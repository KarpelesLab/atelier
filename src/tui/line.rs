//! The input line as a prompt: what its keys do beyond editing the text —
//! the history of what was entered, the search through it, completion —
//! and what is shown under it while they do.
//!
//! [`key`] is the one place a key pressed at the prompt goes through,
//! whichever front end reads it: the interface that runs the session
//! ([`super::read_line`], and [`super::working_key`] while a turn runs) and
//! the one attached to a session elsewhere ([`super::client`]). The text
//! itself is [`super::edit_key`]'s, which is all an answer to a question
//! gets: nothing of the history is offered there, and nothing typed there
//! is added to it.
//!
//! # Keys
//!
//! | Key | |
//! |-----|---|
//! | Up, Ctrl-P | The row above, in a draft of several; on its first row, the line entered before |
//! | Down, Ctrl-N | The row below; on the last row, the line entered after, and at the end the draft that was set aside |
//! | Ctrl-R | Search back through what was entered (see [`search_key`]) |
//! | Tab | Complete the command name or the path before the cursor; again, go through the candidates (Shift-Tab: back) |
//! | Enter | Enter the line — or, on a candidate Tab went to, take it |
//!
//! Everything else is [`super::edit_key`]'s.

use std::path::{Path, PathBuf};

use super::complete::{self, Command, Menu, MenuRow, Places, Tabbed, Tone};
use super::history::{History, Search, Step};
use super::input::{clip, text_width};
use super::term::Key;
use super::{KeyAction, PROMPT_COLS, Renderer, edit_key, term};

/// The most rows the list of candidates takes under the input line.
const MENU_ROWS: usize = 8;

/// What the input line has beyond its text.
pub(super) struct Aids {
    pub(super) history: History,
    /// A search through the history, while it goes on.
    search: Option<Search>,
    /// The candidates for the word before the cursor, while they are
    /// listed.
    menu: Option<Menu>,
    /// The commands whose names complete, as last listed.
    pub(super) commands: Vec<Command>,
    /// Where a relative path in a command's argument starts from: where
    /// this terminal is.
    here: PathBuf,
    /// Where one in a prompt does: the session's directory.
    there: PathBuf,
    /// A word about the last key, shown under the input line until the
    /// next one.
    note: Option<String>,
    /// Tab was pressed on a command's name before the names were known,
    /// and no key since: it completes when they arrive (a remote's, which
    /// asks the session's owner for them).
    pub(super) tab_waits: bool,
}

impl Aids {
    pub(super) fn new() -> Self {
        let here = std::env::current_dir().unwrap_or_default();
        Self {
            history: History::new(),
            search: None,
            menu: None,
            commands: Vec::new(),
            there: here.clone(),
            here,
            note: None,
            tab_waits: false,
        }
    }

    /// The session is in `dir`: its history is that project's, and a path
    /// in a prompt is completed from there.
    pub(super) fn project(&mut self, dir: &Path) {
        self.history.bind(dir);
        self.there = dir.to_path_buf();
    }

    /// Whether a key would go to something other than the draft: a search
    /// or a list of candidates is up.
    pub(super) fn busy(&self) -> bool {
        self.search.is_some() || self.menu.is_some()
    }

    /// Say something under the input line, until the next key.
    pub(super) fn say(&mut self, note: impl Into<String>) {
        self.note = Some(note.into());
    }
}

/// What is shown under the input line.
pub(super) struct Panel {
    pub(super) rows: Vec<MenuRow>,
    /// The cursor, when it is here and not in the draft: the row among
    /// `rows`, and the column.
    pub(super) cursor: Option<(usize, usize)>,
}

/// The columns the draft's text has in the window, the prompt and the
/// column kept free for the cursor taken off.
pub(super) fn text_cols(width: usize) -> usize {
    width.saturating_sub(PROMPT_COLS + 1).max(1)
}

/// The same for the window as it is now.
pub(super) fn cols() -> usize {
    text_cols(term::size().map_or(80, |(w, _)| usize::from(w)))
}

