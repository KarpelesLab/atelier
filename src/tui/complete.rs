//! Completion of what is being typed on the input line, on Tab: the name
//! of a slash command, or a file path.
//!
//! [`complete`] reads the text before the cursor and says what it could
//! become; [`Menu`] is those candidates while the user chooses among them,
//! and how they are listed under the input line. Nothing here touches the
//! terminal or the editor: [`super::line`] does both.
//!
//! # What is completed
//!
//! - **A command name**: the first word of the draft, when it starts with
//!   a slash. The names are those of [`commands`]: the built-in commands,
//!   the command files and the connected MCP servers' prompts, as
//!   `commands/list` gives them (see `docs/protocol.md`) — from the session
//!   itself where the terminal runs it, from its owner where the terminal
//!   is a remote.
//! - **A path**, anywhere else: the word before the cursor, completed
//!   against the files that are there. In a command's argument
//!   (`/image shots/lo`) it is relative to where the terminal is; in a
//!   prompt, to the session's directory, which is where the agent will
//!   look for it. A word that names nothing completes to nothing: Tab in
//!   the middle of a sentence is not a mistake to correct. `~/` is the
//!   home directory, and a leading `@` (a file mentioned to the agent)
//!   stays in front of what follows it.
//!
//! Hidden files are offered only to a word that starts their name with a
//! dot. A directory completes with its slash, ready for the next name.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::input::{char_width, clip, text_width};

/// The most candidates a directory gives: past this they are not all read.
const MOST: usize = 2000;

/// A command that can be typed after a slash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Command {
    /// Without the slash: `model`, `git:sync`, `mcp:github:review`.
    pub name: String,
    /// As typed, with what it takes: `/model [provider/model#variant]`.
    pub usage: String,
    /// One line on what it does.
    pub about: String,
}

/// The commands in the answer to `commands/list` (what
/// `Session::commands_data` returns): built-in ones, command files and MCP
/// prompts, one entry per name, by name.
pub(crate) fn commands(data: &Value) -> Vec<Command> {
    let text = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_string();
    let list = |key: &str| data[key].as_array().cloned().unwrap_or_default();
    let mut out: Vec<Command> = Vec::new();
    for builtin in list("builtin") {
        out.push(Command {
            name: text(&builtin, "name"),
            usage: text(&builtin, "usage"),
            about: text(&builtin, "description"),
        });
    }
    for other in list("custom").into_iter().chain(list("prompts")) {
        let name = text(&other, "name");
        let usage = match other["argument_hint"].as_str() {
            Some(hint) if !hint.is_empty() => format!("/{name} {hint}"),
            _ => format!("/{name}"),
        };
        let about = text(&other, "description");
        out.push(Command { name, usage, about });
    }
    out.retain(|command| !command.name.is_empty());
    // A command with several forms (`/mcp`, `/mcp add …`) is listed once,
    // as its first.
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|later, first| later.name == first.name);
    out
}

/// What the text before the cursor could become.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    /// What replaces the word.
    pub text: String,
    /// What the list shows for it.
    pub label: String,
    /// One line about it, or nothing.
    pub about: String,
    /// Nothing follows it: a command's name or a file, after which a
    /// space is due — unlike a directory, which goes on.
    pub whole: bool,
}

/// The candidates for a word, and how much before the cursor they replace.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Found {
    /// The characters before the cursor that are the word.
    pub chars: usize,
    pub candidates: Vec<Candidate>,
}

/// Where the names come from.
pub(crate) struct Places<'a> {
    pub commands: &'a [Command],
    /// Where a relative path in a command's argument starts from.
    pub here: &'a Path,
    /// Where one in a prompt does.
    pub there: &'a Path,
    /// The user's home directory, for `~/`.
    pub home: Option<&'a Path>,
}

