//! Where a test keeps what it creates on disk.
//!
//! Nothing a test makes goes straight into the temporary directory. Each
//! test process has one directory of its own, and all of those are in one
//! directory, the only entry the tests ever add there:
//!
//! ```text
//! $TMPDIR/atelier-tests/      (else /tmp/atelier-tests/)
//!     <pid>/                  one test binary, for as long as it runs
//!         .owner              whose it is: when the process started, its program
//!         <label>-<n>/        a directory a test asked for ([`dir`])
//! ```
//!
//! [`root`] is the process's directory and [`dir`] a fresh one in it. A
//! helper that builds a path of its own joins it to [`root`] where it would
//! have joined it to `std::env::temp_dir()`.
//!
//! # What is left afterwards: nothing
//!
//! - **When the process exits**, passed or failed, its directory is removed
//!   with all there is in it, and `atelier-tests/` too once it is empty.
//!   The test harness ends by returning from `main` or through
//!   `std::process::exit`: both run what was registered with `atexit`, and
//!   that is where the removal is. So a test can still read, after a child
//!   has exited, what the child wrote: nothing goes before the process does.
//! - **When it could not** — killed, aborted, the machine went down — the
//!   directory stays, and the next test process to start removes it: on its
//!   first use of this module a process takes away every directory whose
//!   process is gone. A pid comes back, so the directory notes when its
//!   process started (`.owner`), and a process with that pid but another
//!   start is not its owner. Where there is no `/proc` to read that from, a
//!   directory is taken away once it is a day old.
//!
//! `ATELIER_TEST_KEEP=1` leaves a process's directory in place when it
//! exits, to look at what a failed test left; the next run removes it. (It
//! is also what keeps the guards some tests have, which remove a test's
//! directories as the test ends, from doing so.)
//!
//! # Names are short
//!
//! A Unix socket's address holds 107 bytes of path, and a test's sessions
//! and its coordinator bind theirs in a directory beside the project
//! ([`dir`] with `.run` for an extension), which the test then connects to
//! by that path. So the process's directory is named after the pid alone,
//! and [`dir`] cuts its label to [`LABEL`] bytes. The longest such path,
//!
//! ```text
//! $TMPDIR/atelier-tests/<pid>/<label>-<n>.run/session-<pid>.sock
//! ```
//!
//! is `$TMPDIR` and 64 bytes at most (pids of seven digits, a hundred
//! directories and more in one process). A run of the whole suite under a
//! `TMPDIR` as long as CI's (`/home/runner/work/_temp/t`, 25 bytes) binds
//! nothing longer than 88 bytes, which is 67 under `/tmp`; any `TMPDIR` of
//! up to 43 bytes keeps it within the address.
//!
//! Past 100 bytes the program itself binds and connects through a handle on
//! the socket's directory (`coord::short_socket`); that is how the relay
//! socket of a Claude or Codex backend, four directories deeper
//! (`….run/atelier/tmp/relay-<pid>-<random>/mcp.sock`), is reached under
//! CI's `TMPDIR`. No test connects to that one by its path.
//!
//! This one file is the unit tests' module too (`crate::testdir`, see
//! `src/lib.rs`), so the library's tests and the tests in `tests/` share
//! the directory, the removal and the sweep.

#![allow(dead_code)]

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// The one directory the tests add to the temporary directory.
const PARENT: &str = "atelier-tests";

/// In a process's directory: when the process started, then its program.
const OWNER: &str = ".owner";

/// Leaves a process's directory in place when it exits.
const KEEP: &str = "ATELIER_TEST_KEEP";

/// The most bytes of its label a directory of [`dir`] is named with.
pub const LABEL: usize = 12;

/// Past this age a directory nobody can vouch for is nobody's.
const OLD: Duration = Duration::from_secs(24 * 3600);

/// This test process's directory, `$TMPDIR/atelier-tests/<pid>`: made on
/// first use, removed when the process exits.
pub fn root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(claim)
}

/// A new, empty directory in [`root`], named after `label` (its first
/// [`LABEL`] bytes) and a number no other directory of this process has.
pub fn dir(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut cut = label.len().min(LABEL);
    while !label.is_char_boundary(cut) {
        cut -= 1;
    }
    // One name, whatever the label holds.
    let label = label[..cut].replace(['/', '\\'], "_");
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = root().join(format!("{label}-{n}"));
        match std::fs::create_dir(&path) {
            Ok(()) => return path,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("could not create {}: {e}", path.display()),
        }
    }
}

