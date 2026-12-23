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
    /// The window changed size.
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

/// Whether the terminal wraps again the lines that are on its screen when
/// its window gets narrower, as most do. Not xterm, the Linux console or
/// GNU screen, which cut them off at the new edge: told by what they put
/// in the environment (tmux, which does wrap again, runs inside any of
/// them). A terminal reached over a connection that does not carry these
/// variables is taken for one that does.
pub fn rewraps() -> bool {
    static REWRAPS: OnceLock<bool> = OnceLock::new();
    *REWRAPS.get_or_init(|| {
        let var = |key: &str| std::env::var(key).unwrap_or_default();
        if !var("TMUX").is_empty() {
            return true;
        }
        let term = var("TERM");
        !(std::env::var_os("XTERM_VERSION").is_some()
            || term == "linux"
            || term.starts_with("screen"))
    })
}

/// Raw mode: keys arrive as typed — unbuffered, unechoed, Ctrl-C included —
/// and output is written as is (so a newline is `\r\n`); what is pasted
/// arrives marked as such. Dropping it restores the modes the terminal
/// had, and its pastes are plain input again.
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
        Ok(Self { saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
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
        paste_marks(false);
        let _ = ioctl(STDIN, os::SET_MODES, &mut saved);
    }
}

/// Ask the terminal to mark what is pasted (`on`), or to send it as plain
/// input again. Raw mode turns the marks on and off by itself; this is for
/// while the keyboard is handed to a running command, which gets its input
/// as a terminal would have sent it — and turns the marks on itself, on a
/// terminal it writes to, if it wants them.
pub fn paste_marks(on: bool) {
    use std::io::Write;
    let mut out = io::stdout();
    let _ = out.write_all(if on { PASTE_ON } else { PASTE_OFF }.as_bytes());
    let _ = out.flush();
}

// --- Keys. ---

/// How long a lone ESC waits for the rest of an escape sequence before it
/// counts as the Esc key.
const ESC_WAIT: Duration = Duration::from_millis(25);
/// How often a blocking [`read`] looks at the window size.
const RESIZE_CHECK: Duration = Duration::from_millis(200);
/// How long a paste may stall before what has arrived of it is taken for
/// all of it: the mark that ends it was lost on the way.
const PASTE_STALL: Duration = Duration::from_secs(2);

/// What the front of the input buffer holds.
#[derive(Debug, PartialEq)]
enum Parsed {
    /// A key, and the bytes it took.
    Key(Key, usize),
    /// The mark that starts a paste, and the bytes it took.
    Paste(usize),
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
    // `1;5C`: the second parameter says which modifiers are held, as one
    // more than their sum (Shift 1, Alt 2, Ctrl 4).
    let mut fields = params.split(|&b| b == b';');
    let first = fields.next().unwrap_or(b"");
    let number =
        |field: Option<&[u8]>| -> Option<u32> { std::str::from_utf8(field?).ok()?.parse().ok() };
    let second = number(fields.next());
    let third = number(fields.next());
    let held = second.map_or(0, |m| m.saturating_sub(1));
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
        b'~' => match first {
            b"1" | b"7" => Key::Home,
            b"4" | b"8" => Key::End,
            // Delete; with Alt or Ctrl, the word ahead (as Alt-D).
            b"3" if word => Key::Alt('d'),
            b"3" => Key::Delete,
            // `27;<modifiers>;13~`: Enter with a modifier, as xterm's
            // modifyOtherKeys reports it.
            b"27" if third == Some(13) && held != 0 => Key::AltEnter,
            _ => return None,
        },
        // `13;<modifiers>u`: the same, as the terminals that report keys
        // this way do (kitty's protocol, "CSI u").
        b'u' if first == b"13" && held != 0 => Key::AltEnter,
        b'u' if first == b"13" => Key::Enter,
        b'u' if first == b"9" && held & 1 != 0 => Key::BackTab,
        b'u' if first == b"9" => Key::Tab,
        b'u' if first == b"127" && word => Key::AltBackspace,
        b'u' if first == b"127" => Key::Backspace,
        b'u' if first == b"27" => Key::Esc,
        _ => return None,
    })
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
    bytes: Receiver<Vec<u8>>,
    buf: VecDeque<u8>,
    /// A paste under way: what of it has arrived, and when the last of
    /// that did.
    paste: Option<(Vec<u8>, Instant)>,
    last_size: Option<(u16, u16)>,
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
        Self {
            bytes: rx,
            buf: VecDeque::new(),
            paste: None,
            last_size: size(),
        }
    }

    /// Wait up to `wait` for bytes; whether some arrived.
    fn fill(&mut self, wait: Duration) -> io::Result<bool> {
        match self.bytes.recv_timeout(wait) {
            Ok(chunk) => {
                self.buf.extend(chunk);
                for chunk in self.bytes.try_iter() {
                    self.buf.extend(chunk);
                }
                Ok(true)
            }
            Err(RecvTimeoutError::Timeout) => Ok(false),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the terminal's input ended",
            )),
        }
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

    fn poll(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        let now = size();
        if now != self.last_size {
            self.last_size = now;
            return Ok(Some(Event::Resize));
        }
        let deadline = Instant::now() + timeout;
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
                if !self.fill(left)? {
                    return Ok(None);
                }
            }
            match parse(self.buf.make_contiguous()) {
                Parsed::Key(key, n) => {
                    self.buf.drain(..n);
                    return Ok(Some(Event::Key(key)));
                }
                Parsed::Paste(n) => {
                    self.buf.drain(..n);
                    self.paste = Some((Vec::new(), Instant::now()));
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

fn input() -> std::sync::MutexGuard<'static, Input> {
    static INPUT: OnceLock<Mutex<Input>> = OnceLock::new();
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

/// The next event, however long it takes.
pub fn read() -> io::Result<Event> {
    loop {
        if let Some(ev) = poll(RESIZE_CHECK)? {
            return Ok(ev);
        }
    }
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
                Parsed::Skip(n) | Parsed::Paste(n) => bytes = &bytes[n..],
                Parsed::Incomplete => panic!("incomplete: {bytes:?}"),
            }
        }
        out
    }

    /// An [`Input`] fed by the test, and the end to feed it from.
    fn fed() -> (Input, mpsc::Sender<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        let input = Input {
            bytes: rx,
            buf: VecDeque::new(),
            paste: None,
            last_size: size(),
        };
        (input, tx)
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
        // A modified key that is not Enter is not taken for it.
        assert_eq!(keys(b"\x1b[27;5;9~\x1b[97;5u"), []);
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