/// What `before` — the text between the start of the cursor's line and the
/// cursor — could be completed to. `first_line`: it starts the draft, so a
/// leading slash makes it a command line.
pub(crate) fn complete(before: &str, first_line: bool, places: &Places<'_>) -> Option<Found> {
    let command_line = first_line && before.starts_with('/');
    if command_line && !before.contains(char::is_whitespace) {
        let prefix = &before[1..];
        let candidates: Vec<Candidate> = places
            .commands
            .iter()
            .filter(|command| command.name.starts_with(prefix))
            .map(|command| Candidate {
                text: format!("/{}", command.name),
                label: command.usage.clone(),
                about: command.about.clone(),
                whole: true,
            })
            .collect();
        // No such command: it may be a path the prompt starts with.
        if !candidates.is_empty() || !prefix.contains('/') {
            let chars = before.chars().count();
            return Some(Found { chars, candidates }).filter(|found| !found.candidates.is_empty());
        }
    }
    let (word, quoted) = word(before, command_line);
    // In a prompt, a file may be mentioned as `@path`.
    let (mark, path) = match word.strip_prefix('@') {
        Some(path) if !command_line => ("@", path),
        _ => ("", word),
    };
    // With nothing typed, only where a path is what the command takes.
    if path.is_empty() && !(mark.is_empty() && takes_path(before, command_line)) {
        return None;
    }
    let base = if command_line {
        places.here
    } else {
        places.there
    };
    let mut candidates = paths(path, base, places.home);
    for candidate in &mut candidates {
        // A command's argument is one word: a name with a space is quoted,
        // the quote left open on a directory, which goes on.
        let spaced = candidate.text.contains(char::is_whitespace);
        candidate.text = match (command_line && (quoted || spaced), candidate.whole) {
            (true, true) => format!("\"{}\"", candidate.text),
            (true, false) => format!("\"{}", candidate.text),
            (false, _) => format!("{mark}{}", candidate.text),
        };
    }
    let chars = word.chars().count() + usize::from(quoted);
    Some(Found { chars, candidates }).filter(|found| !found.candidates.is_empty())
}

/// The word that ends `before`: what follows its last space — or, on a
/// command line, its last opening quote if that is still open (then the
/// second value is `true`, and the quote is not part of the word).
fn word(before: &str, command_line: bool) -> (&str, bool) {
    let (mut start, mut open) = (0, None);
    for (at, c) in before.char_indices() {
        match c {
            '"' if command_line && open.is_some() => open = None,
            '"' if command_line && start == at => open = Some(at + 1),
            c if c.is_whitespace() && open.is_none() => start = at + c.len_utf8(),
            _ => {}
        }
    }
    match open {
        Some(open) => (&before[open..], true),
        None => (&before[start..], false),
    }
}

/// Whether the command line `before` is at an argument that is a path
/// whatever is typed of it: `/image`'s.
fn takes_path(before: &str, command_line: bool) -> bool {
    let mut words = before.split_whitespace();
    command_line && words.next() == Some("/image") && words.next().is_none()
}

/// The files `typed` could name, seen from `base`: as text that replaces
/// it — the directory as typed, then the name.
fn paths(typed: &str, base: &Path, home: Option<&Path>) -> Vec<Candidate> {
    let (dir, prefix) = match typed.rfind('/') {
        Some(at) => typed.split_at(at + 1),
        None => ("", typed),
    };
    let look_in: PathBuf = match (dir.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ if dir.is_empty() => base.to_path_buf(),
        _ => base.join(dir),
    };
    let Ok(entries) = std::fs::read_dir(&look_in) else {
        return Vec::new();
    };
    let mut found: Vec<(String, bool)> = Vec::new();
    for entry in entries.flatten().take(MOST) {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(prefix) || (name.starts_with('.') && !prefix.starts_with('.')) {
            continue;
        }
        // A name that could not be drawn could not be typed either.
        if name.chars().any(char::is_control) {
            continue;
        }
        // Through a link: what matters is whether it can be gone into.
        let is_dir = std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_dir());
        found.push((name, is_dir));
    }
    found.sort();
    found
        .into_iter()
        .map(|(name, is_dir)| {
            let slash = if is_dir { "/" } else { "" };
            Candidate {
                text: format!("{dir}{name}{slash}"),
                label: format!("{name}{slash}"),
                about: String::new(),
                whole: !is_dir,
            }
        })
        .collect()
}

