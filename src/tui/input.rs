//! The text of the input line: a draft of one or several lines, the cursor
//! in it, and how it is laid out in the rows of a terminal.
//!
//! Kept apart from the renderer so that all of it can be tested without a
//! terminal: nothing here reads a key or writes an escape sequence. The
//! keys are [`super::line`]'s, the drawing [`super::Renderer`]'s.
//!
//! # What a draft holds
//!
//! Characters, newlines among them, and **folded pastes**: a paste too long
//! to read on an input line ([`LineEditor::paste`]) is kept whole but shown
//! as one mark — `[pasted 312 lines: Traceback (most recent…]` — which the
//! cursor steps over and Backspace removes as a whole. [`LineEditor::text`]
//! is always the full text.
//!
//! # Columns
//!
//! A character takes the columns a terminal gives it ([`char_width`]): two
//! for CJK and most emoji, none for a combining mark. The tables are a
//! summary of Unicode's, not a copy; a terminal that disagrees about one
//! character (they do, about some emoji sequences) shows the cursor that
//! many columns off for that line.
//!
//! # Layout
//!
//! [`LineEditor::layout`] wraps the draft into rows that fit the window —
//! a long line continues on the next row, at any character — and keeps the
//! row with the cursor among the few that are shown when the draft is
//! taller than its share of the window. [`LineEditor::view`] is the
//! one-row form, scrolled sideways, for a screen that has a single row to
//! give (the Manager dashboard's prompt).

use std::sync::Arc;

use super::term::Key;

/// A pasted text of more lines than this is folded.
const FOLD_LINES: usize = 10;
/// And one of more characters than this, however few its lines.
const FOLD_CHARS: usize = 1000;
/// How many columns of a folded paste's first line its mark shows.
const FOLD_PREVIEW: usize = 24;
/// The columns a tab takes on the input line: fixed, since the line is
/// indented by the prompt and wraps.
const TAB: &str = "    ";
/// What a newline looks like where the whole draft is one row
/// ([`LineEditor::view`]).
const NEWLINE_MARK: char = '⏎';

/// Characters that take no column: combining marks, joiners, variation
/// selectors and other formatting characters.
const ZERO_WIDTH: &[(u32, u32)] = &[
    (0x0300, 0x036F),
    (0x0483, 0x0489),
    (0x0591, 0x05BD),
    (0x05BF, 0x05BF),
    (0x05C1, 0x05C2),
    (0x05C4, 0x05C5),
    (0x05C7, 0x05C7),
    (0x0610, 0x061A),
    (0x064B, 0x065F),
    (0x0670, 0x0670),
    (0x06D6, 0x06DC),
    (0x06DF, 0x06E4),
    (0x06E7, 0x06E8),
    (0x06EA, 0x06ED),
    (0x0900, 0x0902),
    (0x093A, 0x093A),
    (0x093C, 0x093C),
    (0x0941, 0x0948),
    (0x094D, 0x094D),
    (0x0951, 0x0957),
    (0x0962, 0x0963),
    (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A),
    (0x0E47, 0x0E4E),
    (0x0EB1, 0x0EB1),
    (0x0EB4, 0x0EBC),
    (0x0EC8, 0x0ECD),
    (0x1AB0, 0x1AFF),
    (0x1DC0, 0x1DFF),
    (0x200B, 0x200F),
    (0x2028, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0x20D0, 0x20F0),
    (0x3099, 0x309A),
    (0xFE00, 0xFE0F),
    (0xFE20, 0xFE2F),
    (0xFEFF, 0xFEFF),
    (0x1F3FB, 0x1F3FF),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
    (0xE0100, 0xE01EF),
];

/// Characters that take two columns: East Asian wide and fullwidth, and
/// the emoji that are drawn as pictures.
const WIDE: &[(u32, u32)] = &[
    (0x1100, 0x115F),
    (0x231A, 0x231B),
    (0x2329, 0x232A),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x2E80, 0x303E),
    (0x3041, 0x33FF),
    (0x3400, 0x4DBF),
    (0x4E00, 0x9FFF),
    (0xA000, 0xA4CF),
    (0xA960, 0xA97F),
    (0xAC00, 0xD7A3),
    (0xF900, 0xFAFF),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE6F),
    (0xFF00, 0xFF60),
    (0xFFE0, 0xFFE6),
    (0x16FE0, 0x16FE4),
    (0x17000, 0x18CD5),
    (0x1B000, 0x1B2FB),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F200, 0x1F202),
    (0x1F210, 0x1F23B),
    (0x1F240, 0x1F248),
    (0x1F250, 0x1F251),
    (0x1F260, 0x1F265),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F3FA),
    (0x1F400, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA89),
    (0x1FA8F, 0x1FAC6),
    (0x1FACE, 0x1FADC),
    (0x1FADF, 0x1FAE9),
    (0x1FAF0, 0x1FAF8),
    (0x20000, 0x2FFFD),
    (0x30000, 0x3FFFD),
];