/// What goes under the input line, in at most `max` rows of `width`
/// columns: the search, the candidates, or a word about the last key.
pub(super) fn panel(r: &Renderer, width: usize, max: usize) -> Panel {
    let aids = &r.aids;
    // (The last column is the cursor's.)
    let fit = |text: String| clip(&text, width.saturating_sub(1)).to_string();
    if max == 0 {
        return Panel {
            rows: Vec::new(),
            cursor: None,
        };
    }
    if let Some(search) = &aids.search {
        let label = "  search: ";
        let state = match (search.failed, search.query.is_empty()) {
            (_, true) => "type what the line held",
            (true, false) => "nothing further back holds this",
            (false, false) => "Ctrl-R further back",
        };
        let query = fit(format!("{label}{}", search.query));
        let cursor = text_width(&query);
        let hint = format!("   {state} · Enter takes it · Esc gives up");
        let room = width.saturating_sub(cursor + 1);
        let hint = clip(&hint, room).to_string();
        return Panel {
            rows: vec![vec![(query, Tone::Plain), (hint, Tone::Dim)]],
            cursor: Some((0, cursor)),
        };
    }
    if let Some(menu) = &aids.menu {
        return Panel {
            rows: menu.rows(width, max.min(MENU_ROWS)),
            cursor: None,
        };
    }
    let rows = match &aids.note {
        Some(note) => vec![vec![(fit(format!("  {note}")), Tone::Dim)]],
        None => Vec::new(),
    };
    Panel { rows, cursor: None }
}

/// A key at the prompt. See the module docs for which do what.
pub(super) fn key(r: &mut Renderer, k: Key) -> KeyAction {
    r.aids.note = None;
    r.aids.tab_waits = false;
    if r.aids.search.is_some() && search_key(r, k) {
        return KeyAction::Edited;
    }
    if r.aids.menu.is_some() && menu_key(r, k) {
        return KeyAction::Edited;
    }
    match k {
        Key::Tab => tab(r),
        Key::BackTab => {}
        Key::Up | Key::Ctrl('p') => {
            if !r.editor.up(cols()) {
                r.aids.history.older(&mut r.editor);
            }
        }
        Key::Down | Key::Ctrl('n') => {
            if !r.editor.down(cols()) {
                r.aids.history.newer(&mut r.editor);
            }
        }
        Key::Ctrl('r') => r.aids.search = Some(r.aids.history.search(&mut r.editor)),
        // The line cleared is not a line of history any more.
        Key::Ctrl('c') => {
            r.aids.history.reset();
            return edit_key(r, k);
        }
        _ => {
            // As it is on the line, before Enter takes it.
            let entered = r.editor.entry();
            let action = edit_key(r, k);
            if matches!(action, KeyAction::Submit(_)) {
                r.aids.history.add(entered);
            }
            return action;
        }
    }
    KeyAction::Edited
}

/// Text pasted at the prompt: into the draft, wherever a search or a list
/// had the keys.
pub(super) fn paste(r: &mut Renderer, text: &str) {
    r.aids.note = None;
    r.aids.tab_waits = false;
    if let Some(search) = r.aids.search.take() {
        r.aids.history.search_end(search, true, &mut r.editor);
    }
    r.aids.menu = None;
    r.editor.paste(text);
}

/// A key while a search through the history is on. The search:
///
/// | Key | |
/// |-----|---|
/// | a character | One more to look for: the newest line that holds all of it is shown |
/// | Backspace | One less (with none left, the search is given up) |
/// | Ctrl-R, Up | The next line further back that holds it |
/// | Ctrl-S, Down | The next one back towards now |
/// | Enter, Tab | Take the line that is shown: it is the draft, to edit or to enter |
/// | Esc, Ctrl-G, Ctrl-C | Give up: the draft is as it was |
///
/// Any other key takes the line and then does what it does. Returns
/// whether the key was the search's.
fn search_key(r: &mut Renderer, k: Key) -> bool {
    let Some(mut search) = r.aids.search.take() else {
        return false;
    };
    let step = match k {
        Key::Char(c) => Some(Step::Typed(c)),
        Key::Backspace if !search.query.is_empty() => Some(Step::Erased),
        Key::Ctrl('r') | Key::Up => Some(Step::Older),
        Key::Ctrl('s') | Key::Down => Some(Step::Newer),
        _ => None,
    };
    if let Some(step) = step {
        r.aids.history.search_step(&mut search, step, &mut r.editor);
        r.aids.search = Some(search);
        return true;
    }
    let (take, mine) = match k {
        Key::Enter | Key::Tab => (true, true),
        Key::Esc | Key::Ctrl('g' | 'c') | Key::Backspace => (false, true),
        _ => (true, false),
    };
    r.aids.history.search_end(search, take, &mut r.editor);
    mine
}

