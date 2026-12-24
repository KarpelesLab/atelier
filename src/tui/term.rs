//! The terminal, as much of it as the interface needs: raw mode, the
//! window size, key presses, and the handful of escape sequences the
//! renderer writes.
//!
//! Self-contained so the interface also builds where there is no libc
//! (fullrust). The only system call is `ioctl` — to read and set the
//! terminal modes and to read the window size — made through the kernel
//! directly on fullrust and through the C library std already links
//! elsewhere. Keys are read by a thread blocked on stdin, which hands the
//! bytes to [`poll`] over a channel, so waiting with a timeout needs no
//! `poll(2)`; and a resize is noticed by comparing the size between waits
//! rather than by catching `SIGWINCH`.
//!
//! Supported: Linux (fullrust included) and macOS — see `build.rs`, which
//! only enables the interface there. Elsewhere atelier uses the line REPL.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Escape sequences the renderer writes.
pub const HIDE_CURSOR: &str = "\x1b[?25l";
pub const SHOW_CURSOR: &str = "\x1b[?25h";
pub const RESET: &str = "\x1b[0m";
pub const DIM: &str = "\x1b[2m";
pub const REVERSE: &str = "\x1b[7m";
/// Clear from the cursor to the end of the screen.
pub const CLEAR_DOWN: &str = "\x1b[J";
pub const CLEAR_SCREEN: &str = "\x1b[2J";
pub const CLEAR_LINE: &str = "\x1b[2K";
/// Clear from the cursor to the end of its row.
pub const CLEAR_TO_END: &str = "\x1b[K";
pub const ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
pub const LEAVE_ALT_SCREEN: &str = "\x1b[?1049l";
/// Bracketed paste: the terminal marks what is pasted, so that it arrives
/// as one [`Event::Paste`] and not as keys. On for as long as the terminal
/// is in raw mode ([`RawMode`]), less while its keys are another program's
/// ([`paste_marks`]).
const PASTE_ON: &str = "\x1b[?2004h";
const PASTE_OFF: &str = "\x1b[?2004l";
/// What the terminal sends after a paste, once asked to (before it:
/// `CSI 200 ~`, which the key parser reads).
const PASTE_END: &[u8] = b"\x1b[201~";

/// Move the cursor up `n` rows (nothing for 0, which terminals read as 1).
pub fn move_up(n: u16) -> String {
    if n == 0 {
        String::new()
    } else {
        format!("\x1b[{n}A")
    }
}

/// Move the cursor to column `col` (0-based) of its row.
pub fn move_to_column(col: u16) -> String {
    format!("\x1b[{}G", u32::from(col) + 1)
}

/// Move the cursor to `col`, `row` (0-based).
pub fn move_to(col: u16, row: u16) -> String {
    format!("\x1b[{};{}H", u32::from(row) + 1, u32::from(col) + 1)
}

/// A key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    /// Ctrl with a letter (lowercase), e.g. `Ctrl('c')`. Ctrl-J is the
    /// line feed, which no key but it sends in raw mode.
    Ctrl(char),
    /// Alt (Meta) with a printable ASCII character, as typed: `Alt('b')`.
    Alt(char),
    Enter,
    /// Enter with Alt held — and with Shift or Ctrl, on the terminals that
    /// tell those from a plain Enter.
    AltEnter,
    Backspace,
    AltBackspace,
    Delete,
    Tab,
    /// Shift-Tab.
    BackTab,
    Left,
    Right,
    /// Ctrl or Alt with the left arrow.
    WordLeft,
    /// Ctrl or Alt with the right arrow.
    WordRight,
    Up,
    Down,
    Home,
    End,
    Esc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Key(Key),
    /// Text pasted into the terminal, whole and as the terminal sent it
    /// (line ends are usually carriage returns): never keys, so nothing in
    /// it is a command to the interface. Cleaning it is the reader's.
    Paste(String),
    /// The window changed size — or the terminal has just said that it can
    /// tell more keys apart ([`extend_keys`]): either way, what is drawn
    /// is to be drawn again.
    Resize,
}

/// What the terminal sent while its keys were somebody else's to read
/// ([`poll_raw`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Raw {
    /// Bytes as typed, not parsed into keys.
    Bytes(Vec<u8>),
    /// The window changed size.
    Resize,
}

// --- The system side: ioctl, and the structures it fills. ---

const STDIN: i32 = 0;
const STDOUT: i32 = 1;

/// `struct termios` as `ioctl` takes it.
#[cfg(not(target_os = "macos"))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Termios {
    iflag: u32,
    oflag: u32,
    cflag: u32,
    lflag: u32,
    line: u8,
    cc: [u8; 19],
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Termios {
    iflag: u64,
    oflag: u64,
    cflag: u64,
    lflag: u64,
    cc: [u8; 20],
    ispeed: u64,
    ospeed: u64,
}

/// `struct winsize`.
#[repr(C)]
#[derive(Default)]
struct WinSize {
    rows: u16,
    cols: u16,
    xpixel: u16,
    ypixel: u16,
}

/// Requests and mode bits: Linux's generic values (x86, ARM, RISC-V).
#[cfg(not(target_os = "macos"))]
mod os {
    pub const GET_MODES: u64 = 0x5401; // TCGETS
    pub const SET_MODES: u64 = 0x5402; // TCSETS
    pub const GET_SIZE: u64 = 0x5413; // TIOCGWINSZ
    // IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON
    pub const IFLAG_OFF: u32 = 0o1 | 0o2 | 0o10 | 0o40 | 0o100 | 0o200 | 0o400 | 0o2000;
    pub const OPOST: u32 = 0o1;
    // ECHO | ECHONL | ICANON | ISIG | IEXTEN
    pub const LFLAG_OFF: u32 = 0o10 | 0o100 | 0o2 | 0o1 | 0o100000;
    pub const CSIZE: u32 = 0o60;
    pub const PARENB: u32 = 0o400;
    pub const CS8: u32 = 0o60;
    pub const VTIME: usize = 5;
    pub const VMIN: usize = 6;
}

#[cfg(target_os = "macos")]
mod os {
    pub const GET_MODES: u64 = 0x4048_7413; // TIOCGETA
    pub const SET_MODES: u64 = 0x8048_7414; // TIOCSETA
    pub const GET_SIZE: u64 = 0x4008_7468; // TIOCGWINSZ
    pub const IFLAG_OFF: u64 = 0x1 | 0x2 | 0x8 | 0x20 | 0x40 | 0x80 | 0x100 | 0x200;
    pub const OPOST: u64 = 0x1;
    pub const LFLAG_OFF: u64 = 0x8 | 0x10 | 0x100 | 0x80 | 0x400;
    pub const CSIZE: u64 = 0x300;
    pub const PARENB: u64 = 0x1000;
    pub const CS8: u64 = 0x300;
    pub const VMIN: usize = 16;
    pub const VTIME: usize = 17;
}

/// `ioctl(fd, request, arg)`, where `arg` is the structure `request` reads
/// or fills.
#[cfg(target_os = "fullrust")]
fn ioctl<T>(fd: i32, request: u64, arg: &mut T) -> io::Result<()> {
    use std::os::fullrust::syscall::{nr, syscall3};
    // SAFETY: `arg` is a live, exclusively borrowed `T`, the structure the
    // kernel expects for each request used in this module.
    unsafe {
        syscall3(
            nr::IOCTL,
            fd as usize,
            request as usize,
            std::ptr::from_mut(arg) as usize,
        )
    }
    .map(drop)
}

