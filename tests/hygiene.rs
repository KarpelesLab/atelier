//! The tests' own housekeeping (`tests/support/tmp.rs`): a test process
//! keeps what it creates in one directory of the temporary directory,
//! which is gone when the process exits — passed or failed — and which the
//! next test process removes when the first could not.
//!
//! Each test runs this same test binary again as a child, in a temporary
//! directory of the test's own (`TMPDIR`), and looks at what the child left
//! there. What the child does is the test `child`, told its part through
//! the environment; in an ordinary run it does nothing.

#![cfg(unix)]

#[path = "support/tmp.rs"]
mod tmp;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};

/// What the child is to do.
const ROLE: &str = "ATELIER_TEST_TMP_ROLE";

/// The child: makes directories the way every test does, says which
/// directory is its process's, then ends as it was told to.
#[test]
fn child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let project = tmp::dir("project");
    std::fs::create_dir_all(project.join("deep/er")).unwrap();
    std::fs::write(project.join("deep/er/file"), "x").unwrap();
    std::fs::write(project.with_extension("state"), "beside").unwrap();
    // A directory a test took write permission away from still goes.
    let locked = tmp::dir("locked");
    std::fs::write(locked.join("file"), "x").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    }
    println!("root={}", tmp::root().display());
    std::io::stdout().flush().unwrap();
    match role.as_str() {
        "pass" => {}
        "fail" => panic!("failing, as asked"),
        // Until the parent has looked, or has killed it.
        "wait" => {
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
        }
        other => panic!("unknown role {other}"),
    }
}

/// This test binary as a child playing `role`, with `tmpdir` for its
/// temporary directory.
fn spawn(role: &str, tmpdir: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .env("TMPDIR", tmpdir)
        .env_remove("ATELIER_TESTS_KEEP")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// The child's process directory, from what it printed.
fn root_of(stdout: &str) -> PathBuf {
    let line = stdout
        .lines()
        .find_map(|line| line.split_once("root=").map(|(_, root)| root))
        .unwrap_or_else(|| panic!("the child did not say where it works:\n{stdout}"));
    PathBuf::from(line.trim())
}

fn run(role: &str, tmpdir: &Path) -> (Output, PathBuf) {
    let out = spawn(role, tmpdir).wait_with_output().unwrap();
    let root = root_of(&String::from_utf8_lossy(&out.stdout));
    (out, root)
}

/// A child that has made its directories and waits: the child, its
/// process's directory, and the rest of what it says (to be kept for as
/// long as the child runs: it has more to say).
fn waiting(tmpdir: &Path) -> (Child, PathBuf, BufReader<ChildStdout>) {
    let mut child = spawn("wait", tmpdir);
    let mut said = BufReader::new(child.stdout.take().unwrap());
    loop {
        let mut line = String::new();
        assert_ne!(said.read_line(&mut line).unwrap(), 0, "the child ended");
        if line.contains("root=") {
            return (child, root_of(&line), said);
        }
    }
}

/// Everything in `dir`, by name.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_test_process_that_passes_leaves_nothing() {
    let tmpdir = tmp::dir("pass");
    let (out, root) = run("pass", &tmpdir);
    assert!(out.status.success(), "{out:?}");
    // One directory per process, in the one directory of the tests.
    assert_eq!(root.parent().unwrap(), tmpdir.join("atelier-tests"));
    assert!(!root.exists());
    assert_eq!(entries(&tmpdir), [] as [&str; 0]);
}

#[test]
fn a_test_process_that_fails_leaves_nothing() {
    let tmpdir = tmp::dir("fail");
    let (out, root) = run("fail", &tmpdir);
    assert_eq!(out.status.code(), Some(101), "{out:?}");
    assert!(!root.exists());
    assert_eq!(entries(&tmpdir), [] as [&str; 0]);
}

/// A process that was killed could not remove its directory: the next one
/// to start does, and leaves alone what is not a dead process's.
#[cfg(target_os = "linux")]
#[test]
fn the_next_process_removes_what_a_killed_one_left() {
    let tmpdir = tmp::dir("killed");
    let (mut killed, dead, _said) = waiting(&tmpdir);
    killed.kill().unwrap();
    killed.wait().unwrap();
    assert!(dead.join(".owner").is_file(), "killed, it had no chance");
    let parent = tmpdir.join("atelier-tests");

    // A process that is still running, whose directory must stay.
    let (mut running, live, _said) = waiting(&tmpdir);
    // A directory under a pid that is running, but left by an earlier
    // process that had the same pid: it started at another time.
    let reused = parent.join(format!("{}-7", std::process::id()));
    std::fs::create_dir_all(reused.join("project-0")).unwrap();
    std::fs::write(reused.join(".owner"), "1\n/an/earlier/test\n").unwrap();
    // And something in there that is no test process's directory at all.
    let foreign = parent.join("someone-elses");
    std::fs::create_dir_all(&foreign).unwrap();

    let (out, root) = run("pass", &tmpdir);
    assert!(out.status.success(), "{out:?}");
    assert!(!root.exists());
    assert!(!dead.exists(), "a dead process's directory was left");
    assert!(!reused.exists(), "a reused pid kept a directory alive");
    assert!(live.is_dir(), "a running process's directory was removed");
    assert!(foreign.is_dir());

    // The one that waited goes like any other.
    drop(running.stdin.take());
    assert!(running.wait().unwrap().success());
    assert!(!live.exists());
    assert_eq!(entries(&parent), ["someone-elses"]);
}

/// `ATELIER_TESTS_KEEP=1` leaves the directory to be looked at; the next
/// run takes it away.
#[cfg(target_os = "linux")]
#[test]
fn a_kept_directory_stays_until_the_next_run() {
    let tmpdir = tmp::dir("kept");
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(ROLE, "pass")
        .env("TMPDIR", &tmpdir)
        .env("ATELIER_TESTS_KEEP", "1")
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    let kept = root_of(&String::from_utf8_lossy(&child.stdout));
    assert!(kept.join("project-0/deep/er/file").is_file());

    let (out, _) = run("pass", &tmpdir);
    assert!(out.status.success(), "{out:?}");
    assert!(!kept.exists());
    assert_eq!(entries(&tmpdir), [] as [&str; 0]);
}

/// A label is cut so that a socket bound beside the directory still has a
/// path that fits in its address.
#[test]
fn a_directory_is_named_after_a_short_label() {
    let dir = tmp::dir("a-label-much-longer-than-a-socket-path-has-room-for");
    let name = dir.file_name().unwrap().to_str().unwrap();
    let (label, n) = name.rsplit_once('-').unwrap();
    assert_eq!(label, "a-label-much");
    assert!(n.parse::<u32>().is_ok(), "{name}");
    assert_eq!(dir.parent().unwrap(), tmp::root());
    // Two of the same label are two directories.
    assert_ne!(tmp::dir("same"), tmp::dir("same"));
    // Never a path of several names.
    let odd = tmp::dir("a/b");
    assert_eq!(odd.parent().unwrap(), tmp::root());
}
