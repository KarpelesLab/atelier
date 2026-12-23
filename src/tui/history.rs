//! The lines entered at the prompt, kept to be had again: Up and Down go
//! through them, Ctrl-R searches them.
//!
//! # Where they are kept
//!
//! In the project's state directory (see [`crate::state`]), in
//! `input-history.jsonl`: one line of JSON per entry, oldest first —
//!
//! ```json
//! {"at":1766534400,"text":"fix the test\nthen run it","folded":[[13,2048]]}
//! ```
//!
//! `at` is when it was entered (seconds since the epoch), `text` the line
//! whole, `folded` the stretches of it that were pastes shown folded (see
//! [`super::input`]), each as where it starts and how long it is, in
//! characters; absent when there are none. Unknown fields are ignored and
//! a line that is not such an object is skipped, so the file can be edited
//! by hand — or removed, which is how the history is cleared.
//!
//! Every terminal of a project reads and appends the same file, whether it
//! runs the session or is attached to one: the history is the project's.
//! An entry is appended in one write to a file opened for appending, under
//! an advisory lock, so two terminals entering lines at the same time lose
//! neither; a terminal looks at the file again when its user starts going
//! back through the history, and so sees what the others entered.
//!
//! # Bounds
//!
//! [`KEEP`] entries, and [`FILE_BYTES`] for the file: past either the
//! oldest go, when a terminal that reads the file finds it too long (the
//! file is rewritten beside itself and renamed into place, under the same
//! lock). An entry that is by itself half of what the file may hold is not
//! written: it stays with the terminal that entered it, until that ends.
//!
//! # What is not history
//!
//! A line that starts with a space is not kept — the shells' convention for
//! a line to leave no trace. Neither is what is typed anywhere but at the
//! prompt: an answer to a question, a key at an approval, what goes to a
//! running command. Those never get here: only [`super::line`] adds.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use super::input::{Draft, Entry, LineEditor};

/// The file, in the project's state directory.
pub(crate) const FILE: &str = "input-history.jsonl";
/// How many entries are kept.
pub(crate) const KEEP: usize = 1000;
/// How long the file may get before its oldest entries go.
const FILE_BYTES: u64 = 2 * 1024 * 1024;
/// How long an append waits for another terminal's, before it goes ahead
/// without the lock (one write to a file opened for appending lands whole
/// anyway).
const LOCK_WAIT: Duration = Duration::from_millis(250);

/// The file as it was when last read: enough to tell that it changed.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    inode: u64,
}

impl Stamp {
    fn of(path: &Path) -> Option<Stamp> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Stamp {
            len: meta.len(),
            modified: meta.modified().ok(),
            inode: meta.ino(),
        })
    }
}

/// A search through the history, while it goes on ([`History::search`]).
pub(crate) struct Search {
    /// What is looked for.
    pub query: String,
    /// The entry that is on the input line, if one matched.
    found: Option<usize>,
    /// Nothing (more) matched what was last asked.
    pub failed: bool,
    /// Where the search started from: entries older than this one.
    from: usize,
    /// What was on the input line when it started, to put back if it is
    /// given up.
    aside: Draft,
}

/// One step of a search.
pub(crate) enum Step {
    /// A character more to look for.
    Typed(char),
    /// The last character taken back.
    Erased,
    /// The next match further back.
    Older,
    /// The next match back towards now.
    Newer,
}

#[derive(Default)]
pub(crate) struct History {
    /// Oldest first.
    entries: Vec<Entry>,
    /// Entered here and not in the file (too long for it, or it could not
    /// be written): kept across a reading of the file.
    unsaved: Vec<Entry>,
    file: Option<PathBuf>,
    seen: Option<Stamp>,
    /// Whether [`bind`](Self::bind) was called: once is enough.
    bound: bool,
    /// The entry on the input line, while the user goes through them.
    at: Option<usize>,
    /// The draft that was on the input line before, to come back to.
    aside: Option<Draft>,
}

impl History {
    /// A history that is kept nowhere: for where there is no project.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The history kept in the file `path`.
    #[cfg(test)]
    pub(crate) fn at(path: PathBuf) -> Self {
        let mut history = Self::new();
        history.open(path);
        history
    }