/// What all of `candidates` start with.
fn common(candidates: &[Candidate]) -> String {
    let mut texts = candidates.iter().map(|c| c.text.as_str());
    let Some(first) = texts.next() else {
        return String::new();
    };
    let mut len = first.len();
    for text in texts {
        let same = first
            .char_indices()
            .zip(text.chars())
            .find(|((_, a), b)| a != b)
            .map_or(first.len().min(text.len()), |((at, _), _)| at);
        len = len.min(same);
    }
    first[..len].to_string()
}

/// How a stretch of what is shown under the input line is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    /// As text is.
    Plain,
    /// Dimmed: what explains, beside what is chosen from.
    Dim,
    /// Standing out: the candidate the user is on.
    Chosen,
}

/// One row of what is shown under the input line: stretches of text, each
/// with how it is drawn.
pub(crate) type MenuRow = Vec<(String, Tone)>;

/// The candidates for the word before the cursor, while the user chooses
/// among them: listed under the input line, gone through with Tab.
pub(crate) struct Menu {
    candidates: Vec<Candidate>,
    /// The one that is on the input line, once Tab went to one.
    selected: Option<usize>,
    /// The word as it was typed, to put back if the list is given up.
    typed: String,
    /// What is on the input line in the word's place.
    there: String,
}

/// What Tab did to the word before the cursor.
pub(crate) enum Tabbed {
    /// Nothing could be made of it.
    Nothing,
    /// It became this: put it in place of the `chars` characters before
    /// the cursor. With a list to choose from, or — `None` — finished.
    Put {
        chars: usize,
        text: String,
        menu: Option<Menu>,
    },
}

/// Tab on a word nothing is listed for yet: complete it as far as its
/// candidates agree, and list them if they do not.
pub(crate) fn tab(before: &str, first_line: bool, places: &Places<'_>) -> Tabbed {
    let Some(found) = complete(before, first_line, places) else {
        return Tabbed::Nothing;
    };
    let typed: String = {
        let all: Vec<char> = before.chars().collect();
        all[all.len() - found.chars..].iter().collect()
    };
    if let [only] = found.candidates.as_slice() {
        let space = if only.whole { " " } else { "" };
        return Tabbed::Put {
            chars: found.chars,
            text: format!("{}{space}", only.text),
            menu: None,
        };
    }
    // As far as they all agree — never less than what was typed (a quote
    // added in front makes the two differ from the start).
    let agreed = common(&found.candidates);
    let there = match agreed.len() > typed.len() || !agreed.starts_with(&typed) {
        true if !agreed.is_empty() => agreed,
        _ => typed.clone(),
    };
    Tabbed::Put {
        chars: found.chars,
        text: there.clone(),
        menu: Some(Menu {
            candidates: found.candidates,
            selected: None,
            typed,
            there,
        }),
    }
}

impl Menu {
    /// Go to the next candidate (the one before with `back`), around the
    /// ends. Returns how many characters before the cursor to replace, and
    /// with what.
    pub(crate) fn step(&mut self, back: bool) -> (usize, String) {
        let n = self.candidates.len();
        let next = match (self.selected, back) {
            (None, false) => 0,
            (None, true) => n - 1,
            (Some(at), false) => (at + 1) % n,
            (Some(at), true) => (at + n - 1) % n,
        };
        self.selected = Some(next);
        self.put(self.candidates[next].text.clone())
    }

    fn put(&mut self, text: String) -> (usize, String) {
        let chars = self.there.chars().count();
        self.there = text.clone();
        (chars, text)
    }

    /// Give the list up: the word goes back to what was typed.
    pub(crate) fn undo(mut self) -> (usize, String) {
        let typed = self.typed.clone();
        self.put(typed)
    }

    /// Whether Tab went to a candidate, which Enter would then take.
    pub(crate) fn chosen(&self) -> bool {
        self.selected.is_some()
    }