/// A key while candidates are listed: Tab and Shift-Tab go through them,
/// Enter takes the one Tab went to, Esc puts back what was typed. Any
/// other key leaves the word as it is and does what it does. Returns
/// whether the key was the list's.
fn menu_key(r: &mut Renderer, k: Key) -> bool {
    let Some(mut menu) = r.aids.menu.take() else {
        return false;
    };
    match k {
        Key::Tab | Key::BackTab => {
            let (chars, text) = menu.step(k == Key::BackTab);
            r.editor.replace_before_cursor(chars, &text);
            r.aids.menu = Some(menu);
            true
        }
        Key::Enter if menu.chosen() => {
            r.editor.insert_str(menu.after());
            true
        }
        Key::Esc => {
            let (chars, text) = menu.undo();
            r.editor.replace_before_cursor(chars, &text);
            true
        }
        _ => false,
    }
}

/// Tab with no list up: complete the word before the cursor.
fn tab(r: &mut Renderer) {
    let (before, first_line) = r.editor.before_cursor();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let places = Places {
        commands: &r.aids.commands,
        here: &r.aids.here,
        there: &r.aids.there,
        home: home.as_deref().filter(|home| home.is_absolute()),
    };
    match complete::tab(&before, first_line, &places) {
        Tabbed::Nothing => {}
        Tabbed::Put { chars, text, menu } => {
            r.editor.replace_before_cursor(chars, &text);
            r.aids.menu = menu;
        }
    }
}