#[cfg(not(target_os = "fullrust"))]
fn ioctl<T>(fd: i32, request: u64, arg: &mut T) -> io::Result<()> {
    use std::ffi::{c_int, c_ulong};
    unsafe extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }
    // SAFETY: as above; `ioctl` is the C library's, which std links.
    if unsafe { ioctl(fd, request as c_ulong, std::ptr::from_mut(arg)) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The window's size as `(columns, rows)`; `None` if stdout isn't a
/// terminal (or reports no size).
pub fn size() -> Option<(u16, u16)> {
    let mut ws = WinSize::default();
    ioctl(STDOUT, os::GET_SIZE, &mut ws).ok()?;
    (ws.cols > 0 && ws.rows > 0).then_some((ws.cols, ws.rows))
}

/// Raw mode: keys arrive as typed — unbuffered, unechoed, Ctrl-C included —
/// and output is written as is (so a newline is `\r\n`); what is pasted
/// arrives marked as such, and the terminal is asked what it can do (see
/// [`Terminal`]). Dropping it restores the modes the terminal had: its
/// pastes are plain input again, and its keys are reported as they were.
pub struct RawMode {
    saved: Termios,
}

impl RawMode {
    pub fn enable() -> io::Result<Self> {
        let mut saved = Termios::default();
        ioctl(STDIN, os::GET_MODES, &mut saved)?;
        let mut raw = saved;
        raw.iflag &= !os::IFLAG_OFF;
        raw.oflag &= !os::OPOST;
        raw.lflag &= !os::LFLAG_OFF;
        raw.cflag = (raw.cflag & !(os::CSIZE | os::PARENB)) | os::CS8;
        // A read returns as soon as one byte is there.
        raw.cc[os::VMIN] = 1;
        raw.cc[os::VTIME] = 0;
        ioctl(STDIN, os::SET_MODES, &mut raw)?;
        *saved_modes() = Some(saved);
        paste_marks(true);
        let question = terminal().introduce();
        if let Some(question) = question {
            say(&question);
        }
        Ok(Self { saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // An answer still on its way would be typed to whoever reads the
        // terminal next: the shell.
        settle();
        plain_keys();
        paste_marks(false);
        let _ = ioctl(STDIN, os::SET_MODES, &mut self.saved);
        *saved_modes() = None;
    }
}

/// The modes the terminal had before raw mode, while it is in it.
fn saved_modes() -> std::sync::MutexGuard<'static, Option<Termios>> {
    static SAVED: Mutex<Option<Termios>> = Mutex::new(None);
    SAVED.lock().unwrap_or_else(|p| p.into_inner())
}

/// Give the terminal back the modes it had, from whichever thread: for a
/// process that has to end without the interface unwinding (see
/// `own::on_forced_exit`). Nothing to do when raw mode is not on.
pub fn restore() {
    if let Some(mut saved) = *saved_modes() {
        plain_keys();
        paste_marks(false);
        let _ = ioctl(STDIN, os::SET_MODES, &mut saved);
    }
}

/// Write `sequence` to the terminal, now.
fn say(sequence: &str) {
    use std::io::Write;
    let mut out = io::stdout();
    let _ = out.write_all(sequence.as_bytes());
    let _ = out.flush();
}

/// Ask the terminal to mark what is pasted (`on`), or to send it as plain
/// input again.
fn paste_marks(on: bool) {
    say(if on { PASTE_ON } else { PASTE_OFF });
}

/// Whose the keyboard is: atelier's (`ours`), or a running command's that
/// was handed it. The command gets its input as a terminal would have sent
/// it to a program that asked for nothing — pastes unmarked, keys reported
/// the old way — and asks for more itself, on a terminal it writes to, if
/// it wants more. Raw mode does both by itself where it starts and ends.
pub fn keyboard(ours: bool) {
    if ours {
        paste_marks(true);
        extend_keys();
        return;
    }
    // (An answer still on its way would be the command's input.)
    settle();
    plain_keys();
    paste_marks(false);
}

// --- What the terminal says of itself. ---

/// Asks which of kitty's keyboard flags are on: answered (`CSI ? flags u`)
/// by the terminals that have that protocol, ignored by the others.
const KEYS_QUERY: &str = "\x1b[?u";
/// Asks what the terminal is (`CSI ? … c`): every terminal answers, so it
/// goes last, and its answer says the questions before it have had theirs.
const DEVICE_QUERY: &str = "\x1b[c";
/// Asks whether the terminal knows the mode that marks pastes (2004):
/// answered `CSI ? 2004 ; state $ y` by those that do.
const PASTE_MARKS_QUERY: &str = "\x1b[?2004$p";
/// Asks xterm how it reports keys held with modifiers (answered
/// `CSI > 4 ; level m`) — followed by a reset of the text attributes, for
/// the terminals that take the question for a request to underline.
const OTHER_KEYS_QUERY: &str = "\x1b[?4m\x1b[0m";
/// Asks where the cursor is: answered `CSI row ; column R`.
const CURSOR_QUERY: &str = "\x1b[6n";
/// Kitty's protocol: tell apart the keys that send the same bytes (its
/// first flag) from here on, and back to how it was before.
const KEYS_PUSH: &str = "\x1b[>1u";
const KEYS_POP: &str = "\x1b[<u";

/// How long an answer of the terminal's is waited for where one is needed
/// to go on.
pub const ANSWER_WAIT: Duration = Duration::from_millis(150);
/// How long after a question its answer may still be on its way: past
/// that, the terminal is one that does not answer it.
const ANSWER_DUE: Duration = Duration::from_secs(1);

/// An answer of the terminal's to something it was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reply {
    /// Where the cursor is: its row and column, from 1.
    Cursor(u16, u16),
    /// What it is — the Linux console, or anything else.
    Device { console: bool },
    /// It has kitty's keyboard protocol.
    Keys,
    /// xterm's `modifyOtherKeys`, and the level it is at.
    OtherKeys(u8),
    /// Whether it knows the mode that marks pastes.
    PasteMarks(bool),
}

/// The answer a CSI sequence is, from its parameters and final byte.
fn reply(params: &[u8], last: u8) -> Option<Reply> {
    let text = std::str::from_utf8(params).ok()?;
    match last {
        b'R' => {
            let (row, col) = text.split_once(';')?;
            Some(Reply::Cursor(row.parse().ok()?, col.parse().ok()?))
        }
        b'c' => Some(Reply::Device {
            console: text.strip_prefix('?')? == "6",
        }),
        b'u' => text.strip_prefix('?').map(|_| Reply::Keys),
        b'm' => {
            let level = text.strip_prefix(">4")?;
            let level = level.strip_prefix(';').unwrap_or(level);
            Some(Reply::OtherKeys(match level {
                "" => 0,
                level => level.parse().ok()?,
            }))
        }
        b'y' => {
            let state = text.strip_prefix("?2004;")?.strip_suffix('$')?;
            // 1 and 2: on and off. 0 is "what mode?", 4 "never".
            Some(Reply::PasteMarks(matches!(state, "1" | "2" | "3")))
        }
        _ => None,
    }
}

/// How the terminal reports its keys, as atelier has set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Extended {
    /// As it did when atelier started.
    #[default]
    No,
    /// By kitty's protocol.
    Kitty,
    /// By xterm's `modifyOtherKeys`, which was at this level before.
    OtherKeys(u8),
}

/// What is known of the terminal: what it was asked, what it answered, and
/// what was switched on in it as a result.
///
/// Nothing is taken from the environment. A terminal is asked, once, the
/// two questions that are safe on any ([`KEYS_QUERY`], [`DEVICE_QUERY`]);
/// one that answers, and is not the Linux console — which would read the
/// rest as settings of its own — is then asked the rest
/// ([`PASTE_MARKS_QUERY`], [`OTHER_KEYS_QUERY`]). The answers come with
/// the keys, at their own time: nothing waits for them, and a terminal
/// that never answers is one that is told nothing more.
#[derive(Debug, Default)]
struct Terminal {
    /// The first questions were asked.
    introduced: bool,
    /// The rest were, or will not be.
    asked_more: bool,
    /// It answers what it is asked.
    answers: bool,
    /// It has kitty's keyboard protocol.
    keys: bool,
    /// It has xterm's `modifyOtherKeys`, at this level.
    other_keys: Option<u8>,
    /// It marks what is pasted: it said it knows the mode, or a paste
    /// arrived marked.
    marks: bool,
    extended: Extended,
    /// It has just said that it can tell keys apart, and has not been
    /// asked to yet.
    news: bool,
    /// The answers that close a batch of questions and have not come, and
    /// when the last of those was asked.
    due: u32,
    asked_at: Option<Instant>,
    /// The questions about the cursor that have no answer yet, oldest
    /// first, and the answers to the latest.
    cursors_asked: u64,
    cursors_due: VecDeque<(u64, Instant)>,
    cursors: VecDeque<(u64, (u16, u16))>,
}