    /// What to add after the candidate that was taken: a space after one
    /// that is whole.
    pub(crate) fn after(&self) -> &'static str {
        match self.selected.map(|at| &self.candidates[at]) {
            Some(candidate) if candidate.whole => " ",
            _ => "",
        }
    }

    /// The list, in at most `max` rows of `width` columns: one candidate a
    /// row with what it does beside it, or — names alone, as files are —
    /// in columns. With more than fit, the rows around the chosen one and
    /// a last row saying how many more there are.
    pub(crate) fn rows(&self, width: usize, max: usize) -> Vec<MenuRow> {
        let width = width.saturating_sub(1).max(1);
        let n = self.candidates.len();
        if max == 0 || n == 0 {
            return Vec::new();
        }
        let widest = self
            .candidates
            .iter()
            .map(|c| text_width(&c.label))
            .max()
            .unwrap_or(0);
        let described = self.candidates.iter().any(|c| !c.about.is_empty());
        // How many candidates a row holds, and in how many columns each.
        let cell = (widest + 2).min(width.saturating_sub(2).max(1));
        let per_row = match described {
            true => 1,
            false => (width.saturating_sub(2) / cell).max(1),
        };
        let all = n.div_ceil(per_row);
        // With more rows than fit, the last one says so.
        let shown = if all > max {
            max.saturating_sub(1).max(1)
        } else {
            all
        };
        let at = self.selected.unwrap_or(0) / per_row;
        let top = at.saturating_sub(shown - 1).min(all - shown);
        let mut rows: Vec<MenuRow> = Vec::new();
        for row in top..top + shown {
            let mut out: MenuRow = vec![("  ".to_string(), Tone::Dim)];
            for index in row * per_row..((row + 1) * per_row).min(n) {
                let candidate = &self.candidates[index];
                let tone = match self.selected == Some(index) {
                    true => Tone::Chosen,
                    false => Tone::Plain,
                };
                let label = clip(&candidate.label, cell.saturating_sub(2).max(1));
                let pad = " ".repeat(cell.saturating_sub(text_width(label)));
                out.push((label.to_string(), tone));
                // What it does, beside it, in the room there is.
                let about = match described {
                    true => clip(&candidate.about, width.saturating_sub(2 + cell)),
                    false => "",
                };
                out.push((format!("{pad}{about}"), Tone::Dim));
            }
            rows.push(out);
        }
        if all > shown && max > 1 {
            let hidden = n - (shown * per_row).min(n);
            // (Of a list scrolled to its end, the ones above.)
            rows.push(vec![(format!("  … {hidden} more"), Tone::Dim)]);
        }
        rows
    }
}