    /// Keep the history with the state of the project at `root`. The first
    /// call counts; with nowhere to keep state the history is this
    /// terminal's, until it ends.
    pub(crate) fn bind(&mut self, root: &Path) {
        if std::mem::replace(&mut self.bound, true) {
            return;
        }
        if let Some(dir) = crate::state::dir(root) {
            self.open(dir.join(FILE));
        }
    }

    fn open(&mut self, path: PathBuf) {
        self.bound = true;
        self.file = Some(path);
        self.read();
    }

    /// Read the file, if it changed since it was last read.
    fn read(&mut self) {
        let Some(path) = self.file.clone() else {
            return;
        };
        let stamp = Stamp::of(&path);
        if stamp == self.seen && stamp.is_some() {
            return;
        }
        let mut text = std::fs::read(&path).unwrap_or_default();
        // Too long: the oldest go, for every terminal.
        let lines = text.split(|&b| b == b'\n').filter(|l| !l.is_empty());
        if (lines.count() > KEEP + KEEP / 4 || text.len() as u64 > FILE_BYTES)
            && compact(&path).is_ok()
        {
            text = std::fs::read(&path).unwrap_or_default();
        }
        let lines = text.split(|&b| b == b'\n').filter(|l| !l.is_empty());
        let mut entries: Vec<Entry> = lines.filter_map(parse).collect();
        self.seen = Stamp::of(&path);
        entries.extend(self.unsaved.iter().cloned());
        entries.dedup();
        let over = entries.len().saturating_sub(KEEP);
        entries.drain(..over);
        self.entries = entries;
    }

    /// Remember a line that was entered. Not one that is blank or starts
    /// with a space, and not the one just before it again.
    pub(crate) fn add(&mut self, entry: Entry) {
        self.reset();
        if entry.text.trim().is_empty() || entry.text.starts_with(char::is_whitespace) {
            return;
        }
        if self.entries.last() == Some(&entry) {
            return;
        }
        let saved = match &self.file {
            Some(path) if entry.text.len() as u64 <= FILE_BYTES / 2 => append(path, &entry).is_ok(),
            _ => false,
        };
        if !saved {
            self.unsaved.push(entry.clone());
        }
        self.entries.push(entry);
        let over = self.entries.len().saturating_sub(KEEP);
        self.entries.drain(..over);
    }

    /// The user is no longer going through the history: what is on the
    /// input line is the draft.
    pub(crate) fn reset(&mut self) {
        self.at = None;
        self.aside = None;
    }

    /// Whether the line on `editor` is the entry it was given, unchanged.
    fn untouched(&self, editor: &LineEditor) -> bool {
        self.at
            .and_then(|at| self.entries.get(at))
            .is_some_and(|entry| *entry == editor.entry())
    }

    /// Put the entry before the one on the input line there — the last
    /// one, from the draft, which is set aside. `false` when there is none.
    /// An entry that was edited is the draft from then on: nothing typed
    /// is lost to a key that moves through the history.
    pub(crate) fn older(&mut self, editor: &mut LineEditor) -> bool {
        let to = match self.at {
            None => {
                self.read();
                self.entries.len().checked_sub(1)
            }
            Some(at) => at.checked_sub(1),
        };
        let Some(to) = to else {
            return false;
        };
        self.leave(editor);
        self.at = Some(to);
        editor.set_entry(&self.entries[to]);
        true
    }

    /// Put the entry after the one on the input line there — after the
    /// last, the draft that was set aside. `false` when the input line has
    /// the draft already.
    pub(crate) fn newer(&mut self, editor: &mut LineEditor) -> bool {
        let Some(at) = self.at else {
            return false;
        };
        if at + 1 < self.entries.len() {
            self.leave(editor);
            self.at = Some(at + 1);
            editor.set_entry(&self.entries[at + 1]);
            return true;
        }
        // Past the newest: the draft — the entry as it was edited, if it
        // was, which is on the line already.
        if self.untouched(editor) {
            editor.put_back(self.aside.take().unwrap_or_default());
        }
        self.reset();
        true
    }

    /// The input line is about to show another entry: what it holds is set
    /// aside if it is the draft, or an entry that was edited.
    fn leave(&mut self, editor: &mut LineEditor) {
        if self.at.is_none() || !self.untouched(editor) {
            self.aside = Some(editor.set_aside());
        }
    }