fn in_ranges(table: &[(u32, u32)], c: u32) -> bool {
    table
        .binary_search_by(|&(lo, hi)| {
            if c < lo {
                std::cmp::Ordering::Greater
            } else if c > hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// The columns `c` takes in a terminal: 2 for a wide character, 0 for one
/// that combines with the one before it — and for a control character,
/// which is never drawn.
pub(crate) fn char_width(c: char) -> usize {
    let n = c as u32;
    if n < 0x7f {
        return usize::from(n >= 0x20);
    }
    if n < 0xa0 || in_ranges(ZERO_WIDTH, n) {
        return 0;
    }
    // (Nothing below U+1100 is wide.)
    if n >= 0x1100 && in_ranges(WIDE, n) {
        return 2;
    }
    1
}

/// The columns `text` takes.
pub(crate) fn text_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// As much of the start of `text` as fits in `cols` columns.
pub(crate) fn clip(text: &str, cols: usize) -> &str {
    let mut width = 0;
    for (at, c) in text.char_indices() {
        width += char_width(c);
        if width > cols {
            return &text[..at];
        }
    }
    text
}

/// What is pasted or typed, as the draft keeps it: line ends are `\n`
/// whatever the terminal sent (a carriage return, usually), and no control
/// character but the newline and the tab is left — an escape sequence
/// pasted from a log is so much text, and does nothing to the terminal the
/// draft is drawn on.
pub(crate) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// A paste kept whole and shown as one mark.
#[derive(Debug, PartialEq, Eq)]
struct Fold {
    text: String,
    /// What stands for it on the line.
    mark: String,
}

/// How many lines `text` is: one at least, and a newline at its end does
/// not start another.
fn line_count(text: &str) -> usize {
    text.lines().count().max(1)
}

impl Fold {
    fn new(text: String) -> Self {
        let size = match line_count(&text) {
            1 => format!("{} characters", text.chars().count()),
            n => format!("{n} lines"),
        };
        let first = text.lines().map(str::trim).find(|line| !line.is_empty());
        let first = first.unwrap_or_default().replace('\t', " ");
        let shown = clip(&first, FOLD_PREVIEW);
        let more = if shown.len() < first.len() { "…" } else { "" };
        let mark = match shown.is_empty() {
            true => format!("[pasted {size}]"),
            false => format!("[pasted {size}: {shown}{more}]"),
        };
        Self { text, mark }
    }
}

/// One thing on the line: what the cursor steps over at a time.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
    Char(char),
    Fold(Arc<Fold>),
}

impl Piece {
    fn is_newline(&self) -> bool {
        matches!(self, Piece::Char('\n'))
    }

    /// Whether it is part of a word, for the keys that move and delete by
    /// words: a letter, a digit, an underscore — or a folded paste, a word
    /// by itself.
    fn in_word(&self) -> bool {
        match self {
            Piece::Char(c) => c.is_alphanumeric() || *c == '_',
            Piece::Fold(_) => true,
        }
    }

    fn is_space(&self) -> bool {
        matches!(self, Piece::Char(c) if c.is_whitespace())
    }

    fn width(&self) -> usize {
        match self {
            Piece::Char('\t') => TAB.len(),
            Piece::Char(c) => char_width(*c),
            Piece::Fold(fold) => text_width(&fold.mark),
        }
    }

    fn draw(&self, out: &mut String) {
        match self {
            Piece::Char('\t') => out.push_str(TAB),
            Piece::Char(c) => out.push(*c),
            Piece::Fold(fold) => out.push_str(&fold.mark),
        }
    }

    fn write(&self, out: &mut String) {
        match self {
            Piece::Char(c) => out.push(*c),
            Piece::Fold(fold) => out.push_str(&fold.text),
        }
    }
}

/// A line as it is remembered once entered ([`super::history`]): its text,
/// and which stretches of it were folded pastes — so that it comes back as
/// it was written, a long paste folded again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Entry {
    pub text: String,
    /// Each folded stretch of `text`: where it starts and how long it is,
    /// in characters. In order, and apart.
    pub folds: Vec<(usize, usize)>,
}

impl Entry {
    /// What was typed, with nothing pasted folded in it.
    #[cfg(test)]
    pub(crate) fn plain(text: &str) -> Self {
        Self {
            text: text.to_string(),
            folds: Vec::new(),
        }
    }
}

/// A draft set aside, to be put back as it was ([`LineEditor::set_aside`]).
#[derive(Clone, Debug, Default)]
pub(crate) struct Draft {
    buf: Vec<Piece>,
    cursor: usize,
}

/// One row of a draft as laid out for a window.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub text: String,
    /// The columns `text` takes.
    pub width: usize,
    /// Whether the draft starts on this row: the one the prompt is on.
    pub first: bool,
}

/// A draft laid out for a window ([`LineEditor::layout`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    /// The rows that are shown, top to bottom.
    pub rows: Vec<Row>,
    /// The cursor: its row among `rows`, and its column from where the
    /// rows' text starts.
    pub cursor: (usize, usize),
    /// How many rows of the draft are out of sight above and below.
    pub above: usize,
    pub below: usize,
}

/// The draft on the input line, and the cursor in it.
///
/// A character index is a count of [pieces](Piece): a character, or a
/// folded paste. What was last cut ([`kill_to_end`](Self::kill_to_end) and
/// the other `kill_*`) is kept to be put back ([`yank`](Self::yank)).
#[derive(Default)]
pub(crate) struct LineEditor {
    buf: Vec<Piece>,
    /// Cursor position as an index in `0..=buf.len()`.
    cursor: usize,
    /// The column the cursor is trying to keep while it moves up and down
    /// through rows of different lengths.
    column: Option<usize>,
    /// What was last cut.
    killed: Vec<Piece>,
    /// The last thing done was a cut: the next one adds to it.
    killing: bool,
}

impl LineEditor {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Anything but a cut or a move up or down happened.
    fn touch(&mut self) {
        self.column = None;
        self.killing = false;
    }

    /// Insert a character at the cursor and advance past it. A newline
    /// starts a new line; any other control character is not text, and is
    /// left out.
    pub(crate) fn insert(&mut self, c: char) {
        self.touch();
        if c.is_control() && c != '\n' && c != '\t' {
            return;
        }
        self.buf.insert(self.cursor, Piece::Char(c));
        self.cursor += 1;
    }

    /// Insert text at the cursor, as if typed.
    pub(crate) fn insert_str(&mut self, text: &str) {
        self.touch();
        self.splice(clean(text).chars().map(Piece::Char).collect());
    }

    fn splice(&mut self, pieces: Vec<Piece>) {
        let n = pieces.len();
        self.buf.splice(self.cursor..self.cursor, pieces);
        self.cursor += n;
    }

