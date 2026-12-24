//! Open TODOs provider: a bounded, gitignore-aware scan for `TODO`/`FIXME`/
//! `XXX` markers left in the project's source files.
//!
//! The scan quotes the lines it finds, with no call of the model's behind
//! it for the permission rules to decide: a file `read` may not open — a
//! deny or an ask rule of `read` names it — is not opened here either (see
//! [`crate::permissions::screen::ambient`]), and the list says how many
//! paths which rule left out.

use super::{ContextItem, ContextProvider};
use crate::permissions::screen::{self, Screen};
use ignore::WalkBuilder;
use regex::Regex;
use std::io::BufRead;
use std::path::Path;
use std::sync::Arc;

/// Scans the project (respecting `.gitignore`, text files only) for
/// `TODO`/`FIXME`/`XXX` markers and reports them as a compact
/// [`ContextItem`]. Returns `None` when none are found. The scan is bounded
/// (files, lines, and matches) so it stays cheap on large trees.
pub struct TodosProvider;

const MAX_FILES: usize = 500;
const MAX_TOTAL_LINES: usize = 20_000;
const MAX_MATCHES: usize = 100;
const MAX_SHOWN: usize = 10;
const MAX_FILE_SIZE: u64 = 256 * 1024;

impl ContextProvider for TodosProvider {
    fn name(&self) -> &str {
        "todos"
    }

    fn gather(&self, root: &Path) -> Option<ContextItem> {
        let kept = screen::ambient(root).map(Arc::new);
        let matches = scan_todos(root, kept.clone());
        if matches.is_empty() {
            return None;
        }
        let body = crate::tools::with_left_out(render_todos(&matches), kept.as_deref());
        Some(ContextItem::new("open TODOs", body, 50))
    }
}

/// One `TODO`/`FIXME`/`XXX` occurrence.
struct TodoMatch {
    path: String,
    line: usize,
    marker: &'static str,
    text: String,
}

fn todo_regex() -> Regex {
    Regex::new(r"\b(TODO|FIXME|XXX)\b").expect("valid regex")
}

/// Walks `root` (respecting `.gitignore`, skipping hidden dirs, large files,
/// and non-UTF8/binary files) collecting marker occurrences, bounded by
/// [`MAX_FILES`], [`MAX_TOTAL_LINES`], and [`MAX_MATCHES`]. What `kept`
/// hides is neither opened nor entered.
fn scan_todos(root: &Path, kept: Option<Arc<Screen>>) -> Vec<TodoMatch> {
    let re = todo_regex();
    let mut matches = Vec::new();
    let mut files_scanned = 0usize;
    let mut lines_scanned = 0usize;

    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .filter_entry(move |entry| {
            entry.depth() == 0 || kept.as_ref().is_none_or(|kept| !kept.hides(entry.path()))
        })
        .build();

    for result in walker {
        if files_scanned >= MAX_FILES
            || lines_scanned >= MAX_TOTAL_LINES
            || matches.len() >= MAX_MATCHES
        {
            break;
        }
        let entry = match result {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let size = match entry.metadata() {
            Ok(m) => m.len(),
            Err(_) => continue,
        };
        if size > MAX_FILE_SIZE {
            continue;
        }

        let path = entry.path();
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(_) => continue,
        };

        files_scanned += 1;
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string();

        let reader = std::io::BufReader::new(file);
        for (i, line) in reader.lines().enumerate() {
            if lines_scanned >= MAX_TOTAL_LINES || matches.len() >= MAX_MATCHES {
                break;
            }
            let line = match line {
                Ok(l) => l,
                // Not valid UTF-8 (or unreadable): treat as binary, skip the
                // rest of this file rather than erroring out.
                Err(_) => break,
            };
            lines_scanned += 1;
            if let Some((marker, text)) = find_marker(&re, &line) {
                matches.push(TodoMatch {
                    path: rel.clone(),
                    line: i + 1,
                    marker,
                    text,
                });
            }
        }
    }

    matches
}