impl Terminal {
    /// The first questions, the first time.
    fn introduce(&mut self) -> Option<String> {
        if std::mem::replace(&mut self.introduced, true) {
            return None;
        }
        self.expect();
        Some(format!("{KEYS_QUERY}{DEVICE_QUERY}"))
    }

    /// One more answer that closes a batch is on its way.
    fn expect(&mut self) {
        self.due += 1;
        self.asked_at = Some(Instant::now());
    }

    /// Whether an answer may still be on its way.
    fn waiting(&self) -> bool {
        let recent = |at: &Instant| at.elapsed() < ANSWER_DUE;
        (self.due > 0 && self.asked_at.as_ref().is_some_and(recent))
            || self.cursors_due.back().is_some_and(|(_, at)| recent(at))
    }

    /// The terminal answered: what to ask it next, if anything.
    fn hear(&mut self, reply: Reply) -> Option<String> {
        match reply {
            Reply::Keys => {
                self.keys = true;
                self.news = self.extended == Extended::No;
            }
            Reply::OtherKeys(level) => {
                self.other_keys = Some(level);
                self.news = level == 0 && !self.keys && self.extended == Extended::No;
            }
            Reply::PasteMarks(known) => self.marks |= known,
            Reply::Cursor(row, col) => {
                self.forget_cursors();
                if let Some((asked, _)) = self.cursors_due.pop_front() {
                    let at = (row.saturating_sub(1), col.saturating_sub(1));
                    self.cursors.push_back((asked, at));
                    if self.cursors.len() > 4 {
                        self.cursors.pop_front();
                    }
                }
            }
            Reply::Device { console } => {
                self.answers = true;
                self.due = self.due.saturating_sub(1);
                if std::mem::replace(&mut self.asked_more, true) || console {
                    return None;
                }
                let mut more = String::from(PASTE_MARKS_QUERY);
                if !self.keys {
                    more.push_str(OTHER_KEYS_QUERY);
                }
                more.push_str(DEVICE_QUERY);
                self.expect();
                return Some(more);
            }
        }
        None
    }

    /// Stop waiting for the answers about the cursor that never came.
    fn forget_cursors(&mut self) {
        while let Some((_, at)) = self.cursors_due.front() {
            if at.elapsed() < ANSWER_DUE {
                break;
            }
            self.cursors_due.pop_front();
        }
    }

    /// Ask where the cursor is, of a terminal that answers: the number of
    /// the question, to find its answer by.
    fn ask_cursor(&mut self) -> Option<u64> {
        if !self.answers {
            return None;
        }
        self.forget_cursors();
        self.cursors_asked += 1;
        self.cursors_due
            .push_back((self.cursors_asked, Instant::now()));
        Some(self.cursors_asked)
    }

    fn cursor(&self, asked: u64) -> Option<(u16, u16)> {
        let found = self.cursors.iter().find(|(n, _)| *n == asked);
        found.map(|(_, at)| *at)
    }

    /// Have the keys that send the same bytes told apart, on a terminal
    /// that said it can: what to write for that.
    fn extend(&mut self) -> Option<&'static str> {
        if self.extended != Extended::No {
            return None;
        }
        match (self.keys, self.other_keys) {
            (true, _) => {
                self.extended = Extended::Kitty;
                Some(KEYS_PUSH)
            }
            // (Already on, by the user's own setting: left as it is.)
            (false, Some(0)) => {
                self.extended = Extended::OtherKeys(0);
                Some("\x1b[>4;1m")
            }
            _ => None,
        }
    }

    /// Have the keys reported as they were when atelier started: what to
    /// write for that.
    fn plain(&mut self) -> Option<String> {
        match std::mem::take(&mut self.extended) {
            Extended::No => None,
            Extended::Kitty => Some(KEYS_POP.into()),
            Extended::OtherKeys(level) => Some(format!("\x1b[>4;{level}m")),
        }
    }

    /// Whether a paste would arrive unmarked, as if typed: on a terminal
    /// that answers what it is asked and has not said, or shown, that it
    /// marks pastes. One that answers nothing is not a terminal a person
    /// pastes into — a program is typing.
    fn unmarked(&self) -> bool {
        self.answers && !self.marks
    }
}

/// What is known of this process's terminal.
fn terminal() -> std::sync::MutexGuard<'static, Terminal> {
    static TERMINAL: OnceLock<Mutex<Terminal>> = OnceLock::new();
    TERMINAL
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// Have the terminal tell apart the keys that send the same bytes — Enter
/// with Shift from Enter, above all — if it said it can: by kitty's
/// keyboard protocol, or by xterm's `modifyOtherKeys`. For the main screen
/// (kitty's protocol is set for each screen on its own), every time it is
/// drawn on: nothing is written once it is on, or to a terminal that has
/// neither. Undone by [`RawMode`] and by [`restore`], and for a command
/// that is handed the keyboard ([`keyboard`]).
pub fn extend_keys() {
    let sequence = terminal().extend();
    if let Some(sequence) = sequence {
        say(sequence);
    }
}

fn plain_keys() {
    let sequence = terminal().plain();
    if let Some(sequence) = sequence {
        say(&sequence);
    }
}

/// Wait, a moment at most, for the answers that are still on their way,
/// and drop them: so that they are nobody else's input.
fn settle() {
    if !terminal().waiting() {
        return;
    }
    // (Not from under a reader of the keyboard: there is none on the way
    // out, and one that is stuck is not waited for.)
    let input = INPUT.get_or_init(|| Mutex::new(Input::start()));
    if let Ok(mut input) = input.try_lock() {
        input.until(ANSWER_WAIT, || !terminal().waiting());
    }
}

/// Where the terminal has its cursor — the row of the window and the
/// column, from 0 — asked now and waited for up to `wait`: `None` from a
/// terminal that does not say. What is typed meanwhile is kept, in order,
/// for [`poll`].
pub fn cursor(wait: Duration) -> Option<(u16, u16)> {
    let asked = terminal().ask_cursor()?;
    say(CURSOR_QUERY);
    input().until(wait, || terminal().cursor(asked).is_some());
    terminal().cursor(asked)
}

// --- Keys. ---

/// How long a lone ESC waits for the rest of an escape sequence before it
/// counts as the Esc key.
const ESC_WAIT: Duration = Duration::from_millis(25);
/// How long a paste may stall before what has arrived of it is taken for
/// all of it: the mark that ends it was lost on the way.
const PASTE_STALL: Duration = Duration::from_secs(2);
/// How long the next read of a paste that came unmarked is waited for: the
/// rest of it follows at once.
const PASTE_GAP: Duration = Duration::from_millis(50);

/// What the front of the input buffer holds.
#[derive(Debug, PartialEq)]
enum Parsed {
    /// A key, and the bytes it took.
    Key(Key, usize),
    /// The mark that starts a paste, and the bytes it took.
    Paste(usize),
    /// An answer of the terminal's to a question, and the bytes it took.
    Reply(Reply, usize),
    /// Bytes that mean nothing to us (an unknown sequence), to drop.
    Skip(usize),
    /// The start of something; more bytes are needed.
    Incomplete,
}

/// Parse one key from the front of `buf` (not empty).
fn parse(buf: &[u8]) -> Parsed {
    let key = |k| Parsed::Key(k, 1);
    match buf[0] {
        b'\r' => key(Key::Enter),
        0x7f | 0x08 => key(Key::Backspace),
        0x1b => parse_escape(buf),
        b'\t' => key(Key::Tab),
        // Ctrl-A … Ctrl-Z, the line feed (Ctrl-J) among them.
        c @ 0x01..=0x1a => key(Key::Ctrl((c - 1 + b'a') as char)),
        0x00 | 0x1c..=0x1f => Parsed::Skip(1),
        c if c < 0x80 => key(Key::Char(c as char)),
        // UTF-8: a lead byte says how long the character is.
        lead => {
            let len = match lead {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return Parsed::Skip(1),
            };
            if buf.len() < len {
                return Parsed::Incomplete;
            }
            match std::str::from_utf8(&buf[..len]) {
                Ok(s) => Parsed::Key(Key::Char(s.chars().next().expect("one char")), len),
                Err(_) => Parsed::Skip(1),
            }
        }
    }
}

