//! The `grep` tool: regex search over project files, respecting .gitignore.

use anyhow::{Context, Result};
use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use regex::Regex;
use serde_json::{Value, json};

use std::sync::Arc;

use super::{Escort, Tool, ToolCtx, ToolOutput, ToolSpec, spill, walk_filter, with_left_out};
use crate::permissions::screen::Screen;

const MAX_MATCHES: usize = 100;

pub struct GrepTool;

impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    // Only reads.
    fn mutates(&self, _args: &serde_json::Value) -> bool {
        false
    }

    fn requires_approval(&self, _args: &serde_json::Value) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Search file contents for a regular expression, respecting \
                .gitignore. Returns matches as path:line:text, capped at 100 results. \
                `path` may also be the absolute path of a file a tool result names as its \
                \"full output\"."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regular expression to search for."
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory to search under, relative to the project root (default: project root)."
                    },
                    "glob": {
                        "type": "string",
                        "description": "Optional glob to filter which filenames are searched (e.g. '*.rs')."
                    }
                },
                "required": ["pattern"]
            }),
        }
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        search(ctx, &args, None)
    }

    fn call_escorted(
        &self,
        ctx: &mut ToolCtx,
        args: Value,
        escort: &mut dyn Escort,
    ) -> Result<ToolOutput> {
        let screen = escort.screen();
        search(ctx, &args, screen).map(ToolOutput::text)
    }
}