/// The columns a row of the list takes.
pub(crate) fn row_width(row: &MenuRow) -> usize {
    row.iter()
        .map(|(text, _)| text.chars().map(char_width).sum::<usize>())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listed() -> Vec<Command> {
        commands(&json!({
            "builtin": [
                {"name": "help", "usage": "/help", "description": "show this help"},
                {"name": "model", "usage": "/model [provider/model#variant]",
                 "description": "show or switch the active model"},
                {"name": "models", "usage": "/models",
                 "description": "list the models each provider offers"},
                {"name": "mcp", "usage": "/mcp", "description": "list configured MCP servers"},
                {"name": "mcp", "usage": "/mcp remove <name>", "description": "remove an MCP server"},
                {"name": "image", "usage": "/image <path>", "description": "attach an image"},
            ],
            "custom": [
                {"name": "fix", "description": "fix an issue", "argument_hint": "<issue>",
                 "model": null, "path": "/p/.atelier/commands/fix.md"},
                {"name": "git:sync", "description": "sync", "argument_hint": null},
            ],
            "prompts": [
                {"name": "mcp:github:review", "server": "github", "prompt": "review",
                 "description": "Review a pull request", "argument_hint": "<number>"},
            ],
            "skills": [{"name": "deploy", "description": "ship a release"}],
        }))
    }

    /// A directory of a test's own, with these files (a name ending in a
    /// slash is a directory), removed with it.
    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str, files: &[&str]) -> Tree {
            let dir = crate::testdir::root()
                .join(format!("atelier-complete-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            for file in files {
                let path = dir.join(file);
                if file.ends_with('/') {
                    std::fs::create_dir_all(&path).unwrap();
                } else {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(&path, "").unwrap();
                }
            }
            Tree(dir)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn texts(found: Option<Found>) -> Vec<String> {
        let found = found.map(|found| found.candidates).unwrap_or_default();
        found.into_iter().map(|c| c.text).collect()
    }

    #[test]
    fn commands_are_listed_once_by_name_from_every_source() {
        let names: Vec<String> = listed().into_iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            [
                "fix",
                "git:sync",
                "help",
                "image",
                "mcp",
                "mcp:github:review",
                "model",
                "models"
            ]
        );
        let all = listed();
        let usage = |name: &str| all.iter().find(|c| c.name == name).unwrap().usage.clone();
        assert_eq!(usage("mcp"), "/mcp");
        assert_eq!(usage("fix"), "/fix <issue>");
        assert_eq!(usage("git:sync"), "/git:sync");
        assert_eq!(usage("mcp:github:review"), "/mcp:github:review <number>");
        // Something else answered: no commands, no panic.
        assert!(commands(&json!({"error": "busy"})).is_empty());
    }

    #[test]
    fn a_command_name_is_completed_from_the_start_of_the_draft() {
        let all = listed();
        let nowhere = Path::new("/nonexistent");
        let places = Places {
            commands: &all,
            here: nowhere,
            there: nowhere,
            home: None,
        };
        assert_eq!(texts(complete("/mo", true, &places)), ["/model", "/models"]);
        assert_eq!(
            texts(complete("/mcp", true, &places)),
            ["/mcp", "/mcp:github:review"]
        );
        let found = complete("/gi", true, &places).unwrap();
        assert_eq!(found.chars, 3);
        assert_eq!(found.candidates[0].label, "/git:sync");
        assert!(found.candidates[0].whole);
        // Every command, to a slash alone.
        assert_eq!(texts(complete("/", true, &places)).len(), 8);
        // Not a command: nothing. Nor on a later line, nor after a space.
        assert_eq!(complete("/zz", true, &places), None);
        assert_eq!(complete("/mo", false, &places), None);
        assert_eq!(complete(" /mo", true, &places), None);
        assert_eq!(complete("say /mo", true, &places), None);
    }

    #[test]
    fn a_path_is_completed_where_one_is_typed() {
        let tree = Tree::new(
            "paths",
            &[
                "shots/login.png",
                "shots/logout.png",
                "shots/old/",
                "src/main.rs",
                "space dir/a file.txt",
                ".hidden/x",
                "README.md",
            ],
        );
        let elsewhere = Tree::new("elsewhere", &["notes.txt", "shots/there.png"]);
        let all = listed();
        let places = Places {
            commands: &all,
            here: &tree.0,
            there: &elsewhere.0,
            home: Some(&tree.0),
        };
        // A command's argument: from where the terminal is.
        assert_eq!(texts(complete("/image sh", true, &places)), ["shots/"]);
        assert_eq!(
            texts(complete("/image shots/lo", true, &places)),
            ["shots/login.png", "shots/logout.png"]
        );
        let found = complete("/image shots/", true, &places).unwrap();
        assert_eq!(found.chars, 6);
        let labels: Vec<&str> = found.candidates.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["login.png", "logout.png", "old/"]);
        let whole: Vec<bool> = found.candidates.iter().map(|c| c.whole).collect();
        assert_eq!(whole, [true, true, false]);
        // `/image` takes a path: everything there, to nothing typed —
        // less what is hidden, which a dot asks for.
        assert_eq!(
            texts(complete("/image ", true, &places)),
            ["README.md", "shots/", "space dir/", "src/"].map(|name| match name.contains(' ') {
                true => format!("\"{name}"),
                false => name.to_string(),
            })
        );
        assert_eq!(texts(complete("/image .", true, &places)), [".hidden/"]);
        // Another command's argument completes once there is a word.
        assert_eq!(complete("/fix ", true, &places), None);
        assert_eq!(texts(complete("/fix RE", true, &places)), ["README.md"]);
        // A name with a space is one word in quotes, open on a directory.
        assert_eq!(
            texts(complete("/image sp", true, &places)),
            ["\"space dir/"]
        );
        let found = complete("/image \"space dir/a", true, &places).unwrap();
        assert_eq!(found.chars, 12);
        assert_eq!(found.candidates[0].text, "\"space dir/a file.txt\"");
        // The home directory, and an absolute path.
        assert_eq!(texts(complete("/image ~/sr", true, &places)), ["~/src/"]);
        let absolute = format!("{}/sho", tree.0.display());
        assert_eq!(
            texts(complete(&format!("/image {absolute}"), true, &places)),
            [format!("{}/shots/", tree.0.display())]
        );

        // In a prompt: from the session's directory, and only a word.
        assert_eq!(texts(complete("look at no", true, &places)), ["notes.txt"]);
        assert_eq!(
            texts(complete("compare @shots/th", false, &places)),
            ["@shots/there.png"]
        );
        assert_eq!(complete("look at ", true, &places), None);
        assert_eq!(complete("look at @", true, &places), None);
        assert_eq!(complete("an ordinary word", true, &places), None);
        // Prose with a space in a name is not quoted.
        let found = complete(
            "see sp",
            true,
            &Places {
                there: &tree.0,
                ..places
            },
        );
        assert_eq!(texts(found), ["space dir/"]);
        // A prompt that starts with a path is not a command.
        assert_eq!(
            texts(complete(&absolute, true, &places)),
            [format!("{}/shots/", tree.0.display())]
        );
        // What is not there completes to nothing.
        assert_eq!(complete("/image nowhere/x", true, &places), None);
    }

    fn places<'a>(all: &'a [Command], dir: &'a Path) -> Places<'a> {
        Places {
            commands: all,
            here: dir,
            there: dir,
            home: None,
        }
    }

    #[test]
    fn tab_completes_as_far_as_the_candidates_agree() {
        let tree = Tree::new("tab", &["shots/login.png", "shots/logout.png", "src/"]);
        let all = listed();
        let places = places(&all, &tree.0);
        // One candidate: taken, with the space that follows a whole one.
        let Tabbed::Put { chars, text, menu } = tab("/he", true, &places) else {
            panic!("nothing for /he");
        };
        assert_eq!((chars, text.as_str(), menu.is_none()), (3, "/help ", true));
        // A directory goes on: no space.
        let Tabbed::Put { text, menu, .. } = tab("/image sh", true, &places) else {
            panic!("nothing for sh");
        };
        assert_eq!((text.as_str(), menu.is_none()), ("shots/", true));
        // Several: what they share, and the list.
        let Tabbed::Put { chars, text, menu } = tab("/image shots/l", true, &places) else {
            panic!("nothing for shots/l");
        };
        assert_eq!((chars, text.as_str()), (7, "shots/log"));
        let mut menu = menu.expect("a list");
        assert!(!menu.chosen());
        // Tab goes through them, around the end; Shift-Tab back.
        assert_eq!(menu.step(false), (9, "shots/login.png".to_string()));
        assert!(menu.chosen());
        assert_eq!(menu.after(), " ");
        assert_eq!(menu.step(false), (15, "shots/logout.png".to_string()));
        assert_eq!(menu.step(false), (16, "shots/login.png".to_string()));
        assert_eq!(menu.step(true), (15, "shots/logout.png".to_string()));
        // Given up: what was typed.
        assert_eq!(menu.undo(), (16, "shots/l".to_string()));
        // Nothing to complete.
        assert!(matches!(tab("/zz", true, &places), Tabbed::Nothing));
        assert!(matches!(tab("plain words", true, &places), Tabbed::Nothing));
        // Candidates that share nothing more leave the word as typed.
        let Tabbed::Put { text, menu, .. } = tab("/m", true, &places) else {
            panic!("nothing for /m");
        };
        assert_eq!(text, "/m");
        let mut menu = menu.unwrap();
        assert_eq!(menu.step(true), (2, "/models".to_string()));
    }

    fn plain(rows: &[MenuRow]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                row.iter()
                    .map(|(text, _)| text.as_str())
                    .collect::<String>()
            })
            .map(|row| row.trim_end().to_string())
            .collect()
    }

    #[test]
    fn commands_are_listed_with_what_they_do() {
        let tree = Tree::new("rows", &[]);
        let all = listed();
        let places = places(&all, &tree.0);
        let Tabbed::Put { menu, .. } = tab("/m", true, &places) else {
            panic!("nothing for /m");
        };
        let mut menu = menu.unwrap();
        let row = |usage: &str, about: &str| format!("  {usage:<33}{about}");
        assert_eq!(
            plain(&menu.rows(80, 8)),
            [
                row("/mcp", "list configured MCP servers"),
                row("/mcp:github:review <number>", "Review a pull request"),
                row(
                    "/model [provider/model#variant]",
                    "show or switch the active model"
                ),
                row("/models", "list the models each provider offers"),
            ]
        );
        // None is marked until Tab goes to one.
        let chosen = |rows: &[MenuRow]| {
            let all = rows.iter().flatten();
            all.filter(|(_, tone)| *tone == Tone::Chosen).count()
        };
        assert_eq!(chosen(&menu.rows(80, 8)), 0);
        menu.step(false);
        menu.step(false);
        let rows = menu.rows(80, 8);
        assert_eq!(
            rows[1][1],
            ("/mcp:github:review <number>".to_string(), Tone::Chosen)
        );
        assert_eq!(chosen(&rows), 1);
        // No row is wider than the window, whatever it has to say.
        for width in [8, 20, 40] {
            for row in menu.rows(width, 8) {
                assert!(row_width(&row) < width, "{width}: {row:?}");
            }
        }
        // (Nor does a window of no width at all bring it down.)
        let _ = (menu.rows(0, 8), menu.rows(1, 8), menu.rows(3, 1));
        // With no room for all: the rows around the chosen one, and how
        // many are not shown.
        assert_eq!(
            plain(&menu.rows(80, 3)),
            [
                row("/mcp", "list configured MCP servers"),
                row("/mcp:github:review <number>", "Review a pull request"),
                "  … 2 more".to_string(),
            ]
        );
        menu.step(false);
        menu.step(false);
        let rows = plain(&menu.rows(80, 3));
        assert!(rows[1].starts_with("  /models "), "{rows:?}");
        assert_eq!(rows[2], "  … 2 more");
        assert!(menu.rows(80, 0).is_empty());
    }

    #[test]
    fn files_are_listed_in_columns() {
        let names: Vec<String> = (1..=9).map(|n| format!("file-{n}.txt")).collect();
        let files: Vec<&str> = names.iter().map(String::as_str).collect();
        let tree = Tree::new("columns", &files);
        let all = listed();
        let places = places(&all, &tree.0);
        let Tabbed::Put { text, menu, .. } = tab("/image f", true, &places) else {
            panic!("nothing for f");
        };
        assert_eq!(text, "file-");
        let mut menu = menu.unwrap();
        assert_eq!(
            plain(&menu.rows(40, 8)),
            [
                "  file-1.txt  file-2.txt  file-3.txt",
                "  file-4.txt  file-5.txt  file-6.txt",
                "  file-7.txt  file-8.txt  file-9.txt",
            ]
        );
        // Tab goes along the rows.
        for _ in 0..5 {
            menu.step(false);
        }
        let rows = menu.rows(40, 8);
        assert_eq!(rows[1][3], ("file-5.txt".to_string(), Tone::Chosen));
        // Fewer rows than there are: the chosen one's stays in sight.
        assert_eq!(
            plain(&menu.rows(40, 2)),
            ["  file-4.txt  file-5.txt  file-6.txt", "  … 6 more"]
        );
    }
}