/// Parse an escape sequence (`buf[0]` is ESC).
fn parse_escape(buf: &[u8]) -> Parsed {
    match buf.get(1) {
        None => Parsed::Incomplete,
        // CSI: parameters, then a final byte in `@`..=`~`.
        Some(b'[') => {
            let Some(end) = buf[2..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
                return Parsed::Incomplete;
            };
            let (params, last) = (&buf[2..2 + end], buf[2 + end]);
            let len = end + 3;
            if (params, last) == (b"200", b'~') {
                return Parsed::Paste(len);
            }
            if let Some(reply) = reply(params, last) {
                return Parsed::Reply(reply, len);
            }
            match csi(params, last) {
                Some(key) => Parsed::Key(key, len),
                None => Parsed::Skip(len),
            }
        }
        // SS3: what some terminals send for arrows, Home and End.
        Some(b'O') => match buf.get(2) {
            None => Parsed::Incomplete,
            Some(b'A') => Parsed::Key(Key::Up, 3),
            Some(b'B') => Parsed::Key(Key::Down, 3),
            Some(b'C') => Parsed::Key(Key::Right, 3),
            Some(b'D') => Parsed::Key(Key::Left, 3),
            Some(b'H') => Parsed::Key(Key::Home, 3),
            Some(b'F') => Parsed::Key(Key::End, 3),
            Some(b'M') => Parsed::Key(Key::Enter, 3),
            // rxvt's Ctrl with an arrow.
            Some(b'c') => Parsed::Key(Key::WordRight, 3),
            Some(b'd') => Parsed::Key(Key::WordLeft, 3),
            Some(_) => Parsed::Skip(3),
        },
        // Esc pressed twice: the first is the key.
        Some(0x1b) => Parsed::Key(Key::Esc, 1),
        // Alt with a key: ESC, then the key.
        Some(b'\r' | b'\n') => Parsed::Key(Key::AltEnter, 2),
        Some(0x7f | 0x08) => Parsed::Key(Key::AltBackspace, 2),
        Some(&c @ 0x20..=0x7e) => Parsed::Key(Key::Alt(c as char), 2),
        // Alt with a control key means nothing here; with anything else
        // (a character outside ASCII) only the ESC is dropped.
        Some(0x00..=0x1f) => Parsed::Skip(2),
        Some(_) => Parsed::Skip(1),
    }
}

/// The key a CSI sequence stands for, from its parameters and final byte.
fn csi(params: &[u8], last: u8) -> Option<Key> {
    // Numbers between `;`. (Kitty's protocol may add to one, after a `:`,
    // what is not asked for here: the key as shifted, the kind of event.)
    let mut fields = params.split(|&b| b == b';').map(|field| {
        let number = field.split(|&b| b == b':').next().unwrap_or(b"");
        std::str::from_utf8(number).ok()?.parse::<u32>().ok()
    });
    let first = fields.next().flatten();
    let second = fields.next().flatten();
    let third = fields.next().flatten();
    // `1;5C`: the second number says which modifiers are held, as one more
    // than their sum — Shift 1, Alt 2, Ctrl 4, then Super 8, Hyper 16 and
    // Meta 32. (Above those, Caps Lock and Num Lock: not keys held.)
    let held = second.map_or(0, |m| m.saturating_sub(1)) & 0x3f;
    let (alt, ctrl) = (held & 2 != 0, held & 4 != 0);
    let word = alt || ctrl;
    Some(match last {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' if word => Key::WordRight,
        b'D' if word => Key::WordLeft,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'H' => Key::Home,
        b'F' => Key::End,
        b'Z' => Key::BackTab,
        b'~' => match first? {
            1 | 7 => Key::Home,
            4 | 8 => Key::End,
            // Delete; with Alt or Ctrl, the word ahead (as Alt-D).
            3 if word => Key::Alt('d'),
            3 => Key::Delete,
            // `27;<modifiers>;<key>~`: a key with its modifiers, as
            // xterm's modifyOtherKeys reports it.
            27 => return reported(third?, held),
            _ => return None,
        },
        // `<key>;<modifiers>u`: the same, as kitty's protocol reports it
        // ("CSI u").
        b'u' => return reported(first?, held),
        _ => return None,
    })
}

/// The key a terminal reported by its number, with the modifiers `held`
/// (Shift 1, Alt 2, Ctrl 4, others above): the key it is on a terminal
/// that reports nothing of the kind, so that a key means the same whether
/// or not the terminal was asked to tell it apart. The one exception is
/// the reason to ask: Enter with a modifier is [`Key::AltEnter`].
fn reported(code: u32, held: u32) -> Option<Key> {
    // With Super, Hyper or Meta it is somebody else's shortcut.
    if held & 0x38 != 0 {
        return None;
    }
    let (shift, alt, ctrl) = (held & 1 != 0, held & 2 != 0, held & 4 != 0);
    let word = alt || ctrl;
    // The keypad's keys are the keys they double (kitty's numbers).
    let code = match code {
        57399..=57408 => u32::from(b'0') + (code - 57399),
        57409 => u32::from(b'.'),
        57410 => u32::from(b'/'),
        57411 => u32::from(b'*'),
        57412 => u32::from(b'-'),
        57413 => u32::from(b'+'),
        57414 => 13,
        57415 => u32::from(b'='),
        57416 => u32::from(b','),
        57417 if word => return Some(Key::WordLeft),
        57417 => return Some(Key::Left),
        57418 if word => return Some(Key::WordRight),
        57418 => return Some(Key::Right),
        57419 => return Some(Key::Up),
        57420 => return Some(Key::Down),
        57423 => return Some(Key::Home),
        57424 => return Some(Key::End),
        57426 if word => return Some(Key::Alt('d')),
        57426 => return Some(Key::Delete),
        other => other,
    };
    Some(match code {
        13 if held != 0 => Key::AltEnter,
        13 => Key::Enter,
        9 if shift => Key::BackTab,
        9 => Key::Tab,
        27 => Key::Esc,
        8 | 127 if word => Key::AltBackspace,
        8 | 127 => Key::Backspace,
        _ => {
            // (The numbers kitty gives the keys that type nothing — F1,
            // Caps Lock, the media keys — are characters for private use.)
            let typed = |c: &char| !c.is_control() && !('\u{e000}'..='\u{f8ff}').contains(c);
            let c = char::from_u32(code).filter(typed)?;
            match (ctrl, alt) {
                // Ctrl with a key is the control character of old, which
                // for four of them is another key's.
                (true, false) => match c.to_ascii_lowercase() {
                    'h' | '?' => Key::Backspace,
                    'i' => Key::Tab,
                    'm' => Key::Enter,
                    '[' => Key::Esc,
                    c @ 'a'..='z' => Key::Ctrl(c),
                    _ => return None,
                },
                (true, true) => return None,
                (false, true) if shift && c.is_ascii() => Key::Alt(c.to_ascii_uppercase()),
                (false, true) if c.is_ascii() => Key::Alt(c),
                (false, true) => return None,
                (false, false) => Key::Char(c),
            }
        }
    })
}

/// Whether `chunk` — all that one read of the terminal returned — is
/// nothing but text: no key that is not a character, no escape sequence.
fn text_only(chunk: &[u8]) -> bool {
    let text = |b: &u8| (*b >= 0x20 && *b != 0x7f) || matches!(*b, b'\r' | b'\n' | b'\t');
    chunk.iter().all(text)
}

/// Whether `chunk`, one read of a terminal that does not mark what is
/// pasted, was pasted rather than typed: it is nothing but text, and in it
/// a line ends — a carriage return, which typed is Enter — with more
/// behind it. Nobody types the end of a line, Enter and the start of the
/// next between two reads of the keyboard; a paste arrives that way.
fn pasted_unmarked(chunk: &[u8]) -> bool {
    if !text_only(chunk) {
        return false;
    }
    let Some(text) = chunk.iter().position(|&b| b != b'\r') else {
        return false;
    };
    let end = chunk[text..].iter().position(|&b| b == b'\r');
    end.is_some_and(|end| text + end + 1 < chunk.len())
}