    /// The newest entry among `range` that holds `query`: letters in any
    /// case, unless the query has a capital.
    fn find(&self, query: &str, range: impl Iterator<Item = usize>) -> Option<usize> {
        if query.is_empty() {
            return None;
        }
        let exact = query.chars().any(char::is_uppercase);
        let mut range = range;
        range.find(|&at| match exact {
            true => self.entries[at].text.contains(query),
            false => self.entries[at].text.to_lowercase().contains(query),
        })
    }

    /// Start a search back through the history, from the entry on the
    /// input line (or from the newest). What is on the line stays until
    /// something matches.
    pub(crate) fn search(&mut self, editor: &mut LineEditor) -> Search {
        if self.at.is_none() {
            self.read();
        }
        let aside = editor.set_aside();
        editor.put_back(aside.clone());
        Search {
            query: String::new(),
            found: None,
            failed: false,
            from: self.at.unwrap_or(self.entries.len()),
            aside,
        }
    }

    /// Take a search one step on, and show what it finds on `editor`.
    pub(crate) fn search_step(&self, search: &mut Search, step: Step, editor: &mut LineEditor) {
        let found = match step {
            // The match that is shown may still be one.
            Step::Typed(c) => {
                search.query.push(c);
                let from = search.found.map_or(search.from, |at| at + 1);
                self.find(&search.query, (0..from).rev())
            }
            Step::Erased => {
                search.query.pop();
                self.find(&search.query, (0..search.from).rev())
            }
            Step::Older => {
                let from = search.found.unwrap_or(search.from);
                self.find(&search.query, (0..from).rev())
            }
            Step::Newer => {
                let after = search.found.map_or(search.from, |at| at + 1);
                self.find(&search.query, after..self.entries.len())
            }
        };
        search.failed = found.is_none() && !search.query.is_empty();
        match (found, &step) {
            (Some(at), _) => {
                search.found = Some(at);
                editor.set_entry(&self.entries[at]);
            }
            // Nothing further in that direction: the match stays.
            (None, Step::Older | Step::Newer) => {}
            // Nothing holds what is looked for: the line as it was.
            (None, Step::Typed(_) | Step::Erased) => {
                search.found = None;
                editor.put_back(search.aside.clone());
            }
        }
    }

    /// End a search. Taken (`take`), what it found is on the input line
    /// as if Up had been pressed until it was; given up, the line is as
    /// the search found it.
    pub(crate) fn search_end(&mut self, search: Search, take: bool, editor: &mut LineEditor) {
        match (take, search.found) {
            (true, Some(at)) => {
                if self.at.is_none() {
                    self.aside = Some(search.aside);
                }
                self.at = Some(at);
            }
            (true, None) => {}
            (false, _) => editor.put_back(search.aside),
        }
    }

    #[cfg(test)]
    fn texts(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.text.as_str()).collect()
    }
}

/// One line of the file as an entry, if it is one.
fn parse(line: &[u8]) -> Option<Entry> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let text = value.get("text")?.as_str()?.to_string();
    let pair = |fold: &Value| {
        Some((
            fold.get(0)?.as_u64()? as usize,
            fold.get(1)?.as_u64()? as usize,
        ))
    };
    let folds = value["folded"].as_array();
    let folds = folds.map(|folds| folds.iter().filter_map(pair).collect());
    Some(Entry {
        text,
        folds: folds.unwrap_or_default(),
    })
}

/// An entry as a line of the file.
fn line_of(entry: &Entry) -> String {
    let at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut value = json!({ "at": at, "text": entry.text });
    if !entry.folds.is_empty() {
        value["folded"] = json!(entry.folds);
    }
    format!("{value}\n")
}

/// Lock `file` against the other terminals, waiting a moment for one that
/// has it. `false` when it could not be had: the caller goes ahead.
fn lock(file: &File) -> bool {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return true,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => return false,
        }
    }
}

/// Whether `file` is still the file at `path`: not one that was replaced
/// while this process waited for its lock.
fn current(file: &File, path: &Path) -> bool {
    let (Ok(open), Ok(named)) = (file.metadata(), std::fs::metadata(path)) else {
        return false;
    };
    (open.dev(), open.ino()) == (named.dev(), named.ino())
}

/// Open the file at `path` for appending, creating it — for its user
/// alone, as what is typed at a prompt is — and lock it.
fn open_locked(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let open = || {
        OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
    };
    // The file may be replaced between the opening and the lock (see
    // `compact`): then it is the new one that is wanted.
    let mut file = open()?;
    for _ in 0..4 {
        lock(&file);
        if current(&file, path) {
            break;
        }
        file = open()?;
    }
    Ok(file)
}

