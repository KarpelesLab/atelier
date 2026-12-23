//! The `ls` tool: list directory entries.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use std::sync::Arc;

use super::{Escort, Tool, ToolCtx, ToolOutput, ToolSpec, with_left_out};
use crate::permissions::screen::Screen;

pub struct LsTool;

impl Tool for LsTool {
    fn name(&self) -> &str {
        "ls"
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
            description: "List the entries of a directory (default: the project root). \
                Directories are shown with a trailing '/'."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory to list, relative to the project root (default: project root)."
                    }
                },
                "required": []
            }),
        }
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        list(ctx, &args, None)
    }

    fn call_escorted(
        &self,
        ctx: &mut ToolCtx,
        args: Value,
        escort: &mut dyn Escort,
    ) -> Result<ToolOutput> {
        let screen = escort.screen();
        list(ctx, &args, screen).map(ToolOutput::text)
    }
}

/// The listing. An entry `screen` hides is not listed, and the result says
/// how many were not.
fn list(ctx: &mut ToolCtx, args: &Value, screen: Option<Arc<Screen>>) -> Result<String> {
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let resolved = ctx.resolve(path)?;
    if !resolved.exists() {
        bail!("path {path:?} does not exist");
    }
    if !resolved.is_dir() {
        bail!("path {path:?} is not a directory");
    }

    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&resolved).with_context(|| format!("listing {path:?}"))? {
        let entry = entry.with_context(|| format!("reading entry in {path:?}"))?;
        if screen.as_ref().is_some_and(|s| s.hides(&entry.path())) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push(if is_dir { format!("{name}/") } else { name });
    }
    entries.sort();

    // Nothing to list is not an empty directory when something of it
    // was left out: the note says what.
    let left_out = with_left_out(String::new(), screen.as_deref());
    if entries.is_empty() && left_out.is_empty() {
        return Ok("(empty directory)".to_string());
    }
    Ok(with_left_out(entries.join("\n"), screen.as_deref()))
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

    /// An entry the rules name is not listed, and the result says how
    /// many were not.
    #[test]
    fn a_listing_leaves_out_the_entries_the_rules_name() {
        use crate::permissions::screen::testing::Project;
        let project = Project::with(
            "ls",
            &[
                ("a.txt", ""),
                (".env", ""),
                (".env.local", ""),
                ("build/out.o", ""),
                ("src/deep/.env", ""),
            ],
        );
        let deny = ["ls(.env*)", "ls(build)", "read(a.txt)"];
        let out = project.run(&LsTool, json!({}), &[], &deny);
        let file = project.0.join("atelier.toml");
        let file = file.display();
        assert_eq!(
            out,
            format!(
                "a.txt\nsrc/\n\
                 [2 paths left out by the permission rule `ls(.env*)` (project, {file}). The \
                 user has ruled them out: do not go after them another way.]\n\
                 [1 path left out by the permission rule `ls(build)` (project, {file}). The \
                 user has ruled them out: do not go after them another way.]"
            )
        );
        // A directory all of whose entries are left out is not an empty one.
        let out = project.run(&LsTool, json!({"path": "src/deep"}), &[], &deny);
        assert!(out.starts_with("[1 path left out by"), "{out}");
        let out = project.run(&LsTool, json!({"path": "src/deep"}), &[], &[]);
        assert_eq!(out, ".env");
    }

    #[test]
    fn lists_entries_with_dir_marker() {
        let root = tempdir("ls-basic");
        std::fs::write(root.join("b.txt"), "").unwrap();
        std::fs::create_dir_all(root.join("a_dir")).unwrap();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let out = LsTool.call(&mut ctx, json!({})).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["a_dir/", "b.txt"]);
    }

    #[test]
    fn empty_dir() {
        let root = tempdir("ls-empty");
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let out = LsTool.call(&mut ctx, json!({})).unwrap();
        assert_eq!(out, "(empty directory)");
    }

    #[test]
    fn missing_path_errors() {
        let root = tempdir("ls-missing");
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        assert!(LsTool.call(&mut ctx, json!({"path": "nope"})).is_err());
    }

    #[test]
    fn file_path_errors() {
        let root = tempdir("ls-file");
        std::fs::write(root.join("f.txt"), "x").unwrap();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        assert!(LsTool.call(&mut ctx, json!({"path": "f.txt"})).is_err());
    }

    #[test]
    fn path_escape_rejected() {
        let root = tempdir("ls-escape");
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        assert!(LsTool.call(&mut ctx, json!({"path": "../"})).is_err());
    }
}
