//! A program inside GNU screen: a real terminal, and not one of atelier's
//! own making, to run the interface in.
//!
//! Included with `#[path = "support/screen.rs"] mod screen;` beside
//! `support/pty.rs`, by the tests that are about what the terminal
//! interface draws (`tests/input.rs`). The emulator of `pty.rs` is what
//! atelier's tests read the interface on, and it was written by who wrote
//! the interface: it shows what its author thought a terminal does. GNU
//! screen is somebody else's idea of one, thirty years older — it keeps a
//! screen and a scrollback, wraps and wraps again, answers when asked
//! where its cursor is, and can be typed into, read and resized from
//! outside:
//!
//! - typed into with `screen -X stuff`, which arrives as one read of the
//!   terminal (as does what screen pastes: it marks nothing);
//! - read with `screen -X hardcopy`, the window alone or with everything
//!   above it. Screen does what it is told in the order it is told, and
//!   answers nothing: a second hardcopy is asked for after each, and the
//!   first is read once the second is there. (`screen -Q`, which does
//!   answer, at times never does: nothing here waits on it. So where the
//!   cursor is cannot be read: the tests look at what is drawn.)
//! - resized by resizing the terminal screen itself is attached to: a
//!   pseudo-terminal of this test's ([`pty::Term`]), whose own picture of
//!   what screen draws is not looked at.
//!
//! What a test must know of it:
//!
//! - **A hardcopy keeps one byte of each character**, the low one of its
//!   number: plain ASCII is itself, and atelier's prompt `›` (U+203A)
//!   reads `:`. So tests type ASCII and look for [`PROMPT`].
//! - **Screen does not mark what is pasted** (before its version 5), nor
//!   tell Shift-Enter from Enter; it passes on what the outer terminal
//!   sends.
//! - Everything of a session is in the directory it is given — screen's
//!   socket (`SCREENDIR`), the hardcopies — and nothing of it is left
//!   running: dropped, the session is told to quit, and then its two
//!   processes are killed by their pids if they are still there.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::pty::{Kind, Reflow, Term};
use crate::sessions::alive;

/// How long a test waits for something that should happen at once.
const PATIENCE: Duration = Duration::from_secs(60);

/// How atelier's prompt reads in a hardcopy (see the module docs).
pub const PROMPT: &str = ": ";

/// Whether GNU screen is installed. A test that needs it says that it was
/// skipped, and passes, where it is not.
pub fn available() -> bool {
    let version = Command::new("screen")
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    version.is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("Screen version"))
}

/// A program in a window of a screen session of its own.
pub struct Session {
    name: String,
    /// Where its socket and its hardcopies are.
    dir: PathBuf,
    /// Screen as attached to this test's terminal: the process that draws
    /// the window on it.
    front: Term,
    /// The process that has the window and the program: screen's other
    /// half, which is nobody's child.
    back: u32,
    shots: usize,
}

impl Session {
    /// Start `program` in a window of `cols` by `rows`. Its arguments, its
    /// directory and its environment are `program`'s; `dir`, which exists
    /// and is this session's alone, gets screen's socket and files.
    pub fn start(program: &Command, dir: &Path, cols: u16, rows: u16) -> Session {
        use std::os::unix::fs::PermissionsExt;
        // (Screen refuses a socket directory others can enter.)
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        // (Short: the socket's path has a hundred bytes or so to fit in.)
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let name = format!("a{}", STARTED.fetch_add(1, Ordering::Relaxed));
        let mut cmd = Command::new("screen");
        // No configuration of the user's, UTF-8, a scrollback to read.
        cmd.args(["-U", "-c", "/dev/null", "-h", "2000", "-S", &name]);
        cmd.arg(program.get_program()).args(program.get_args());
        for (key, value) in program.get_envs() {
            match value {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            };
        }
        if let Some(cwd) = program.get_current_dir() {
            cmd.current_dir(cwd);
        }
        // The terminal screen is on: an xterm as far as it knows, and one
        // that says nothing as far as it asks.
        cmd.env("SCREENDIR", dir).env("TERM", "xterm");
        cmd.env_remove("STY").env_remove("WINDOW");
        let front = Term::spawn_on(cmd, cols, rows, Kind::of(Reflow::Wraps).mute());
        // Its socket is `<pid>.<name>`, the pid being the other half's.
        let mut back = None;
        let deadline = Instant::now() + PATIENCE;
        while back.is_none() {
            assert!(Instant::now() < deadline, "screen did not start");
            thread::sleep(Duration::from_millis(20));
            let entries = std::fs::read_dir(dir).unwrap().flatten();
            back = entries
                .filter_map(|entry| entry.file_name().into_string().ok())
                .find_map(|file| file.strip_suffix(&format!(".{name}"))?.parse::<u32>().ok());
        }
        let mut session = Session {
            name,
            dir: dir.to_path_buf(),
            front,
            back: back.unwrap(),
            shots: 0,
        };
        // The window is there once it can be read.
        session.rows();
        session
    }