/// Add an entry to the file at `path`: one write, at its end.
fn append(path: &Path, entry: &Entry) -> std::io::Result<()> {
    let mut file = open_locked(path)?;
    file.write_all(line_of(entry).as_bytes())
}

/// Rewrite the file at `path` without its oldest entries, as far as it is
/// over its bounds: beside itself, then renamed into place, so that it is
/// whole at every moment. Lines are kept as they are, known fields or not.
fn compact(path: &Path) -> std::io::Result<()> {
    let mut file = open_locked(path)?;
    let mut text = Vec::new();
    file.read_to_end(&mut text)?;
    let lines: Vec<&[u8]> = text
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .collect();
    // The newest, as many as fit in half the room: it is not done again
    // at the next line entered.
    let mut from = lines.len().saturating_sub(KEEP);
    let mut size: u64 = lines[from..].iter().map(|l| l.len() as u64 + 1).sum();
    while size > FILE_BYTES / 2 && from < lines.len() {
        size -= lines[from].len() as u64 + 1;
        from += 1;
    }
    if from == 0 {
        return Ok(());
    }
    let beside = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = (|| {
        let mut out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&beside)?;
        for line in &lines[from..] {
            out.write_all(line)?;
            out.write_all(b"\n")?;
        }
        out.sync_all()?;
        std::fs::rename(&beside, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of a test's own, removed with it.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = crate::testdir::root()
                .join(format!("atelier-history-{name}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("state").join(FILE)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn typed(text: &str) -> LineEditor {
        let mut editor = LineEditor::new();
        editor.set(text);
        editor
    }

    fn filled(lines: &[&str]) -> History {
        let mut history = History::new();
        for line in lines {
            history.add(Entry::plain(line));
        }
        history
    }

    #[test]
    fn up_and_down_go_through_the_entries_and_back_to_the_draft() {
        let mut history = filled(&["one", "two", "three"]);
        let mut editor = typed("a draft");
        editor.left();
        assert!(history.older(&mut editor));
        assert_eq!(editor.text(), "three");
        assert!(history.older(&mut editor));
        assert!(history.older(&mut editor));
        assert_eq!(editor.text(), "one");
        // The oldest: nothing before it.
        assert!(!history.older(&mut editor));
        assert_eq!(editor.text(), "one");
        assert!(history.newer(&mut editor));
        assert_eq!(editor.text(), "two");
        assert!(history.newer(&mut editor));
        assert!(history.newer(&mut editor));
        // The draft, with its cursor where it was.
        editor.insert('|');
        assert_eq!(editor.text(), "a draf|t");
        assert!(!history.newer(&mut editor));
        // With no history, Up has nowhere to go and the draft stays.
        let mut none = History::new();
        assert!(!none.older(&mut editor));
        assert_eq!(editor.text(), "a draf|t");
    }

    #[test]
    fn an_entry_that_was_edited_becomes_the_draft() {
        let mut history = filled(&["one", "two", "three"]);
        let mut editor = typed("first draft");
        history.older(&mut editor);
        history.older(&mut editor);
        editor.insert('!');
        assert_eq!(editor.text(), "two!");
        // Further back, and forward again: past the newest is what was
        // edited, not the entry and not the first draft.
        history.older(&mut editor);
        assert_eq!(editor.text(), "one");
        history.newer(&mut editor);
        assert_eq!(editor.text(), "two");
        history.newer(&mut editor);
        assert_eq!(editor.text(), "three");
        history.newer(&mut editor);
        assert_eq!(editor.text(), "two!");
        assert!(!history.newer(&mut editor));
        // Edited at the newest, Down leaves it on the line as the draft.
        history.older(&mut editor);
        editor.insert('?');
        assert!(history.newer(&mut editor));
        assert_eq!(editor.text(), "three?");
        assert!(!history.newer(&mut editor));
        // The entries themselves are as they were entered.
        assert_eq!(history.texts(), ["one", "two", "three"]);
    }

    #[test]
    fn what_is_not_kept() {
        let mut history = filled(&["one", "one", "", "   ", " private", "two", "one"]);
        assert_eq!(history.texts(), ["one", "two", "one"]);
        // Adding ends a walk through the entries.
        let mut editor = typed("");
        history.older(&mut editor);
        history.add(Entry::plain("three"));
        assert!(!history.newer(&mut editor));
        history.older(&mut editor);
        assert_eq!(editor.text(), "three");
    }

    #[test]
    fn a_search_finds_the_newest_match_first_and_goes_back() {
        let mut history = filled(&["cargo build", "git status", "cargo test", "Cargo.toml?"]);
        let mut editor = typed("draft");
        let mut search = history.search(&mut editor);
        // Nothing asked yet: the line as it was.
        assert_eq!(editor.text(), "draft");
        for c in "cargo".chars() {
            history.search_step(&mut search, Step::Typed(c), &mut editor);
        }
        // Small letters match any case.
        assert_eq!(editor.text(), "Cargo.toml?");
        history.search_step(&mut search, Step::Older, &mut editor);
        assert_eq!(editor.text(), "cargo test");
        history.search_step(&mut search, Step::Older, &mut editor);
        assert_eq!(editor.text(), "cargo build");
        // No more: the match stays, and the search says so.
        history.search_step(&mut search, Step::Older, &mut editor);
        assert_eq!(editor.text(), "cargo build");
        assert!(search.failed);
        history.search_step(&mut search, Step::Newer, &mut editor);
        assert_eq!(editor.text(), "cargo test");
        assert!(!search.failed);
        // Narrowed, the match that is shown stays if it still is one.
        history.search_step(&mut search, Step::Typed(' '), &mut editor);
        history.search_step(&mut search, Step::Typed('t'), &mut editor);
        assert_eq!(editor.text(), "cargo test");
        // What nothing holds: the line as it was, until it is taken back.
        history.search_step(&mut search, Step::Typed('z'), &mut editor);
        assert!(search.failed);
        assert_eq!(editor.text(), "draft");
        history.search_step(&mut search, Step::Erased, &mut editor);
        assert_eq!(editor.text(), "cargo test");
        // Taken: on the line as if Up had got there, the draft below.
        history.search_end(search, true, &mut editor);
        assert_eq!(editor.text(), "cargo test");
        history.older(&mut editor);
        assert_eq!(editor.text(), "git status");
        for _ in 0..3 {
            history.newer(&mut editor);
        }
        assert_eq!(editor.text(), "draft");
    }

    #[test]
    fn a_search_given_up_leaves_the_line_as_it_was() {
        let mut history = filled(&["cargo build", "Cargo.toml?"]);
        let mut editor = typed("half a thought");
        let mut search = history.search(&mut editor);
        // A capital asks for that case.
        history.search_step(&mut search, Step::Typed('C'), &mut editor);
        assert_eq!(editor.text(), "Cargo.toml?");
        history.search_step(&mut search, Step::Older, &mut editor);
        assert!(search.failed);
        history.search_end(search, false, &mut editor);
        assert_eq!(editor.text(), "half a thought");
        assert!(!history.newer(&mut editor));
        // An empty search taken changes nothing either.
        let search = history.search(&mut editor);
        history.search_end(search, true, &mut editor);
        assert_eq!(editor.text(), "half a thought");
    }

    #[test]
    fn entries_are_kept_in_a_file_and_read_back() {
        let dir = Dir::new("file");
        let mut history = History::at(dir.file());
        history.add(Entry::plain("first"));
        history.add(Entry {
            text: "two\nlines \"quoted\" — and ünïcode".into(),
            folds: vec![(4, 5)],
        });
        history.add(Entry::plain(" not this one"));
        // For its user alone.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.file()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let text = std::fs::read_to_string(dir.file()).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.lines().all(|l| l.starts_with("{\"at\":")), "{text}");

        let again = History::at(dir.file());
        assert_eq!(again.entries, history.entries);
        assert_eq!(again.entries[1].folds, [(4, 5)]);
    }

    #[test]
    fn a_file_edited_by_hand_is_read_as_far_as_it_is_understood() {
        let dir = Dir::new("hand");
        std::fs::create_dir_all(dir.file().parent().unwrap()).unwrap();
        std::fs::write(
            dir.file(),
            "{\"text\":\"plain\"}\nnot json\n\n{\"at\":1}\n\"a string\"\n\
             {\"text\":\"with more\",\"later\":true,\"folded\":[[0,4],\"odd\"]}\n",
        )
        .unwrap();
        let history = History::at(dir.file());
        assert_eq!(history.texts(), ["plain", "with more"]);
        assert_eq!(history.entries[1].folds, [(0, 4)]);
        // Removing the file clears the history, for a terminal that looks.
        let mut history = history;
        std::fs::remove_file(dir.file()).unwrap();
        let mut editor = LineEditor::new();
        assert!(!history.older(&mut editor));
    }

    #[test]
    fn another_terminals_lines_are_seen_when_going_back() {
        let dir = Dir::new("shared");
        let mut here = History::at(dir.file());
        let mut there = History::at(dir.file());
        here.add(Entry::plain("typed here"));
        there.add(Entry::plain("typed there"));
        let mut editor = LineEditor::new();
        assert!(here.older(&mut editor));
        assert_eq!(editor.text(), "typed there");
        assert!(here.older(&mut editor));
        assert_eq!(editor.text(), "typed here");
        // What the file could not take stays with the terminal that has it.
        let huge = Entry::plain(&"x".repeat(FILE_BYTES as usize));
        there.add(huge.clone());
        here.add(Entry::plain("small"));
        let mut editor = LineEditor::new();
        there.older(&mut editor);
        assert_eq!(editor.entry(), huge);
        there.older(&mut editor);
        assert_eq!(editor.text(), "small");
        here.reset();
        here.older(&mut editor);
        here.older(&mut editor);
        assert_eq!(editor.text(), "typed there");
    }

    #[test]
    fn lines_entered_at_the_same_time_are_all_kept() {
        let dir = Dir::new("race");
        let file = dir.file();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let file = file.clone();
                std::thread::spawn(move || {
                    let mut history = History::at(file);
                    for n in 0..50 {
                        // Long enough that a write cut in two would show.
                        history.add(Entry::plain(&format!("{t}-{n} {}", "y".repeat(3000))));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let history = History::at(file);
        assert_eq!(history.entries.len(), 400);
        for t in 0..8 {
            let own: Vec<&str> = history
                .texts()
                .into_iter()
                .filter(|text| text.starts_with(&format!("{t}-")))
                .collect();
            assert_eq!(own.len(), 50);
            // And each terminal's in the order it entered them.
            for (n, text) in own.iter().enumerate() {
                assert!(text.starts_with(&format!("{t}-{n} ")), "{}", &text[..8]);
            }
        }
    }

    #[test]
    fn the_file_is_bounded_and_so_is_what_is_read() {
        let dir = Dir::new("bound");
        let file = dir.file();
        let mut history = History::at(file.clone());
        for n in 0..KEEP + KEEP / 2 {
            history.add(Entry::plain(&format!("line {n}")));
        }
        // In memory at once; in the file when it is next read.
        assert_eq!(history.entries.len(), KEEP);
        let lines = |file: &Path| std::fs::read_to_string(file).unwrap().lines().count();
        assert_eq!(lines(&file), KEEP + KEEP / 2);
        let again = History::at(file.clone());
        assert_eq!(again.entries.len(), KEEP);
        assert_eq!(again.texts()[0], format!("line {}", KEEP / 2));
        assert_eq!(lines(&file), KEEP);
        assert_eq!(History::at(file.clone()).entries, again.entries);
        // By size too: a few long entries push the old ones out.
        let long = "z".repeat(FILE_BYTES as usize / 3);
        let mut history = History::at(file.clone());
        for n in 0..4 {
            history.add(Entry::plain(&format!("{n}{long}")));
        }
        let again = History::at(file.clone());
        assert!(std::fs::metadata(&file).unwrap().len() <= FILE_BYTES / 2);
        assert_eq!(again.entries.len(), 1);
        assert!(again.texts()[0].starts_with('3'));
        // Nothing is left beside the file.
        let left: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from(FILE)]);
    }

    #[test]
    fn a_history_is_bound_to_a_projects_state_once() {
        let dir = Dir::new("bind");
        let mut history = History::new();
        history.bind(&dir.0);
        let file = crate::state::dir(&dir.0).unwrap().join(FILE);
        history.add(Entry::plain("kept with the project"));
        assert!(file.exists(), "{}", file.display());
        // A second call does not move it.
        history.bind(Path::new("/nonexistent/elsewhere"));
        history.add(Entry::plain("so is this"));
        assert_eq!(History::at(file.clone()).entries.len(), 2);
        crate::state::forget(&dir.0);
    }
}