/// Whether Tab now would complete a command's name: the cursor is in the
/// first word of the draft, which starts with a slash. (Where the names
/// have to be asked for, this is when.)
pub(super) fn at_command_name(r: &Renderer) -> bool {
    let (before, first_line) = r.editor.before_cursor();
    first_line && before.starts_with('/') && !before.contains(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::input::Entry;
    use serde_json::json;

    fn typed(r: &mut Renderer, text: &str) {
        for c in text.chars() {
            assert!(matches!(key(r, Key::Char(c)), KeyAction::Edited));
        }
    }

    fn entered(r: &mut Renderer, text: &str) -> String {
        typed(r, text);
        match key(r, Key::Enter) {
            KeyAction::Submit(line) => line,
            _ => panic!("{text:?} was not entered"),
        }
    }

    fn renderer() -> Renderer {
        let mut r = Renderer::new();
        r.aids.commands = complete::commands(&json!({
            "builtin": [
                {"name": "help", "usage": "/help", "description": "show this help"},
                {"name": "model", "usage": "/model [name]", "description": "the model"},
                {"name": "models", "usage": "/models", "description": "list models"},
            ],
        }));
        r
    }

    fn panel_text(r: &Renderer) -> Vec<String> {
        panel(r, 80, 8)
            .rows
            .iter()
            .map(|row| row.iter().map(|(text, _)| text.as_str()).collect())
            .collect()
    }

    #[test]
    fn entered_lines_come_back_with_up_and_the_draft_with_down() {
        let mut r = renderer();
        assert_eq!(entered(&mut r, "first"), "first");
        assert_eq!(entered(&mut r, "second"), "second");
        typed(&mut r, "a draft");
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "second");
        key(&mut r, Key::Ctrl('p'));
        assert_eq!(r.editor.text(), "first");
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "first");
        key(&mut r, Key::Down);
        key(&mut r, Key::Ctrl('n'));
        assert_eq!(r.editor.text(), "a draft");
        // An entry entered again is the newest, once.
        key(&mut r, Key::Ctrl('c'));
        key(&mut r, Key::Up);
        key(&mut r, Key::Up);
        assert_eq!(entered(&mut r, ""), "first");
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "first");
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "second");
    }

    #[test]
    fn up_and_down_move_in_a_draft_of_several_lines_before_the_history() {
        let mut r = renderer();
        entered(&mut r, "earlier");
        typed(&mut r, "one");
        key(&mut r, Key::Ctrl('j'));
        typed(&mut r, "two");
        key(&mut r, Key::AltEnter);
        typed(&mut r, "three");
        assert_eq!(r.editor.text(), "one\ntwo\nthree");
        key(&mut r, Key::Up);
        key(&mut r, Key::Up);
        typed(&mut r, "!");
        assert_eq!(r.editor.text(), "one!\ntwo\nthree");
        // From the first row, the history; and the draft is kept.
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "earlier");
        key(&mut r, Key::Down);
        assert_eq!(r.editor.text(), "one!\ntwo\nthree");
        // Entered whole, and recalled whole: Up goes through its rows.
        assert_eq!(entered(&mut r, ""), "one!\ntwo\nthree");
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "one!\ntwo\nthree");
        key(&mut r, Key::Up);
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "one!\ntwo\nthree");
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "earlier");
    }

    #[test]
    fn a_backslash_before_enter_continues_the_line() {
        let mut r = renderer();
        typed(&mut r, "first\\");
        assert!(matches!(key(&mut r, Key::Enter), KeyAction::Edited));
        assert_eq!(entered(&mut r, "second"), "first\nsecond");
        // One line of history, of two lines.
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "first\nsecond");
    }

    #[test]
    fn a_paste_is_text_and_never_enters_the_line() {
        let mut r = renderer();
        typed(&mut r, "see ");
        paste(&mut r, "one\rtwo\r");
        assert_eq!(r.editor.text(), "see one\ntwo\n");
        // A long one is folded on the line and whole in what is entered,
        // and in the history.
        key(&mut r, Key::Ctrl('c'));
        let long = "x\n".repeat(100);
        paste(&mut r, &long);
        assert_eq!(r.editor.layout(80, 10).rows.len(), 1);
        assert_eq!(entered(&mut r, " ok"), format!("{long} ok"));
        key(&mut r, Key::Up);
        assert_eq!(r.editor.layout(80, 10).rows.len(), 1);
        assert_eq!(r.editor.text(), format!("{long} ok"));
    }

    #[test]
    fn ctrl_r_searches_and_enter_takes_the_line_without_entering_it() {
        let mut r = renderer();
        for line in ["cargo build", "git status", "cargo test"] {
            entered(&mut r, line);
        }
        typed(&mut r, "draft");
        key(&mut r, Key::Ctrl('r'));
        assert!(r.aids.busy());
        assert_eq!(
            panel_text(&r),
            ["  search:    type what the line held · Enter takes it · Esc gives up"]
        );
        assert_eq!(panel(&r, 80, 8).cursor, Some((0, 10)));
        typed(&mut r, "cargo");
        assert_eq!(r.editor.text(), "cargo test");
        assert_eq!(panel(&r, 80, 8).cursor, Some((0, 15)));
        key(&mut r, Key::Ctrl('r'));
        assert_eq!(r.editor.text(), "cargo build");
        key(&mut r, Key::Ctrl('r'));
        assert!(panel_text(&r)[0].contains("nothing further back holds this"));
        key(&mut r, Key::Ctrl('s'));
        assert_eq!(r.editor.text(), "cargo test");
        // Enter takes it: the search is over, the line is not entered.
        assert!(matches!(key(&mut r, Key::Enter), KeyAction::Edited));
        assert!(!r.aids.busy());
        assert_eq!(r.editor.text(), "cargo test");
        assert_eq!(entered(&mut r, " --all"), "cargo test --all");

        // Esc gives up; so does Backspace on nothing.
        typed(&mut r, "draft");
        key(&mut r, Key::Ctrl('r'));
        typed(&mut r, "git");
        assert_eq!(r.editor.text(), "git status");
        key(&mut r, Key::Esc);
        assert_eq!(r.editor.text(), "draft");
        key(&mut r, Key::Ctrl('r'));
        typed(&mut r, "g");
        key(&mut r, Key::Backspace);
        key(&mut r, Key::Backspace);
        assert!(!r.aids.busy());
        assert_eq!(r.editor.text(), "draft");
        // Another key takes the line and does its work.
        key(&mut r, Key::Ctrl('r'));
        typed(&mut r, "build");
        key(&mut r, Key::Home);
        typed(&mut r, "> ");
        assert_eq!(r.editor.text(), "> cargo build");
        // A paste ends the search and goes into the line.
        key(&mut r, Key::Ctrl('c'));
        key(&mut r, Key::Ctrl('r'));
        typed(&mut r, "status");
        paste(&mut r, " -s");
        assert_eq!(r.editor.text(), "git status -s");
    }

    #[test]
    fn tab_completes_a_command_and_lists_the_candidates() {
        let mut r = renderer();
        typed(&mut r, "/he");
        key(&mut r, Key::Tab);
        assert_eq!(r.editor.text(), "/help ");
        assert!(!r.aids.busy());
        key(&mut r, Key::Ctrl('c'));

        typed(&mut r, "/m");
        assert!(at_command_name(&r));
        key(&mut r, Key::Tab);
        assert_eq!(r.editor.text(), "/model");
        assert_eq!(
            panel_text(&r),
            [
                format!("  {:<15}the model", "/model [name]"),
                format!("  {:<15}list models", "/models"),
            ]
        );
        // Tab goes to the first, then the next; Enter takes it, with the
        // space a command's name is followed by, and does not enter it.
        key(&mut r, Key::Tab);
        assert_eq!(r.editor.text(), "/model");
        key(&mut r, Key::Tab);
        assert_eq!(r.editor.text(), "/models");
        key(&mut r, Key::BackTab);
        assert_eq!(r.editor.text(), "/model");
        assert!(matches!(key(&mut r, Key::Enter), KeyAction::Edited));
        assert_eq!(r.editor.text(), "/model ");
        assert!(panel_text(&r).is_empty());
        assert!(!at_command_name(&r));
        assert_eq!(entered(&mut r, "x"), "/model x");

        // Esc puts back what was typed; any other key keeps the word.
        typed(&mut r, "/m");
        key(&mut r, Key::Tab);
        key(&mut r, Key::Tab);
        key(&mut r, Key::Tab);
        key(&mut r, Key::Esc);
        assert_eq!(r.editor.text(), "/m");
        key(&mut r, Key::Tab);
        key(&mut r, Key::Tab);
        key(&mut r, Key::Tab);
        typed(&mut r, " ");
        assert_eq!(r.editor.text(), "/models ");
        assert!(!r.aids.busy());
        // With a list up and no candidate gone to, Enter enters the line.
        key(&mut r, Key::Ctrl('c'));
        typed(&mut r, "/m");
        key(&mut r, Key::Tab);
        assert!(matches!(key(&mut r, Key::Enter), KeyAction::Submit(line) if line == "/model"));
        // Tab on what is no command and no file does nothing.
        typed(&mut r, "nothing-like-this");
        key(&mut r, Key::Tab);
        assert_eq!(r.editor.text(), "nothing-like-this");
    }

    #[test]
    fn an_answer_to_a_question_is_no_history_and_gets_none() {
        use super::super::question_key;
        let mut r = renderer();
        entered(&mut r, "a prompt");
        let question = crate::tools::ask::Question::from_args(&json!({
            "question": "Which?",
            "options": [{"label": "A"}, {"label": "B"}],
            "allow_other": true,
        }))
        .unwrap();
        r.ask(question);
        // Up offers nothing, Tab completes nothing, Ctrl-R searches nothing.
        typed_answer(&mut r, "/he");
        assert_eq!(question_key(&mut r, Key::Up), None);
        assert_eq!(question_key(&mut r, Key::Tab), None);
        assert_eq!(question_key(&mut r, Key::Ctrl('r')), None);
        assert_eq!(r.editor.text(), "/he");
        assert!(!r.aids.busy());
        assert!(question_key(&mut r, Key::Enter).is_some());
        // And the answer is not among what Up brings back.
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "a prompt");
        key(&mut r, Key::Up);
        assert_eq!(r.editor.text(), "a prompt");
    }

    fn typed_answer(r: &mut Renderer, text: &str) {
        for c in text.chars() {
            assert_eq!(super::super::question_key(r, Key::Char(c)), None);
        }
    }

    #[test]
    fn a_line_that_starts_with_a_space_is_not_kept() {
        let mut r = renderer();
        entered(&mut r, "kept");
        entered(&mut r, " not kept");
        key(&mut r, Key::Up);
        assert_eq!(r.editor.entry(), Entry::plain("kept"));
    }
}