    /// `screen <how> <args>` to this session's window: what it printed.
    fn screen(&self, how: &str, args: &[&str]) -> Option<String> {
        let out = Command::new("screen")
            .env("SCREENDIR", &self.dir)
            .args(["-S", &self.name, "-p", "0", how])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .expect("run screen");
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Whether the session is gone: its program ended, and screen with it.
    pub fn gone(&self) -> bool {
        !alive(self.back)
    }

    /// Type `text`, all of it in one go.
    pub fn type_text(&self, text: &str) {
        // (To `stuff`, a backslash, a caret and a dollar start something.)
        let mut plain = String::new();
        for c in text.chars() {
            if matches!(c, '\\' | '^' | '$') {
                plain.push('\\');
            }
            plain.push(c);
        }
        self.keys(&plain);
    }

    /// Press keys, written as `stuff` reads them: `^M` is Enter, `^C`
    /// Ctrl-C, `^[` the escape that starts an arrow key's sequence.
    pub fn keys(&self, keys: &str) {
        self.screen("-X", &["stuff", keys]).expect("type");
    }

    /// Type a line and Enter.
    pub fn line(&self, text: &str) {
        self.type_text(text);
        self.keys("^M");
    }

    /// Paste `text` the way screen does, from its own buffer: as if typed,
    /// its newlines as carriage returns.
    pub fn paste(&mut self, text: &str) {
        self.shots += 1;
        let file = self.dir.join(format!("paste-{}", self.shots));
        std::fs::write(&file, text).unwrap();
        let file = file.to_str().unwrap();
        self.screen("-X", &["readbuf", file]).expect("readbuf");
        self.screen("-X", &["paste", "."]).expect("paste");
        // (Read by now: what is asked next is done after it.)
        self.rows();
        let _ = std::fs::remove_file(file);
    }

    fn hardcopy(&mut self, above: bool) -> Vec<String> {
        self.shots += 1;
        let file = self.dir.join(format!("shot-{}", self.shots));
        let after = self.dir.join(format!("after-{}", self.shots));
        let (path, then) = (file.to_str().unwrap(), after.to_str().unwrap());
        let args: &[&str] = match above {
            true => &["hardcopy", "-h", path],
            false => &["hardcopy", path],
        };
        // (A session that is starting is not there yet for `-X`.)
        let deadline = Instant::now() + PATIENCE;
        while self.screen("-X", args).is_none() {
            assert!(Instant::now() < deadline, "screen takes no command");
            thread::sleep(Duration::from_millis(20));
        }
        // The first is written, whole, by the time the second is begun.
        self.screen("-X", &["hardcopy", then]).expect("hardcopy");
        while !after.exists() {
            assert!(Instant::now() < deadline, "screen wrote no hardcopy");
            thread::sleep(Duration::from_millis(5));
        }
        let bytes = std::fs::read(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&after);
        // One byte a character (see the module docs).
        let text: String = bytes.iter().map(|&b| b as char).collect();
        let mut rows: Vec<String> = text.lines().map(|row| row.trim_end().to_string()).collect();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }

    /// The rows of the window, top to bottom, without what trails them.
    pub fn rows(&mut self) -> Vec<String> {
        self.hardcopy(false)
    }

    /// Everything screen has: what scrolled off the window, then the
    /// window. Without the empty rows: screen has as many as its
    /// scrollback is long.
    pub fn all(&mut self) -> Vec<String> {
        let rows = self.hardcopy(true);
        rows.into_iter().filter(|row| !row.is_empty()).collect()
    }

    /// Wait until the window is as `done` wants it: its rows.
    pub fn wait(&mut self, what: &str, done: impl Fn(&[String]) -> bool) -> Vec<String> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let rows = self.rows();
            if done(&rows) {
                return rows;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what} in screen:\n{}",
                rows.join("\n")
            );
            thread::sleep(Duration::from_millis(30));
        }
    }

    /// Give the window another size: the terminal screen is on gets it,
    /// and screen gives it to the window, in its own time — what the
    /// window then shows is what to wait for.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.front.resize(cols, rows);
        // (The test's terminal is not the controlling terminal of what
        // runs on it, so nobody is told that its size changed: screen is
        // told here, and reads the new one.)
        let told = Command::new("kill")
            .args(["-WINCH", &self.front.pid().to_string()])
            .status();
        assert!(told.is_ok_and(|status| status.success()), "screen is gone");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Told to quit, which ends its window's program; then whatever is
        // left of it is killed, the half that is not this test's child
        // first. (Its other half goes with `front`.)
        let _ = self.screen("-X", &["quit"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(self.back) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if alive(self.back) {
            let _ = Command::new("kill")
                .args(["-KILL", &self.back.to_string()])
                .stderr(Stdio::null())
                .status();
            let deadline = Instant::now() + Duration::from_secs(5);
            while alive(self.back) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        }
        // (A socket whose process was killed stays: it is in `dir`.)
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().ends_with(&format!(".{}", self.name)) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}
