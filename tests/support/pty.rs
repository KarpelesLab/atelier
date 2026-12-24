//! A program on a pseudo-terminal, typed to and read as a person would —
//! and seen as a person would: [`Screen`] is what a terminal would show of
//! what the program wrote, the rows above the window included.
//!
//! Included with `#[path = "support/pty.rs"] mod pty;` by the tests that
//! are about what the terminal interface draws (`tests/input.rs`).
//!
//! The screen is a small terminal emulator: enough of one for what atelier
//! writes (text, the cursor's moves, clearing, a few modes), with the two
//! things that make a redraw hard to get right — characters two columns
//! wide, and a window that changes size. Terminals differ in what they do
//! with the lines on the screen when the window gets narrower, and the
//! emulator can be either kind ([`Reflow`]): the kind that wraps them
//! again, as most do, and the kind that cuts them off.
//!
//! They differ too in what they answer when asked what they are and where
//! their cursor is, in whether they mark what is pasted, and in whether
//! they can tell Shift-Enter from Enter and how: the emulator can be each
//! of those as well ([`Kind`]). It keeps what it was sent that a terminal
//! of its kind would not have understood ([`Screen::strange`]): a test's
//! proof that the program asked before it wrote.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How long a test waits for something that should happen at once (the
/// machine may be busy with other work).
const PATIENCE: Duration = Duration::from_secs(60);

unsafe extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname_r(fd: i32, buf: *mut u8, len: usize) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

const TIOCSWINSZ: u64 = 0x5414;

/// What the terminal does with its lines when its window gets narrower.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reflow {
    /// Wraps them again at the new width, the cursor staying with its
    /// character: most terminals, and tmux.
    Wraps,
    /// Cuts them off at the new edge: xterm, the Linux console. (Not GNU
    /// screen, which wraps them again: `tests/screen.rs` runs in a real
    /// one.)
    Cuts,
}

/// How the terminal reports a key held with a modifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keys {
    /// As terminals always did: Shift-Enter is Enter.
    Plain,
    /// By kitty's keyboard protocol, once asked to (`CSI > flags u`).
    Kitty,
    /// By xterm's `modifyOtherKeys`, once asked to (`CSI > 4 ; level m`).
    Other,
}

/// The kind of terminal the emulator is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    pub reflow: Reflow,
    /// Whether it answers what it is asked: what it is, where its cursor
    /// is. One that does not is a pipe with a window size.
    pub answers: bool,
    /// Whether it marks what is pasted, and says it knows that mode.
    pub marks: bool,
    pub keys: Keys,
    /// The Linux console: it says so, and it misreads what is asked of
    /// other terminals.
    pub console: bool,
}

impl Kind {
    /// A terminal of today that does `reflow`: it answers, marks what is
    /// pasted, and reports keys as terminals always did.
    pub fn of(reflow: Reflow) -> Kind {
        Kind {
            reflow,
            answers: true,
            marks: true,
            keys: Keys::Plain,
            console: false,
        }
    }

    pub fn keys(self, keys: Keys) -> Kind {
        Kind { keys, ..self }
    }

    /// One that does not mark what is pasted (GNU screen before 5).
    pub fn unmarked(self) -> Kind {
        Kind {
            marks: false,
            ..self
        }
    }

    /// One that answers nothing.
    pub fn mute(self) -> Kind {
        Kind {
            answers: false,
            marks: false,
            ..self
        }
    }

    /// The Linux console: it cuts, marks nothing, and has neither way of
    /// telling keys apart.
    pub fn console() -> Kind {
        Kind {
            reflow: Reflow::Cuts,
            answers: true,
            marks: false,
            keys: Keys::Plain,
            console: true,
        }
    }
}

// ------------------------------------------------------------ the screen

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    ch: char,
    /// The columns it takes: 2 for a wide character, whose second column
    /// is a cell of 0.
    width: u8,
    reverse: bool,
    dim: bool,
}

#[derive(Clone, Debug, Default)]
struct Row {
    cells: Vec<Cell>,
    /// The line goes on in the next row: it was wrapped at the edge.
    wrapped: bool,
}