/// If `line` contains a `TODO`/`FIXME`/`XXX` marker, returns it plus the
/// trailing text (trimmed of leading punctuation/whitespace).
fn find_marker(re: &Regex, line: &str) -> Option<(&'static str, String)> {
    let m = re.captures(line)?.get(1)?;
    let marker = match m.as_str() {
        "TODO" => "TODO",
        "FIXME" => "FIXME",
        "XXX" => "XXX",
        _ => return None,
    };
    let rest = line[m.end()..].trim_start_matches([':', '-', ' ', '\t']);
    Some((marker, rest.trim().to_string()))
}

fn render_todos(matches: &[TodoMatch]) -> String {
    let mut body = format!("{} open TODO/FIXME/XXX marker(s):\n", matches.len());
    for m in matches.iter().take(MAX_SHOWN) {
        body.push_str(&format!("{}:{}: {} {}\n", m.path, m.line, m.marker, m.text));
    }
    if matches.len() > MAX_SHOWN {
        body.push_str(&format!("+{} more\n", matches.len() - MAX_SHOWN));
    }
    body.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_markers_and_renders() {
        let dir = crate::testdir::root().join(format!("atelier-todos-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.rs"),
            "fn main() {}\n// TODO: fix this\nlet x = 1; // FIXME broken\n",
        )
        .unwrap();

        let provider = TodosProvider;
        let item = provider.gather(&dir).expect("expected todos");
        assert_eq!(item.title, "open TODOs");
        assert!(item.body.contains("2 open TODO/FIXME/XXX marker(s):"));
        assert!(item.body.contains("a.rs:2: TODO fix this"));
        assert!(item.body.contains("a.rs:3: FIXME broken"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_markers_returns_none() {
        let dir =
            crate::testdir::root().join(format!("atelier-todos-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "fn main() {}\n").unwrap();

        let provider = TodosProvider;
        assert!(provider.gather(&dir).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file `read` may not open is not scanned: the list quotes lines.
    #[test]
    fn a_file_read_may_not_open_is_not_scanned() {
        use crate::permissions::screen::testing::Project;

        let rules = "[permissions]\ndeny = [\"read(secrets/**)\"]\nask = [\"read(*.key.rs)\"]\n";
        let project = Project::with(
            "todos-kept",
            &[
                ("atelier.toml", rules),
                ("src/a.rs", "// TODO: say hello\n"),
                ("secrets/plan.rs", "// TODO: rotate KEPT-BACK\n"),
                ("secrets/deep/more.rs", "// FIXME KEPT-BACK\n"),
                ("id.key.rs", "// XXX KEPT-BACK\n"),
            ],
        );
        let item = TodosProvider
            .gather(&project.0)
            .expect("one marker is open");
        assert!(
            item.body.starts_with("1 open TODO/FIXME/XXX marker(s):\n"),
            "{}",
            item.body
        );
        assert!(
            item.body.contains("src/a.rs:1: TODO say hello"),
            "{}",
            item.body
        );
        assert!(!item.body.contains("KEPT-BACK"), "{}", item.body);
        // What was left out is said, in the words of a search: the two
        // files of `secrets`, and the one a rule asks about — nobody is
        // asked for what is gathered unasked.
        let from = format!("(project, {})", project.0.join("atelier.toml").display());
        assert!(
            item.body.contains(&format!(
                "[2 paths left out by the permission rule `read(secrets/**)` {from}. The user \
                 has ruled them out: do not go after them another way.]"
            )),
            "{}",
            item.body
        );
        assert!(
            item.body.contains(&format!(
                "[1 path left out: the permission rule `read(*.key.rs)` {from} asks before"
            )),
            "{}",
            item.body
        );
        // With nothing else to list, nothing is said at all.
        std::fs::remove_file(project.0.join("src/a.rs")).unwrap();
        assert!(TodosProvider.gather(&project.0).is_none());
    }

    #[test]
    fn find_marker_extracts_text() {
        let re = todo_regex();
        assert_eq!(
            find_marker(&re, "// TODO: fix this"),
            Some(("TODO", "fix this".to_string()))
        );
        assert_eq!(find_marker(&re, "no markers here"), None);
    }
}