/// The search. What `screen` hides is neither opened nor entered, and the
/// result says how much that was.
fn search(ctx: &mut ToolCtx, args: &Value, screen: Option<Arc<Screen>>) -> Result<String> {
    let pattern = args
        .get("pattern")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing required argument 'pattern'"))?;
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let glob = args.get("glob").and_then(Value::as_str);

    let re = Regex::new(pattern).with_context(|| format!("invalid regex {pattern:?}"))?;
    let matcher: Option<GlobMatcher> = match glob {
        Some(g) => Some(
            Glob::new(g)
                .with_context(|| format!("invalid glob {g:?}"))?
                .compile_matcher(),
        ),
        None => None,
    };

    // In the project, or output a tool kept for it (which is outside).
    let search_root = match ctx.resolve(path) {
        Ok(inside) => inside,
        Err(e) => spill::kept_file(ctx.project_root, path).ok_or(e)?,
    };
    if !search_root.exists() {
        anyhow::bail!("path {path:?} does not exist");
    }

    let mut matches = Vec::new();
    let mut truncated = false;

    let walker = WalkBuilder::new(&search_root)
        .hidden(false)
        .filter_entry(walk_filter(ctx.project_root, screen.clone()))
        .build();
    'walk: for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let file_path = entry.path();
        if let Some(m) = &matcher
            && let Some(name) = file_path.file_name()
            && !m.is_match(name)
        {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(file_path) else {
            continue; // skip binary/unreadable files
        };
        let rel = file_path
            .strip_prefix(ctx.project_root)
            .unwrap_or(file_path)
            .display();
        for (i, line) in contents.lines().enumerate() {
            if re.is_match(line) {
                matches.push(format!("{rel}:{}:{line}", i + 1));
                if matches.len() >= MAX_MATCHES {
                    truncated = true;
                    break 'walk;
                }
            }
        }
    }

    if matches.is_empty() {
        let none = "no matches found".to_string();
        return Ok(with_left_out(none, screen.as_deref()));
    }
    let mut out = matches.join("\n");
    if truncated {
        out.push_str(&format!("\n[truncated at {MAX_MATCHES} matches]"));
    }
    Ok(with_left_out(out, screen.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::FileState;
    use std::path::PathBuf;

    fn tempdir(name: &str) -> PathBuf {
        let dir = crate::testdir::root().join(format!(
            "atelier-test-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// What the rules name below the start is not opened, and the result
    /// says how much was left out and why.
    #[test]
    fn a_search_leaves_out_what_the_rules_name() {
        use crate::permissions::screen::testing::Project;
        let project = Project::with(
            "grep",
            &[
                ("a.txt", "needle here\n"),
                ("src/b.txt", "needle too\n"),
                ("certs/server.pem", "needle in a key\n"),
                ("certs/readme.txt", "no key, a needle\n"),
                (".env", "needle=1\n"),
                ("web/.env.local", "needle=2\n"),
                ("vault/deep/x.txt", "needle below\n"),
                ("vault/top.txt", "needle on top\n"),
                ("id.key", "needle, asked\n"),
            ],
        );
        let (ask, deny) = (
            ["read(*.key)"],
            ["grep(*.pem)", "read(.env*)", "read(vault/**)"],
        );
        let search = json!({"pattern": "needle"});
        let out = project.run(&GrepTool, search.clone(), &ask, &deny);
        let (mut found, mut notes): (Vec<&str>, Vec<&str>) =
            out.lines().partition(|line| !line.starts_with('['));
        found.sort();
        notes.sort();
        assert_eq!(
            found,
            [
                "a.txt:1:needle here",
                "certs/readme.txt:1:no key, a needle",
                "src/b.txt:1:needle too",
            ],
            "{out}"
        );
        let file = project.0.join("atelier.toml");
        let file = file.display();
        assert_eq!(
            notes,
            [
                format!(
                    "[1 path left out by the permission rule `grep(*.pem)` (project, {file}). \
                     The user has ruled them out: do not go after them another way.]"
                ),
                format!(
                    "[1 path left out: the permission rule `read(*.key)` (project, {file}) asks \
                     before they are read, and a search asks nobody. Read one with `read` and \
                     the user is asked.]"
                ),
                // `.env` and `web/.env.local`; then `vault/deep`, not entered,
                // and `vault/top.txt`.
                format!(
                    "[2 paths left out by the permission rule `read(.env*)` (project, {file}). \
                     The user has ruled them out: do not go after them another way.]"
                ),
                format!(
                    "[2 paths left out by the permission rule `read(vault/**)` (project, \
                     {file}). The user has ruled them out: do not go after them another way.]"
                ),
            ],
            "{out}"
        );
        // Nothing found, and something left out: both are said.
        let out = project.run(&GrepTool, json!({"pattern": "=2"}), &ask, &deny);
        assert!(
            out.starts_with("no matches found\n[1 path left out by"),
            "{out}"
        );
        // From a start no rule reaches into, nothing is said.
        let inside = json!({"pattern": "needle", "path": "src"});
        let out = project.run(&GrepTool, inside, &ask, &deny);
        assert_eq!(out, "src/b.txt:1:needle too");
        // The screen is what leaves them out: the same search without one
        // finds them all.
        let out = project.run(&GrepTool, search, &[], &[]);
        assert_eq!(out.lines().count(), 9, "{out}");
    }

    #[test]
    fn finds_matches() {
        let root = tempdir("grep-basic");
        std::fs::write(root.join("a.txt"), "hello\nworld\nhello again\n").unwrap();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let out = GrepTool
            .call(&mut ctx, json!({"pattern": "hello"}))
            .unwrap();
        assert!(out.contains("a.txt:1:hello"));
        assert!(out.contains("a.txt:3:hello again"));
        assert!(!out.contains("world"));
    }

    #[test]
    fn filters_by_glob() {
        let root = tempdir("grep-glob");
        std::fs::write(root.join("a.txt"), "needle\n").unwrap();
        std::fs::write(root.join("b.rs"), "needle\n").unwrap();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let out = GrepTool
            .call(&mut ctx, json!({"pattern": "needle", "glob": "*.rs"}))
            .unwrap();
        assert!(out.contains("b.rs"));
        assert!(!out.contains("a.txt"));
    }

    #[test]
    fn no_matches() {
        let root = tempdir("grep-none");
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let out = GrepTool.call(&mut ctx, json!({"pattern": "zzz"})).unwrap();
        assert_eq!(out, "no matches found");
    }
}