impl Row {
    fn text(&self) -> String {
        let text: String = self
            .cells
            .iter()
            .filter(|cell| cell.width > 0)
            .map(|cell| cell.ch)
            .collect();
        text.trim_end().to_string()
    }
}

/// The columns a terminal gives `c`.
fn width_of(c: char) -> u8 {
    let c = c as u32;
    let zero = matches!(c, 0x300..=0x36F | 0x200B..=0x200F | 0xFE00..=0xFE0F | 0x1F3FB..=0x1F3FF);
    let wide = matches!(c,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD);
    match (zero, wide) {
        (true, _) => 0,
        (false, true) => 2,
        (false, false) => 1,
    }
}

/// The main screen as it was left for the alternate one: its rows, where
/// the window was in them, and the cursor.
#[derive(Clone, Debug)]
struct Main {
    lines: Vec<Row>,
    top: usize,
    row: usize,
    col: usize,
}

/// What a terminal shows of what was written to it.
#[derive(Clone, Debug)]
pub struct Screen {
    pub cols: usize,
    pub rows: usize,
    kind: Kind,
    reflow: Reflow,
    /// Every row there is, those that scrolled off the top first: the
    /// window shows `rows` of them from `top` on (those past the end are
    /// blank).
    lines: Vec<Row>,
    top: usize,
    /// The cursor: its row in the window, and its column.
    row: usize,
    col: usize,
    /// The last column was written: the next character starts a new row.
    wrap_next: bool,
    reverse: bool,
    dim: bool,
    /// Whether the cursor is shown.
    pub cursor_shown: bool,
    /// Whether the program asked for what is pasted to be marked.
    pub paste_marks: bool,
    /// The main screen, while the alternate one is up.
    main: Option<Box<Main>>,
    /// An escape sequence, or a character, that has not all arrived.
    partial: Vec<u8>,
    /// What it has to say to the program, not yet sent.
    answers: Vec<u8>,
    /// Kitty's keyboard flags as the program pushed them: the main
    /// screen's, and the alternate one's.
    key_flags: [Vec<u8>; 2],
    /// The level `modifyOtherKeys` is at.
    other_keys: u8,
    /// What it was sent that a terminal of its kind does not understand.
    strange: Vec<String>,
}

impl Screen {
    pub fn new(cols: usize, rows: usize, reflow: Reflow) -> Screen {
        Screen::of(cols, rows, Kind::of(reflow))
    }

    pub fn of(cols: usize, rows: usize, kind: Kind) -> Screen {
        Screen {
            cols,
            rows,
            kind,
            reflow: kind.reflow,
            lines: Vec::new(),
            top: 0,
            row: 0,
            col: 0,
            wrap_next: false,
            reverse: false,
            dim: false,
            cursor_shown: true,
            paste_marks: false,
            main: None,
            partial: Vec::new(),
            answers: Vec::new(),
            key_flags: [Vec::new(), Vec::new()],
            other_keys: 0,
            strange: Vec::new(),
        }
    }

    /// Kitty's keyboard flags in effect on the screen that is up: 0 when
    /// the program asked for none, or gave back what it asked for.
    pub fn key_flags(&self) -> u8 {
        let stack = &self.key_flags[usize::from(self.main.is_some())];
        stack.last().copied().unwrap_or(0)
    }

    /// How many times the program asked for flags and has not given them
    /// back: on the main screen, and on the alternate one.
    pub fn key_stacks(&self) -> (usize, usize) {
        (self.key_flags[0].len(), self.key_flags[1].len())
    }

    /// The level `modifyOtherKeys` is at.
    pub fn other_keys(&self) -> u8 {
        self.other_keys
    }

    /// What the program wrote that a terminal of this kind would have
    /// shown as garbage, or taken for something else.
    pub fn strange(&self) -> &[String] {
        &self.strange
    }