    /// Insert what was pasted: [cleaned](clean), its newlines kept as
    /// newlines — and, when it is too long to read on an input line, as
    /// one folded piece (see the module docs).
    pub(crate) fn paste(&mut self, text: &str) {
        self.touch();
        let text = clean(text);
        // (Bytes are at least as many as characters: a cheap first test.)
        let long = text.len() > FOLD_CHARS && text.chars().count() > FOLD_CHARS;
        if line_count(&text) > FOLD_LINES || long {
            self.splice(vec![Piece::Fold(Arc::new(Fold::new(text)))]);
        } else {
            self.splice(text.chars().map(Piece::Char).collect());
        }
    }

    /// Delete the character before the cursor (Backspace).
    pub(crate) fn backspace(&mut self) {
        self.touch();
        if self.cursor > 0 {
            self.cursor -= 1;
            self.buf.remove(self.cursor);
        }
    }

    /// Delete the character under the cursor (Delete).
    pub(crate) fn delete(&mut self) {
        self.touch();
        if self.cursor < self.buf.len() {
            self.buf.remove(self.cursor);
        }
    }

    pub(crate) fn left(&mut self) {
        self.touch();
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub(crate) fn right(&mut self) {
        self.touch();
        if self.cursor < self.buf.len() {
            self.cursor += 1;
        }
    }

    /// Where the line the cursor is on starts.
    fn line_start(&self) -> usize {
        let before = &self.buf[..self.cursor];
        before
            .iter()
            .rposition(Piece::is_newline)
            .map_or(0, |at| at + 1)
    }

    /// Where the line the cursor is on ends: at its newline, or at the end
    /// of the draft.
    fn line_end(&self) -> usize {
        let after = &self.buf[self.cursor..];
        self.cursor
            + after
                .iter()
                .position(Piece::is_newline)
                .unwrap_or(after.len())
    }

    /// To the start of the line the cursor is on.
    pub(crate) fn home(&mut self) {
        self.touch();
        self.cursor = self.line_start();
    }

    /// To the end of the line the cursor is on.
    pub(crate) fn end(&mut self) {
        self.touch();
        self.cursor = self.line_end();
    }

    /// Where the word before the cursor starts: back over what is not a
    /// word, then over the word.
    fn word_start(&self) -> usize {
        let mut at = self.cursor;
        while at > 0 && !self.buf[at - 1].in_word() {
            at -= 1;
        }
        while at > 0 && self.buf[at - 1].in_word() {
            at -= 1;
        }
        at
    }

    /// Where the word ahead of the cursor ends.
    fn word_end(&self) -> usize {
        let mut at = self.cursor;
        while at < self.buf.len() && !self.buf[at].in_word() {
            at += 1;
        }
        while at < self.buf.len() && self.buf[at].in_word() {
            at += 1;
        }
        at
    }

    /// To the start of the word before the cursor.
    pub(crate) fn word_left(&mut self) {
        self.touch();
        self.cursor = self.word_start();
    }

    /// Past the end of the word ahead of the cursor.
    pub(crate) fn word_right(&mut self) {
        self.touch();
        self.cursor = self.word_end();
    }

    /// Cut `from..to` out of the draft, and keep it to be put back: added
    /// to what the cut just before it took, so that a run of cuts comes
    /// back whole.
    fn kill(&mut self, from: usize, to: usize) {
        self.column = None;
        if from >= to {
            return;
        }
        let cut: Vec<Piece> = self.buf.drain(from..to).collect();
        if !std::mem::replace(&mut self.killing, true) {
            self.killed.clear();
        }
        // What is cut behind the cursor goes in front of what was cut.
        if to <= self.cursor {
            self.killed.splice(0..0, cut);
            self.cursor -= to - from;
        } else {
            self.killed.extend(cut);
            self.cursor = from;
        }
    }

    /// Cut from the cursor to the end of its line — or, at the end of a
    /// line, the newline, which joins the next line to it.
    pub(crate) fn kill_to_end(&mut self) {
        let end = self.line_end();
        let to = match end == self.cursor {
            true => (end + 1).min(self.buf.len()),
            false => end,
        };
        self.kill(self.cursor, to);
    }

    /// Cut from the start of the cursor's line to the cursor — or, at the
    /// start of a line, the newline before it.
    pub(crate) fn kill_to_start(&mut self) {
        let start = self.line_start();
        let from = match start == self.cursor {
            true => start.saturating_sub(1),
            false => start,
        };
        self.kill(from, self.cursor);
    }

    /// Cut back to the start of the word before the cursor.
    pub(crate) fn kill_word_back(&mut self) {
        self.kill(self.word_start(), self.cursor);
    }

    /// Cut back to the last space: the word before the cursor as a shell
    /// counts words, punctuation and all (Ctrl-W).
    pub(crate) fn kill_space_word_back(&mut self) {
        let mut at = self.cursor;
        while at > 0 && self.buf[at - 1].is_space() {
            at -= 1;
        }
        while at > 0 && !self.buf[at - 1].is_space() {
            at -= 1;
        }
        self.kill(at, self.cursor);
    }

    /// Cut to the end of the word ahead of the cursor.
    pub(crate) fn kill_word_forward(&mut self) {
        self.kill(self.cursor, self.word_end());
    }

    /// Apply a key that edits a line — one that types into it, moves in
    /// it, cuts from it or puts back what was cut — and say whether `k`
    /// was one. The same keys wherever a line is typed: at the prompt,
    /// which adds its own to them ([`super::edit_key`]), and on the prompt
    /// line of the Manager's dashboard.
    ///
    /// | Key | |
    /// |-----|---|
    /// | Left, Right, Ctrl-B, Ctrl-F | One character |
    /// | Ctrl-Left, Ctrl-Right, Alt-B, Alt-F | One word |
    /// | Home, End, Ctrl-A, Ctrl-E | The start and the end of the line |
    /// | Backspace, Delete, Ctrl-D | Delete one character |
    /// | Alt-Backspace, Alt-D | Cut the word before the cursor, the word after it |
    /// | Ctrl-W | Cut back to the last space |
    /// | Ctrl-U, Ctrl-K | Cut to the start of the line, to its end |
    /// | Ctrl-Y | Put back what was last cut |
    pub(crate) fn key(&mut self, k: Key) -> bool {
        match k {
            Key::Char(c) => self.insert(c),
            Key::Backspace => self.backspace(),
            Key::Delete | Key::Ctrl('d') => self.delete(),
            Key::Left | Key::Ctrl('b') => self.left(),
            Key::Right | Key::Ctrl('f') => self.right(),
            Key::WordLeft | Key::Alt('b') => self.word_left(),
            Key::WordRight | Key::Alt('f') => self.word_right(),
            Key::Home | Key::Ctrl('a') => self.home(),
            Key::End | Key::Ctrl('e') => self.end(),
            Key::AltBackspace => self.kill_word_back(),
            Key::Alt('d') => self.kill_word_forward(),
            Key::Ctrl('w') => self.kill_space_word_back(),
            Key::Ctrl('u') => self.kill_to_start(),
            Key::Ctrl('k') => self.kill_to_end(),
            Key::Ctrl('y') => self.yank(),
            _ => return false,
        }
        true
    }

    /// Cut the whole draft, to be put back with [`yank`](Self::yank): how
    /// Ctrl-C clears a line without losing it.
    pub(crate) fn kill_all(&mut self) {
        self.killing = false;
        self.cursor = 0;
        self.kill(0, self.buf.len());
        self.killing = false;
    }

    /// Put back what was last cut, at the cursor.
    pub(crate) fn yank(&mut self) {
        self.touch();
        self.splice(self.killed.clone());
    }

    pub(crate) fn clear(&mut self) {
        self.touch();
        self.buf.clear();
        self.cursor = 0;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The current contents as a `String`: all of it, folded pastes too.
    pub(crate) fn text(&self) -> String {
        let mut text = String::new();
        for piece in &self.buf {
            piece.write(&mut text);
        }
        text
    }

    /// Take the current contents, leaving the editor empty.
    pub(crate) fn take(&mut self) -> String {
        let s = self.text();
        self.clear();
        s
    }

    /// The current contents as history keeps them.
    pub(crate) fn entry(&self) -> Entry {
        let mut entry = Entry::default();
        let mut at = 0;
        for piece in &self.buf {
            match piece {
                Piece::Char(c) => {
                    entry.text.push(*c);
                    at += 1;
                }
                Piece::Fold(fold) => {
                    let len = fold.text.chars().count();
                    entry.text.push_str(&fold.text);
                    entry.folds.push((at, len));
                    at += len;
                }
            }
        }
        entry
    }

    /// Replace the contents with a line from history, the cursor at its
    /// end. Folds that do not fit the text (a file edited by hand) are
    /// taken as far as they do.
    pub(crate) fn set_entry(&mut self, entry: &Entry) {
        self.touch();
        self.buf.clear();
        let mut chars = entry.text.chars();
        let mut at = 0;
        for &(start, len) in &entry.folds {
            if start < at {
                continue;
            }
            self.buf
                .extend(chars.by_ref().take(start - at).map(Piece::Char));
            let folded: String = chars.by_ref().take(len).collect();
            if !folded.is_empty() {
                self.buf.push(Piece::Fold(Arc::new(Fold::new(folded))));
            }
            at = start + len;
        }
        self.buf.extend(chars.map(Piece::Char));
        self.cursor = self.buf.len();
    }

    /// Replace the contents with `text`, the cursor at its end.
    #[cfg(test)]
    pub(crate) fn set(&mut self, text: &str) {
        self.set_entry(&Entry::plain(&clean(text)));
    }

    /// Take the draft out, to put it back later as it was.
    pub(crate) fn set_aside(&mut self) -> Draft {
        self.touch();
        Draft {
            buf: std::mem::take(&mut self.buf),
            cursor: std::mem::take(&mut self.cursor),
        }
    }

    /// Put back a draft that was [set aside](Self::set_aside).
    pub(crate) fn put_back(&mut self, draft: Draft) {
        self.touch();
        self.buf = draft.buf;
        self.cursor = draft.cursor.min(self.buf.len());
    }

    /// The characters between the start of the cursor's line and the
    /// cursor, as far back as they are plain characters (a folded paste
    /// is where they start), and whether they start the whole draft: what
    /// completion reads.
    pub(crate) fn before_cursor(&self) -> (String, bool) {
        let mut start = self.line_start();
        let line = &self.buf[start..self.cursor];
        if let Some(fold) = line.iter().rposition(|p| matches!(p, Piece::Fold(_))) {
            start += fold + 1;
        }
        let mut text = String::new();
        for piece in &self.buf[start..self.cursor] {
            piece.write(&mut text);
        }
        (text, start == 0)
    }

    /// Replace the `chars` characters before the cursor with `text`.
    pub(crate) fn replace_before_cursor(&mut self, chars: usize, text: &str) {
        self.touch();
        let from = self.cursor.saturating_sub(chars);
        self.buf.drain(from..self.cursor);
        self.cursor = from;
        self.splice(text.chars().map(Piece::Char).collect());
    }

    /// Whether the character before the cursor is `c`.
    pub(crate) fn follows(&self, c: char) -> bool {
        self.cursor > 0 && self.buf[self.cursor - 1] == Piece::Char(c)
    }

    /// The rows the draft takes in `cols` columns: for each, the pieces it
    /// shows (`start..end`). A row ends at a newline, which it does not
    /// show, or where the next piece would not fit.
    fn wrap(&self, cols: usize) -> Vec<(usize, usize)> {
        let cols = cols.max(1);
        let mut rows = Vec::new();
        let (mut start, mut width) = (0, 0);
        for (at, piece) in self.buf.iter().enumerate() {
            if piece.is_newline() {
                rows.push((start, at));
                (start, width) = (at + 1, 0);
                continue;
            }
            let w = piece.width().min(cols);
            if width + w > cols && at > start {
                rows.push((start, at));
                (start, width) = (at, 0);
            }
            width += w;
        }
        rows.push((start, self.buf.len()));
        rows
    }

    /// The row `at` is on, among `rows`: the last that starts at or before
    /// it — where a line wraps, the cursor between two rows is at the
    /// start of the second.
    fn row_of(rows: &[(usize, usize)], at: usize) -> usize {
        rows.iter()
            .rposition(|&(start, _)| start <= at)
            .unwrap_or(0)
    }

    /// The columns the pieces `from..to` take, one row being `cols` wide.
    fn columns(&self, from: usize, to: usize, cols: usize) -> usize {
        self.buf[from..to]
            .iter()
            .map(|p| p.width().min(cols.max(1)))
            .sum()
    }

    /// Move the cursor one row up (`down` false) or down in the draft as
    /// it is laid out in `cols` columns, keeping to its column as far as
    /// the rows allow. `false` when there is no such row: the cursor is on
    /// the first, or the last.
    fn vertical(&mut self, cols: usize, down: bool) -> bool {
        self.killing = false;
        let rows = self.wrap(cols);
        let row = Self::row_of(&rows, self.cursor);
        let target = match down {
            true if row + 1 < rows.len() => row + 1,
            false if row > 0 => row - 1,
            _ => return false,
        };
        let here = self.columns(rows[row].0, self.cursor, cols);
        let column = *self.column.get_or_insert(here);
        let (start, end) = rows[target];
        // A row that wraps into the next ends before its last piece's far
        // side, which is the next row's start.
        let wraps = rows.get(target + 1).is_some_and(|next| next.0 == end);
        let last = if wraps && end > start { end - 1 } else { end };
        let (mut at, mut width) = (start, 0);
        while at < last {
            let w = self.buf[at].width().min(cols.max(1));
            if width + w > column {
                break;
            }
            width += w;
            at += 1;
        }
        self.cursor = at;
        true
    }

    /// One row up in the draft as laid out in `cols` columns; `false` on
    /// its first row.
    pub(crate) fn up(&mut self, cols: usize) -> bool {
        self.vertical(cols, false)
    }

    /// One row down; `false` on the last row.
    pub(crate) fn down(&mut self, cols: usize) -> bool {
        self.vertical(cols, true)
    }

    /// Lay the draft out in rows of at most `cols` columns, showing at
    /// most `max_rows` of them: those around the cursor, when there are
    /// more.
    pub(crate) fn layout(&self, cols: usize, max_rows: usize) -> Layout {
        let cols = cols.max(1);
        let rows = self.wrap(cols);
        let at = Self::row_of(&rows, self.cursor);
        let shown = max_rows.max(1).min(rows.len());
        // The window: the end of the draft if the cursor is near it, else
        // the rows around the cursor's.
        let top = if rows.len() - at <= shown {
            rows.len() - shown
        } else {
            at.saturating_sub(shown / 2)
        };
        let mut out = Vec::with_capacity(shown);
        for (n, &(start, end)) in rows.iter().enumerate().skip(top).take(shown) {
            let mut text = String::new();
            let mut width = 0;
            for piece in &self.buf[start..end] {
                match piece {
                    // A mark wider than the window: as much as fits.
                    Piece::Fold(fold) if piece.width() > cols => {
                        let part = clip(&fold.mark, cols);
                        text.push_str(part);
                        width += text_width(part);
                    }
                    piece => {
                        piece.draw(&mut text);
                        width += piece.width();
                    }
                }
            }
            out.push(Row {
                text,
                width,
                first: n == 0,
            });
        }
        Layout {
            rows: out,
            cursor: (at - top, self.columns(rows[at].0, self.cursor, cols)),
            above: top,
            below: rows.len() - top - shown,
        }
    }

    /// Compute the visible slice of the draft and the absolute cursor
    /// column, given the total terminal `width` and a leading prompt of
    /// `prompt_cols` columns, for where the draft has **one row**: the
    /// returned text always fits on it (it never wraps). When the draft is
    /// longer than the available space it is scrolled horizontally so the
    /// cursor stays visible; a newline in it is shown as `⏎`. One trailing
    /// column is reserved so the cursor can sit just past the last
    /// character without triggering the terminal's auto-wrap.
    pub(crate) fn view(&self, width: usize, prompt_cols: usize) -> (String, usize) {
        let avail = width.saturating_sub(prompt_cols).saturating_sub(1).max(1);
        // On one row a newline is a mark, of one column.
        let cols = |piece: &Piece| match piece.is_newline() {
            true => 1,
            false => piece.width().min(avail),
        };
        let total: usize = self.buf.iter().map(cols).sum();
        // Anchor the window so the cursor is always within `avail` columns
        // (a draft that fits is shown from its start).
        let (mut start, mut before) = (self.cursor, 0);
        while start > 0 && (total <= avail || before + cols(&self.buf[start - 1]) <= avail) {
            before += cols(&self.buf[start - 1]);
            start -= 1;
        }
        let mut text = String::new();
        let mut shown = 0;
        for piece in &self.buf[start..] {
            if shown + cols(piece) > avail {
                break;
            }
            shown += cols(piece);
            match piece {
                Piece::Char('\n') => text.push(NEWLINE_MARK),
                Piece::Fold(fold) => text.push_str(clip(&fold.mark, avail)),
                piece => piece.draw(&mut text),
            }
        }
        (text, prompt_cols + before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(ed: &mut LineEditor, s: &str) {
        for c in s.chars() {
            ed.insert(c);
        }
    }

    fn editor(s: &str) -> LineEditor {
        let mut ed = LineEditor::new();
        feed(&mut ed, s);
        ed
    }

    /// The rows of a layout as text, and the cursor.
    fn rows(ed: &LineEditor, cols: usize, max: usize) -> (Vec<String>, (usize, usize)) {
        let layout = ed.layout(cols, max);
        let rows = layout.rows.iter().map(|r| r.text.clone()).collect();
        (rows, layout.cursor)
    }

    #[test]
    fn insert_and_text() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "hello");
        assert_eq!(ed.text(), "hello");
        assert!(!ed.is_empty());
    }

    #[test]
    fn insert_in_middle() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "helo");
        ed.home();
        ed.right();
        ed.right();
        ed.insert('l'); // "he" | "lo" -> insert 'l' between -> "hello"
        assert_eq!(ed.text(), "hello");
    }