/// Make this process's directory, having taken away those of processes
/// that are gone.
fn claim() -> PathBuf {
    let tmp = std::env::temp_dir();
    let parent = tmp.join(PARENT);
    let pid = std::process::id();
    let mut swept = false;
    let mut taken = 0;
    // The last process to leave removes `atelier-tests/` under the next
    // one to come: made again, a few times at most.
    for _ in 0..100 {
        match std::fs::create_dir(&parent) {
            // Anyone's tests go in it, like the temporary directory it is
            // in: open to all, and each removes only what is theirs.
            Ok(()) => open_to_all(&parent),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                std::fs::create_dir_all(&tmp)
                    .unwrap_or_else(|e| panic!("no temporary directory {}: {e}", tmp.display()));
                continue;
            }
            Err(e) => panic!("could not create {}: {e}", parent.display()),
        }
        if !swept {
            sweep(&parent);
            swept = true;
        }
        let root = parent.join(match taken {
            0 => pid.to_string(),
            n => format!("{pid}-{n}"),
        });
        match private().create(&root) {
            Ok(()) => {
                let exe = std::env::current_exe().unwrap_or_default();
                let note = format!("{}\n{}\n", started(pid).unwrap_or_default(), exe.display());
                let _ = std::fs::write(root.join(OWNER), note);
                at_exit(&root);
                return root;
            }
            // Someone else's by that name, which could not be removed.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => taken += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => panic!("could not create {}: {e}", root.display()),
        }
    }
    panic!("could not make a directory in {}", parent.display());
}

/// What makes a directory only this user can enter.
fn private() -> std::fs::DirBuilder {
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

/// Let every user make directories in `dir` and remove only their own.
fn open_to_all(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o1777));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Remove the directories in `parent` whose process is gone.
fn sweep(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if stale(&path) {
            remove(&path);
        }
    }
}

/// Whether `root` is a test process's directory, and that process is gone.
fn stale(root: &Path) -> bool {
    // `<pid>` or `<pid>-<n>`; anything else in there is not ours to judge.
    let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let (pid, n) = name.split_once('-').unwrap_or((name, "0"));
    let (Ok(pid), Ok(_)) = (pid.parse::<u32>(), n.parse::<u32>()) else {
        return false;
    };
    let old = || {
        let made = std::fs::symlink_metadata(root).and_then(|m| m.modified());
        made.ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > OLD)
    };
    if !Path::new("/proc/self/stat").exists() {
        return old();
    }
    let note = std::fs::read_to_string(root.join(OWNER)).unwrap_or_default();
    match (started(pid), note.lines().next().filter(|l| !l.is_empty())) {
        (None, _) => true,
        // The pid is another process's now.
        (Some(now), Some(then)) => now != then,
        // Being made this instant, or made by nobody we can ask.
        (Some(_), None) => old(),
    }
}

/// When the process `pid` started, as `/proc` counts it: what tells it
/// from a later process with the same pid. `None` when there is no such
/// process (a zombie is none: it holds nothing any more) or no `/proc`.
fn started(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The program's name is in parentheses and may hold anything: the
    // fields that follow start after the last one. The state is the first
    // of them, the start time the twentieth.
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    fields.nth(18).map(str::to_string)
}

/// Remove `path` and all in it; whether it is gone.
fn remove(path: &Path) -> bool {
    for _ in 0..5 {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return true,
            Err(e) if e.kind() == ErrorKind::NotFound => return true,
            // A test took write permission away from a directory, or
            // something is still being written: once more.
            Err(_) => {
                unlock(path);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    false
}

/// Make `dir` and every directory under it one whose entries can be
/// removed.
fn unlock(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return;
        }
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            unlock(&entry.path());
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Have `root` removed when this process exits.
fn at_exit(root: &Path) {
    #[cfg(unix)]
    {
        static MINE: OnceLock<(u32, PathBuf)> = OnceLock::new();
        unsafe extern "C" {
            fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
        }
        extern "C" fn leave() {
            let Some((pid, root)) = MINE.get() else {
                return;
            };
            // Not in a process forked from the one that made it.
            if *pid != std::process::id() || std::env::var_os(KEEP).is_some() {
                return;
            }
            remove(root);
            if let Some(parent) = root.parent() {
                // Only when it is empty: the last one out.
                let _ = std::fs::remove_dir(parent);
            }
        }
        if MINE.set((std::process::id(), root.to_path_buf())).is_ok() {
            // SAFETY: `leave` is a function of this program, there for as
            // long as the process is, and it reads only a static that is
            // set before it is registered.
            unsafe { atexit(leave) };
        }
    }
    #[cfg(not(unix))]
    let _ = root;
}