    /// What the terminal has to send the program, taken from it.
    fn take_answers(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.answers)
    }

    /// A question, or a setting of the keyboard: whether `params` and
    /// `last` were one, which is then dealt with.
    fn asked(&mut self, params: &str, last: u8) -> bool {
        let kind = self.kind;
        let whole = format!("CSI {params}{}", last as char);
        let say = |screen: &mut Screen, answer: String| {
            if kind.answers {
                screen.answers.extend_from_slice(answer.as_bytes());
            }
        };
        match (last, params) {
            // What are you?
            (b'c', "" | "0") => {
                let what = if kind.console { "6" } else { "62;22" };
                say(self, format!("\x1b[?{what}c"));
            }
            // Where is your cursor?
            (b'n', "6") => {
                let answer = format!("\x1b[{};{}R", self.row + 1, self.col + 1);
                say(self, answer);
            }
            // Kitty's keyboard protocol: asked about by anyone, used only
            // on a terminal that has it.
            (b'u', "?") => {
                if kind.keys == Keys::Kitty {
                    let answer = format!("\x1b[?{}u", self.key_flags());
                    say(self, answer);
                }
            }
            (b'u', p) if p.starts_with(['>', '<', '=']) => {
                if kind.keys != Keys::Kitty {
                    self.strange.push(whole);
                    return true;
                }
                let n: u8 = p[1..].split(';').next().unwrap().parse().unwrap_or(0);
                let stack = &mut self.key_flags[usize::from(self.main.is_some())];
                match p.as_bytes()[0] {
                    b'>' => stack.push(n),
                    b'<' => stack.truncate(stack.len().saturating_sub(usize::from(n.max(1)))),
                    _ => match stack.last_mut() {
                        Some(top) => *top = n,
                        None => stack.push(n),
                    },
                }
            }
            // xterm's modifyOtherKeys: the Linux console takes the
            // question for a setting of its own.
            (b'm', "?4") => match kind.keys {
                _ if kind.console => self.strange.push(whole),
                Keys::Other => {
                    let answer = format!("\x1b[>4;{}m", self.other_keys);
                    say(self, answer);
                }
                _ => {}
            },
            (b'm', p) if p.starts_with('>') => {
                if kind.keys != Keys::Other {
                    self.strange.push(whole);
                    return true;
                }
                let level = p.strip_prefix(">4;").and_then(|n| n.parse().ok());
                self.other_keys = level.unwrap_or(0);
            }
            // Do you know the mode that marks pastes? (The Linux console
            // prints the end of the question.)
            (b'p', "?2004$") => match kind.marks {
                _ if kind.console => self.strange.push(whole),
                true => {
                    let state = if self.paste_marks { 1 } else { 2 };
                    say(self, format!("\x1b[?2004;{state}$y"));
                }
                false => {}
            },
            _ => return false,
        }
        true
    }

    /// The rows of the window, top to bottom, without what trails them.
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = (0..self.rows)
            .map(|row| {
                self.lines
                    .get(self.top + row)
                    .map(Row::text)
                    .unwrap_or_default()
            })
            .collect();
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines
    }

    /// The window, a row a line.
    pub fn text(&self) -> String {
        self.lines().join("\n")
    }

    /// The rows that scrolled off the top of the window.
    pub fn scrolled(&self) -> Vec<String> {
        self.lines[..self.top.min(self.lines.len())]
            .iter()
            .map(Row::text)
            .collect()
    }

    /// Everything: what scrolled off, then the window.
    pub fn all(&self) -> String {
        let mut all = self.scrolled();
        all.extend(self.lines());
        all.join("\n")
    }

    /// Whether the alternate screen is up.
    pub fn alternate(&self) -> bool {
        self.main.is_some()
    }

    /// Where the cursor is: its row in the window and its column, from 0.
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    /// The row the cursor is on.
    pub fn cursor_line(&self) -> String {
        self.lines
            .get(self.top + self.row)
            .map(Row::text)
            .unwrap_or_default()
    }

    /// The row the cursor is on, up to the cursor.
    pub fn before_cursor(&self) -> String {
        let Some(row) = self.lines.get(self.top + self.row) else {
            return String::new();
        };
        let cells = &row.cells[..self.col.min(row.cells.len())];
        cells.iter().filter(|c| c.width > 0).map(|c| c.ch).collect()
    }

    /// The first row of the window that holds `needle`, from 0.
    pub fn find(&self, needle: &str) -> Option<usize> {
        self.lines().iter().position(|line| line.contains(needle))
    }

    /// How many rows of the window hold `needle`.
    pub fn count(&self, needle: &str) -> usize {
        self.lines()
            .iter()
            .filter(|line| line.contains(needle))
            .count()
    }

    /// What is in reverse video in the window: each stretch of it, in
    /// order, without the blanks around it.
    pub fn reversed(&self) -> Vec<String> {
        let mut found = Vec::new();
        for row in 0..self.rows {
            let Some(row) = self.lines.get(self.top + row) else {
                continue;
            };
            let mut stretch = String::new();
            for cell in &row.cells {
                match cell.reverse {
                    true if cell.width > 0 => stretch.push(cell.ch),
                    true => {}
                    false => {
                        let text = std::mem::take(&mut stretch);
                        if !text.trim().is_empty() {
                            found.push(text.trim().to_string());
                        }
                    }
                }
            }
            if !stretch.trim().is_empty() {
                found.push(stretch.trim().to_string());
            }
        }
        found
    }

    /// The row of the window the status strip is on — the last one that
    /// has anything in reverse video — if it is there.
    pub fn strip_row(&self) -> Option<usize> {
        (0..self.rows).rev().find(|row| {
            let row = self.lines.get(self.top + row);
            row.is_some_and(|row| row.cells.iter().any(|cell| cell.reverse))
        })
    }

    /// How many columns are in reverse video in each row of the window
    /// that has any: the status strip, as wide as it was drawn.
    pub fn strips(&self) -> Vec<usize> {
        let rows = (0..self.rows).filter_map(|row| self.lines.get(self.top + row));
        rows.map(|row| row.cells.iter().filter(|cell| cell.reverse).count())
            .filter(|n| *n > 0)
            .collect()
    }

    // ---- writing

    /// The program wrote `bytes`.
    pub fn write(&mut self, bytes: &[u8]) {
        let mut all = std::mem::take(&mut self.partial);
        all.extend_from_slice(bytes);
        let mut at = 0;
        while at < all.len() {
            match self.one(&all[at..]) {
                Some(used) => at += used,
                // The rest has not all arrived.
                None => break,
            }
        }
        self.partial = all[at..].to_vec();
    }

    /// Take one character or escape sequence off the front of `bytes`:
    /// how long it was, or `None` if it is not whole yet.
    fn one(&mut self, bytes: &[u8]) -> Option<usize> {
        match bytes[0] {
            0x1b => self.escape(bytes),
            b'\r' => {
                (self.col, self.wrap_next) = (0, false);
                Some(1)
            }
            b'\n' => {
                self.wrap_next = false;
                self.down();
                Some(1)
            }
            0x08 => {
                (self.col, self.wrap_next) = (self.col.saturating_sub(1), false);
                Some(1)
            }
            b'\t' => {
                self.col = ((self.col / 8 + 1) * 8).min(self.cols - 1);
                Some(1)
            }
            0x00..=0x1f | 0x7f => Some(1),
            first => {
                let len = match first {
                    0x00..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                };
                if bytes.len() < len {
                    return None;
                }
                let c = std::str::from_utf8(&bytes[..len])
                    .ok()
                    .and_then(|s| s.chars().next())
                    .unwrap_or('\u{fffd}');
                self.put(c);
                Some(len)
            }
        }
    }

    fn escape(&mut self, bytes: &[u8]) -> Option<usize> {
        match *bytes.get(1)? {
            b'[' => {
                let end = bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b))? + 2;
                let params = String::from_utf8_lossy(&bytes[2..end]).into_owned();
                self.csi(&params, bytes[end]);
                Some(end + 1)
            }
            // A title or the like: up to its end, and not shown.
            b']' => {
                let rest = &bytes[2..];
                let bell = rest.iter().position(|&b| b == 0x07);
                let st = rest.windows(2).position(|w| w == b"\x1b\\");
                match (bell, st) {
                    (Some(bell), Some(st)) if st < bell => Some(2 + st + 2),
                    (Some(bell), _) => Some(2 + bell + 1),
                    (None, Some(st)) => Some(2 + st + 2),
                    (None, None) => None,
                }
            }
            _ => Some(2),
        }
    }

    fn csi(&mut self, params: &str, last: u8) {
        if self.asked(params, last) {
            return;
        }
        let private = params.starts_with('?');
        let numbers: Vec<usize> = params
            .trim_start_matches('?')
            .split(';')
            .map(|n| n.parse().unwrap_or(0))
            .collect();
        let n = numbers[0].max(1);
        let moved = matches!(last, b'A' | b'B' | b'C' | b'D' | b'G' | b'H');
        if moved {
            self.wrap_next = false;
        }
        match last {
            b'A' => self.row = self.row.saturating_sub(n),
            b'B' => self.row = (self.row + n).min(self.rows - 1),
            b'C' => self.col = (self.col + n).min(self.cols - 1),
            b'D' => self.col = self.col.saturating_sub(n),
            b'G' => self.col = (n - 1).min(self.cols - 1),
            b'H' => {
                let col = numbers.get(1).copied().unwrap_or(1).max(1);
                self.row = (n - 1).min(self.rows - 1);
                self.col = (col - 1).min(self.cols - 1);
            }
            b'J' => match numbers[0] {
                0 if (self.row, self.col) != (0, 0) => {
                    let at = self.top + self.row;
                    self.lines.truncate(at + 1);
                    if let Some(row) = self.lines.get_mut(at) {
                        row.cells.truncate(self.col);
                        row.wrapped = false;
                    }
                }
                // The whole screen — which a clearing from its first cell
                // is too. As GNU screen has it, the strictest there is:
                // what was on the main screen is kept, every row of it,
                // above the window.
                _ if self.main.is_none() => {
                    self.lines.resize(self.top + self.rows, Row::default());
                    self.top += self.rows;
                }
                _ => self.lines.truncate(self.top),
            },
            b'K' => {
                let (at, col) = (self.top + self.row, self.col);
                if let Some(row) = self.lines.get_mut(at) {
                    match numbers[0] {
                        0 => row.cells.truncate(col),
                        _ => row.cells.clear(),
                    }
                    row.wrapped = false;
                }
            }
            b'm' => {
                for n in numbers {
                    match n {
                        0 => (self.reverse, self.dim) = (false, false),
                        2 => self.dim = true,
                        7 => self.reverse = true,
                        22 => self.dim = false,
                        27 => self.reverse = false,
                        _ => {}
                    }
                }
            }
            b'h' | b'l' if private => {
                let on = last == b'h';
                match numbers[0] {
                    25 => self.cursor_shown = on,
                    2004 => self.paste_marks = on && self.kind.marks,
                    1049 if on && self.main.is_none() => {
                        self.main = Some(Box::new(Main {
                            lines: std::mem::take(&mut self.lines),
                            top: self.top,
                            row: self.row,
                            col: self.col,
                        }));
                        (self.top, self.row, self.col) = (0, 0, 0);
                    }
                    1049 if !on => {
                        if let Some(main) = self.main.take() {
                            let Main {
                                lines,
                                top,
                                row,
                                col,
                            } = *main;
                            (self.lines, self.top, self.row, self.col) = (lines, top, row, col);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// One row down, the window going up a row from its last.
    fn down(&mut self) {
        if self.row + 1 < self.rows {
            self.row += 1;
            return;
        }
        // (The alternate screen keeps nothing of what leaves it.)
        match self.main.is_some() && !self.lines.is_empty() {
            true => drop(self.lines.remove(0)),
            false => self.top += 1,
        }
    }

    fn row_mut(&mut self) -> &mut Row {
        let at = self.top + self.row;
        if self.lines.len() <= at {
            self.lines.resize(at + 1, Row::default());
        }
        &mut self.lines[at]
    }

    fn put(&mut self, c: char) {
        let width = width_of(c);
        if width == 0 {
            return;
        }
        let w = usize::from(width);
        if self.wrap_next || self.col + w > self.cols {
            self.row_mut().wrapped = true;
            (self.col, self.wrap_next) = (0, false);
            self.down();
        }
        let (col, reverse, dim) = (self.col, self.reverse, self.dim);
        let blank = Cell {
            ch: ' ',
            width: 1,
            reverse: false,
            dim: false,
        };
        let row = self.row_mut();
        if row.cells.len() < col + w {
            row.cells.resize(col + w, blank);
        }
        row.cells[col] = Cell {
            ch: c,
            width,
            reverse,
            dim,
        };
        if w == 2 {
            row.cells[col + 1] = Cell {
                width: 0,
                ..row.cells[col]
            };
        }
        match col + w >= self.cols {
            true => (self.col, self.wrap_next) = (self.cols - 1, true),
            false => self.col = col + w,
        }
    }

    // ---- the window changes size

    /// The window is now `cols` by `rows`.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.wrap_next = false;
        if self.reflow == Reflow::Wraps && cols != self.cols && self.main.is_none() {
            self.rewrap(cols);
        } else if cols < self.cols {
            // Cut off at the new edge.
            for row in self.lines.iter_mut().skip(self.top) {
                row.cells.truncate(cols);
                row.wrapped = false;
            }
        }
        self.cols = cols;
        self.col = self.col.min(cols - 1);
        // A shorter window keeps the cursor's row in it: rows leave by
        // the top. A taller one shows again what had left, if it wraps.
        let at = self.top + self.row;
        let top = match self.reflow {
            Reflow::Wraps => self.lines.len().max(at + 1).saturating_sub(rows),
            Reflow::Cuts => self.top.max((at + 1).saturating_sub(rows)),
        };
        self.top = top.min(at);
        self.row = at - self.top;
        self.rows = rows;
    }

    /// Wrap every line again for a window `cols` wide, the cursor staying
    /// with the character it is at — or, past the end of its line, with
    /// the last one.
    fn rewrap(&mut self, cols: usize) {
        let at = self.top + self.row;
        if self.lines.len() <= at {
            self.lines.resize(at + 1, Row::default());
        }
        let old = std::mem::take(&mut self.lines);
        let mut new: Vec<Row> = Vec::new();
        let mut cursor = (0, 0);
        let mut line: Vec<Cell> = Vec::new();
        // Where the cursor is in the line being gathered, in cells.
        let mut mark: Option<usize> = None;
        for (n, row) in old.into_iter().enumerate() {
            if n == at {
                mark = Some(line.len() + self.col);
            }
            line.extend(row.cells);
            if row.wrapped {
                continue;
            }
            let first = new.len();
            // Where each row of the line starts, in its cells.
            let mut starts = vec![0];
            let mut taken = 0;
            new.push(Row::default());
            for cell in std::mem::take(&mut line) {
                let last = new.last_mut().unwrap();
                // (A wide character goes to the next row whole.)
                if cell.width > 0 && last.cells.len() + usize::from(cell.width) > cols {
                    last.wrapped = true;
                    starts.push(taken);
                    new.push(Row::default());
                }
                new.last_mut().unwrap().cells.push(cell);
                taken += 1;
            }
            if let Some(mark) = mark.take() {
                // The row the cursor's cell went to; past the end, the
                // last one, as far along as the window is wide.
                let row = starts.iter().rposition(|&start| start <= mark).unwrap_or(0);
                let row = match mark >= taken {
                    true => starts.len() - 1,
                    false => row,
                };
                cursor = (first + row, (mark - starts[row]).min(cols - 1));
            }
        }
        self.lines = new;
        // The window is placed by `resize`, around the cursor's row.
        self.top = 0;
        (self.row, self.col) = cursor;
    }
}

// ---------------------------------------------------------- the terminal

struct Seen {
    screen: Screen,
    raw: Vec<u8>,
}

/// A program on a pseudo-terminal. Killed when dropped: no test leaves one
/// behind.
pub struct Term {
    child: Child,
    master: File,
    seen: Arc<Mutex<Seen>>,
}

impl Term {
    /// Start `cmd` on a terminal of `cols` by `rows` that does `reflow`
    /// and is otherwise a terminal of today ([`Kind::of`]).
    pub fn spawn(cmd: Command, cols: u16, rows: u16, reflow: Reflow) -> Term {
        Term::spawn_on(cmd, cols, rows, Kind::of(reflow))
    }

    /// Start `cmd` on a terminal of `cols` by `rows`, of this `kind`. The
    /// program is told nothing of the kind: it has the terminal to ask.
    pub fn spawn_on(mut cmd: Command, cols: u16, rows: u16, kind: Kind) -> Term {
        const O_RDWR: i32 = 2;
        const O_NOCTTY: i32 = 0o400;
        // SAFETY: plain calls into the C library std links, on a
        // descriptor this function owns.
        let (master, slave) = unsafe {
            let fd = posix_openpt(O_RDWR | O_NOCTTY);
            assert!(fd >= 0, "posix_openpt");
            assert_eq!(grantpt(fd), 0);
            assert_eq!(unlockpt(fd), 0);
            let mut name = [0u8; 128];
            assert_eq!(ptsname_r(fd, name.as_mut_ptr(), name.len()), 0);
            let len = name.iter().position(|&b| b == 0).unwrap();
            let path = std::str::from_utf8(&name[..len]).unwrap().to_string();
            let size: [u16; 4] = [rows, cols, 0, 0];
            assert_eq!(ioctl(fd, TIOCSWINSZ, size.as_ptr()), 0);
            (File::from_raw_fd(fd), path)
        };
        let end = || {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&slave)
                .expect("open the terminal")
        };
        let child = cmd
            .stdin(end())
            .stdout(end())
            .stderr(end())
            .spawn()
            .expect("spawn the program on a terminal");
        let seen = Arc::new(Mutex::new(Seen {
            screen: Screen::of(usize::from(cols), usize::from(rows), kind),
            raw: Vec::new(),
        }));
        let sink = Arc::clone(&seen);
        let mut reader = master.try_clone().unwrap();
        let mut writer = master.try_clone().unwrap();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let answers = {
                    let mut seen = sink.lock().unwrap();
                    seen.raw.extend_from_slice(&buf[..n]);
                    seen.screen.write(&buf[..n]);
                    seen.screen.take_answers()
                };
                // What it was asked, it answers: typed to the program.
                if !answers.is_empty() && writer.write_all(&answers).is_err() {
                    break;
                }
            }
        });
        Term {
            child,
            master,
            seen,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// What the terminal shows now.
    pub fn screen(&self) -> Screen {
        self.seen.lock().unwrap().screen.clone()
    }

    /// Every byte the program wrote.
    pub fn raw(&self) -> Vec<u8> {
        self.seen.lock().unwrap().raw.clone()
    }

    /// Everything the program wrote, less the escape sequences: all that
    /// was ever drawn, in the order it was.
    pub fn text(&self) -> String {
        let raw = String::from_utf8_lossy(&self.raw()).into_owned();
        let mut out = String::new();
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '\x1b' {
                out.push(c);
                continue;
            }
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        }
        out
    }

    /// Wait until the program has written `needle`, at any time.
    pub fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.text().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} on the terminal:\n{}",
                self.screen().all()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the screen is as `done` wants it, and return it.
    pub fn wait_screen(&self, what: &str, done: impl Fn(&Screen) -> bool) -> Screen {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let screen = self.screen();
            if done(&screen) {
                return screen;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; the terminal ({}x{}, cursor at {:?}):\n{}",
                screen.cols,
                screen.rows,
                screen.cursor(),
                screen.all()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the row the cursor is on is `line`.
    pub fn wait_line(&self, line: &str) -> Screen {
        self.wait_screen(&format!("the cursor on the row {line:?}"), |screen| {
            screen.cursor_line() == line
        })
    }

    /// Wait until the program has written nothing for a moment: it has
    /// drawn what it had to draw.
    pub fn settle(&self) {
        let deadline = Instant::now() + PATIENCE;
        let mut last = (self.raw().len(), Instant::now());
        while last.1.elapsed() < Duration::from_millis(300) {
            assert!(Instant::now() < deadline, "the terminal never came to rest");
            thread::sleep(Duration::from_millis(20));
            let len = self.raw().len();
            if len != last.0 {
                last = (len, Instant::now());
            }
        }
    }

    pub fn keys(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("type");
    }

    /// Type text.
    pub fn type_text(&mut self, text: &str) {
        self.keys(text.as_bytes());
    }

    /// Type a line and Enter.
    pub fn line(&mut self, text: &str) {
        self.keys(text.as_bytes());
        self.keys(b"\r");
    }

    /// Paste `text`, as a terminal does once it was asked to mark what is
    /// pasted: between the marks, its newlines as carriage returns.
    pub fn paste(&mut self, text: &str) {
        assert!(
            self.screen().paste_marks,
            "the program has not asked for pastes to be marked"
        );
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(text.replace('\n', "\r").as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        // (In pieces a terminal's size: the pty takes only so much at once.)
        for chunk in bytes.chunks(1024) {
            self.master.write_all(chunk).expect("paste");
        }
    }

    /// Paste `text` as a terminal that does not mark what is pasted does:
    /// typed all at once, its newlines as carriage returns.
    pub fn paste_unmarked(&mut self, text: &str) {
        assert!(
            !self.screen().paste_marks,
            "this terminal marks what is pasted"
        );
        let bytes = text.replace('\n', "\r");
        self.master.write_all(bytes.as_bytes()).expect("paste");
    }

    /// Give the window another size. What the program has written so far
    /// is on the screen first: call this when it is at rest.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.settle();
        let mut seen = self.seen.lock().unwrap();
        let size: [u16; 4] = [rows, cols, 0, 0];
        // SAFETY: an ioctl on a descriptor this terminal owns, with the
        // structure it takes.
        assert_eq!(
            unsafe { ioctl(self.master.as_raw_fd(), TIOCSWINSZ, size.as_ptr()) },
            0
        );
        seen.screen.resize(usize::from(cols), usize::from(rows));
    }

    /// Wait for the program to end: its exit status.
    pub fn exit(&mut self) -> i32 {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(
                Instant::now() < deadline,
                "the program did not exit; its terminal:\n{}",
                self.screen().all()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(cols: usize, rows: usize, reflow: Reflow, text: &str) -> Screen {
        let mut screen = Screen::new(cols, rows, reflow);
        screen.write(text.as_bytes());
        screen
    }

    #[test]
    fn the_screen_shows_what_was_written() {
        let s = screen(
            20,
            4,
            Reflow::Wraps,
            "one\r\ntwo\r\n\x1b[7m bar \x1b[0m\r\n> x",
        );
        assert_eq!(s.lines(), ["one", "two", " bar", "> x"]);
        assert_eq!(s.cursor(), (3, 3));
        assert_eq!(s.reversed(), ["bar"]);
        // Up, to the first column, clear down, write again.
        let mut s = s;
        s.write(b"\x1b[1A\x1b[1G\x1b[Jthree\r\n\x1b[7m bar2 \x1b[0m");
        assert_eq!(s.lines(), ["one", "two", "three", " bar2"]);
        assert_eq!(s.scrolled(), Vec::<String>::new());
        assert_eq!(s.strips(), [6]);
        s.write(b"\r\n> y");
        assert_eq!(s.scrolled(), ["one"]);
        assert_eq!(s.lines(), ["two", "three", " bar2", "> y"]);
        assert_eq!(s.before_cursor(), "> y");
        // Wide characters take two columns, and wrap whole.
        let s = screen(5, 3, Reflow::Wraps, "ab日本語");
        assert_eq!(s.lines(), ["ab日", "本語"]);
        assert_eq!(s.cursor(), (1, 4));
        // A sequence that arrives in pieces.
        let mut s = Screen::new(10, 2, Reflow::Wraps);
        s.write(b"a\x1b[");
        s.write(b"?2004");
        s.write(b"hb\xe6\x97");
        s.write(b"\xa5");
        assert_eq!(s.text(), "ab日");
        assert!(s.paste_marks);
    }

    #[test]
    fn a_narrower_window_wraps_the_lines_again_or_cuts_them() {
        let text = "0123456789\r\nabcdefghij\r\n> xyz";
        let mut s = screen(10, 5, Reflow::Wraps, text);
        s.resize(6, 5);
        assert_eq!(s.all(), "012345\n6789\nabcdef\nghij\n> xyz");
        assert_eq!(s.cursor(), (4, 5));
        s.resize(10, 5);
        assert_eq!(s.lines(), ["0123456789", "abcdefghij", "> xyz"]);
        assert_eq!(s.cursor(), (2, 5));
        let mut s = screen(10, 5, Reflow::Cuts, text);
        s.resize(6, 5);
        assert_eq!(s.lines(), ["012345", "abcdef", "> xyz"]);
        assert_eq!(s.cursor(), (2, 5));
    }
}