    #[test]
    fn backspace_and_delete() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "abc");
        ed.backspace(); // "ab"
        assert_eq!(ed.text(), "ab");
        ed.home();
        ed.delete(); // remove 'a' -> "b"
        assert_eq!(ed.text(), "b");
        // backspace at start is a no-op
        ed.home();
        ed.backspace();
        assert_eq!(ed.text(), "b");
    }

    #[test]
    fn cursor_bounds() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "ab");
        // right past the end clamps
        ed.right();
        ed.right();
        ed.right();
        ed.insert('c');
        assert_eq!(ed.text(), "abc");
        // left past the start clamps
        ed.home();
        ed.left();
        ed.left();
        ed.insert('X');
        assert_eq!(ed.text(), "Xabc");
    }

    #[test]
    fn take_clears() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "cmd");
        assert_eq!(ed.take(), "cmd");
        assert!(ed.is_empty());
        assert_eq!(ed.text(), "");
    }

    #[test]
    fn view_fits_within_width() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "hi");
        // prompt of 2 cols, plenty of width: whole line shown, cursor after it.
        let (disp, col) = ed.view(80, 2);
        assert_eq!(disp, "hi");
        assert_eq!(col, 4); // 2 (prompt) + 2 (chars)
    }

    #[test]
    fn view_scrolls_horizontally_keeping_cursor_visible() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "0123456789"); // 10 chars, cursor at end (10)
        // width 6, prompt 2 => avail = 6 - 2 - 1 = 3 columns of text.
        let (disp, col) = ed.view(6, 2);
        assert_eq!(disp.chars().count(), 3);
        // Cursor kept just inside the reserved last column.
        assert_eq!(col, 5); // width - 1
        // The visible window ends at the cursor (tail of the buffer).
        assert_eq!(disp, "789");
    }

    #[test]
    fn view_survives_tiny_width() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "abc");
        // Degenerate widths must not panic.
        let _ = ed.view(0, 2);
        let _ = ed.view(1, 2);
        let _ = ed.view(2, 5);
    }

    #[test]
    fn view_counts_columns_and_marks_newlines() {
        // Two columns a character: the cursor is where the terminal puts it.
        let ed = editor("日本語");
        assert_eq!(ed.view(80, 2), ("日本語".to_string(), 8));
        // Scrolled, it never shows half a character.
        let (shown, col) = ed.view(8, 2);
        assert_eq!((shown.as_str(), col), ("本語", 6));
        // A draft of two lines on one row.
        let ed = editor("a\nb");
        assert_eq!(ed.view(80, 2), ("a⏎b".to_string(), 5));
    }

    #[test]
    fn widths_of_characters() {
        for (c, width) in [
            ('a', 1),
            ('é', 1),
            ('›', 1),
            ('…', 1),
            ('日', 2),
            ('한', 2),
            ('Ａ', 2),
            ('💭', 2),
            ('✅', 2),
            ('\u{301}', 0),
            ('\u{200d}', 0),
            ('\u{fe0f}', 0),
            ('\x07', 0),
            ('\u{9b}', 0),
        ] {
            assert_eq!(char_width(c), width, "{c:?}");
        }
        assert_eq!(text_width("e\u{301}日本"), 5);
        assert_eq!(clip("日本語", 5), "日本");
        assert_eq!(clip("abc", 5), "abc");
        // The tables are sorted and apart, as the search needs.
        for table in [ZERO_WIDTH, WIDE] {
            for pair in table.windows(2) {
                assert!(pair[0].0 <= pair[0].1 && pair[0].1 < pair[1].0, "{pair:x?}");
            }
        }
    }

    #[test]
    fn control_characters_are_not_text() {
        let mut ed = LineEditor::new();
        feed(&mut ed, "a\x1b[31m\x07b\x00\u{9b}c");
        assert_eq!(ed.text(), "a[31mbc");
        assert_eq!(
            clean("one\r\ntwo\rthree\n\tfour\x1b\x7f"),
            "one\ntwo\nthree\n\tfour"
        );
    }

    #[test]
    fn lines_and_the_keys_that_keep_to_them() {
        let mut ed = editor("one\ntwo words\nthree");
        // Home and End are the line's.
        ed.home();
        ed.insert('>');
        assert_eq!(ed.text(), "one\ntwo words\n>three");
        ed.up(80);
        ed.end();
        ed.insert('<');
        assert_eq!(ed.text(), "one\ntwo words<\n>three");
        // Cut to the end of the line, then the newline that is left.
        ed.home();
        ed.kill_to_end();
        assert_eq!(ed.text(), "one\n\n>three");
        ed.kill_to_end();
        assert_eq!(ed.text(), "one\n>three");
        // What a run of cuts took comes back whole, the cursor after it.
        ed.yank();
        assert_eq!(ed.text(), "one\ntwo words<\n>three");
        // Cut to the start of the line, then the newline before it.
        ed.left();
        ed.kill_to_start();
        assert_eq!(ed.text(), "one\n\n>three");
        ed.kill_to_start();
        assert_eq!(ed.text(), "one\n>three");
    }

    #[test]
    fn the_keys_that_edit_a_line_anywhere() {
        let mut ed = editor("alpha beta");
        assert!(ed.key(Key::Alt('b')));
        assert!(ed.key(Key::Ctrl('k')));
        assert_eq!(ed.text(), "alpha ");
        assert!(ed.key(Key::Ctrl('y')));
        assert!(ed.key(Key::Char('!')));
        assert_eq!(ed.text(), "alpha beta!");
        assert!(ed.key(Key::WordLeft));
        assert!(ed.key(Key::AltBackspace));
        assert_eq!(ed.text(), "beta!");
        assert!(ed.key(Key::Ctrl('e')));
        assert!(ed.key(Key::Ctrl('u')));
        assert!(ed.is_empty());
        assert!(ed.key(Key::Ctrl('y')));
        // What is not a line's is for whoever has the line to decide.
        let others = [
            Key::Enter,
            Key::AltEnter,
            Key::Ctrl('j'),
            Key::Ctrl('c'),
            Key::Ctrl('r'),
            Key::Up,
            Key::Down,
            Key::Tab,
            Key::Esc,
        ];
        for k in others {
            assert!(!ed.key(k), "{k:?}");
        }
        assert_eq!(ed.text(), "beta!");
    }

    #[test]
    fn words_are_moved_over_and_cut() {
        let mut ed = editor("fix src/main.rs now");
        ed.word_left();
        ed.insert('|');
        assert_eq!(ed.text(), "fix src/main.rs |now");
        ed.left();
        ed.word_left();
        ed.word_left();
        ed.insert('|');
        assert_eq!(ed.text(), "fix src/|main.rs |now");
        ed.word_right();
        ed.insert('|');
        assert_eq!(ed.text(), "fix src/|main|.rs |now");
        // A word back, as letters and digits make one.
        let mut ed = editor("fix src/main.rs");
        ed.kill_word_back();
        assert_eq!(ed.text(), "fix src/main.");
        // And as spaces do: the path whole.
        ed.kill_space_word_back();
        assert_eq!(ed.text(), "fix ");
        // The two cuts were one run.
        ed.yank();
        assert_eq!(ed.text(), "fix src/main.rs");
        ed.home();
        ed.kill_word_forward();
        assert_eq!(ed.text(), " src/main.rs");
        // Anything else between two cuts starts a new run.
        ed.end();
        ed.kill_word_back();
        ed.yank();
        assert_eq!(ed.text(), " src/main.rs");
        ed.yank();
        assert_eq!(ed.text(), " src/main.rsrs");
    }

    #[test]
    fn a_cleared_line_can_be_put_back() {
        let mut ed = editor("a long thought\nin two lines");
        ed.kill_all();
        assert!(ed.is_empty());
        ed.yank();
        assert_eq!(ed.text(), "a long thought\nin two lines");
    }

    #[test]
    fn a_draft_wraps_and_the_cursor_moves_through_its_rows() {
        // Eight columns a row.
        let mut ed = editor("0123456789abcdefghij\nxy");
        let (shown, cursor) = rows(&ed, 8, 10);
        assert_eq!(shown, ["01234567", "89abcdef", "ghij", "xy"]);
        assert_eq!(cursor, (3, 2));
        // Up keeps the column where the row has it.
        assert!(ed.up(8));
        assert_eq!(rows(&ed, 8, 10).1, (2, 2));
        assert!(ed.up(8));
        assert_eq!(rows(&ed, 8, 10).1, (1, 2));
        assert!(ed.up(8));
        assert_eq!(rows(&ed, 8, 10).1, (0, 2));
        // The first row: there is nowhere to go.
        assert!(!ed.up(8));
        ed.insert('|');
        assert_eq!(ed.text(), "01|23456789abcdefghij\nxy");
        // Down, to the end of a shorter row and back out to the column.
        let mut ed = editor("0123456\nab\n0123456");
        ed.up(8);
        ed.up(8);
        assert_eq!(rows(&ed, 8, 10).1, (0, 7));
        assert!(ed.down(8));
        assert_eq!(rows(&ed, 8, 10).1, (1, 2));
        assert!(ed.down(8));
        assert_eq!(rows(&ed, 8, 10).1, (2, 7));
        assert!(!ed.down(8));
        // The end of a full row that wraps is the start of the next.
        let mut ed = editor("0123456789");
        ed.home();
        for _ in 0..8 {
            ed.right();
        }
        assert_eq!(rows(&ed, 8, 10).1, (1, 0));
        // And of a full row that does not, the column past it.
        let ed = editor("01234567");
        assert_eq!(rows(&ed, 8, 10), (vec!["01234567".to_string()], (0, 8)));
    }

    #[test]
    fn wide_characters_wrap_whole_and_count_two_columns() {
        let ed = editor("日本語のテキスト");
        // Seven columns: three characters a row, never half of one.
        let (shown, cursor) = rows(&ed, 7, 10);
        assert_eq!(shown, ["日本語", "のテキ", "スト"]);
        assert_eq!(cursor, (2, 4));
        let layout = ed.layout(7, 10);
        assert_eq!(layout.rows[0].width, 6);
        // A combining mark stays with its letter and takes no column.
        let ed = editor("e\u{301}x");
        assert_eq!(rows(&ed, 10, 10), (vec!["e\u{301}x".to_string()], (0, 2)));
        // A tab is four columns.
        let ed = editor("\tx");
        assert_eq!(rows(&ed, 10, 10), (vec!["    x".to_string()], (0, 5)));
    }

    #[test]
    fn a_tall_draft_shows_the_rows_around_the_cursor() {
        let mut ed = editor("1\n2\n3\n4\n5\n6\n7\n8");
        let layout = ed.layout(20, 3);
        let shown: Vec<&str> = layout.rows.iter().map(|r| r.text.as_str()).collect();
        // At the end: the last rows.
        assert_eq!(shown, ["6", "7", "8"]);
        assert_eq!((layout.above, layout.below, layout.cursor), (5, 0, (2, 1)));
        assert!(!layout.rows[0].first);
        for _ in 0..4 {
            ed.up(20);
        }
        let layout = ed.layout(20, 3);
        let shown: Vec<&str> = layout.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(shown, ["3", "4", "5"]);
        assert_eq!((layout.above, layout.below, layout.cursor), (2, 3, (1, 1)));
        for _ in 0..3 {
            ed.up(20);
        }
        let layout = ed.layout(20, 3);
        assert_eq!((layout.above, layout.cursor), (0, (0, 1)));
        assert!(layout.rows[0].first);
        // A window of no rows is one row.
        assert_eq!(ed.layout(0, 0).rows.len(), 1);
    }

    #[test]
    fn a_short_paste_is_text_with_its_line_ends() {
        let mut ed = editor("see: ");
        ed.paste("first\r\nsecond\rthird\x1b[0m\x07");
        assert_eq!(ed.text(), "see: first\nsecond\nthird[0m");
        // Editable like anything typed.
        ed.backspace();
        assert_eq!(ed.text(), "see: first\nsecond\nthird[0");
        assert_eq!(ed.entry().folds, []);
    }

    #[test]
    fn a_long_paste_is_kept_whole_and_shown_as_a_mark() {
        let pasted: String = (1..=300).map(|n| format!("line {n}\n")).collect();
        let mut ed = editor("why does this fail? ");
        ed.paste(&pasted);
        feed(&mut ed, " thanks");
        assert_eq!(ed.text(), format!("why does this fail? {pasted} thanks"));
        let (shown, cursor) = rows(&ed, 100, 10);
        assert_eq!(
            shown,
            ["why does this fail? [pasted 300 lines: line 1] thanks"]
        );
        assert_eq!(cursor, (0, 53));
        // The cursor steps over it, and Backspace takes it whole.
        for _ in 0..8 {
            ed.left();
        }
        assert_eq!(rows(&ed, 100, 10).1, (0, 20));
        ed.right();
        ed.backspace();
        assert_eq!(ed.text(), "why does this fail?  thanks");
        // One long line folds too, and says how long it is.
        let mut ed = LineEditor::new();
        ed.paste(&"x".repeat(5000));
        assert_eq!(
            rows(&ed, 100, 10).0,
            [format!("[pasted 5000 characters: {}…]", "x".repeat(24))]
        );
        // In a window narrower than the mark, as much of it as fits.
        assert_eq!(
            rows(&ed, 12, 10),
            (vec!["[pasted 5000".to_string()], (0, 12))
        );
    }

    #[test]
    fn a_huge_paste_costs_nothing_to_type_after() {
        let pasted = "0123456789\n".repeat(200_000);
        let mut ed = LineEditor::new();
        let started = std::time::Instant::now();
        ed.paste(&pasted);
        for _ in 0..1000 {
            ed.insert('x');
            let _ = ed.layout(80, 10);
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(ed.text().len(), pasted.len() + 1000);
    }

    #[test]
    fn an_entry_comes_back_as_it_was_written() {
        let pasted = "row\n".repeat(50);
        let mut ed = editor("check ");
        ed.paste(&pasted);
        feed(&mut ed, " please");
        let entry = ed.entry();
        assert_eq!(entry.text, format!("check {pasted} please"));
        assert_eq!(entry.folds, [(6, 200)]);
        let mut again = LineEditor::new();
        again.set_entry(&entry);
        assert_eq!(again.text(), entry.text);
        assert_eq!(again.entry(), entry);
        assert_eq!(
            rows(&again, 100, 10).0,
            ["check [pasted 50 lines: row] please"]
        );
        // Folds that do not fit the text are taken as far as they do.
        let odd = Entry {
            text: "short".into(),
            folds: vec![(3, 100), (1, 2), (50, 5)],
        };
        again.set_entry(&odd);
        assert_eq!(again.text(), "short");
        // Plain text is set with the cursor at its end.
        again.set("a\r\nb");
        again.insert('!');
        assert_eq!(again.text(), "a\nb!");
    }

    #[test]
    fn a_draft_set_aside_is_put_back_with_its_cursor() {
        let mut ed = editor("half a thou");
        ed.left();
        let draft = ed.set_aside();
        assert!(ed.is_empty());
        feed(&mut ed, "something else");
        ed.put_back(draft);
        ed.insert('|');
        assert_eq!(ed.text(), "half a tho|u");
    }

    #[test]
    fn what_completion_reads_and_writes() {
        let mut ed = editor("/ima");
        assert_eq!(ed.before_cursor(), ("/ima".to_string(), true));
        ed.replace_before_cursor(4, "/image ");
        assert_eq!(ed.text(), "/image ");
        // On a later line, only that line — and it does not start the draft.
        let mut ed = editor("look at\nsrc/ma");
        assert_eq!(ed.before_cursor(), ("src/ma".to_string(), false));
        ed.replace_before_cursor(6, "src/main.rs");
        assert_eq!(ed.text(), "look at\nsrc/main.rs");
        // A folded paste is not read into.
        let mut ed = LineEditor::new();
        ed.paste(&"x\n".repeat(40));
        feed(&mut ed, " then src");
        assert_eq!(ed.before_cursor(), (" then src".to_string(), false));
        // Where the cursor is, not the end of the line.
        let mut ed = editor("/he lp");
        ed.left();
        ed.left();
        ed.left();
        assert_eq!(ed.before_cursor(), ("/he".to_string(), true));
        assert!(ed.follows('e'));
    }
}