/// Where the mark that ends a paste starts in `buf`, if it is there.
fn paste_end(buf: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(at) = buf[from..].iter().position(|&b| b == 0x1b) {
        let at = from + at;
        if buf[at..].starts_with(PASTE_END) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// The keyboard: bytes from the reader thread, and what is being parsed.
struct Input {
    /// What each read of the terminal returned.
    bytes: Receiver<Vec<u8>>,
    buf: VecDeque<u8>,
    /// A paste under way: what of it has arrived, and when the last of
    /// that did.
    paste: Option<(Vec<u8>, Instant)>,
    /// What was read while an answer of the terminal's was waited for
    /// ([`Input::until`]): the next events, in order.
    ready: VecDeque<Event>,
    /// An answer of the terminal's ends the wait it arrives in.
    answering: bool,
    last_size: Option<(u16, u16)>,
    /// What is known of the terminal the bytes come from, and how to ask
    /// it more.
    told: fn() -> std::sync::MutexGuard<'static, Terminal>,
    ask: fn(&str),
}

impl Input {
    fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        // Lives as long as the process; ends when stdin does, which shows
        // up in `poll` as the channel closing.
        std::thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut chunk = vec![0u8; 16 * 1024];
            loop {
                match stdin.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => {
                        if tx.send(chunk[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        });
        Self::reading(rx, terminal, say)
    }

    fn reading(
        bytes: Receiver<Vec<u8>>,
        told: fn() -> std::sync::MutexGuard<'static, Terminal>,
        ask: fn(&str),
    ) -> Self {
        Self {
            bytes,
            buf: VecDeque::new(),
            paste: None,
            ready: VecDeque::new(),
            answering: false,
            last_size: size(),
            told,
            ask,
        }
    }

    /// Wait up to `wait` for what one read of the terminal returned.
    fn read(&mut self, wait: Duration) -> io::Result<Option<Vec<u8>>> {
        match self.bytes.recv_timeout(wait) {
            Ok(chunk) => Ok(Some(chunk)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the terminal's input ended",
            )),
        }
    }

    /// Wait up to `wait` for bytes; whether some arrived.
    fn fill(&mut self, wait: Duration) -> io::Result<bool> {
        let Some(chunk) = self.read(wait)? else {
            return Ok(false);
        };
        self.buf.extend(chunk);
        for chunk in self.bytes.try_iter() {
            self.buf.extend(chunk);
        }
        Ok(true)
    }

    /// Move what has arrived of the paste under way out of the buffer:
    /// the paste, once its end is there. Each byte is looked at once,
    /// however the paste is cut into reads.
    fn pasted(&mut self) -> Option<String> {
        let (mut text, since) = self.paste.take()?;
        let buf = self.buf.make_contiguous();
        if let Some(end) = paste_end(buf) {
            text.extend_from_slice(&buf[..end]);
            self.buf.drain(..end + PASTE_END.len());
            return Some(String::from_utf8_lossy(&text).into_owned());
        }
        // All of it but what may be the start of the mark.
        let keep = PASTE_END.len() - 1;
        let take = buf.len().saturating_sub(keep);
        let since = if take > 0 { Instant::now() } else { since };
        text.extend_from_slice(&buf[..take]);
        self.buf.drain(..take);
        if since.elapsed() >= PASTE_STALL {
            text.extend(self.buf.drain(..));
            return Some(String::from_utf8_lossy(&text).into_owned());
        }
        self.paste = Some((text, since));
        None
    }

    /// The paste that `text` is the first read of, on a terminal that does
    /// not mark it ([`pasted_unmarked`]): with the reads that follow at
    /// once, for as long as they are text.
    fn unmarked_paste(&mut self, mut text: Vec<u8>) -> String {
        while let Ok(more) = self.bytes.recv_timeout(PASTE_GAP) {
            if !text_only(&more) {
                self.buf.extend(more);
                break;
            }
            text.extend(more);
        }
        String::from_utf8_lossy(&text).into_owned()
    }

    fn poll(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        if let Some(event) = self.ready.pop_front() {
            return Ok(Some(event));
        }
        let now = size();
        if now != self.last_size {
            self.last_size = now;
            return Ok(Some(Event::Resize));
        }
        self.next(Instant::now() + timeout)
    }

    /// The next event off the terminal, waited for until `deadline`.
    fn next(&mut self, deadline: Instant) -> io::Result<Option<Event>> {
        loop {
            if self.paste.is_some() {
                if let Some(text) = self.pasted() {
                    return Ok(Some(Event::Paste(text)));
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if !self.fill(left)? {
                    return Ok(None);
                }
                continue;
            }
            if self.buf.is_empty() {
                let left = deadline.saturating_duration_since(Instant::now());
                let Some(chunk) = self.read(left)? else {
                    return Ok(None);
                };
                // One read, looked at whole before its keys are: a paste
                // the terminal did not mark is told by how it arrives.
                if (self.told)().unmarked() && pasted_unmarked(&chunk) {
                    let text = self.unmarked_paste(chunk);
                    return Ok(Some(Event::Paste(text)));
                }
                self.buf.extend(chunk);
            }
            match parse(self.buf.make_contiguous()) {
                Parsed::Key(key, n) => {
                    self.buf.drain(..n);
                    return Ok(Some(Event::Key(key)));
                }
                Parsed::Paste(n) => {
                    self.buf.drain(..n);
                    self.paste = Some((Vec::new(), Instant::now()));
                    // It marks what is pasted: seen.
                    (self.told)().marks = true;
                }
                Parsed::Reply(reply, n) => {
                    self.buf.drain(..n);
                    let more = (self.told)().hear(reply);
                    if let Some(more) = more {
                        (self.ask)(&more);
                    }
                    // What it said changes what it is asked for when the
                    // input line is drawn: have it drawn again.
                    if std::mem::take(&mut (self.told)().news) {
                        return Ok(Some(Event::Resize));
                    }
                    if self.answering {
                        return Ok(None);
                    }
                }
                Parsed::Skip(n) => {
                    self.buf.drain(..n);
                }
                // The rest of a sequence follows at once if it is one.
                Parsed::Incomplete => {
                    if !self.fill(ESC_WAIT)? {
                        let lone_esc = self.buf.len() == 1 && self.buf[0] == 0x1b;
                        self.buf.clear();
                        if lone_esc {
                            return Ok(Some(Event::Key(Key::Esc)));
                        }
                    }
                }
            }
        }
    }

    /// Read on until `done`, for `wait` at most, keeping what is typed
    /// meanwhile for [`poll`](Self::poll): for an answer of the terminal's
    /// that something waits for. Whether it came.
    fn until(&mut self, wait: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + wait;
        self.answering = true;
        while !done() && Instant::now() < deadline {
            match self.next(deadline) {
                Ok(Some(event)) => self.ready.push_back(event),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        self.answering = false;
        done()
    }
}

impl Input {
    /// [`poll`](Self::poll) without the parsing: whatever bytes are there.
    fn poll_raw(&mut self, timeout: Duration) -> io::Result<Option<Raw>> {
        let now = size();
        if now != self.last_size {
            self.last_size = now;
            return Ok(Some(Raw::Resize));
        }
        // A paste that was under way when the keyboard changed hands goes
        // with it, as the bytes it is.
        let mut bytes = self.paste.take().map(|(text, _)| text).unwrap_or_default();
        // Nothing here yet is waited for; with something here, only what
        // has arrived since goes with it.
        let nothing = bytes.is_empty() && self.buf.is_empty();
        let wait = if nothing { timeout } else { Duration::ZERO };
        if !self.fill(wait)? && nothing {
            return Ok(None);
        }
        bytes.extend(self.buf.drain(..));
        Ok(Some(Raw::Bytes(bytes)))
    }
}

static INPUT: OnceLock<Mutex<Input>> = OnceLock::new();

fn input() -> std::sync::MutexGuard<'static, Input> {
    INPUT
        .get_or_init(|| Mutex::new(Input::start()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// The next event, waiting up to `timeout` for one. Fails when the
/// terminal's input ends.
pub fn poll(timeout: Duration) -> io::Result<Option<Event>> {
    input().poll(timeout)
}

/// What the terminal sent, unparsed, waiting up to `timeout` for it: for
/// while the keyboard is handed to a running command, which gets the bytes
/// a terminal would have sent it (an arrow key's escape sequence whole,
/// Ctrl-C as `0x03`). Fails when the terminal's input ends.
pub fn poll_raw(timeout: Duration) -> io::Result<Option<Raw>> {
    input().poll_raw(timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key in `bytes`, parsed as if it had all arrived.
    fn keys(mut bytes: &[u8]) -> Vec<Key> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            match parse(bytes) {
                Parsed::Key(k, n) => {
                    out.push(k);
                    bytes = &bytes[n..];
                }
                Parsed::Skip(n) | Parsed::Paste(n) | Parsed::Reply(_, n) => bytes = &bytes[n..],
                Parsed::Incomplete => panic!("incomplete: {bytes:?}"),
            }
        }
        out
    }

    thread_local! {
        /// What the test's terminal is known for, and what it was asked:
        /// each test's own (a test is a thread).
        static TOLD: &'static Mutex<Terminal> = Box::leak(Box::new(Mutex::default()));
        static ASKED: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }

    fn told() -> std::sync::MutexGuard<'static, Terminal> {
        TOLD.with(|told| *told).lock().unwrap()
    }

    fn asked() -> String {
        ASKED.with(|asked| asked.borrow().clone())
    }

    /// An [`Input`] fed by the test, and the end to feed it from.
    fn fed() -> (Input, mpsc::Sender<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        let ask = |question: &str| ASKED.with(|asked| asked.borrow_mut().push_str(question));
        (Input::reading(rx, told, ask), tx)
    }

    /// Every event `chunks` amount to, read as they arrive.
    fn events(chunks: &[&[u8]]) -> Vec<Event> {
        let (mut input, tx) = fed();
        let mut out = Vec::new();
        for chunk in chunks {
            tx.send(chunk.to_vec()).unwrap();
            while let Some(event) = input.poll(Duration::ZERO).unwrap() {
                // (A test's window does not change size.)
                if event != Event::Resize {
                    out.push(event);
                }
            }
        }
        out
    }

    #[test]
    fn plain_and_control_keys() {
        assert_eq!(
            keys(b"aZ \r\x7f\x08"),
            [
                Key::Char('a'),
                Key::Char('Z'),
                Key::Char(' '),
                Key::Enter,
                Key::Backspace,
                Key::Backspace,
            ]
        );
        assert_eq!(
            keys(b"\x03\x04\x1a"),
            [Key::Ctrl('c'), Key::Ctrl('d'), Key::Ctrl('z')]
        );
        // The line feed is Ctrl-J, not Enter: in raw mode Enter is the
        // carriage return.
        assert_eq!(keys(b"\n\t"), [Key::Ctrl('j'), Key::Tab]);
        // Stray control bytes are dropped.
        assert_eq!(keys(b"\x00\x1fx"), [Key::Char('x')]);
    }

    #[test]
    fn utf8_characters() {
        assert_eq!(
            keys("é›💭".as_bytes()),
            [Key::Char('é'), Key::Char('›'), Key::Char('💭')]
        );
        // A character still arriving is waited for, not mangled.
        assert_eq!(parse(&"💭".as_bytes()[..2]), Parsed::Incomplete);
        // Invalid bytes are skipped one at a time.
        assert_eq!(keys(b"\xff\xc3(a"), [Key::Char('('), Key::Char('a')]);
    }

    #[test]
    fn escape_sequences() {
        assert_eq!(
            keys(b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F\x1b[3~\x1b[Z"),
            [
                Key::Up,
                Key::Down,
                Key::Right,
                Key::Left,
                Key::Home,
                Key::End,
                Key::Delete,
                Key::BackTab,
            ]
        );
        assert_eq!(
            keys(b"\x1b[1~\x1b[4~\x1b[7~\x1b[8~\x1bOA\x1bOH\x1bOF"),
            [
                Key::Home,
                Key::End,
                Key::Home,
                Key::End,
                Key::Up,
                Key::Home,
                Key::End
            ]
        );
        // Unknown sequences vanish whole.
        assert_eq!(
            keys(b"\x1b[15~\x1bOPx\x1b[5~y"),
            [Key::Char('x'), Key::Char('y')]
        );
        // Esc Esc is the key once, then whatever the second begins.
        assert_eq!(keys(b"\x1b\x1b[A"), [Key::Esc, Key::Up]);
    }

    #[test]
    fn keys_with_alt_ctrl_and_shift() {
        // Alt is ESC before the key.
        assert_eq!(
            keys(b"\x1bb\x1bf\x1bd\x1b\r\x1b\x7f"),
            [
                Key::Alt('b'),
                Key::Alt('f'),
                Key::Alt('d'),
                Key::AltEnter,
                Key::AltBackspace,
            ]
        );
        // Ctrl or Alt with an arrow is a word; Shift alone is the arrow.
        assert_eq!(
            keys(b"\x1b[1;5C\x1b[1;5D\x1b[1;3C\x1b[1;3D\x1b[1;2C\x1bOc\x1bOd"),
            [
                Key::WordRight,
                Key::WordLeft,
                Key::WordRight,
                Key::WordLeft,
                Key::Right,
                Key::WordRight,
                Key::WordLeft,
            ]
        );
        assert_eq!(keys(b"\x1b[3;5~\x1b[3;3~"), [Key::Alt('d'), Key::Alt('d')]);
        // Enter with a modifier, where the terminal tells: both ways of
        // saying so.
        assert_eq!(
            keys(b"\x1b[13;2u\x1b[13;5u\x1b[27;2;13~\x1b[27;5;13~\x1b[13u"),
            [
                Key::AltEnter,
                Key::AltEnter,
                Key::AltEnter,
                Key::AltEnter,
                Key::Enter,
            ]
        );
        // With Super held it is somebody else's shortcut.
        assert_eq!(keys(b"\x1b[13;9u\x1b[97;9u\x1b[27;9;13~"), []);
    }

    /// Every key the interface understands, as a terminal reports it once
    /// asked to tell keys apart by kitty's protocol: the key it was.
    #[test]
    fn keys_reported_by_kitty_s_protocol() {
        let cases: &[(&[u8], Key)] = &[
            (b"\x1b[27u", Key::Esc),
            (b"\x1b[99;5u", Key::Ctrl('c')),
            (b"\x1b[100;5u", Key::Ctrl('d')),
            (b"\x1b[108;5u", Key::Ctrl('l')),
            (b"\x1b[114;5u", Key::Ctrl('r')),
            (b"\x1b[116;5u", Key::Ctrl('t')),
            (b"\x1b[122;5u", Key::Ctrl('z')),
            (b"\x1b[97;5u", Key::Ctrl('a')),
            (b"\x1b[101;5u", Key::Ctrl('e')),
            (b"\x1b[107;5u", Key::Ctrl('k')),
            (b"\x1b[117;5u", Key::Ctrl('u')),
            (b"\x1b[119;5u", Key::Ctrl('w')),
            // The line feed, the tab, the carriage return, the backspace
            // and the escape are Ctrl with a letter too.
            (b"\x1b[106;5u", Key::Ctrl('j')),
            (b"\x1b[105;5u", Key::Tab),
            (b"\x1b[109;5u", Key::Enter),
            (b"\x1b[104;5u", Key::Backspace),
            (b"\x1b[91;5u", Key::Esc),
            (b"\x1b[98;3u", Key::Alt('b')),
            (b"\x1b[102;3u", Key::Alt('f')),
            (b"\x1b[100;3u", Key::Alt('d')),
            (b"\x1b[98;4u", Key::Alt('B')),
            (b"\x1b[13u", Key::Enter),
            (b"\x1b[13;2u", Key::AltEnter),
            (b"\x1b[13;3u", Key::AltEnter),
            (b"\x1b[13;5u", Key::AltEnter),
            (b"\x1b[9u", Key::Tab),
            (b"\x1b[9;2u", Key::BackTab),
            (b"\x1b[127u", Key::Backspace),
            (b"\x1b[127;3u", Key::AltBackspace),
            (b"\x1b[127;5u", Key::AltBackspace),
            // The arrows and their kin keep the sequences they had, with
            // the modifiers in them.
            (b"\x1b[A", Key::Up),
            (b"\x1b[1;5D", Key::WordLeft),
            (b"\x1b[1;3C", Key::WordRight),
            (b"\x1b[1;2C", Key::Right),
            (b"\x1b[H", Key::Home),
            (b"\x1b[F", Key::End),
            (b"\x1b[3~", Key::Delete),
            (b"\x1b[3;5~", Key::Alt('d')),
            // The keypad: Enter, a digit with Ctrl held (alone it is the
            // text it types), an arrow.
            (b"\x1b[57414u", Key::Enter),
            (b"\x1b[57414;2u", Key::AltEnter),
            (b"\x1b[57417u", Key::Left),
            (b"\x1b[57423u", Key::Home),
            // Num Lock and Caps Lock are not keys held: Enter on the
            // keypad with Num Lock on, Shift-Enter with it, an arrow.
            (b"\x1b[57414;129u", Key::Enter),
            (b"\x1b[13;130u", Key::AltEnter),
            (b"\x1b[1;129A", Key::Up),
            (b"\x1b[99;69u", Key::Ctrl('c')),
            // What follows a `:` is more than was asked for.
            (b"\x1b[13:13;2:1u", Key::AltEnter),
        ];
        for (bytes, key) in cases {
            assert_eq!(keys(bytes), [*key], "{:?}", String::from_utf8_lossy(bytes));
        }
        // Text is still text, and a key nothing is bound to is no key.
        assert_eq!(
            keys("a\u{e9}".as_bytes()),
            [Key::Char('a'), Key::Char('\u{e9}')]
        );
        assert_eq!(keys(b"\x1b[32;5u\x1b[57358u\x1b[97;7u"), []);
    }

    /// The same for xterm's `modifyOtherKeys`: at the level atelier sets
    /// only what had no sequence of its own gets one, and at the level
    /// above (a user's own setting) every key with a modifier does.
    #[test]
    fn keys_reported_by_modify_other_keys() {
        let cases: &[(&[u8], Key)] = &[
            (b"\x1b[27;2;13~", Key::AltEnter),
            (b"\x1b[27;5;13~", Key::AltEnter),
            (b"\x1b[27;3;13~", Key::AltEnter),
            (b"\x1b[27;5;9~", Key::Tab),
            (b"\x1b[27;2;9~", Key::BackTab),
            (b"\x1b[27;5;127~", Key::AltBackspace),
            (b"\x1b[27;5;99~", Key::Ctrl('c')),
            (b"\x1b[27;5;100~", Key::Ctrl('d')),
            (b"\x1b[27;5;122~", Key::Ctrl('z')),
            (b"\x1b[27;5;106~", Key::Ctrl('j')),
            (b"\x1b[27;3;98~", Key::Alt('b')),
            (b"\x1b[27;2;65~", Key::Char('A')),
            // What it leaves alone at the level atelier sets.
            (b"\x03", Key::Ctrl('c')),
            (b"\x1b", Key::Esc),
            (b"\x1bb", Key::Alt('b')),
            (b"\x1b[Z", Key::BackTab),
            (b"\x1b[1;5C", Key::WordRight),
        ];
        for (bytes, key) in cases {
            let got = match *bytes {
                b"\x1b" => vec![Key::Esc],
                bytes => keys(bytes),
            };
            assert_eq!(got, [*key], "{:?}", String::from_utf8_lossy(bytes));
        }
    }

    #[test]
    fn the_terminal_s_answers_are_not_keys() {
        assert_eq!(reply(b"24;13", b'R'), Some(Reply::Cursor(24, 13)));
        assert_eq!(reply(b"?1;2", b'c'), Some(Reply::Device { console: false }));
        assert_eq!(reply(b"?6", b'c'), Some(Reply::Device { console: true }));
        assert_eq!(reply(b"?0", b'u'), Some(Reply::Keys));
        assert_eq!(reply(b">4;0", b'm'), Some(Reply::OtherKeys(0)));
        assert_eq!(reply(b">4;2", b'm'), Some(Reply::OtherKeys(2)));
        assert_eq!(reply(b">4", b'm'), Some(Reply::OtherKeys(0)));
        assert_eq!(reply(b"?2004;2$", b'y'), Some(Reply::PasteMarks(true)));
        assert_eq!(reply(b"?2004;0$", b'y'), Some(Reply::PasteMarks(false)));
        assert_eq!(reply(b"1;5", b'C'), None);
        assert_eq!(reply(b"13;2", b'u'), None);
        // Between keys, they are taken out and the keys are all there.
        assert_eq!(
            events(&[b"a\x1b[?1;2c\x1b[?0ub\x1b[?2004;2$y\x1b[>4;0m\x1b[3;4Rc"]),
            [
                Event::Key(Key::Char('a')),
                Event::Key(Key::Char('b')),
                Event::Key(Key::Char('c')),
            ]
        );
        let known = told();
        assert!(known.answers && known.keys && known.marks);
        assert_eq!(known.other_keys, Some(0));
        // It was asked the rest when it said what it is.
        assert_eq!(asked(), "\x1b[?2004$p\x1b[?4m\x1b[0m\x1b[c");
    }

    /// A terminal is asked more only once it has answered, and only what
    /// it would not misread; what it is asked to do is undone the way it
    /// was done.
    #[test]
    fn what_a_terminal_is_asked() {
        // One that has kitty's protocol.
        let mut kitty = Terminal::default();
        assert_eq!(kitty.introduce().as_deref(), Some("\x1b[?u\x1b[c"));
        assert_eq!(kitty.introduce(), None);
        assert!(kitty.waiting());
        assert_eq!(kitty.extend(), None);
        assert_eq!(kitty.hear(Reply::Keys), None);
        let more = kitty.hear(Reply::Device { console: false });
        assert_eq!(more.as_deref(), Some("\x1b[?2004$p\x1b[c"));
        assert_eq!(kitty.hear(Reply::PasteMarks(true)), None);
        assert_eq!(kitty.hear(Reply::Device { console: false }), None);
        assert!(!kitty.waiting() && !kitty.unmarked());
        assert_eq!(kitty.extend(), Some("\x1b[>1u"));
        assert_eq!(kitty.extend(), None);
        assert_eq!(kitty.plain().as_deref(), Some("\x1b[<u"));
        assert_eq!(kitty.plain(), None);
        // xterm: asked how it reports modified keys, set to report them,
        // and put back to what it said.
        let mut xterm = Terminal::default();
        xterm.introduce();
        let more = xterm.hear(Reply::Device { console: false });
        assert_eq!(more.as_deref(), Some("\x1b[?2004$p\x1b[?4m\x1b[0m\x1b[c"));
        xterm.hear(Reply::OtherKeys(0));
        assert_eq!(xterm.extend(), Some("\x1b[>4;1m"));
        assert_eq!(xterm.plain().as_deref(), Some("\x1b[>4;0m"));
        // (Set by its user already, it is left as it is.)
        xterm.hear(Reply::OtherKeys(2));
        assert_eq!(xterm.extend(), None);
        assert_eq!(xterm.plain(), None);
        // The Linux console is asked nothing more: it has neither, and a
        // paste into it comes unmarked.
        let mut console = Terminal::default();
        console.introduce();
        assert_eq!(console.hear(Reply::Device { console: true }), None);
        assert!(!console.waiting() && console.unmarked());
        assert_eq!(console.extend(), None);
        // One that answers nothing is asked nothing more either, and is
        // not asked where its cursor is.
        let mut mute = Terminal::default();
        mute.introduce();
        assert!(!mute.unmarked());
        assert_eq!(mute.extend(), None);
        assert_eq!(mute.ask_cursor(), None);
        assert_eq!(mute.plain(), None);
    }

    #[test]
    fn where_the_cursor_is() {
        let mut t = Terminal::default();
        t.hear(Reply::Device { console: true });
        let first = t.ask_cursor().unwrap();
        let second = t.ask_cursor().unwrap();
        assert!(t.waiting());
        assert_eq!(t.cursor(first), None);
        // Answers come in the order of the questions, from 1.
        t.hear(Reply::Cursor(5, 1));
        assert_eq!(t.cursor(first), Some((4, 0)));
        assert_eq!(t.cursor(second), None);
        t.hear(Reply::Cursor(7, 12));
        assert_eq!(t.cursor(second), Some((6, 11)));
        assert!(!t.waiting());
        // One nobody asked for is nobody's.
        t.hear(Reply::Cursor(1, 1));
        assert_eq!(t.cursors.len(), 2);
    }

    #[test]
    fn what_is_typed_while_an_answer_is_waited_for_is_kept() {
        let (mut input, tx) = fed();
        told().hear(Reply::Device { console: false });
        let asked = told().ask_cursor().unwrap();
        tx.send(b"ab".to_vec()).unwrap();
        tx.send(b"\x1b[9;4Rc".to_vec()).unwrap();
        let came = input.until(Duration::from_secs(5), || told().cursor(asked).is_some());
        assert!(came);
        assert_eq!(told().cursor(asked), Some((8, 3)));
        let mut got = Vec::new();
        while let Some(event) = input.poll(Duration::ZERO).unwrap() {
            if event != Event::Resize {
                got.push(event);
            }
        }
        let keys = ['a', 'b', 'c'].map(|c| Event::Key(Key::Char(c)));
        assert_eq!(got, keys);
        // An answer that does not come is waited for no longer than said.
        let asked = told().ask_cursor().unwrap();
        let started = Instant::now();
        assert!(!input.until(Duration::from_millis(40), || told().cursor(asked).is_some()));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// On a terminal that does not mark what is pasted, text that arrives
    /// in one read with a line's end inside it is a paste: nothing in it
    /// is entered.
    #[test]
    fn a_paste_that_comes_unmarked_is_told_by_how_it_arrives() {
        assert!(pasted_unmarked(b"one\rtwo"));
        assert!(pasted_unmarked(b"one\rtwo\rthree\r"));
        assert!(pasted_unmarked("d\u{e9}j\u{e0}\r\tvu".as_bytes()));
        assert!(pasted_unmarked(b"one\r\r"));
        // A line and Enter: typed, or a script's — and so are Enter alone,
        // Enter and what was typed next, text with no line end.
        assert!(!pasted_unmarked(b"one\r"));
        assert!(!pasted_unmarked(b"\r"));
        assert!(!pasted_unmarked(b"\r\r"));
        assert!(!pasted_unmarked(b"\rone"));
        assert!(!pasted_unmarked(b"one two"));
        // Keys among it: not text.
        assert!(!pasted_unmarked(b"one\r\x1b[Atwo"));
        assert!(!pasted_unmarked(b"one\r\x7ftwo"));
        assert!(!pasted_unmarked(b"one\r\x03two"));

        // A terminal that answers and has not said it marks pastes.
        told().hear(Reply::Device { console: true });
        assert_eq!(
            events(&[b"x", b"one\rtwo\rthree", b"y\r"]),
            [
                Event::Key(Key::Char('x')),
                Event::Paste("one\rtwo\rthree".into()),
                Event::Key(Key::Char('y')),
                Event::Key(Key::Enter),
            ]
        );
        // The reads that follow at once are the rest of it, a line's end
        // at the end of one included.
        let (mut input, tx) = fed();
        for read in [&b"one\rtwo\r"[..], b"three\r", b"four"] {
            tx.send(read.to_vec()).unwrap();
        }
        let got = input.poll(Duration::from_secs(5)).unwrap();
        assert_eq!(got, Some(Event::Paste("one\rtwo\rthree\rfour".into())));
        // Once the terminal has marked a paste, it is one that does:
        // lines that arrive together are typed, by a program if not by a
        // person.
        assert_eq!(
            events(&[b"\x1b[200~p\x1b[201~", b"one\rtwo"]).len(),
            1 + "one\rtwo".len()
        );
    }

    /// A terminal that answers nothing has no person pasting into it: the
    /// lines a program types into it are entered, however they arrive.
    #[test]
    fn lines_typed_by_a_program_are_entered() {
        let got = events(&[b"one\rtwo\r"]);
        assert_eq!(
            got.iter().filter(|e| **e == Event::Key(Key::Enter)).count(),
            2
        );
        // And so on one that said it marks its pastes.
        told().hear(Reply::Device { console: false });
        told().hear(Reply::PasteMarks(true));
        let got = events(&[b"one\rtwo\r"]);
        assert_eq!(
            got.iter().filter(|e| **e == Event::Key(Key::Enter)).count(),
            2
        );
    }

    #[test]
    fn partial_sequences_wait_for_more() {
        for partial in [&b"\x1b"[..], b"\x1b[", b"\x1b[1;", b"\x1bO", b"\x1b[20"] {
            assert_eq!(parse(partial), Parsed::Incomplete, "{partial:?}");
        }
    }

    #[test]
    fn a_paste_is_one_event_whatever_it_holds() {
        // Keys before and after; what is between the marks is text, its
        // carriage returns, control bytes and escape sequences included.
        assert_eq!(
            events(&[b"a\x1b[200~one\rtwo\x03\x1b[Aq\x1b[201~b\r"]),
            [
                Event::Key(Key::Char('a')),
                Event::Paste("one\rtwo\x03\x1b[Aq".into()),
                Event::Key(Key::Char('b')),
                Event::Key(Key::Enter),
            ]
        );
        // Cut anywhere between reads — inside a character, inside the mark
        // that ends it — it is the same paste.
        let whole: &[u8] = "\x1b[200~日本語 text\x1b[201~".as_bytes();
        for cut in 1..whole.len() {
            let (head, tail) = whole.split_at(cut);
            // (Cut inside the mark that starts it, the start would have to
            // wait for the rest, which this feeds at once.)
            let (mut input, tx) = fed();
            tx.send(head.to_vec()).unwrap();
            tx.send(tail.to_vec()).unwrap();
            let mut got = Vec::new();
            while let Some(event) = input.poll(Duration::from_millis(50)).unwrap() {
                if event != Event::Resize {
                    got.push(event);
                }
            }
            assert_eq!(got, [Event::Paste("日本語 text".into())], "cut at {cut}");
        }
        // An empty paste is one too.
        assert_eq!(
            events(&[b"\x1b[200~\x1b[201~"]),
            [Event::Paste(String::new())]
        );
    }

    #[test]
    fn a_large_paste_arrives_whole_and_quickly() {
        let line = "the quick brown fox jumps over the lazy dog\r";
        let body = line.repeat(50_000);
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(body.as_bytes());
        bytes.extend_from_slice(PASTE_END);
        let chunks: Vec<&[u8]> = bytes.chunks(4096).collect();
        let started = Instant::now();
        let got = events(&chunks);
        assert_eq!(got.len(), 1);
        assert!(matches!(&got[0], Event::Paste(text) if *text == body));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_paste_under_way_goes_with_the_keyboard() {
        let (mut input, tx) = fed();
        tx.send(b"\x1b[200~half".to_vec()).unwrap();
        assert_eq!(input.poll(Duration::ZERO).unwrap(), None);
        tx.send(b" and half".to_vec()).unwrap();
        let raw = input.poll_raw(Duration::ZERO).unwrap();
        assert_eq!(raw, Some(Raw::Bytes(b"half and half".to_vec())));
    }

    #[test]
    fn cursor_sequences() {
        assert_eq!(move_up(0), "");
        assert_eq!(move_up(2), "\x1b[2A");
        assert_eq!(move_to_column(0), "\x1b[1G");
        assert_eq!(move_to(0, 3), "\x1b[4;1H");
    }

    #[test]
    fn structure_sizes_match_the_kernel() {
        #[cfg(not(target_os = "macos"))]
        assert_eq!(std::mem::size_of::<Termios>(), 36);
        #[cfg(target_os = "macos")]
        assert_eq!(std::mem::size_of::<Termios>(), 72);
        assert_eq!(std::mem::size_of::<WinSize>(), 8);
    }
}
