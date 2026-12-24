//! Two ateliers in one project directory: who owns the session, and what
//! the one started second can do about it (`src/own.rs`,
//! `docs/sessions.md`). Real processes throughout — the binary against a
//! scripted mock of an OpenAI-compatible server, on pipes where the line
//! REPL or a protocol will do and on pseudo-terminals where the terminal
//! interface is the subject.
//!
//! Who owns a session is the coordinator's to say, so every test has a
//! coordinator of its own, in a directory beside its project; it is asked
//! who the owner is as atelier asks it (`claims`), and stopped when the
//! test is over.
//!
//! Nothing sleeps to let something happen: a test waits for a line, a file,
//! a process to be gone, each with a deadline. The process table is read
//! from `/proc`, so this is Linux's.

#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_atelier");

/// How long a test waits for something that should happen at once (the
/// machine may be busy with other work).
const PATIENCE: Duration = Duration::from_secs(60);

const EXIT_IN_USE: i32 = 7;
const EXIT_CANCELLED: i32 = 8;
const SESSION_IN_USE: i64 = -32010;

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------- the mock

/// Answers the Nth chat request (0-based), given its body, by writing the
/// HTTP response to the connection — at once or, to hold a turn open, when
/// the test says.
type Responder = Arc<dyn Fn(usize, &str, &mut TcpStream) + Send + Sync>;

struct Mock {
    port: u16,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Mock {
    fn scripted(script: impl Fn(usize, &str) -> Vec<u8> + Send + Sync + 'static) -> Mock {
        Mock::start(Arc::new(move |n, body, stream| {
            let _ = stream.write_all(&script(n, body));
        }))
    }

    /// Each request on a thread of its own, so that one held open does not
    /// keep the next from being answered.
    fn start(responder: Responder) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let (stop_thread, bodies_thread) = (Arc::clone(&stop), Arc::clone(&bodies));
        let handle = thread::spawn(move || {
            let counter = Arc::new(AtomicUsize::new(0));
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (responder, bodies) =
                            (Arc::clone(&responder), Arc::clone(&bodies_thread));
                        let counter = Arc::clone(&counter);
                        thread::spawn(move || {
                            let _ = handle_conn(stream, &counter, &responder, &bodies);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Mock {
            port,
            bodies,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn requests(&self) -> usize {
        self.bodies.lock().unwrap().len()
    }

    fn body(&self, n: usize) -> String {
        self.bodies.lock().unwrap()[n].clone()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// atelier's startup asks every provider whether it is an oxinfer server;
/// a mock is not one, and the question is not one of its scripted turns.
fn is_oxinfer_probe(request_line: &str) -> bool {
    request_line.starts_with("GET ") && request_line.contains("/api/web/info")
}

fn handle_conn(
    stream: TcpStream,
    counter: &AtomicUsize,
    responder: &Responder,
    bodies: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut content_length = 0usize;
    let mut line = String::new();
    let mut request_line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
            break;
        }
        if request_line.is_empty() {
            request_line = line.clone();
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    if is_oxinfer_probe(&request_line) {
        writer.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")?;
        return Ok(());
    }
    let body = String::from_utf8_lossy(&body).into_owned();
    let n = {
        let mut bodies = bodies.lock().unwrap();
        bodies.push(body.clone());
        counter.fetch_add(1, Ordering::SeqCst)
    };
    responder(n, &body, &mut writer);
    let _ = writer.shutdown(std::net::Shutdown::Write);
    Ok(())
}

const SSE_HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                        Cache-Control: no-cache\r\nConnection: close\r\n\r\n";

fn sse(frames: &[String]) -> Vec<u8> {
    format!("{SSE_HEAD}{}data: [DONE]\n\n", frames.concat()).into_bytes()
}

fn answer(text: &str) -> Vec<u8> {
    let chunk = json!({"choices": [{"index": 0, "delta": {"content": text}}]});
    sse(&[format!("data: {chunk}\n\n")])
}

fn tool_calls(calls: &[(&str, &str, Value)]) -> Vec<u8> {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({"index": index, "id": id, "type": "function",
                   "function": {"name": name, "arguments": arguments.to_string()}})
        })
        .collect();
    let chunk = json!({"choices": [{"index": 0, "delta": {"tool_calls": calls}}]});
    sse(&[format!("data: {chunk}\n\n")])
}

/// Whether a request already carries a tool result.
fn has_tool_result(body: &str) -> bool {
    let request: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    request["messages"]
        .as_array()
        .is_some_and(|m| m.iter().any(|m| m["role"] == "tool"))
}

/// Whether a request ends on a tool's result: the step after a call,
/// rather than a prompt's first.
fn after_tool(body: &str) -> bool {
    let request: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let last = request["messages"]
        .as_array()
        .and_then(|m| m.last().cloned());
    last.is_some_and(|m| m["role"] == "tool")
}

/// What the user said last in a request.
fn last_user(body: &str) -> String {
    let request: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let last = messages.iter().rev().find(|m| m["role"] == "user");
    last.and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// A mock that answers every prompt with `re: <the prompt's last word>`.
fn echo() -> Mock {
    Mock::scripted(|_, body| {
        let said = last_user(body);
        answer(&format!(
            "re: {}",
            said.split_whitespace().last().unwrap_or("")
        ))
    })
}

// ------------------------------------------------------------ the project

/// A project directory of a test's own, removed — with the directories
/// beside it that stand for the user's, where the session's state and what
/// its background process wrote are — when the test ends, passed or not.
/// (`ATELIER_TEST_KEEP=1` leaves them, to look at what a failed test left.)
struct Project(PathBuf);

impl std::ops::Deref for Project {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        // A session in the background outlives the terminal that started
        // it, by design: none outlives its test, passed or not.
        end_ateliers_in(&self.0);
        // The test's coordinator goes with it, passed or not.
        stop_coordinator(&self.0);
        if std::env::var_os("ATELIER_TEST_KEEP").is_some() {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.0);
        for beside in ["run", "state", "data", "home"] {
            let _ = std::fs::remove_dir_all(self.0.with_extension(beside));
        }
        // (A file a test put where a directory was wanted.)
        let _ = std::fs::remove_file(self.0.with_extension("file"));
        let _ = std::fs::remove_file(self.0.with_extension("run"));
    }
}

fn project(name: &str) -> Project {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    // Short: the owner's socket goes in a directory beside it.
    let dir = std::env::temp_dir().join(format!("atl-own-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    Project(dir)
}

/// Where the coordinator of the project in `dir` is, and its owners'
/// sockets: a directory of the test's own.
fn coord_dir(dir: &Path) -> PathBuf {
    dir.with_extension("run")
}

/// One request to the coordinator of the project in `dir`, if one is
/// running: its result.
fn ask_coordinator(dir: &Path, method: &str, params: Value) -> Option<Value> {
    use std::os::unix::net::UnixStream;
    let stream = UnixStream::connect(coord_dir(dir).join("coordinator.sock")).ok()?;
    stream.set_read_timeout(Some(PATIENCE)).ok()?;
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    (&stream)
        .write_all(format!("{request}\n").as_bytes())
        .ok()?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).ok()?;
    let answer: Value = serde_json::from_str(&line).ok()?;
    answer.get("result").cloned()
}

/// The pid of the coordinator of the project in `dir`, if one is running.
fn coordinator_pid(dir: &Path) -> Option<u32> {
    let status = ask_coordinator(dir, "status", json!({}))?;
    status["pid"].as_u64().map(|pid| pid as u32)
}

/// End the coordinator of the project in `dir`, and see it gone.
fn stop_coordinator(dir: &Path) {
    let Some(pid) = coordinator_pid(dir) else {
        return;
    };
    ask_coordinator(dir, "shutdown", json!({}));
    let deadline = Instant::now() + PATIENCE;
    while alive(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

/// `atelier <args>` in `cwd` against the mock, with nothing of the outer
/// environment or the real home leaking in, and its coordinator and
/// sockets in a directory of the test's own.
fn atelier(base_url: &str, cwd: &Path, args: &[&str]) -> Command {
    atelier_at(Path::new(BIN), base_url, cwd, args)
}

/// [`atelier`], of the program at `exe`: where a test installs one of its
/// own.
fn atelier_at(exe: &Path, base_url: &str, cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .current_dir(cwd)
        .env("ATELIER_BASE_URL", base_url)
        .env("ATELIER_MODEL", "mock")
        .env("ATELIER_APPROVE", "all")
        .env("ATELIER_COORDINATOR_DIR", coord_dir(cwd))
        .env("ATELIER_NO_UPDATE", "1")
        .env("XDG_RUNTIME_DIR", cwd.with_extension("run"))
        .env("XDG_STATE_HOME", cwd.with_extension("state"))
        // What it keeps for the project: next to it, not in the real home.
        .env(
            "ATELIER_STATE_DIR",
            cwd.with_extension("state").join("atelier"),
        )
        .env("XDG_CONFIG_HOME", cwd.join(".no-user-config"))
        .env("XDG_DATA_HOME", cwd.with_extension("data"))
        .env("HOME", cwd.with_extension("home"))
        .env("TERM", "xterm")
        .env_remove("ATELIER_NO_COORDINATOR")
        .env_remove("ATELIER_FOREGROUND")
        .env_remove("ATELIER_COORDINATOR_WAKE")
        .env_remove("ATELIER_TRUST_HOOKS")
        .env_remove("ATELIER_TRUST_PROJECT")
        .env_remove("ATELIER_API_KEY")
        .env_remove("ATELIER_TRACE")
        .env_remove("ATELIER_DEBUG")
        .env_remove("ATELIER_BACKEND")
        .env_remove("ATELIER_CONTEXT_LIMIT")
        .env_remove("ATELIER_REVIEW")
        .env_remove("ATELIER_MODE")
        .env_remove("ATELIER_PARALLEL_TOOLS");
    cmd
}

/// The record of the owner of the session in `dir`, as the coordinator has
/// it — if the session has one.
fn record(dir: &Path) -> Option<Value> {
    let real = dir.canonicalize().ok()?;
    let claims = ask_coordinator(dir, "claims", json!({ "dir": real }))?;
    let owner = claims["claims"][0]["owner"].clone();
    owner.is_object().then_some(owner)
}

/// Wait until `pid` owns the session in `dir`, and return its record.
fn wait_owner(dir: &Path, pid: u32) -> Value {
    wait_until(&format!("pid {pid} to own the session"), || {
        record(dir).is_some_and(|r| r["pid"] == pid)
    });
    record(dir).unwrap()
}

/// Whether `pid` is a process that is still running (a zombie is not).
fn alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rsplit(')')
        .next()
        .and_then(|rest| rest.split_whitespace().next());
    state.is_some_and(|s| s != "Z")
}

/// The pid a command wrote to `file`, once it has.
fn pid_in(file: &Path) -> u32 {
    let mut pid = None;
    wait_until(&format!("{}", file.display()), || {
        pid = std::fs::read_to_string(file)
            .ok()
            .and_then(|t| t.trim().parse().ok());
        pid.is_some()
    });
    pid.unwrap()
}

/// Every `atelier` process started from this test binary that is still
/// running in `dir`.
fn ateliers_in(dir: &Path) -> Vec<u32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
        if exe.as_deref() == Some(Path::new(BIN)) && cwd.as_deref() == Some(dir) && alive(pid) {
            found.push(pid);
        }
    }
    found
}

/// Kill every atelier still running in `dir`, and what each started: a
/// session's background process is the leader of a process group of its
/// own.
fn end_ateliers_in(dir: &Path) {
    let left = ateliers_in(dir);
    for pid in &left {
        for target in [format!("-{pid}"), pid.to_string()] {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &target])
                .stderr(Stdio::null())
                .status();
        }
    }
    let deadline = Instant::now() + PATIENCE;
    while left.iter().any(|pid| alive(*pid)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    remove_left_by(&left);
    // What a killed atelier had started in a process group of its own — a
    // command of the `bash` tool waiting for a file, a stand-in CLI — and
    // which would wait for good in a test that failed before the file.
    for pid in left_in(dir) {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stderr(Stdio::null())
            .status();
    }
}

/// Every process still running in `dir` or below it, whatever it is.
fn left_in(dir: &Path) -> Vec<u32> {
    let real = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
        let here = cwd.is_some_and(|cwd| cwd.starts_with(dir) || cwd.starts_with(&real));
        if here && pid != std::process::id() {
            found.push(pid);
        }
    }
    found
}

/// Remove what the ateliers `pids`, killed, had no chance to remove from
/// the temp directory: the directory of the socket a Claude or Codex CLI
/// calls tools through, `atelier-<the session's pid>-<a token>`.
fn remove_left_by(pids: &[u32]) {
    let theirs: Vec<String> = pids.iter().map(|pid| format!("atelier-{pid}-")).collect();
    for entry in std::fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if theirs.iter().any(|prefix| name.starts_with(prefix)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

// ------------------------------------------------- a process on pipes

/// An `atelier` on pipes whose output the test can watch while it runs.
struct Piped {
    child: Child,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
    /// The threads reading the two, until the pipes close.
    readers: Vec<JoinHandle<()>>,
}

fn collect(pipe: impl Read + Send + 'static) -> (Arc<Mutex<String>>, JoinHandle<()>) {
    let text = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&text);
    let reader = thread::spawn(move || {
        let mut pipe = pipe;
        let mut bytes = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
            *sink.lock().unwrap() = String::from_utf8_lossy(&bytes).into_owned();
        }
    });
    (text, reader)
}

impl Piped {
    fn spawn(mut cmd: Command) -> Piped {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn atelier");
        let (stdout, out_reader) = collect(child.stdout.take().unwrap());
        let (stderr, err_reader) = collect(child.stderr.take().unwrap());
        Piped {
            child,
            stdout,
            stderr,
            readers: vec![out_reader, err_reader],
        }
    }

    /// The line REPL in `dir`, and the session its: waits until it owns it.
    fn repl(mock: &Mock, dir: &Path, args: &[&str]) -> Piped {
        let piped = Piped::spawn(atelier(&mock.base_url(), dir, args));
        wait_owner(dir, piped.pid());
        piped
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn line(&mut self, text: &str) {
        writeln!(self.child.stdin.as_mut().expect("stdin open"), "{text}").expect("write a line");
    }

    fn stdout(&self) -> String {
        self.stdout.lock().unwrap().clone()
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !(self.stdout().contains(needle) || self.stderr().contains(needle)) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?}\nstdout:\n{}\nstderr:\n{}",
                self.stdout(),
                self.stderr()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait for the process to end by itself, and return its exit status
    /// (-1 when a signal ended it). What it printed is all there then.
    fn exit(&mut self) -> i32 {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                // The pipes close with the process, unless something it
                // started still holds them: that is not waited for long.
                let patience = Instant::now() + Duration::from_secs(5);
                while self.readers.iter().any(|r| !r.is_finished()) && Instant::now() < patience {
                    thread::sleep(Duration::from_millis(5));
                }
                return status.code().unwrap_or(-1);
            }
            assert!(
                Instant::now() < deadline,
                "atelier did not exit\nstdout:\n{}\nstderr:\n{}",
                self.stdout(),
                self.stderr()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// End the input, and wait for the exit.
    fn finish(&mut self) -> i32 {
        drop(self.child.stdin.take());
        self.exit()
    }
}

impl Drop for Piped {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_left_by(&[self.child.id()]);
    }
}

/// Run `atelier <args>` to its end with `stdin` as its input: its exit
/// status, stdout and stderr.
fn run(mock: &Mock, dir: &Path, args: &[&str], stdin: &str) -> (i32, String, String) {
    let mut piped = Piped::spawn(atelier(&mock.base_url(), dir, args));
    piped
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let code = piped.finish();
    (code, piped.stdout(), piped.stderr())
}

// ------------------------------------------- a process on a terminal

unsafe extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname_r(fd: i32, buf: *mut u8, len: usize) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

/// An `atelier` on a pseudo-terminal: the terminal interface, typed to and
/// read as a person would.
struct Term {
    child: Child,
    master: File,
    screen: Arc<Mutex<Vec<u8>>>,
}

impl Term {
    fn spawn(mut cmd: Command) -> Term {
        const O_RDWR: i32 = 2;
        const O_NOCTTY: i32 = 0o400;
        const TIOCSWINSZ: u64 = 0x5414;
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
            let size: [u16; 4] = [40, 200, 0, 0];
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
            .expect("spawn atelier on a terminal");
        let screen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&screen);
        let mut reader = master.try_clone().unwrap();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        let _ = master.as_raw_fd();
        Term {
            child,
            master,
            screen,
        }
    }

    /// The terminal interface in `dir`.
    fn start(mock: &Mock, dir: &Path, args: &[&str]) -> Term {
        Term::spawn(atelier(&mock.base_url(), dir, args))
    }

    /// The terminal interface in `dir`, up and the session its: run in
    /// the terminal's own process (`--foreground`), not in the background.
    fn owner(mock: &Mock, dir: &Path, args: &[&str]) -> Term {
        let mut all = vec!["--foreground"];
        all.extend_from_slice(args);
        let term = Term::start(mock, dir, &all);
        wait_owner(dir, term.pid());
        term.wait_for("/help for commands");
        term
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Everything the terminal was sent, escape sequences included.
    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned()
    }

    /// Everything the terminal was sent, less the escape sequences.
    fn text(&self) -> String {
        let raw = self.raw();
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

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.text().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} on the terminal:\n{}",
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until `needle` has been shown `times` times.
    fn wait_times(&self, needle: &str, times: usize) {
        let deadline = Instant::now() + PATIENCE;
        while self.text().matches(needle).count() < times {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} ({times} times) on the terminal:\n{}",
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn keys(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("type");
    }

    /// Type a line and Enter.
    fn line(&mut self, text: &str) {
        self.keys(text.as_bytes());
        self.keys(b"\r");
    }

    fn exit(&mut self) -> i32 {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(
                Instant::now() < deadline,
                "atelier did not exit; its terminal:\n{}",
                self.text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_left_by(&[self.child.id()]);
    }
}

// --------------------------------------------------- a serve client

/// The client end of an `atelier serve` on pipes.
struct Client {
    piped: Piped,
    seen: usize,
    next_id: u64,
}

impl Client {
    fn spawn(mock: &Mock, dir: &Path, args: &[&str]) -> Client {
        let mut all = vec!["serve"];
        all.extend_from_slice(args);
        let mut cmd = atelier(&mock.base_url(), dir, &all);
        cmd.env_remove("ATELIER_APPROVE");
        Client {
            piped: Piped::spawn(cmd),
            seen: 0,
            next_id: 0,
        }
    }

    fn send(&mut self, message: Value) {
        self.piped.line(&message.to_string());
    }

    /// The next message for which `want` holds, skipping the others.
    fn next(&mut self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let out = self.piped.stdout();
            let lines: Vec<&str> = out.lines().collect();
            // The last line may still be arriving.
            let whole = if out.ends_with('\n') {
                lines.len()
            } else {
                lines.len().saturating_sub(1)
            };
            while self.seen < whole {
                let message: Value = serde_json::from_str(lines[self.seen])
                    .unwrap_or_else(|e| panic!("not JSON ({e}): {}", lines[self.seen]));
                self.seen += 1;
                if want(&message) {
                    return message;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\nstdout:\n{out}\nstderr:\n{}",
                self.piped.stderr()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Send a request and wait for its answer (result or error).
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.next(method, |m| m["id"] == id && m.get("method").is_none())
    }

    fn result(&mut self, method: &str, params: Value) -> Value {
        let answer = self.call(method, params);
        assert!(answer.get("error").is_none(), "{method} failed: {answer}");
        answer["result"].clone()
    }

    fn notification(&mut self, method: &str) -> Value {
        self.next(method, |m| m["method"] == method)["params"].clone()
    }
}

/// Where atelier keeps what it writes for the project at `dir` — outside
/// it: under the state base these tests give it (`ATELIER_STATE_DIR`, next
/// to the project), in a directory named after the project's path.
fn state_dir(dir: &Path) -> PathBuf {
    let real = dir.canonicalize().expect("the project exists");
    let base = dir.with_extension("state").join("atelier");
    let base = base.canonicalize().unwrap_or(base);
    base.join("projects")
        .join(real.to_string_lossy().replace('/', "-"))
}

// ============================================================== the cases

/// A start that cannot ask finds the session owned and leaves: its own exit
/// status, the owner named, nothing touched. `--cancel` is the same answer
/// given beforehand, with a status of its own.
#[test]
fn a_start_that_cannot_ask_is_refused_and_touches_nothing() {
    let mock = echo();
    let dir = project("refused");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_idle(&dir);
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });
    let saved = std::fs::read(state_dir(&dir).join("session.json")).unwrap();
    let before = record(&dir).unwrap();
    assert_eq!(before["kind"], "repl");
    assert_eq!(before["pid"], owner.pid());

    // The REPL, on a pipe.
    let (code, out, err) = run(&mock, &dir, &[], "say two\n");
    assert_eq!(code, EXIT_IN_USE, "{out}\n{err}");
    assert!(
        err.contains("a session is already running in this directory"),
        "{err}"
    );
    assert!(err.contains(&format!("pid {}", owner.pid())), "{err}");
    assert!(
        err.contains("the line REPL") && err.contains("now: idle"),
        "{err}"
    );
    assert!(
        err.contains("--take-over") && err.contains("--cancel"),
        "{err}"
    );
    // `--print --continue`, and `serve` whose client just leaves.
    let (code, _, err) = run(&mock, &dir, &["--continue", "--print", "say two"], "");
    assert_eq!(code, EXIT_IN_USE, "{err}");
    let (code, out, err) = run(&mock, &dir, &["serve"], "");
    assert_eq!(code, EXIT_IN_USE, "{err}");
    assert!(out.is_empty(), "{out}");
    // The answer given beforehand.
    for args in [
        &["--cancel"][..],
        &["--continue", "--print", "--cancel", "x"],
        &["serve", "--cancel"],
    ] {
        let (code, _, err) = run(&mock, &dir, args, "say two\n");
        assert_eq!(code, EXIT_CANCELLED, "{args:?}: {err}");
        assert!(err.contains("left alone"), "{args:?}: {err}");
    }

    // Nothing was asked of the model, written or stopped.
    assert_eq!(mock.requests(), 1);
    assert_eq!(
        std::fs::read(state_dir(&dir).join("session.json")).unwrap(),
        saved
    );
    assert_eq!(record(&dir).unwrap(), before);
    owner.line("say three");
    owner.wait_for("re: three");
    assert_eq!(owner.finish(), 0);
    assert!(ateliers_in(&dir).is_empty());
}

/// Runs with a conversation of their own are never in the way, nor in it:
/// a one-shot `--print`, `debug prompt` and `doctor` run next to a live
/// session as if it were not there — and leave its saved file alone.
#[test]
fn runs_that_do_not_own_the_session_are_never_blocked() {
    let mock = echo();
    let dir = project("unowned");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });
    let saved = std::fs::read(state_dir(&dir).join("session.json")).unwrap();

    let (code, out, err) = run(&mock, &dir, &["--print", "say aside"], "");
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("re: aside"), "{out}");
    let (code, out, err) = run(&mock, &dir, &["debug", "prompt", "hello"], "");
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"messages\""), "{out}");
    let (code, _, err) = run(&mock, &dir, &["doctor", "--offline"], "");
    assert!(!err.contains("already running"), "{code}: {err}");
    // The flags are about a session a run would own.
    let (code, _, err) = run(&mock, &dir, &["--print", "--take-over", "x"], "");
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("--print needs --continue"), "{err}");

    // The saved session is still the owner's own.
    assert_eq!(
        std::fs::read(state_dir(&dir).join("session.json")).unwrap(),
        saved
    );
    assert_eq!(record(&dir).unwrap()["pid"], owner.pid());
    // With nobody owning it, a one-shot run saves as it always did.
    assert_eq!(owner.finish(), 0);
    let (code, ..) = run(&mock, &dir, &["--print", "say after"], "");
    assert_eq!(code, 0);
    assert_ne!(
        std::fs::read(state_dir(&dir).join("session.json")).unwrap(),
        saved
    );
}

/// An owner killed outright leaves nothing behind: its claim ends with its
/// connection, and the next start is the owner without a word.
#[test]
fn an_owner_killed_outright_leaves_nothing_behind() {
    let mock = echo();
    let dir = project("stale");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    let old = record(&dir).unwrap();
    let socket = PathBuf::from(old["socket"].as_str().expect("a socket"));
    assert!(socket.exists());
    Command::new("kill")
        .args(["-9", &owner.pid().to_string()])
        .status()
        .unwrap();
    assert_eq!(owner.exit(), -1);
    wait_until("the session to be nobody's", || record(&dir).is_none());

    let mut next = Piped::repl(&mock, &dir, &[]);
    assert!(!socket.exists(), "the dead owner's socket is taken away");
    next.line("say hello");
    next.wait_for("re: hello");
    assert_eq!(next.finish(), 0);
    let err = next.stderr();
    assert!(
        !err.contains("already running") && !err.contains("took over"),
        "{err}"
    );
}

/// Owning a session writes nothing in the project: an atelier started and
/// quit in a fresh directory, no turn taken, leaves it as it found it.
#[test]
fn starting_and_quitting_leaves_the_directory_as_it_was() {
    let mock = echo();
    let dir = project("clean");
    let mut repl = Piped::repl(&mock, &dir, &[]);
    assert_eq!(repl.finish(), 0, "{}", repl.stderr());
    let mut term = Term::start(&mock, &dir, &["--foreground"]);
    term.wait_for("/help for commands");
    wait_owner(&dir, term.pid());
    term.line("/quit");
    assert_eq!(term.exit(), 0);
    // A start that is refused, and one that only looks.
    let mut owner = Piped::repl(&mock, &dir, &[]);
    let (code, ..) = run(&mock, &dir, &[], "");
    assert_eq!(code, EXIT_IN_USE);
    let (code, ..) = run(&mock, &dir, &["doctor", "--offline"], "");
    assert_eq!(code, 0);
    assert_eq!(owner.finish(), 0);

    let left: Vec<_> = std::fs::read_dir(&*dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(left.is_empty(), "left in the project: {left:?}");
    assert_eq!(mock.requests(), 0);
}

/// The coordinator is killed under an owner. The owner finds the next one
/// — here the one a newcomer starts — and claims its session again before
/// the newcomer is given it: the newcomer is refused as on any other day.
#[test]
fn an_owner_keeps_its_session_across_coordinators() {
    let mock = echo();
    let dir = project("restart");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    for round in 0..3 {
        let daemon = coordinator_pid(&dir).expect("a coordinator");
        Command::new("kill")
            .args(["-9", &daemon.to_string()])
            .status()
            .unwrap();
        wait_until("the coordinator to be gone", || !alive(daemon));

        let (code, _, err) = run(&mock, &dir, &[], "say two\n");
        assert_eq!(code, EXIT_IN_USE, "round {round}: {err}");
        assert!(err.contains(&format!("pid {}", owner.pid())), "{err}");
        assert_ne!(coordinator_pid(&dir), Some(daemon));
        assert_eq!(wait_owner(&dir, owner.pid())["kind"], "repl");
    }
    // And one that is stopped, with nobody arriving: the owner starts the
    // next one itself.
    let daemon = coordinator_pid(&dir).expect("a coordinator");
    stop_coordinator(&dir);
    wait_owner(&dir, owner.pid());
    assert_ne!(coordinator_pid(&dir), Some(daemon));

    owner.line("say one");
    owner.wait_for("re: one");
    assert_eq!(owner.finish(), 0);
    let err = owner.stderr();
    assert!(!err.contains("another atelier"), "{err}");
    assert_eq!(mock.requests(), 1);
}

/// Kill the coordinator of the project in `dir` outright, and see it gone.
fn kill_coordinator(dir: &Path) -> u32 {
    let daemon = coordinator_pid(dir).expect("a coordinator");
    Command::new("kill")
        .args(["-9", &daemon.to_string()])
        .status()
        .unwrap();
    wait_until("the coordinator to be gone", || !alive(daemon));
    daemon
}

/// A take-over that starts while there is no coordinator: the newcomer
/// starts the next one, and is kept from the session until the owner has
/// claimed it again there — then takes it over as on any other day, and
/// continues it.
#[test]
fn take_over_right_after_the_coordinator_died() {
    let mock = echo();
    let dir = project("takeover-restart");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });
    let daemon = kill_coordinator(&dir);

    let mut next = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    assert_eq!(owner.exit(), 0, "it left by itself: {}", owner.stderr());
    assert!(
        owner.stderr().contains(&format!(
            "another atelier (pid {}) took this session over",
            next.pid()
        )),
        "{}",
        owner.stderr()
    );
    assert_eq!(wait_owner(&dir, next.pid())["kind"], "repl");
    assert_ne!(coordinator_pid(&dir), Some(daemon));
    next.wait_for("resumed session (2 message(s))");
    let err = next.stderr();
    assert!(
        err.contains(&format!(
            "took over the session of pid {} (it stopped when asked)",
            owner.pid()
        )),
        "{err}"
    );
    next.line("say two");
    next.wait_for("re: two");
    let body = mock.body(1);
    assert!(body.contains("re: one"), "{body}");
    assert_eq!(ateliers_in(&dir), vec![next.pid()]);
    assert_eq!(next.finish(), 0);
    assert!(
        !next.stderr().contains("another atelier"),
        "{}",
        next.stderr()
    );
}

/// The coordinator dies in the middle of a take-over: the newcomer is
/// already in line behind the owner — which is stopped here, so that it
/// can neither yield nor claim again — when the coordinator that has that
/// line is killed. The newcomer finds the next coordinator and takes the
/// session up there. The owner, let go on (`resume`), finds the request to
/// yield waiting and does; left stopped, it is signalled. Either way the
/// newcomer ends up the one owner, of the one coordinator, and the old one
/// is gone.
fn take_over_across_a_dying_coordinator(name: &str, resume: bool) {
    let mock = echo();
    let dir = project(name);
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    // A streamed reply can appear before the session is on disk. The
    // stopped owner may never run again to finish saving this turn.
    wait_until("the first turn to be saved", || {
        std::fs::read_to_string(state_dir(&dir).join("session.json"))
            .is_ok_and(|s| s.contains("re: one"))
    });
    let pid = owner.pid().to_string();
    Command::new("kill").args(["-STOP", &pid]).status().unwrap();

    let mut next = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    let real = dir.canonicalize().unwrap();
    wait_until("the newcomer to be in line", || {
        ask_coordinator(&dir, "claims", json!({ "dir": real }))
            .is_some_and(|c| c["claims"][0]["heir"]["pid"] == next.pid())
    });
    let daemon = kill_coordinator(&dir);
    if resume {
        Command::new("kill").args(["-CONT", &pid]).status().unwrap();
    }

    wait_owner(&dir, next.pid());
    let code = owner.exit();
    next.wait_for("took over the session of pid");
    let err = next.stderr();
    if resume {
        assert_eq!(code, 0, "{}", owner.stderr());
        assert!(err.contains("(it stopped when asked)"), "{err}");
    } else {
        assert_eq!(code, -1, "ended by a signal");
        assert!(err.contains("had to be killed"), "{err}");
    }
    next.wait_for("resumed session (2 message(s))");
    next.line("say two");
    next.wait_for("re: two");
    assert_ne!(coordinator_pid(&dir), Some(daemon));
    let claims = ask_coordinator(&dir, "claims", json!({})).unwrap();
    assert_eq!(claims["claims"].as_array().unwrap().len(), 1, "{claims}");
    assert_eq!(ateliers_in(&dir), vec![next.pid()]);
    assert_eq!(next.finish(), 0);
    assert!(
        !next.stderr().contains("another atelier"),
        "{}",
        next.stderr()
    );
}

#[test]
fn take_over_survives_the_coordinator_dying_under_it() {
    take_over_across_a_dying_coordinator("takeover-midway", true);
}

#[test]
fn take_over_of_a_stuck_owner_survives_the_coordinator_dying_under_it() {
    take_over_across_a_dying_coordinator("takeover-stuck", false);
}

/// With the coordinator switched off nobody says whose the session is: a
/// second atelier starts as it did before there were owners — no question,
/// no refusal — and no coordinator is started to ask.
#[test]
fn without_a_coordinator_nothing_is_asked() {
    let mock = echo();
    let dir = project("alone");
    let alone = |args: &[&str]| {
        let mut cmd = atelier(&mock.base_url(), &dir, args);
        cmd.env("ATELIER_NO_COORDINATOR", "1");
        cmd
    };
    let mut first = Piped::spawn(alone(&[]));
    first.line("say one");
    first.wait_for("re: one");
    let mut second = Piped::spawn(alone(&["--take-over"]));
    second.line("say two");
    second.wait_for("re: two");
    // A terminal is asked nothing either.
    let mut third = Term::spawn(alone(&[]));
    third.wait_for("/help for commands");
    third.line("/quit");
    assert_eq!(third.exit(), 0);
    assert!(!third.text().contains("already running"));

    assert_eq!(first.finish(), 0);
    assert_eq!(second.finish(), 0);
    for err in [first.stderr(), second.stderr()] {
        assert!(
            !err.contains("already running") && !err.contains("took over"),
            "{err}"
        );
    }
    assert_eq!(coordinator_pid(&dir), None);
    assert!(!coord_dir(&dir).join("coordinator.sock").exists());
}

/// Two owners that could not see each other when they started — there was
/// no coordinator to be had — meet when one comes up: the first to claim
/// the session has it, the other is told, and neither is stopped.
#[test]
fn two_owners_that_meet_later_are_told_and_left_running() {
    let mock = echo();
    let dir = project("meet");
    // Where the coordinator would be is a file: none can start.
    std::fs::write(coord_dir(&dir), "in the way").unwrap();
    let mut both: Vec<Piped> = (0..2)
        .map(|_| Piped::spawn(atelier(&mock.base_url(), &dir, &[])))
        .collect();
    for one in &mut both {
        one.wait_for("the coordinator cannot be reached");
        one.line("say one");
        one.wait_for("re: one");
    }
    assert_eq!(coordinator_pid(&dir), None);

    std::fs::remove_file(coord_dir(&dir)).unwrap();
    wait_until("one of them to own the session", || record(&dir).is_some());
    let owner = record(&dir).unwrap()["pid"].as_u64().unwrap() as u32;
    let other = both.iter().position(|p| p.pid() != owner).unwrap();
    let mut other = both.remove(other);
    let mut owner = both.remove(0);
    // Said where the interface next looks: at its prompt.
    let told = |one: &mut Piped, what: &str| {
        wait_until(what, || {
            let answered = one.stdout().matches("re: more").count();
            one.line("say more");
            wait_until("an answer", || {
                one.stdout().matches("re: more").count() > answered
            });
            one.stderr().contains(what)
        });
    };
    told(
        &mut other,
        &format!("another atelier (pid {}) has a session", owner.pid()),
    );
    owner.line("say more");
    owner.wait_for("re: more");
    assert!(!owner.stderr().contains("has a session open"));
    assert!(alive(owner.pid()) && alive(other.pid()));

    // A newcomer is told of the one the coordinator has; and when that one
    // ends, the session is the other's.
    let (code, _, err) = run(&mock, &dir, &[], "");
    assert_eq!(code, EXIT_IN_USE, "{err}");
    assert!(err.contains(&format!("pid {}", owner.pid())), "{err}");
    assert_eq!(owner.finish(), 0);
    wait_owner(&dir, other.pid());
    told(&mut other, "the only one here again");
    assert_eq!(other.finish(), 0);
}

/// Of two started together in a free directory, one owns the session and
/// the other is refused.
#[test]
fn two_started_together_resolve_to_one_owner() {
    let mock = echo();
    for round in 0..5 {
        let dir = project(&format!("race{round}"));
        let mut both: Vec<Piped> = (0..2)
            .map(|_| Piped::spawn(atelier(&mock.base_url(), &dir, &[])))
            .collect();
        wait_until("one of them to be refused", || {
            both.iter_mut()
                .any(|p| p.child.try_wait().unwrap().is_some())
        });
        let refused = both
            .iter_mut()
            .position(|p| p.child.try_wait().unwrap().is_some())
            .unwrap();
        let mut refused = both.remove(refused);
        let mut owner = both.remove(0);
        assert_eq!(refused.exit(), EXIT_IN_USE, "{}", refused.stderr());
        assert!(refused.stderr().contains(&format!("pid {}", owner.pid())));
        assert_eq!(wait_owner(&dir, owner.pid())["pid"], owner.pid());
        owner.line("say hi");
        owner.wait_for("re: hi");
        assert_eq!(owner.finish(), 0);
    }
}

/// `--take-over`: the owner is asked, stops, and says why on its way out;
/// the newcomer continues the saved conversation.
#[test]
fn take_over_stops_an_idle_owner_and_continues_its_session() {
    let mock = echo();
    let dir = project("takeover");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });

    let mut next = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    assert_eq!(owner.exit(), 0, "it left by itself: {}", owner.stderr());
    let said = owner.stderr();
    assert!(
        said.contains(&format!(
            "another atelier (pid {}) took this session over",
            next.pid()
        )),
        "{said}"
    );
    let now = wait_owner(&dir, next.pid());
    assert_eq!(now["kind"], "repl");
    next.wait_for("resumed session (2 message(s))");
    let err = next.stderr();
    assert!(
        err.contains(&format!(
            "took over the session of pid {} (it stopped when asked)",
            owner.pid()
        )),
        "{err}"
    );
    next.line("say two");
    next.wait_for("re: two");
    // The conversation went on from what was saved.
    let body = mock.body(1);
    assert!(
        body.contains("say one") && body.contains("re: one"),
        "{body}"
    );
    assert_eq!(next.finish(), 0);
    assert!(ateliers_in(&dir).is_empty());
}

/// Two newcomers that both take over: one of them ends up the owner, and
/// the other is told or stopped — never two at once.
#[test]
fn two_take_overs_at_once_leave_one_owner() {
    let mock = echo();
    let dir = project("two-takers");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    let mut takers: Vec<Piped> = (0..2)
        .map(|_| Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"])))
        .collect();
    assert_eq!(owner.exit(), 0, "{}", owner.stderr());
    // One of the two leaves: refused, or taken over in its turn.
    wait_until("one taker to leave", || {
        takers
            .iter_mut()
            .any(|p| p.child.try_wait().unwrap().is_some())
    });
    let left = takers
        .iter_mut()
        .position(|p| p.child.try_wait().unwrap().is_some())
        .unwrap();
    let mut left = takers.remove(left);
    let mut winner = takers.remove(0);
    let code = left.exit();
    assert!(
        code == EXIT_IN_USE || code == 0,
        "{code}: {}",
        left.stderr()
    );
    wait_owner(&dir, winner.pid());
    winner.line("say hi");
    winner.wait_for("re: hi");
    assert_eq!(ateliers_in(&dir), vec![winner.pid()]);
    assert_eq!(winner.finish(), 0);
}

/// The hard case: the owner is in the middle of a turn, running a command
/// that will not end, with a background job going. It cannot stop in time;
/// the newcomer gets the session anyway, and nothing of the old one's is
/// left in the process table.
#[test]
fn take_over_kills_a_running_command_and_a_background_job() {
    let mock = Mock::scripted(|_, body| {
        if last_user(body).contains("after") {
            return answer("re: after");
        }
        match has_tool_result(body) {
            false => tool_calls(&[(
                "call_bg",
                "bash",
                json!({"command": "echo $$ > bg.pid; exec sleep 600", "background": true}),
            )]),
            true => tool_calls(&[(
                "call_fg",
                "bash",
                json!({"command": "sleep 600 & echo $! > child.pid; echo $$ > fg.pid; wait"}),
            )]),
        }
    });
    let dir = project("busy");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("work");
    let (bg, fg, child) = (
        pid_in(&dir.join("bg.pid")),
        pid_in(&dir.join("fg.pid")),
        pid_in(&dir.join("child.pid")),
    );
    assert!(alive(bg) && alive(fg) && alive(child));

    let (code, _, err) = run(&mock, &dir, &[], "");
    assert_eq!(code, EXIT_IN_USE);
    assert!(
        err.contains("now: a turn in progress · 1 background job"),
        "{err}"
    );

    let mut next = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    wait_owner(&dir, next.pid());
    owner.exit();
    assert!(
        owner.stderr().contains("took this session over"),
        "{}",
        owner.stderr()
    );
    wait_until("the old owner's processes to be gone", || {
        !alive(bg) && !alive(fg) && !alive(child)
    });
    next.wait_for("took over the session of pid");
    next.line("say after");
    next.wait_for("re: after");
    assert_eq!(ateliers_in(&dir), vec![next.pid()]);
    assert_eq!(next.finish(), 0);
}

/// `atelier coordinator <cmd>` for the coordinator in `coord`.
fn coordinator(coord: &Path, cmd: &str) -> String {
    let out = Command::new(BIN)
        .args(["coordinator", cmd])
        .env("ATELIER_COORDINATOR_DIR", coord)
        .output()
        .expect("run atelier coordinator");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A subagent that runs as a process of its own is the owner's too: it and
/// the command it runs are gone after a take-over. The coordinator both
/// were joined to is not the owner's to stop: it stays, forgets the old
/// instance and its subagent, and has the new owner under the same name.
#[test]
fn take_over_stops_a_process_subagent_and_takes_its_place_among_the_instances() {
    let mock = Mock::scripted(|_, body| {
        let request: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let system = request["messages"][0]["content"]
            .as_str()
            .unwrap_or_default();
        if system.contains("general-purpose agent") {
            return tool_calls(&[(
                "call_sub",
                "bash",
                json!({"command": "echo $$ > sub.pid; sleep 600"}),
            )]);
        }
        if last_user(body).contains("after") {
            return answer("re: after");
        }
        tool_calls(&[(
            "call_task",
            "task",
            json!({"agent": "general", "prompt": "CHILD-TASK", "description": "wait",
                   "process": true}),
        )])
    });
    let dir = project("sub");
    let coord = coord_dir(&dir);
    let joined = |args: &[&str]| atelier(&mock.base_url(), &dir, args);
    let name = dir.file_name().unwrap().to_str().unwrap().to_string();
    let instances = || -> Vec<String> {
        let status = coordinator(&coord, "status");
        let lines = status.lines().skip(1);
        lines
            .filter(|l| l.contains(" — "))
            .map(str::to_string)
            .collect()
    };
    // The coordinator, less how long it has been up.
    let daemon = || -> String {
        let status = coordinator(&coord, "status");
        let first = status.lines().next().unwrap_or_default();
        first.split(", up").next().unwrap_or_default().to_string()
    };

    let mut owner = Piped::spawn(joined(&[]));
    wait_owner(&dir, owner.pid());
    owner.line("work");
    let command = pid_in(&dir.join("sub.pid"));
    let before = ateliers_in(&dir);
    assert_eq!(before.len(), 2, "the owner and its subagent: {before:?}");
    let subagent = *before.iter().find(|p| **p != owner.pid()).unwrap();
    wait_until("both to be instances", || instances().len() == 2);
    let was = daemon();
    assert!(was.contains("(pid "), "{was}");

    let mut next = Piped::spawn(joined(&["--take-over"]));
    wait_owner(&dir, next.pid());
    owner.exit();
    wait_until("the subagent and its command to be gone", || {
        !alive(subagent) && !alive(command)
    });
    next.line("say after");
    next.wait_for("re: after");
    assert_eq!(ateliers_in(&dir), vec![next.pid()]);
    // One instance, under the name the old owner had; the same coordinator.
    wait_until("the new owner to be the one instance", || {
        let now = instances();
        now.len() == 1 && now[0].starts_with(&format!("{name} — "))
    });
    assert_eq!(
        daemon(),
        was,
        "the coordinator was not the old owner's to stop"
    );
    assert_eq!(next.finish(), 0);
}

/// An owner that cannot be asked — stopped, here, so that it answers
/// nothing — is signalled, once it is certain to be the process the record
/// names.
#[test]
fn an_owner_that_does_not_answer_is_signalled() {
    let mock = echo();
    let dir = project("deaf");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    Command::new("kill")
        .args(["-STOP", &owner.pid().to_string()])
        .status()
        .unwrap();
    let mut next = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    wait_owner(&dir, next.pid());
    assert_eq!(owner.exit(), -1, "ended by a signal");
    next.wait_for("took over the session of pid");
    let err = next.stderr();
    assert!(
        err.contains("was terminated") || err.contains("had to be killed"),
        "{err}"
    );
    assert_eq!(next.finish(), 0);
}

/// `serve`'s client is the one to ask: `initialize` fails with the owner
/// described and the choices named, `session/take_over` makes one, and the
/// session is then the client's, resumed.
#[test]
fn serve_puts_the_choice_to_its_client() {
    let mock = echo();
    let dir = project("serve");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_idle(&dir);
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });

    // Leaving is the other choice.
    let mut client = Client::spawn(&mock, &dir, &[]);
    let refused = client.call("initialize", json!({}));
    assert_eq!(refused["error"]["code"], SESSION_IN_USE, "{refused}");
    let data = &refused["error"]["data"];
    assert_eq!(data["owner"]["pid"], owner.pid());
    assert_eq!(data["owner"]["kind"], "repl");
    assert_eq!(data["owner"]["busy"], false);
    assert_eq!(data["choices"], json!(["attach", "take_over", "cancel"]));
    let refused = client.call("turn/start", json!({"text": "hi"}));
    assert_eq!(refused["error"]["code"], SESSION_IN_USE, "{refused}");
    client.result("shutdown", json!({}));
    assert_eq!(client.piped.exit(), EXIT_CANCELLED);
    assert_eq!(record(&dir).unwrap()["pid"], owner.pid());

    let mut client = Client::spawn(&mock, &dir, &[]);
    let refused = client.call("initialize", json!({}));
    assert_eq!(refused["error"]["code"], SESSION_IN_USE, "{refused}");
    let taken = client.result("session/take_over", json!({}));
    assert_eq!(taken["took_over"], true);
    assert_eq!(owner.exit(), 0);
    let hello = client.result(
        "initialize",
        json!({"client": {"name": "ui", "version": "1"}}),
    );
    assert_eq!(hello["protocol"], 1);
    let history = client.result("session/history", json!({}));
    assert_eq!(history["total"], 2, "{history}");
    assert_eq!(record(&dir).unwrap()["kind"], "serve");

    // And a served session is taken from its client in turn: it is told.
    let mut next = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    let closed = client.notification("session/closed");
    assert_eq!(closed["reason"], "taken_over");
    assert!(
        closed["by"]
            .as_str()
            .unwrap()
            .contains(&next.pid().to_string())
    );
    assert_eq!(client.piped.exit(), 0);
    wait_owner(&dir, next.pid());
    // Who was driving it is said to whoever asks next.
    let (code, _, err) = run(&mock, &dir, &[], "");
    assert_eq!(code, EXIT_IN_USE);
    assert!(err.contains("the line REPL"), "{err}");
    assert_eq!(next.finish(), 0);

    // With the flag there is nothing to ask.
    let mut owner = Piped::repl(&mock, &dir, &[]);
    let mut client = Client::spawn(&mock, &dir, &["--take-over"]);
    client.result(
        "initialize",
        json!({"client": {"name": "ui", "version": "1"}}),
    );
    assert_eq!(owner.exit(), 0);
    let (code, _, err) = run(&mock, &dir, &[], "");
    assert_eq!(code, EXIT_IN_USE);
    assert!(err.contains("atelier serve, driven by ui 1"), "{err}");
    assert!(err.contains("ends that program's session"), "{err}");
    client.result("shutdown", json!({}));
    assert_eq!(client.piped.exit(), 0);
}

/// `--print --continue --take-over`: a script's way to carry a session on,
/// whoever has it.
#[test]
fn print_continue_takes_over_with_the_flag() {
    let mock = echo();
    let dir = project("print");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });
    let (code, out, err) = run(
        &mock,
        &dir,
        &["--continue", "--print", "--take-over", "say two"],
        "",
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("re: two"), "{out}");
    assert!(err.contains("took over the session of pid"), "{err}");
    assert_eq!(owner.exit(), 0);
    assert!(mock.body(1).contains("re: one"));
    assert!(ateliers_in(&dir).is_empty());
}

/// An editor's session cannot be asked either: `session/new` fails with the
/// owner named, unless the agent was started with `--take-over`.
#[test]
fn acp_refuses_a_directory_in_use_unless_told_to_take_over() {
    let mock = echo();
    let dir = project("acp");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    let new_session = |args: &[&str]| {
        let mut all = vec!["acp"];
        all.extend_from_slice(args);
        let mut client = Client {
            piped: Piped::spawn(atelier(&mock.base_url(), &dir, &all)),
            seen: 0,
            next_id: 0,
        };
        client.result("initialize", json!({"protocolVersion": 1}));
        let answer = client.call("session/new", json!({"cwd": &*dir, "mcpServers": []}));
        (client, answer)
    };
    let (mut client, refused) = new_session(&[]);
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("a session is already running"),
        "{refused}"
    );
    assert!(
        message.contains(&format!("pid {}", owner.pid())),
        "{refused}"
    );
    assert!(message.contains("atelier acp --take-over"), "{refused}");
    assert_eq!(client.piped.finish(), 0);
    assert_eq!(record(&dir).unwrap()["pid"], owner.pid());

    let (mut client, opened) = new_session(&["--take-over"]);
    assert!(opened["result"]["sessionId"].is_string(), "{opened}");
    assert_eq!(owner.exit(), 0);
    assert_eq!(record(&dir).unwrap()["kind"], "acp");
    assert_eq!(client.piped.finish(), 0);
}

/// An editor's second `session/new`, in another directory, is a session of
/// that directory's: the atelier that runs it (one the agent starts for
/// it) claims it, is refused it while another atelier has it, takes it
/// over with `--take-over`, and gives it up when the editor goes.
#[test]
fn acp_claims_the_directory_of_each_session_it_opens() {
    let mock = echo();
    let dir = project("acp-two");
    // Another project, under the same coordinator.
    let other = dir.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let real = other.canonicalize().unwrap();
    let owner_of = |path: &Path| -> Option<Value> {
        let real = path.canonicalize().unwrap();
        let claims = ask_coordinator(&dir, "claims", json!({ "dir": real }))?;
        let owner = claims["claims"][0]["owner"].clone();
        owner.is_object().then_some(owner)
    };
    let repl_in_other = || {
        let mut cmd = atelier(&mock.base_url(), &dir, &[]);
        cmd.current_dir(&other);
        let piped = Piped::spawn(cmd);
        wait_until("the REPL to own the other directory", || {
            owner_of(&other).is_some_and(|o| o["pid"] == piped.pid())
        });
        piped
    };
    let editor = |args: &[&str]| {
        let mut all = vec!["acp"];
        all.extend_from_slice(args);
        let mut client = Client {
            piped: Piped::spawn(atelier(&mock.base_url(), &dir, &all)),
            seen: 0,
            next_id: 0,
        };
        client.result("initialize", json!({"protocolVersion": 1}));
        client.result("session/new", json!({"cwd": &*dir, "mcpServers": []}));
        assert_eq!(owner_of(&dir).unwrap()["pid"], client.piped.pid());
        client
    };

    let mut owner = repl_in_other();
    let mut client = editor(&[]);
    let refused = client.call("session/new", json!({"cwd": real, "mcpServers": []}));
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("a session is already running"),
        "{refused}"
    );
    assert!(
        message.contains(&format!("pid {}", owner.pid())),
        "{refused}"
    );
    assert!(message.contains("atelier acp --take-over"), "{refused}");
    assert_eq!(owner_of(&other).unwrap()["pid"], owner.pid());

    // Free, it is the editor's — the atelier's that runs that session.
    assert_eq!(owner.finish(), 0);
    wait_until("the other directory to be free", || {
        owner_of(&other).is_none()
    });
    let opened = client.result("session/new", json!({"cwd": real, "mcpServers": []}));
    let session = opened["sessionId"].as_str().unwrap().to_string();
    let claim = owner_of(&other).expect("claimed");
    assert_eq!(claim["kind"], "acp");
    let runner = claim["pid"].as_u64().unwrap() as u32;
    assert_ne!(runner, client.piped.pid());
    assert_eq!(ateliers_in(&real), vec![runner]);
    let answer = client.result(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "say two"}]}),
    );
    assert_eq!(answer["stopReason"], "end_turn");
    assert!(client.piped.stdout().contains("re: two"));

    // The editor goes: both sessions are given up, and nothing is left.
    assert_eq!(client.piped.finish(), 0);
    wait_until("both directories to be free", || {
        owner_of(&dir).is_none() && owner_of(&other).is_none()
    });
    wait_until("the other session's atelier to be gone", || !alive(runner));

    // Told to take over, it does, for the second directory as for a first.
    let mut owner = repl_in_other();
    let mut client = editor(&["--take-over"]);
    let opened = client.result("session/new", json!({"cwd": real, "mcpServers": []}));
    let session = opened["sessionId"].as_str().unwrap().to_string();
    assert_eq!(owner.exit(), 0, "{}", owner.stderr());
    assert!(
        owner.stderr().contains("took this session over"),
        "{}",
        owner.stderr()
    );
    let claim = owner_of(&other).expect("claimed");
    assert_eq!(claim["kind"], "acp");
    let runner = claim["pid"].as_u64().unwrap() as u32;
    assert_ne!(runner, client.piped.pid());

    // Taken over in its turn, that session ends, and the editor's first
    // goes on.
    let mut cmd = atelier(&mock.base_url(), &dir, &["--take-over"]);
    cmd.current_dir(&other);
    let mut taker = Piped::spawn(cmd);
    wait_until("the taker to own the other directory", || {
        owner_of(&other).is_some_and(|o| o["pid"] == taker.pid())
    });
    wait_until("the other session's atelier to be gone", || !alive(runner));
    let gone = client.call(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "say three"}]}),
    );
    assert_eq!(gone["error"]["code"], -32002, "{gone}");
    assert_eq!(owner_of(&dir).unwrap()["pid"], client.piped.pid());
    assert_eq!(taker.finish(), 0);
    assert_eq!(client.piped.finish(), 0);
    wait_until("both directories to be free", || {
        owner_of(&dir).is_none() && owner_of(&other).is_none()
    });
}

/// One connection to a `serve --listen` socket: lines out, lines in.
struct Connection {
    stream: std::os::unix::net::UnixStream,
    reader: BufReader<std::os::unix::net::UnixStream>,
}

impl Connection {
    fn open(socket: &Path) -> Connection {
        let stream = std::os::unix::net::UnixStream::connect(socket).expect("connect");
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        Connection { stream, reader }
    }

    /// Send a request and return its answer, skipping notifications.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": method, "method": method, "params": params});
        writeln!(self.stream, "{request}").unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.reader.read_line(&mut line).unwrap() > 0,
                "closed before {method}'s answer"
            );
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == method {
                return message;
            }
        }
    }
}

/// A listener's connections are conversations of their own, several at
/// once: next to an owner they are not asked anything and leave its saved
/// session alone. Started with `--continue` they are about the saved
/// session, and the second one is told the first has it.
#[test]
fn listen_connections_own_the_session_only_with_continue() {
    let mock = echo();
    let dir = project("listen");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });
    let saved = std::fs::read(state_dir(&dir).join("session.json")).unwrap();

    let listen = |args: &[&str], name: &str| {
        let socket = dir.with_extension("run").join(name);
        let at = format!("unix:{}", socket.display());
        let mut all = vec!["serve", "--listen", &at];
        all.extend_from_slice(args);
        let listener = Piped::spawn(atelier(&mock.base_url(), &dir, &all));
        listener.wait_for("\"listening\"");
        (listener, socket)
    };
    let (_listener, socket) = listen(&[], "plain.sock");
    let (mut a, mut b) = (Connection::open(&socket), Connection::open(&socket));
    for c in [&mut a, &mut b] {
        let hello = c.call("initialize", json!({}));
        assert_eq!(hello["result"]["protocol"], 1, "{hello}");
    }
    let started = a.call("turn/start", json!({"text": "say aside"}));
    assert_eq!(started["result"]["turn"], 1, "{started}");
    wait_until("the turn to reach the model", || mock.requests() == 2);
    a.call("shutdown", json!({"force": true}));
    b.call("shutdown", json!({}));
    assert_eq!(
        std::fs::read(state_dir(&dir).join("session.json")).unwrap(),
        saved
    );
    assert_eq!(record(&dir).unwrap()["pid"], owner.pid());
    assert_eq!(owner.finish(), 0);

    let (_listener, socket) = listen(&["--continue"], "continue.sock");
    let (mut a, mut b) = (Connection::open(&socket), Connection::open(&socket));
    let hello = a.call("initialize", json!({}));
    assert_eq!(hello["result"]["protocol"], 1, "{hello}");
    let refused = b.call("initialize", json!({}));
    assert_eq!(refused["error"]["code"], SESSION_IN_USE, "{refused}");
    assert_eq!(refused["error"]["data"]["owner"]["kind"], "serve");
    let taken = b.call("session/take_over", json!({}));
    assert_eq!(taken["result"]["took_over"], true, "{taken}");
    let hello = b.call("initialize", json!({}));
    assert_eq!(hello["result"]["protocol"], 1, "{hello}");
    b.call("shutdown", json!({}));
}

// ------------------------------------------------ at a terminal

/// At a terminal the newcomer is told who has the session and asked, as
/// the `ask` tool asks: numbered lines, answered on the input line.
/// "Cancel" leaves everything as it was.
#[test]
fn the_question_is_asked_at_a_terminal_and_cancel_touches_nothing() {
    let mock = echo();
    let dir = project("ask");
    let mut owner = Term::owner(&mock, &dir, &[]);
    let before = record(&dir).unwrap();
    assert_eq!(before["kind"], "terminal");
    assert!(
        before["tty"].as_str().unwrap().starts_with("/dev/pts/"),
        "{before}"
    );

    let mut next = Term::start(&mock, &dir, &[]);
    next.wait_for("(answer with a number)");
    let asked = next.text();
    assert!(
        asked.contains("A session is already running in this directory:"),
        "{asked}"
    );
    assert!(
        asked.contains(&format!(
            "pid {} · the terminal interface on /dev/pts/",
            owner.pid()
        )),
        "{asked}"
    );
    assert!(asked.contains("now: idle"), "{asked}");
    assert!(asked.contains("? What do you want to do?"), "{asked}");
    assert!(asked.contains("Take over — stop that atelier"), "{asked}");
    assert!(
        asked.contains("3. Cancel — leave it alone and exit"),
        "{asked}"
    );
    // An answer that is none of the options is asked again.
    next.line("9");
    next.wait_for("is not one of the");
    next.line("cancel");
    assert_eq!(next.exit(), EXIT_CANCELLED);
    assert_eq!(record(&dir).unwrap(), before);
    assert_eq!(mock.requests(), 0);

    // Ctrl-C at the question is the same answer.
    let mut next = Term::start(&mock, &dir, &[]);
    next.wait_for("(answer with a number)");
    next.keys(b"\x03");
    assert_eq!(next.exit(), EXIT_CANCELLED);

    // The owner never noticed.
    owner.line("say one");
    owner.wait_for("re: one");
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// "Take over", answered at the question: the old terminal is left with a
/// line saying so and its shell back, and this one continues the session.
#[test]
fn take_over_from_the_question_leaves_the_old_terminal_a_line() {
    let mock = echo();
    let dir = project("ask-take");
    let mut owner = Term::owner(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });

    let mut next = Term::start(&mock, &dir, &["--foreground"]);
    next.wait_for("(answer with a number)");
    next.line("take over");
    assert_eq!(owner.exit(), 0);
    let left = owner.text();
    assert!(
        left.contains(&format!("another atelier (pid {} on /dev/pts/", next.pid())),
        "{left}"
    );
    assert!(left.contains("took this session over"), "{left}");
    next.wait_for("resumed session (2 message(s))");
    next.wait_for("/help for commands");
    wait_owner(&dir, next.pid());
    next.line("say two");
    next.wait_for("re: two");
    assert!(mock.body(1).contains("re: one"));
    next.line("/quit");
    assert_eq!(next.exit(), 0);
}

/// The owner ends while the question is on the screen: there is nothing
/// left to ask about, and the newcomer starts as on any other day — its
/// session in the background, and this terminal on it.
#[test]
fn the_owner_ending_while_the_question_is_up_starts_normally() {
    let mock = echo();
    let dir = project("gone");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    let mut next = Term::start(&mock, &dir, &[]);
    next.wait_for("(answer with a number)");
    assert_eq!(owner.finish(), 0);
    next.wait_for(&format!(
        "the other atelier (pid {}) has ended: starting normally",
        owner.pid()
    ));
    next.wait_for("/help for commands");
    let host = background(&dir);
    assert_ne!(host, next.pid());
    next.line("say hi");
    next.wait_for("re: hi");
    next.line("/stop");
    assert_eq!(next.exit(), 0);
    wait_until("the session to have ended", || !alive(host));
}

/// A terminal interface in the middle of a turn that will not stop — the
/// model has not answered — is not waited for: it gives its terminal back,
/// says why, and ends.
#[test]
fn a_terminal_owner_stuck_in_a_turn_still_gives_its_terminal_back() {
    let release = Arc::new(AtomicBool::new(false));
    let held = Arc::clone(&release);
    let mock = Mock::start(Arc::new(move |_, body, stream| {
        if last_user(body).contains("after") {
            let _ = stream.write_all(&answer("re: after"));
            return;
        }
        // The model that never answers.
        while !held.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(20));
        }
    }));
    let dir = project("stuck");
    let mut owner = Term::owner(&mock, &dir, &[]);
    owner.line("think forever");
    wait_until("the request to reach the model", || mock.requests() == 1);

    let mut next = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    assert_eq!(owner.exit(), 0);
    let left = owner.text();
    assert!(
        left.contains("stopping: another atelier is taking this session over"),
        "{left}"
    );
    assert!(left.contains("took this session over"), "{left}");
    wait_owner(&dir, next.pid());
    next.line("say after");
    next.wait_for("re: after");
    release.store(true, Ordering::SeqCst);
    assert_eq!(next.finish(), 0);
    assert!(ateliers_in(&dir).is_empty());
}

// ============================================================ remotes

/// A front end attached to an owner's socket: the embedding protocol,
/// spoken by hand.
struct Remote {
    stream: std::os::unix::net::UnixStream,
    /// Every message received so far, in order.
    log: Arc<Mutex<Vec<Value>>>,
    /// Set once the owner closed the connection.
    closed: Arc<AtomicBool>,
    seen: usize,
    next_id: u64,
    /// Its number among the owner's remotes (`initialize`).
    number: u64,
}

impl Remote {
    /// Connect to the socket of the session's owner in `dir`.
    fn connect(dir: &Path) -> Remote {
        let socket = record(dir).expect("an owner")["socket"]
            .as_str()
            .expect("with a socket")
            .to_string();
        let stream = std::os::unix::net::UnixStream::connect(&socket).expect("connect");
        let (log, closed) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(AtomicBool::new(false)),
        );
        let (sink, ended) = (Arc::clone(&log), Arc::clone(&closed));
        let reader = BufReader::new(stream.try_clone().unwrap());
        thread::spawn(move || {
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let message: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
                sink.lock().unwrap().push(message);
            }
            ended.store(true, Ordering::SeqCst);
        });
        Remote {
            stream,
            log,
            closed,
            seen: 0,
            next_id: 100,
            number: 0,
        }
    }

    /// Connect and attach, as a client that shows a command's terminal
    /// (`terminal`) or one that does not.
    fn attach(dir: &Path, terminal: bool) -> Remote {
        let mut remote = Remote::connect(dir);
        let hello = remote.result(
            "initialize",
            json!({"client": {"name": "test", "version": "1"}, "terminal": terminal}),
        );
        assert_eq!(hello["protocol"], 1, "{hello}");
        assert_eq!(hello["capabilities"]["shared"], true, "{hello}");
        remote.number = hello["shared"]["remote"].as_u64().expect("a number");
        remote
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stream, "{message}").expect("write to the owner");
    }

    /// The next message, from where the last look stopped, for which
    /// `want` holds; the others are skipped.
    fn next(&mut self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + PATIENCE;
        loop {
            {
                let log = self.log.lock().unwrap();
                while self.seen < log.len() {
                    let message = log[self.seen].clone();
                    self.seen += 1;
                    if want(&message) {
                        return message;
                    }
                }
            }
            assert!(
                !self.closed.load(Ordering::SeqCst) || self.seen < self.log.lock().unwrap().len(),
                "the owner closed the connection before {what}; received:\n{:#?}",
                self.log.lock().unwrap()
            );
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; received:\n{:#?}",
                self.log.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        // Answers are looked for from the start: one may have been passed
        // over while waiting for a notification.
        let deadline = Instant::now() + PATIENCE;
        loop {
            let log = self.log.lock().unwrap();
            let answer = log
                .iter()
                .find(|m| m["id"] == id && m.get("method").is_none());
            if let Some(answer) = answer {
                return answer.clone();
            }
            assert!(Instant::now() < deadline, "no answer to {method}: {log:#?}");
            drop(log);
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn result(&mut self, method: &str, params: Value) -> Value {
        let answer = self.call(method, params);
        assert!(answer.get("error").is_none(), "{method} failed: {answer}");
        answer["result"].clone()
    }

    /// The next notification `method`: its params.
    fn notification(&mut self, method: &str) -> Value {
        self.next(method, |m| m["method"] == method && m.get("id").is_none())["params"].clone()
    }

    /// The next request `method` the owner makes: the whole message.
    fn request(&mut self, method: &str) -> Value {
        self.next(method, |m| m["method"] == method && m.get("id").is_some())
    }

    /// Answer a request of the owner's.
    fn answer(&mut self, request: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}));
    }

    /// The text of the turn's answer: `event/text` up to `turn/ended`,
    /// whose params are returned with it.
    fn turn(&mut self) -> (String, Value) {
        let mut text = String::new();
        loop {
            let message = self.next("the turn's end", |m| {
                m["method"] == "event/text" || m["method"] == "turn/ended"
            });
            if message["method"] == "turn/ended" {
                return (text, message["params"].clone());
            }
            text.push_str(message["params"]["text"].as_str().unwrap_or_default());
        }
    }

    /// Wait for the owner to close the connection.
    fn closed(&self) {
        wait_until("the owner to close the connection", || {
            self.closed.load(Ordering::SeqCst)
        });
    }

    /// Whether a notification `method` was ever received.
    fn ever(&self, method: &str) -> bool {
        self.log
            .lock()
            .unwrap()
            .iter()
            .any(|m| m["method"] == method)
    }
}

impl Drop for Remote {
    /// Hang up: the reader's copy of the socket would keep it open.
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Wait until the owner in `dir` says no turn is running: a turn's answer
/// is on the screen a moment before the turn is over.
fn wait_idle(dir: &Path) {
    let mut asking = Remote::connect(dir);
    wait_until("the owner to be idle", || {
        asking.result("owner/status", json!({}))["busy"] == false
    });
}

/// A `bash` call that says it started (`started`) and waits for the test
/// to let it go (`go`).
fn gated_bash(id: &str) -> Vec<u8> {
    tool_calls(&[(
        id,
        "bash",
        json!({"command": "echo > started; while [ ! -e go ]; do sleep 0.02; done; echo released"}),
    )])
}

/// A remote is a second front end of the owner's session: it is shown the
/// conversation so far, then what happens as it happens, whoever typed;
/// what it sends is served as if typed at the owner's terminal, where it is
/// marked as the remote's; and its leaving ends nothing.
#[test]
fn a_remote_sees_the_conversation_and_drives_the_session() {
    let mock = echo();
    let dir = project("remote");
    let mut owner = Term::owner(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_idle(&dir);

    let mut remote = Remote::connect(&dir);
    // Before it has said who it is, it is nobody.
    let early = remote.call("turn/start", json!({"text": "hi"}));
    assert_eq!(early["error"]["code"], -32002, "{early}");
    let hello = remote.result(
        "initialize",
        json!({"client": {"name": "test", "version": "1"}}),
    );
    assert_eq!(hello["session"]["model"], "mock");
    assert_eq!(hello["session"]["cwd"], dir.display().to_string());
    assert!(
        hello["session"]["tools"]
            .as_array()
            .is_some_and(|t| !t.is_empty()),
        "{hello}"
    );
    assert_eq!(hello["shared"]["owner"]["pid"], owner.pid());
    assert_eq!(hello["shared"]["owner"]["kind"], "terminal");
    assert_eq!(hello["shared"]["busy"], false);
    // What a terminal's keys and screens ask for is said to be answered:
    // a front end asks for nothing the owner does not name.
    for can in ["workers", "unsteer", "loops", "typing", "stop"] {
        assert_eq!(hello["capabilities"][can], true, "{can}: {hello}");
    }
    let number = hello["shared"]["remote"].as_u64().unwrap();
    owner.wait_for(&format!("· remote {number} attached (test 1)"));
    let twice = remote.call("initialize", json!({}));
    assert_eq!(twice["error"]["code"], -32005, "{twice}");

    // The conversation so far.
    let history = remote.result("session/history", json!({}));
    assert_eq!(history["total"], 2, "{history}");
    assert_eq!(history["items"][0]["text"], "say one");
    assert_eq!(history["items"][1]["text"], "re: one");

    // A line of the remote's: a turn in the owner's session.
    let ran = remote.result("command/run", json!({"line": "say two", "start": true}));
    assert_eq!(ran["kind"], "prompt");
    assert_eq!(ran["handled"], true);
    assert_eq!(ran["turn"], 2, "the session's second turn: {ran}");
    let started = remote.notification("turn/started");
    assert_eq!(
        started,
        json!({"turn": 2, "text": "say two", "from": format!("remote-{number}")})
    );
    let (text, ended) = remote.turn();
    assert_eq!(text, "re: two");
    assert_eq!(ended["turn"], 2);
    assert_eq!(ended["status"], "completed");
    owner.wait_for(&format!("› say two  ← remote {number}"));
    owner.wait_for("re: two");
    assert!(mock.body(1).contains("re: one"), "one conversation");

    // A line typed at the owner's terminal: the remote sees it too.
    owner.line("say three");
    let started = remote.notification("turn/started");
    assert_eq!(
        started,
        json!({"turn": 3, "text": "say three", "from": "terminal"})
    );
    let (text, ended) = remote.turn();
    assert_eq!(
        (text.as_str(), &ended["status"]),
        ("re: three", &json!("completed"))
    );
    let history = remote.result("session/history", json!({}));
    assert_eq!(history["total"], 6, "{history}");

    // `turn/start`, as `serve` has it; and what a line is, without sending it.
    let started = remote.result("turn/start", json!({"text": "say four"}));
    assert_eq!(started, json!({"turn": 4}));
    assert_eq!(remote.turn().0, "re: four");
    let asked = remote.result("command/run", json!({"line": "say five"}));
    assert_eq!(
        asked,
        json!({"handled": false, "kind": "prompt", "text": "say five", "model": null})
    );
    assert_eq!(mock.requests(), 4);

    // Settings live in the owner's process and are changed there.
    let ran = remote.result("command/run", json!({"line": "/mode plan"}));
    assert_eq!(ran, json!({"handled": true, "kind": "handled"}));
    assert_eq!(
        remote.notification("event/input"),
        json!({"text": "/mode plan", "from": format!("remote-{number}")})
    );
    assert!(
        remote.notification("event/info")["text"]
            .as_str()
            .unwrap()
            .contains("mode: plan")
    );
    // What the session is has changed, and every remote is told.
    assert_eq!(remote.notification("session/updated")["mode"], "plan");
    let status = remote.result("session/status", json!({}));
    assert_eq!(status["mode"], "plan");
    assert_eq!(
        (&status["busy"], &status["remotes"]),
        (&json!(false), &json!(1))
    );
    owner.wait_for("· plan");
    // What belongs to the owner's terminal is said to.
    assert_eq!(
        remote.result("command/run", json!({"line": "/config"}))["kind"],
        "config"
    );
    assert_eq!(
        remote.result("command/run", json!({"line": "/quit"}))["kind"],
        "quit"
    );
    // What needs the session is answered from it.
    let usage = remote.result("usage/get", json!({}));
    assert_eq!(usage["total"]["requests"], 4, "{usage}");
    let settings = remote.result("settings/get", json!({}));
    assert!(
        settings["settings"]
            .as_array()
            .is_some_and(|s| !s.is_empty())
    );
    let unknown = remote.call("no/such", json!({}));
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");

    // Leaving ends the connection and nothing else.
    remote.result("shutdown", json!({}));
    remote.closed();
    owner.wait_for(&format!("· remote {number} detached"));
    owner.line("/mode auto-edit");
    owner.line("say six");
    owner.wait_for("re: six");
    assert_eq!(record(&dir).unwrap()["pid"], owner.pid());
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// An approval is put to the owner's terminal and to every remote, and
/// whoever answers first has answered: the others see it answered, and by
/// whom. A remote that attaches while one is waiting is asked too.
#[test]
fn an_approval_is_put_to_all_and_answered_by_the_first() {
    let mock = Mock::scripted(|_, body| match after_tool(body) {
        false => tool_calls(&[("call_1", "bash", json!({"command": "echo ran > ran.txt"}))]),
        true => answer("done"),
    });
    let dir = project("approve");
    let mut cmd = atelier(&mock.base_url(), &dir, &["--foreground"]);
    cmd.env_remove("ATELIER_APPROVE");
    let mut owner = Term::spawn(cmd);
    wait_owner(&dir, owner.pid());
    owner.wait_for("/help for commands");
    let mut a = Remote::attach(&dir, false);

    // Answered at a remote.
    owner.line("first");
    owner.wait_for("allow tool 'bash'?");
    let asked = a.request("approval/request");
    assert_eq!(asked["params"]["tool"], "bash");
    assert_eq!(
        asked["params"]["arguments"]["command"],
        "echo ran > ran.txt"
    );
    assert_eq!(asked["params"]["turn"], 1);
    // One that comes while it waits is brought up to date, and asked.
    let mut b = Remote::attach(&dir, false);
    assert_eq!(b.notification("turn/started")["text"], "first");
    let also = b.request("approval/request");
    assert_eq!(also["id"], asked["id"]);
    // An answer that is none leaves the question up.
    a.answer(&asked, json!({"decision": "maybe"}));
    a.answer(&asked, json!({"decision": "once"}));
    let told = b.notification("request/cancelled");
    assert_eq!(
        told,
        json!({"id": asked["id"], "reason": "answered", "by": format!("remote-{}", a.number),
               "decision": "once"})
    );
    owner.wait_for(&format!("↳ allowed once at remote {}", a.number));
    assert_eq!(a.turn().0, "done");
    assert_eq!(
        std::fs::read_to_string(dir.join("ran.txt")).unwrap(),
        "ran\n"
    );
    // The late one saw the rest of the turn as well.
    assert_eq!(b.turn().1["status"], "completed");

    // Answered at the owner's terminal: the remotes are told.
    std::fs::remove_file(dir.join("ran.txt")).unwrap();
    owner.line("second");
    let asked = a.request("approval/request");
    b.request("approval/request");
    // (Typed once the prompt is up, as a person would.)
    owner.wait_times("allow tool 'bash'?", 2);
    owner.keys(b"n");
    for remote in [&mut a, &mut b] {
        let told = remote.notification("request/cancelled");
        assert_eq!(
            told,
            json!({"id": asked["id"], "reason": "answered", "by": "terminal", "decision": "deny"})
        );
    }
    a.turn();
    assert!(!dir.join("ran.txt").exists(), "denied");
    // An answer that comes after is nobody's.
    b.answer(&asked, json!({"decision": "once"}));
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
    assert!(!dir.join("ran.txt").exists());
}

/// A question of the model's goes the same way.
#[test]
fn a_question_is_answered_at_a_remote_or_at_the_terminal() {
    let mock = Mock::scripted(|_, body| match after_tool(body) {
        false => tool_calls(&[(
            "call_1",
            "ask",
            json!({"question": "Which database?", "options": ["SQLite", "Postgres"]}),
        )]),
        true => answer("noted"),
    });
    let dir = project("question");
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut a = Remote::attach(&dir, false);
    let mut b = Remote::attach(&dir, false);

    owner.line("first");
    owner.wait_for("? Which database?");
    let asked = a.request("question/request");
    assert_eq!(asked["params"]["question"], "Which database?");
    a.answer(&asked, json!({"labels": ["Postgres"]}));
    let told = b.notification("request/cancelled");
    assert_eq!(told["by"], format!("remote-{}", a.number));
    assert_eq!(told["answer"], json!({"labels": ["Postgres"]}));
    owner.wait_for(&format!("↳ answered at remote {}: Postgres", a.number));
    assert_eq!(a.turn().0, "noted");
    assert!(mock.body(1).contains("Postgres"), "{}", mock.body(1));

    owner.line("second");
    let asked = b.request("question/request");
    owner.wait_times("? Which database?", 2);
    owner.line("1");
    let told = b.notification("request/cancelled");
    assert_eq!(
        told,
        json!({"id": asked["id"], "reason": "answered", "by": "terminal",
               "answer": {"labels": ["SQLite"]}})
    );
    b.turn();
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// A remote steers the running turn and stops it, as the keyboard does.
#[test]
fn a_remote_steers_and_interrupts_the_turn() {
    let mock = Mock::scripted(|n, body| {
        if last_user(body).contains("hold") && !after_tool(body) {
            return gated_bash(&format!("call_{n}"));
        }
        answer(&format!(
            "heard: {}",
            last_user(body).split_whitespace().last().unwrap_or("")
        ))
    });
    let dir = project("steer");
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Remote::attach(&dir, false);

    // Not without a turn.
    let none = remote.call("turn/steer", json!({"text": "x"}));
    assert_eq!(none["error"]["code"], -32003, "{none}");
    let none = remote.call("turn/interrupt", json!({}));
    assert_eq!(none["error"]["code"], -32003, "{none}");

    owner.line("hold");
    owner.wait_for("⚙ bash");
    wait_until("the command to start", || dir.join("started").exists());
    // The session is the turn's: what needs it waits or is refused.
    let busy = remote.call("command/run", json!({"line": "/help"}));
    assert_eq!(busy["error"]["code"], -32001, "{busy}");
    assert_eq!(busy["error"]["data"]["turn"], 1);
    let busy = remote.call("turn/start", json!({"text": "x"}));
    assert_eq!(busy["error"]["code"], -32001, "{busy}");
    let status = remote.result("session/status", json!({}));
    assert_eq!(
        (&status["busy"], &status["turn"]),
        (&json!(true), &json!(1))
    );
    let steered = remote.result("turn/steer", json!({"text": "and then lemons"}));
    assert_eq!(steered, json!({"turn": 1, "queued": 1}));
    owner.wait_for(&format!(
        "› and then lemons  (queued · remote {})",
        remote.number
    ));
    std::fs::write(dir.join("go"), "").unwrap();
    assert_eq!(
        remote.notification("event/delivered")["text"],
        "and then lemons"
    );
    let (text, ended) = remote.turn();
    assert_eq!(text, "heard: lemons");
    assert_eq!(ended["status"], "completed");

    // Stopped from the remote: the command on the owner's terminal is
    // killed, and the turn ends interrupted.
    std::fs::remove_file(dir.join("go")).unwrap();
    std::fs::remove_file(dir.join("started")).unwrap();
    let started = remote.result("turn/start", json!({"text": "hold"}));
    wait_until("the command to start", || dir.join("started").exists());
    let stopped = remote.result("turn/interrupt", json!({}));
    assert_eq!(stopped["turn"], started["turn"]);
    let (_, ended) = remote.turn();
    assert_eq!(ended["status"], "interrupted", "{ended}");
    owner.wait_for(&format!("! stopping… (asked at remote {})", remote.number));
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// What a program steers into a turn is a message for the model, whatever
/// it looks like: `/quit` and `/stop` sent that way end nothing, and no
/// other slash command runs — neither when the turn takes the message at
/// its next step, nor when the turn ends first and the message is the next
/// prompt. In the terminal's own process and in a background one.
#[test]
fn a_steered_message_is_never_run_as_a_command() {
    for background in [false, true] {
        let dir = project(if background { "steer-bg" } else { "steer-cmd" });
        let say = dir.join("say");
        let mock = Mock::start(Arc::new(move |n, body, stream| {
            let said = last_user(body);
            if said.contains("hold") && !after_tool(body) {
                let _ = stream.write_all(&gated_bash(&format!("call_{n}")));
                return;
            }
            // The answer that ends the turn comes when the test says.
            if said.contains("think") {
                while !say.exists() {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            let word = said.split_whitespace().last().unwrap_or("");
            let _ = stream.write_all(&answer(&format!("heard: {word}")));
        }));
        let mut owner = match background {
            false => Term::owner(&mock, &dir, &[]),
            true => Term::start(&mock, &dir, &[]),
        };
        let host = match background {
            false => owner.pid(),
            true => {
                owner.wait_for("remote control of the session of pid");
                self::background(&dir)
            }
        };
        let mut remote = Remote::attach(&dir, false);
        let me = format!("remote-{}", remote.number);
        let mode = remote.result("session/status", json!({}))["mode"].clone();
        assert_ne!(mode, "plan");

        // Taken by the turn: text, as the model gets it.
        let started = remote.result("turn/start", json!({"text": "hold"}));
        wait_until("the command to start", || dir.join("started").exists());
        for (queued, text) in [(1, "/quit"), (2, "/mode plan")] {
            let steered = remote.result("turn/steer", json!({ "text": text }));
            assert_eq!(steered, json!({"turn": started["turn"], "queued": queued}));
        }
        std::fs::write(dir.join("go"), "").unwrap();
        assert_eq!(remote.notification("event/delivered")["text"], "/quit");
        assert_eq!(remote.notification("event/delivered")["text"], "/mode plan");
        let (text, ended) = remote.turn();
        assert_eq!(
            (text.as_str(), &ended["status"]),
            ("heard: plan", &json!("completed"))
        );
        let sent = mock.body(mock.requests() - 1);
        assert!(
            sent.contains("/quit") && sent.contains("/mode plan"),
            "{sent}"
        );

        // Left by a turn that ended first: the next prompt, as it is — and
        // what waits behind it is that turn's.
        remote.result("turn/start", json!({"text": "think"}));
        wait_until("the request to reach the model", || mock.requests() == 3);
        for text in ["/stop", "/quit", "/new"] {
            remote.result("turn/steer", json!({ "text": text }));
        }
        std::fs::write(dir.join("say"), "").unwrap();
        let (text, _) = remote.turn();
        assert_eq!(text, "heard: think");
        let next = remote.notification("turn/started");
        assert_eq!(
            (&next["text"], &next["from"]),
            (&json!("/stop"), &json!(me))
        );
        assert_eq!(remote.notification("event/delivered")["text"], "/quit");
        assert_eq!(remote.notification("event/delivered")["text"], "/new");
        let (text, ended) = remote.turn();
        assert_eq!(
            (text.as_str(), &ended["status"]),
            ("heard: /new", &json!("completed"))
        );
        if !background {
            owner.wait_for(&format!("› /stop  ← remote {}", remote.number));
        }

        // Nothing ended, nothing was switched, and the conversation is the
        // one it was.
        let status = remote.result("session/status", json!({}));
        assert_eq!(
            (&status["mode"], &status["busy"]),
            (&mode, &json!(false)),
            "{status}"
        );
        assert!(alive(host));
        assert_eq!(record(&dir).unwrap()["pid"], host);
        let history = remote.result("session/history", json!({}));
        let texts: Vec<&str> = history["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect();
        assert!(texts.contains(&"heard: plan"), "{texts:?}");
        assert!(!owner.text().contains("mode: plan"), "{}", owner.text());

        // The same line as a command is a command; `/quit` there is the
        // front end's own to act on, and the session stays.
        assert_eq!(
            remote.result("command/run", json!({"line": "/quit"}))["kind"],
            "quit"
        );
        assert!(alive(host));
        drop(remote);
        owner.line(if background { "/stop" } else { "/quit" });
        assert_eq!(owner.exit(), 0);
        wait_until("the session's process to be gone", || !alive(host));
    }
}

/// A remote that goes away in the middle of the turn it started takes
/// nothing with it: the turn runs to its end, and is saved.
#[test]
fn a_remote_leaving_mid_turn_does_not_stop_the_turn() {
    let mock = Mock::scripted(|n, body| match has_tool_result(body) {
        false => gated_bash(&format!("call_{n}")),
        true => answer("finished without you"),
    });
    let dir = project("leave");
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Remote::attach(&dir, false);
    let number = remote.number;
    remote.result("turn/start", json!({"text": "work"}));
    wait_until("the command to start", || dir.join("started").exists());
    drop(remote);
    owner.wait_for(&format!("· remote {number} detached"));
    std::fs::write(dir.join("go"), "").unwrap();
    owner.wait_for("finished without you");
    wait_until("the turn to be saved", || {
        std::fs::read_to_string(state_dir(&dir).join("session.json"))
            .is_ok_and(|s| s.contains("finished without you"))
    });
    // And the next one is brought up to date from what was saved.
    let mut again = Remote::attach(&dir, false);
    // (Attached while the turn was still closing, it is sent the turn as
    // events and the history as of before it: the turn is in the history
    // once it has ended.)
    wait_until("the session to be idle", || {
        again.result("session/status", json!({}))["busy"] == false
    });
    let history = again.result("session/history", json!({}));
    let last = history["items"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["text"], "finished without you");
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// However the owner ends, its remotes find out: told when it could tell
/// (a quit, a take-over), cut off when it could not.
#[test]
fn remotes_learn_that_the_owner_is_gone() {
    let mock = echo();
    let dir = project("gone-owner");

    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Remote::attach(&dir, false);
    owner.line("/quit");
    assert_eq!(
        remote.notification("session/closed"),
        json!({"reason": "ended"})
    );
    remote.closed();
    assert_eq!(owner.exit(), 0);

    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Remote::attach(&dir, false);
    let mut next = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    let closed = remote.notification("session/closed");
    assert_eq!(closed["reason"], "taken_over");
    assert!(
        closed["by"]
            .as_str()
            .unwrap()
            .contains(&next.pid().to_string()),
        "{closed}"
    );
    remote.closed();
    assert_eq!(owner.exit(), 0);
    wait_owner(&dir, next.pid());
    // The new line REPL is a fresh owner with a fresh set of remotes.
    next.wait_for("type a message");
    let mut attached = Remote::attach(&dir, false);
    attached.result("turn/start", json!({"text":"say reattached"}));
    assert_eq!(attached.turn().0, "re: reattached");
    assert_eq!(next.finish(), 0);
    assert_eq!(attached.notification("session/closed")["reason"], "ended");

    let mut owner = Term::owner(&mock, &dir, &[]);
    let remote = Remote::attach(&dir, false);
    Command::new("kill")
        .args(["-9", &owner.pid().to_string()])
        .status()
        .unwrap();
    remote.closed();
    assert!(!remote.ever("session/closed"));
    assert_eq!(owner.exit(), -1);
}

/// A command that stops to ask is typed to from a remote that shows its
/// terminal. What is typed goes to the command and nowhere else: the
/// owner's terminal and the model see the command's output without it.
#[test]
fn a_command_is_typed_to_from_a_remote() {
    let mock = Mock::scripted(|_, body| match has_tool_result(body) {
        false => tool_calls(&[(
            "call_1",
            "bash",
            json!({"command": "printf 'Code: '; read -r code; echo \"got ${#code} characters\"",
                   "interactive": true}),
        )]),
        true => answer("thanks"),
    });
    let dir = project("typed");
    let mut owner = Term::owner(&mock, &dir, &[]);
    // Something on the input line: the keyboard is not handed over by
    // itself, and stays the owner's.
    owner.keys(b"x");
    let mut typist = Remote::attach(&dir, true);
    let mut watcher = Remote::attach(&dir, true);
    let plain = Remote::attach(&dir, false);

    typist.result("turn/start", json!({"text": "ask me"}));
    let started = typist.notification("event/command_started");
    assert_eq!(started["interactive"], true);
    let mut shown = String::new();
    while !shown.contains("Code: ") {
        shown.push_str(
            typist.notification("event/command_output")["data"]
                .as_str()
                .unwrap(),
        );
    }
    typist.result(
        "command/input",
        json!({"attached": true, "cols": 80, "rows": 24}),
    );
    typist.result("command/input", json!({"data": "sesame-4242\r"}));
    typist.notification("event/command_ended");
    let (text, ended) = typist.turn();
    assert_eq!(
        (text.as_str(), &ended["status"]),
        ("thanks", &json!("completed"))
    );
    // Once it is over there is nothing to type to.
    let late = typist.call("command/input", json!({"data": "x"}));
    assert_eq!(late["error"]["code"], -32006, "{late}");

    // The command ran with what was typed.
    let result = mock.body(1);
    assert!(result.contains("got 11 characters"), "{result}");
    // Nobody was sent it but the command: not the model, not the owner's
    // terminal, and the other remote only as the terminal's own echo.
    assert!(!result.contains("sesame-4242"), "{result}");
    owner.wait_for("thanks");
    assert!(!owner.text().contains("sesame-4242"), "{}", owner.text());
    watcher.notification("event/command_ended");
    let all = |remote: &Remote| -> String {
        let log = remote.log.lock().unwrap();
        log.iter()
            .filter(|m| m["method"] != "event/command_output")
            .map(Value::to_string)
            .collect()
    };
    assert!(!all(&typist).contains("sesame-4242"));
    assert!(!all(&watcher).contains("sesame-4242"));
    // A remote that did not ask for the terminal is shown none of it.
    wait_until("the turn to end for all", || plain.ever("turn/ended"));
    assert!(!plain.ever("event/command_started") && !plain.ever("event/command_output"));
    let saved = std::fs::read_to_string(state_dir(&dir).join("session.json")).unwrap();
    assert!(!saved.contains("sesame-4242"), "{saved}");
    owner.keys(b"\x7f");
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

// ================================================== remote control

/// The first choice at the question: this terminal becomes a second front
/// end of the session. It is shown the conversation so far, then what
/// happens; each terminal marks what the other typed; settings are changed
/// in the owner; leaving ends nothing; and the remote is nobody among the
/// coordinator's instances.
#[test]
fn remote_control_makes_a_second_terminal_of_the_same_session() {
    let mock = echo();
    let dir = project("control");
    let coord = coord_dir(&dir);
    let joined = |args: &[&str]| atelier(&mock.base_url(), &dir, args);
    let instances = || -> usize {
        let status = coordinator(&coord, "status");
        status.lines().skip(1).filter(|l| l.contains(" — ")).count()
    };
    let mut owner = Term::spawn(joined(&["--foreground"]));
    wait_owner(&dir, owner.pid());
    owner.wait_for("/help for commands");
    owner.line("say one");
    owner.wait_for("re: one");
    wait_idle(&dir);
    wait_until("the owner to be an instance", || instances() == 1);

    let mut remote = Term::spawn(joined(&[]));
    remote.wait_for("(answer with a number)");
    let asked = remote.text();
    assert!(
        asked.contains("1. Remote control — this terminal becomes a second front end"),
        "{asked}"
    );
    assert!(
        asked.contains("2. Take over") && asked.contains("3. Cancel"),
        "{asked}"
    );
    remote.line("1");
    remote.wait_for(&format!(
        "remote control of the session of pid {} on /dev/pts/",
        owner.pid()
    ));
    // The conversation so far.
    remote.wait_for("── the conversation so far ──");
    remote.wait_for("› say one");
    remote.wait_for("re: one");
    remote.wait_for("── now ──");
    remote.wait_for(&format!(" remote of pid {}", owner.pid()));
    owner.wait_for("attached (atelier ");

    // Typed at the remote: served by the owner, shown at both.
    remote.line("say two");
    remote.wait_for("re: two");
    owner.wait_for("› say two  ← remote ");
    owner.wait_for("re: two");
    // Typed at the owner: shown at the remote, as the other terminal's.
    owner.line("say three");
    remote.wait_for("› say three  ← the owner's terminal");
    remote.wait_for("re: three");
    assert_eq!(mock.requests(), 3);
    assert!(mock.body(2).contains("re: two"), "one conversation");

    // A setting is changed where it lives, and both strips show it.
    remote.line("/mode plan");
    remote.wait_for("mode: plan");
    remote.wait_for("· plan");
    owner.wait_for("› /mode plan  ← remote ");
    owner.wait_for("· plan");
    // A command typed at the owner's terminal is shown at the remote with
    // its output, as the other terminal's.
    owner.line("/mode ask-edits");
    remote.wait_for("› /mode ask-edits  ← the owner's terminal");
    remote.wait_for("mode: ask-edits");
    remote.wait_for("· ask-edits");
    // The settings screen is each terminal's own.
    remote.line("/config");
    remote.wait_for("atelier · settings · active backend");
    remote.keys(b"q");

    // One owner, one instance: the remote is nobody among them.
    assert_eq!(instances(), 1);
    assert_eq!(record(&dir).unwrap()["pid"], owner.pid());
    assert_eq!(ateliers_in(&dir).len(), 2);

    // Leaving ends the remote, and nothing else.
    remote.line("/quit");
    assert_eq!(remote.exit(), 0);
    owner.wait_for("detached");
    owner.line("/mode auto-edit");
    owner.line("say four");
    owner.wait_for("re: four");
    // Ctrl-D leaves too.
    let mut remote = Term::spawn(joined(&["--attach"]));
    remote.wait_for("re: four");
    remote.keys(b"\x04");
    assert_eq!(remote.exit(), 0);
    owner.wait_times("detached", 2);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
    coordinator(&coord, "stop");
}

/// `--attach`: the same without the question. From the remote terminal a
/// turn is steered and stopped and an approval answered — and one answered
/// at the owner's terminal is taken down at the remote.
#[test]
fn a_remote_terminal_answers_steers_and_stops() {
    let mock = Mock::scripted(|n, body| {
        let said = last_user(body);
        if after_tool(body) {
            return answer("done");
        }
        if said.contains("hold") {
            return gated_bash(&format!("call_{n}"));
        }
        if said.contains("run") {
            return tool_calls(&[("call_1", "bash", json!({"command": "echo ran >> ran.txt"}))]);
        }
        answer(&format!(
            "heard: {}",
            said.split_whitespace().last().unwrap_or("")
        ))
    });
    let dir = project("answers");
    let mut cmd = atelier(&mock.base_url(), &dir, &["--foreground"]);
    cmd.env_remove("ATELIER_APPROVE");
    let mut owner = Term::spawn(cmd);
    wait_owner(&dir, owner.pid());
    owner.wait_for("/help for commands");
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");

    // Asked of both; answered at the remote.
    owner.line("run it");
    owner.wait_for("allow tool 'bash'?");
    remote.wait_for("› run it  ← the owner's terminal");
    remote.wait_for("allow tool 'bash'?");
    remote.wait_for("approval needed [y/a/n]");
    remote.keys(b"y");
    owner.wait_for("↳ allowed once at remote ");
    remote.wait_for("done");
    assert_eq!(
        std::fs::read_to_string(dir.join("ran.txt")).unwrap(),
        "ran\n"
    );

    // Asked from the remote; answered at the owner's terminal.
    remote.line("run it again");
    remote.wait_times("allow tool 'bash'?", 2);
    owner.wait_times("allow tool 'bash'?", 2);
    owner.keys(b"n");
    remote.wait_for("↳ denied at the owner's terminal");
    remote.wait_times("done", 2);
    assert_eq!(
        std::fs::read_to_string(dir.join("ran.txt")).unwrap(),
        "ran\n"
    );

    // A line typed at the remote during a turn joins it.
    remote.line("/mode yolo");
    remote.wait_for("· yolo");
    remote.line("hold");
    wait_until("the command to start", || dir.join("started").exists());
    remote.wait_times("echo > started", 1);
    remote.line("and lemons");
    remote.wait_for("› and lemons  (queued)");
    owner.wait_for("› and lemons  (queued · remote ");
    // A command waits for the turn to end, and is served then.
    remote.line("/help");
    remote.wait_for("› /help  (queued)");
    assert!(!remote.text().contains("show this help"));
    std::fs::write(dir.join("go"), "").unwrap();
    remote.wait_for("heard: lemons");
    owner.wait_for("heard: lemons");
    remote.wait_for("show this help");

    // Ctrl-C at the remote stops the turn.
    std::fs::remove_file(dir.join("go")).unwrap();
    std::fs::remove_file(dir.join("started")).unwrap();
    remote.line("hold");
    wait_until("the command to start", || dir.join("started").exists());
    remote.wait_times("echo > started", 2);
    remote.keys(b"\x03");
    remote.wait_for("! stopping…");
    owner.wait_for("! stopping… (asked at remote ");
    // Both are back at their prompts: the next line is a turn of its own.
    owner.line("say after");
    owner.wait_for("heard: after");
    remote.wait_for("heard: after");
    remote.line("/quit");
    assert_eq!(remote.exit(), 0);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// A command that asks for something is typed to from the remote terminal
/// (Ctrl-T), and what is typed there is not shown at the owner's.
#[test]
fn a_remote_terminal_types_to_a_command() {
    let mock = Mock::scripted(|_, body| match after_tool(body) {
        false => tool_calls(&[(
            "call_1",
            "bash",
            json!({"command": "printf 'Code: '; read -r code; echo \"got ${#code} characters\""}),
        )]),
        true => answer("thanks"),
    });
    let dir = project("ctrl-t");
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");
    remote.line("ask me");
    remote.wait_for("⌨ the command is waiting for input: Code:");
    owner.wait_for("⌨ the command is waiting for input: Code:");
    remote.keys(b"\x14");
    remote.wait_for("your keys now go to the command");
    remote.keys(b"sesame-4242\r");
    remote.wait_for("thanks");
    owner.wait_for("thanks");
    assert!(
        mock.body(1).contains("got 11 characters"),
        "{}",
        mock.body(1)
    );
    assert!(!mock.body(1).contains("sesame-4242"));
    assert!(!owner.text().contains("sesame-4242"), "{}", owner.text());
    remote.line("/quit");
    assert_eq!(remote.exit(), 0);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// A remote terminal learns how the owner ended, says so, and exits; and a
/// remote terminal that dies in the middle of a turn takes nothing with it.
#[test]
fn a_remote_terminal_outlives_nothing_and_ends_nothing() {
    let mock = Mock::scripted(|n, body| {
        if after_tool(body) {
            return answer("finished anyway");
        }
        match last_user(body).contains("hold") {
            true => gated_bash(&format!("call_{n}")),
            false => answer("re"),
        }
    });
    let dir = project("ends");

    // The remote dies mid-turn: the turn goes on.
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");
    remote.line("hold");
    wait_until("the command to start", || dir.join("started").exists());
    Command::new("kill")
        .args(["-9", &remote.pid().to_string()])
        .status()
        .unwrap();
    assert_eq!(remote.exit(), -1);
    owner.wait_for("detached");
    std::fs::write(dir.join("go"), "").unwrap();
    owner.wait_for("finished anyway");

    // The owner quits: the remote says so and ends.
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("finished anyway");
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
    remote.wait_for("has quit: this remote has ended");
    remote.wait_for("atelier --continue");
    assert_eq!(remote.exit(), 0);

    // The owner is taken over: the remote says by whom.
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");
    let mut taker = Piped::spawn(atelier(&mock.base_url(), &dir, &["--take-over"]));
    remote.wait_for(&format!(
        "another atelier (pid {}) took the session over",
        taker.pid()
    ));
    assert_eq!(remote.exit(), 0);
    assert_eq!(owner.exit(), 0);
    wait_owner(&dir, taker.pid());
    assert_eq!(taker.finish(), 0);

    // The owner is killed: the remote notices, and says that too.
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");
    Command::new("kill")
        .args(["-9", &owner.pid().to_string()])
        .status()
        .unwrap();
    remote.wait_for("is gone without a word");
    assert_eq!(remote.exit(), 0);
    assert_eq!(owner.exit(), -1);
    assert!(ateliers_in(&dir).is_empty());
}

// ------------------------------------- a remote terminal, like the owner's

/// How often `needle` was drawn on `term` so far: a screen is drawn again
/// with every key.
fn drawn(term: &Term, needle: &str) -> usize {
    term.text().matches(needle).count()
}

/// The settings screen is every terminal's own. At a remote it is put up on
/// what the owner says the settings are, says what the session does behind
/// it, and what is changed on it is saved where the owner's screen saves
/// it: by the owner, in the project's file and the user's.
#[test]
fn a_remote_terminal_edits_the_settings_on_a_screen_of_its_own() {
    let mock = Mock::scripted(|n, body| {
        if after_tool(body) {
            return answer("finished");
        }
        match last_user(body).contains("hold") {
            true => gated_bash(&format!("call_{n}")),
            false => answer("re"),
        }
    });
    let dir = project("settings");
    let mut cmd = atelier(&mock.base_url(), &dir, &["--foreground"]);
    cmd.env_remove("ATELIER_APPROVE");
    let mut owner = Term::spawn(cmd);
    wait_owner(&dir, owner.pid());
    owner.wait_for("/help for commands");
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");

    // The session goes on behind the screen, and the screen says when it
    // waits for an answer: given on the normal screen, once this one is
    // left.
    remote.line("/config");
    remote.wait_for("atelier · settings · active backend openai");
    remote.wait_for("off (this session)");
    owner.line("hold");
    remote.wait_for("the session waits for your answer: leave this screen to give it");
    remote.keys(b"q");
    remote.wait_for("› hold  ← the owner's terminal");
    remote.wait_for("approval needed [y/a/n]");
    remote.keys(b"y");
    wait_until("the command to start", || dir.join("started").exists());
    std::fs::write(dir.join("go"), "").unwrap();
    remote.wait_for("finished");
    wait_idle(&dir);
    // Nothing was changed, so nothing was written.
    assert!(!dir.join("atelier.toml").exists());

    // The model and the context limit are edited, auto-approve and the
    // backend are switched; leaving the screen saves.
    let shown = drawn(&remote, "atelier · settings");
    remote.line("/config");
    remote.wait_times("atelier · settings", shown + 1);
    let erase = [0x7f_u8; 12];
    remote.keys(b"\r");
    remote.keys(&erase);
    remote.keys(b"tuned\rj j\r");
    remote.keys(&erase);
    remote.keys(b"9000\rjjj ");
    remote.wait_for("codex (user, next session)");
    remote.keys(b"s");
    // Auto-approve is the session's mode: switched, as `/mode` switches it.
    remote.wait_for("› /mode yolo");
    remote.wait_for("mode: yolo");
    owner.wait_for("› /mode yolo  ← remote ");
    remote.wait_for("· tuned ·");
    remote.wait_for("· yolo");
    owner.wait_for(" tuned ·");
    let saved = |file: &Path| std::fs::read_to_string(file).unwrap_or_default();
    let project_file = dir.join("atelier.toml");
    wait_until("the project's settings to be saved", || {
        let saved = saved(&project_file);
        saved.contains("model = \"tuned\"") && saved.contains("context_limit = 9000")
    });
    // Not a file's to switch every prompt off: the mode is this session's.
    assert!(!saved(&project_file).contains("approve"));
    let user_file = dir.join(".no-user-config/atelier/atelier.toml");
    wait_until("the user's settings to be saved", || {
        saved(&user_file).contains("backend = \"codex\"")
    });
    assert!(!saved(&project_file).contains("backend"));

    // The owner's own answer is what the next look at the screen shows.
    wait_idle(&dir);
    let shown = drawn(&remote, "9000");
    remote.line("/config");
    remote.wait_times("9000", shown + 1);
    remote.wait_for("on (this session)");
    remote.keys(b"q");

    remote.keys(b"\x04");
    assert_eq!(remote.exit(), 0);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// When the conversation a session holds is replaced — `/new`, `/resume`,
/// `/fork`, `/rewind`, at whichever terminal — every terminal on the
/// session shows what it holds now, as a terminal that attaches is shown
/// it, and after `/new` a line that says the conversation is new. A
/// program is told the same (`session/updated`'s `conversation`), and
/// reads `session/history` again.
#[test]
fn every_terminal_shows_the_conversation_that_replaced_the_one_it_showed() {
    for background in [false, true] {
        let mock = echo();
        let dir = project(if background { "swap-bg" } else { "swap" });
        // The first terminal is the owner's own, or one of two on a
        // session in the background.
        let mut first = match background {
            false => Term::owner(&mock, &dir, &[]),
            true => Term::start(&mock, &dir, &[]),
        };
        if background {
            first.wait_for("remote control of the session of pid");
        }
        let mut second = Term::start(&mock, &dir, &["--attach"]);
        second.wait_for("remote control of the session of pid");
        let mut program = Remote::attach(&dir, false);
        let replaced = |program: &mut Remote| {
            let updated = program.next("the conversation to be replaced", |m| {
                m["method"] == "session/updated" && m["params"]["conversation"].is_string()
            });
            updated["params"].clone()
        };
        let texts = |program: &mut Remote| -> Vec<String> {
            let history = program.result("session/history", json!({}));
            let items = history["items"].as_array().unwrap().iter();
            items
                .filter_map(|item| item["text"].as_str().map(str::to_string))
                .collect()
        };

        first.line("say one");
        first.wait_for("re: one");
        second.wait_for("re: one");
        wait_idle(&dir);
        let one = program.result("session/status", json!({}))["conversation_id"].clone();
        let one = one.as_str().expect("a saved conversation").to_string();

        // A new one, asked for at the second terminal.
        second.line("/new");
        for term in [&first, &second] {
            term.wait_for("── a new conversation ──");
        }
        let updated = replaced(&mut program);
        assert_eq!(updated["conversation"], "new", "{updated}");
        assert!(updated["conversation_id"].is_null(), "{updated}");
        assert_eq!(texts(&mut program), Vec::<String>::new());
        // (A change that replaces nothing says nothing of the conversation.)
        second.line("/mode plan");
        let updated = program.notification("session/updated");
        assert!(updated.get("conversation").is_none(), "{updated}");
        second.line("/mode auto-edit");
        second.wait_for("mode: auto-edit");

        first.line("say two");
        for term in [&first, &second] {
            term.wait_for("re: two");
        }
        wait_idle(&dir);

        // The first one again, asked for at the first terminal: both show
        // it from its start, and a prompt goes on from it.
        first.line(&format!("/resume {one}"));
        for term in [&first, &second] {
            term.wait_for(
                "── the conversation the session holds now ──\r\n› say one\r\nre: one\r\n",
            );
            term.wait_times("re: one", 2);
            // (Each came to a session with nothing to show yet.)
            term.wait_times("── now ──", 1);
        }
        let updated = replaced(&mut program);
        assert_eq!(updated["conversation"], "switched", "{updated}");
        assert_eq!(updated["conversation_id"], one.as_str(), "{updated}");
        assert_eq!(texts(&mut program), ["say one", "re: one"]);

        // A fork is another conversation that holds the same; a rewind to
        // before the first prompt, one that holds nothing.
        second.line("/fork");
        for term in [&first, &second] {
            term.wait_times("── the conversation the session holds now ──", 2);
            term.wait_times("re: one", 3);
        }
        let updated = replaced(&mut program);
        assert_eq!(updated["conversation"], "switched", "{updated}");
        assert_ne!(updated["conversation_id"], one.as_str(), "{updated}");
        first.line("/rewind 1 chat --confirm");
        for term in [&first, &second] {
            term.wait_for(
                "── the session holds another conversation now: nothing has been said in it \
                 yet ──",
            );
        }
        assert_eq!(replaced(&mut program)["conversation"], "switched");
        assert_eq!(texts(&mut program), Vec::<String>::new());

        drop(program);
        second.keys(b"\x04");
        assert_eq!(second.exit(), 0);
        first.line(if background { "/stop" } else { "/quit" });
        assert_eq!(first.exit(), 0);
    }
}

/// `git` in `dir`, with an identity of the test's and none of the
/// machine's configuration.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("HOME", dir.with_extension("home"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Make `dir` a repository on `main` with one commit, and return what a
/// worker will have made of it: a second commit ("add the second note"),
/// which the checkout does not have.
fn a_workers_commit(dir: &Path) -> String {
    git(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("notes"), "one\n").unwrap();
    git(dir, &["add", "notes"]);
    git(dir, &["commit", "-qm", "start"]);
    std::fs::write(dir.join("notes"), "one\ntwo\n").unwrap();
    git(dir, &["commit", "-qam", "add the second note"]);
    let result = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["reset", "-q", "--hard", "HEAD~1"]);
    result
}

/// A full screen at the terminal that owns the session takes the terminal,
/// not the session. What remotes ask is answered while it is up; a turn one
/// of them starts runs behind it, and the screen's title says so; what was
/// said meanwhile is the transcript the owner finds on leaving it; and what
/// the screen needs of the session — the settings saved, the list read
/// again — is done once the session is free.
#[test]
fn a_screen_at_the_owners_terminal_does_not_hold_the_remotes() {
    let dir = project("behind");
    let say = dir.join("say");
    let mock = Mock::start(Arc::new(move |n, body, stream| {
        let said = last_user(body);
        if said.contains("hold") && !after_tool(body) {
            let _ = stream.write_all(&gated_bash(&format!("call_{n}")));
            return;
        }
        // An answer that comes when the test says.
        while said.contains("think") && !say.exists() {
            thread::sleep(Duration::from_millis(10));
        }
        let _ = stream.write_all(&answer("done behind the screen"));
    }));
    let result = a_workers_commit(&dir);
    let id = "0123456789abcdef0123456789abcdef";
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Remote::attach(&dir, false);
    let setting = |remote: &mut Remote, key: &str| {
        let settings = remote.result("settings/get", json!({}));
        let entries = settings["settings"].as_array().expect("the settings");
        let entry = entries.iter().find(|e| e["key"] == key).expect(key);
        entry["value"].clone()
    };
    let release = |remote: &mut Remote, gate: &str| {
        std::fs::write(dir.join(gate), "").unwrap();
        let (text, ended) = remote.turn();
        assert_eq!(text, "done behind the screen");
        assert_eq!(ended["status"], "completed", "{ended}");
    };

    // The settings screen: a query, a setting read, a command and a turn
    // are served behind it.
    owner.line("/config");
    owner.wait_for("atelier · settings · active backend openai");
    assert_eq!(setting(&mut remote, "review.enabled"), false);
    assert!(remote.result("session/history", json!({}))["items"].is_array());
    let ran = remote.result("command/run", json!({ "line": "/help" }));
    assert_eq!(ran, json!({ "handled": true, "kind": "handled" }));
    remote.result("turn/start", json!({ "text": "hold" }));
    wait_until("the command to start", || dir.join("started").exists());
    owner.wait_for("· a turn is running");
    // Nothing is drawn under the screen.
    let echoed = format!("› hold  ← remote {}", remote.number);
    assert!(!owner.text().contains(&echoed), "{}", owner.text());
    // Left in the middle of the turn — with the review mode switched on —
    // the owner finds what happened, and the settings are saved once the
    // session is its own again.
    owner.keys(b"jjj q");
    owner.wait_for(&echoed);
    owner.wait_for("· the settings are saved when the turn ends");
    assert_eq!(
        remote.call("settings/get", json!({}))["error"]["code"],
        -32001
    );
    release(&mut remote, "go");
    owner.wait_for("done behind the screen");
    wait_until("the settings to be saved", || {
        setting(&mut remote, "review.enabled") == true
    });
    let saved = std::fs::read_to_string(dir.join("atelier.toml")).unwrap_or_default();
    assert!(saved.contains("[review]"), "{saved}");

    // The review screen: the list is asked for again during a turn, and
    // read when the turn is over — the screen is up again, with the
    // result that came meanwhile.
    let ran = remote.result("command/run", json!({ "line": "/mode delegate" }));
    assert_eq!(ran["handled"], true, "{ran}");
    owner.wait_for("mode: delegate");
    owner.line("/workers");
    owner.wait_for("Azusa workers  ·  main");
    owner.wait_for("No jobs or Git results yet.");
    let asked = mock.requests();
    remote.result("turn/start", json!({ "text": "think" }));
    wait_until("the request to reach the model", || mock.requests() > asked);
    owner.wait_for("local changes  ·  a turn is running");
    git(
        &dir,
        &["update-ref", &format!("refs/atelier/workers/{id}"), &result],
    );
    owner.keys(b"r");
    owner.wait_for("a turn is running: what you asked for is read when it ends");
    assert!(!owner.text().contains("add the second note"));
    release(&mut remote, "say");
    owner.wait_for("add the second note");
    // And a remote reads the same list while the screen shows it.
    let list = remote.result("workers/list", json!({}));
    assert!(list["results"].as_str().unwrap().starts_with(id), "{list}");
    assert!(alive(owner.pid()));

    // The session ended from elsewhere while a screen is up: the terminal
    // is given back as it was found, out of the alternate screen.
    owner.keys(b"q");
    let shown = drawn(&owner, "atelier · settings");
    owner.line("/config");
    owner.wait_times("atelier · settings", shown + 1);
    remote.result("session/stop", json!({}));
    assert_eq!(owner.exit(), 0);
    let raw = owner.raw();
    assert_eq!(
        raw.matches("\x1b[?1049h").count(),
        raw.matches("\x1b[?1049l").count(),
        "{}",
        owner.text()
    );
    assert!(raw.rfind("\x1b[?1049l") > raw.rfind("\x1b[?1049h"));
    owner.wait_for("this session was stopped");
}

/// The review screen of Azusa's jobs and results is every terminal's own
/// too: at a remote the list and the reports are read by the owner, and
/// the action chosen on the screen is a line to send like any other.
#[test]
fn a_remote_terminal_reviews_the_workers_on_a_screen_of_its_own() {
    let mock = echo();
    let dir = project("review");
    let git = |args: &[&str]| git(&dir, args);
    let result = a_workers_commit(&dir);
    let id = "0123456789abcdef0123456789abcdef";

    let mut owner = Term::owner(&mock, &dir, &["--mode", "delegate"]);
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");
    remote.line("/workers");
    remote.wait_for("Azusa workers  ·  main");
    remote.wait_for("No jobs or Git results yet.");

    // `r` reads the list again: the result that came meanwhile is on it.
    git(&["update-ref", &format!("refs/atelier/workers/{id}"), &result]);
    remote.keys(b"r");
    remote.wait_for("add the second note");
    remote.wait_for("t test   b rebase   m merge");
    // Enter reads its review, Esc is back on the list.
    let listed = drawn(&remote, "Enter review");
    remote.keys(b"\r");
    remote.wait_for("Commits");
    remote.wait_for("+two");
    remote.keys(b"\x1b");
    remote.wait_times("Enter review", listed + 1);
    // An action is a command put on the input line, to look at and send:
    // the merge asks before it moves the checkout, and is answered here.
    remote.keys(b"m");
    remote.wait_for(&format!("› /workers merge {id}"));
    remote.keys(b"\r");
    remote.wait_for("Fast-forward your checkout from");
    owner.wait_for("Fast-forward your checkout from");
    remote.line("2");
    wait_until("the checkout to have the result", || {
        std::fs::read_to_string(dir.join("notes")).is_ok_and(|notes| notes == "one\ntwo\n")
    });
    assert_eq!(git(&["rev-parse", "HEAD"]), result);

    // The same over the socket, for any front end; and what cannot be
    // read is an error, not a screen.
    wait_idle(&dir);
    let mut raw = Remote::attach(&dir, false);
    let list = raw.result("workers/list", json!({}));
    assert!(
        list["status"].as_str().unwrap().starts_with("## main"),
        "{list}"
    );
    assert_eq!(list["jobs"], "No Azusa jobs in this project.", "{list}");
    assert!(list["results"].as_str().unwrap().starts_with(id), "{list}");
    let log = raw.result("workers/view", json!({ "view": "log", "id": id }));
    assert!(log["text"].is_string(), "{log}");
    let unknown = "f".repeat(32);
    for (params, code) in [
        (json!({ "view": "everything", "id": id }), -32602),
        (json!({ "view": "diff" }), -32602),
        (json!({ "view": "diff", "id": unknown }), -32603),
    ] {
        let refused = raw.call("workers/view", params);
        assert_eq!(refused["error"]["code"], code, "{refused}");
    }

    // Without delegate mode there is nothing to browse: the screen does
    // not open, and the reason is said.
    remote.line("/mode auto-edit");
    remote.wait_for("mode: auto-edit");
    remote.line("/workers");
    remote.wait_for("Azusa workers need delegate mode");

    remote.keys(b"\x04");
    assert_eq!(remote.exit(), 0);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// Ctrl-C on an empty line does at a remote what it does at the owner's
/// terminal: it drops what waits for the turn — what this terminal sent to
/// it included — or else stops the turn, or else, between turns, ends the
/// `/loop`s. And nothing starts under the fingers of somebody typing at a
/// remote: a loop waits for the line to be sent or given up.
#[test]
fn a_remote_terminal_is_typed_at_and_interrupts_like_the_owners() {
    let mock = Mock::scripted(|n, body| {
        if after_tool(body) {
            return answer("finished");
        }
        match last_user(body).contains("hold") {
            true => gated_bash(&format!("call_{n}")),
            false => answer("all green"),
        }
    });
    let dir = project("keys");
    let mut owner = Term::owner(&mock, &dir, &[]);
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");

    // A line is under way at the remote: the loop does not run.
    remote.keys(b"hal");
    remote.wait_for("› hal");
    owner.line("/loop 10m look at the build");
    owner.wait_for("loop 1: every 10m");
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(mock.requests(), 0);
    // The line is given up: it does.
    remote.keys(b"\x7f\x7f\x7f");
    remote.wait_for("⏰ loop 1 (run 1 of 50): look at the build");
    remote.wait_for("all green");
    remote.line("/loop");
    remote.wait_for("1 of 50 runs, next in");
    // Between turns, Ctrl-C ends the loops.
    remote.keys(b"\x03");
    remote.wait_for("⏰ stopped 1 loop(s)");
    owner.wait_for("⏰ stopped 1 loop(s)");

    // During a turn, it first drops what waits for the turn...
    remote.line("hold");
    wait_until("the command to start", || dir.join("started").exists());
    remote.line("one more thing");
    owner.wait_for("› one more thing  (queued · remote ");
    remote.wait_for("1 queued for the turn");
    // (At the owner's terminal too, where the remote's message goes with
    // the rest, and the remote is told.)
    owner.keys(b"\x03");
    remote.wait_for("! dropped 1 queued message(s) at the owner's terminal");
    remote.line("another thing");
    owner.wait_for("› another thing  (queued · remote ");
    remote.keys(b"\x03");
    remote.wait_times("! dropped 1 queued message(s)", 2);
    owner.wait_for("! dropped 1 queued message(s) (asked at remote ");
    // ... and then, with nothing left to drop, stops the turn.
    remote.keys(b"\x03");
    remote.wait_for("! stopping…");
    wait_idle(&dir);
    let heard = |text: &str| (0..mock.requests()).any(|n| mock.body(n).contains(text));
    assert!(!heard("one more thing") && !heard("another thing"));

    // What is typed before the owner has said that a turn started is that
    // turn's, as it is at the owner's terminal: it does not wait for the
    // turn's end to become a prompt of its own.
    std::fs::remove_file(dir.join("started")).unwrap();
    remote.keys(b"hold on\rand then this\r");
    wait_until("the command to start", || dir.join("started").exists());
    owner.wait_for("› and then this  (queued · remote ");
    std::fs::write(dir.join("go"), "").unwrap();
    remote.wait_times("all green", 2);
    wait_idle(&dir);
    assert!(heard("and then this"));
    // Three turns: the loop's, the one that was stopped, and this one.
    remote.wait_for("· turn 3");
    assert!(!remote.text().contains("· turn 4"));

    // The same over the socket. With no turn there is nothing to take
    // back, and no loop to stop.
    let mut raw = Remote::attach(&dir, false);
    let none = raw.call("turn/unsteer", json!({}));
    assert_eq!(none["error"]["code"], -32003, "{none}");
    assert_eq!(
        raw.result("loops/stop", json!({})),
        json!({ "stopped": false })
    );
    let odd = raw.call("session/typing", json!({ "typing": "yes" }));
    assert_eq!(odd["error"]["code"], -32602, "{odd}");
    // A remote that leaves in the middle of a line holds nothing up.
    assert_eq!(
        raw.result("session/typing", json!({ "typing": true })),
        json!({})
    );
    owner.line("/loop 10m look again");
    owner.wait_for("loop 2: every 10m");
    thread::sleep(Duration::from_millis(600));
    assert!(!heard("look again"));
    drop(raw);
    remote.wait_for("⏰ loop 2 (run 1 of 50): look again");
    remote.wait_times("all green", 3);
    wait_idle(&dir);

    remote.keys(b"\x04");
    assert_eq!(remote.exit(), 0);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// A session with no terminal of its own has no screen to leave a line on
/// while nobody is looking: what it says between turns then — here, that a
/// background job ended — is kept for the next terminal that attaches, and
/// shown there with when it was. A program that was attached meanwhile was
/// sent the line as it came, and takes it from nobody.
#[test]
fn a_session_with_no_terminal_keeps_what_it_said_for_the_next_terminal() {
    let mock = Mock::scripted(|n, body| {
        let said = last_user(body);
        match said.split_whitespace().last() {
            _ if after_tool(body) => answer("started"),
            Some(gate) if gate.starts_with("go-") => tool_calls(&[(
                &format!("call_{n}"),
                "bash",
                json!({
                    "command": format!("while [ ! -e {gate} ]; do sleep 0.02; done"),
                    "background": true,
                }),
            )]),
            _ => answer("re"),
        }
    });
    let dir = project("bare");
    let _guard = Managed(&dir);
    let mut manager = Term::start(&mock, &dir, &["manager"]);
    manager.wait_for("Atelier Manager");
    manager.keys(b"n\r");
    manager.wait_for("Background session ready");
    let owner = record(&dir).unwrap();
    assert_eq!(owner["kind"], "managed");

    let mut raw = Remote::attach(&dir, false);
    for gate in ["go-one", "go-two"] {
        raw.result("turn/start", json!({ "text": format!("work {gate}") }));
        let (_, ended) = raw.turn();
        assert!(ended["error"].is_null(), "{ended}");
    }
    let ended = |m: &Value, job: &str| {
        m["method"] == "event/idle"
            && m["params"]["text"]
                .as_str()
                .is_some_and(|text| text.contains(job))
    };
    // A program is told as it happens, and no terminal was attached: the
    // line is kept. Then nobody is attached at all.
    std::fs::write(dir.join("go-one"), "").unwrap();
    let said = raw.next("the first job's end", |m| ended(m, "job 1 finished"));
    assert_eq!(said["params"]["kind"], "info", "{said}");
    assert!(said["params"].get("ago_ms").is_none(), "{said}");
    drop(raw);
    let mut asking = Remote::connect(&dir);
    wait_until("the remote to be gone", || {
        asking.result("owner/status", json!({}))["remotes"] == 0
    });
    std::fs::write(dir.join("go-two"), "").unwrap();
    wait_until("the second job to end", || {
        asking.result("owner/status", json!({}))["jobs"] == 0
    });

    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("s ago, with no terminal attached ──");
    remote.wait_for("job 1 finished");
    remote.wait_for("job 2 finished");
    let shown = remote.text();
    assert!(
        shown.find("with no terminal attached") < shown.find("job 1 finished"),
        "{shown}"
    );
    remote.keys(b"\x04");
    assert_eq!(remote.exit(), 0);
    // It was said once: the next terminal has the conversation to read.
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session");
    remote.line("anything else?");
    remote.wait_for("· turn 3");
    wait_idle(&dir);
    assert_eq!(drawn(&remote, "with no terminal attached"), 0);
    assert_eq!(drawn(&remote, "finished (exit"), 0);
    remote.keys(b"\x04");
    assert_eq!(remote.exit(), 0);

    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
}

/// Plain `atelier`: the terminal is a remote of a session in the
/// background, and the settings screen is as much its own there — read
/// from the session's process, and saved by it.
#[test]
fn a_remote_terminal_of_a_background_session_has_the_settings_screen() {
    let mock = echo();
    let dir = project("bg-settings");
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    assert_ne!(host, term.pid());
    term.line("/config");
    term.wait_for("atelier · settings · active backend openai");
    term.keys(b"jj\r");
    term.keys(&[0x7f_u8; 12]);
    term.keys(b"7000\rs");
    let project_file = dir.join("atelier.toml");
    wait_until("the project's settings to be saved", || {
        std::fs::read_to_string(&project_file)
            .is_ok_and(|saved| saved.contains("context_limit = 7000"))
    });
    // The session took it at once, as it does from a screen of its own.
    wait_idle(&dir);
    let mut raw = Remote::attach(&dir, false);
    let settings = raw.result("settings/get", json!({}));
    let limit = settings["settings"]
        .as_array()
        .and_then(|all| all.iter().find(|s| s["key"] == "defaults.context_limit"))
        .map(|s| s["value"].clone());
    assert_eq!(limit, Some(json!(7000)), "{settings}");
    drop(raw);
    // And the session goes on, for the terminal that looked.
    term.line("say one");
    term.wait_for("re: one");
    wait_idle(&dir);
    term.line("/stop");
    assert_eq!(term.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
}

/// `--attach` where it cannot be had: an owner that takes no remote is
/// left alone, with the reason; and with no session running there is
/// nothing to attach to, so the run starts as it would without the flag.
#[test]
fn attach_needs_an_owner_that_takes_remotes() {
    let mock = echo();
    let dir = project("no-remote");
    let mut owner = Client::spawn(&mock, &dir, &[]);
    owner.result("initialize", json!({}));
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    assert_eq!(remote.exit(), EXIT_IN_USE);
    // The PTY reader may still be draining the child's last output.
    remote.wait_for("it takes no remote. Attach to a terminal, REPL or background session");
    let said = remote.text();
    assert!(
        said.contains(&format!("pid {}", owner.piped.pid())),
        "{said}"
    );
    // The question does not offer it either, and says why.
    let mut asking = Term::start(&mock, &dir, &[]);
    asking.wait_for("(answer with a number)");
    let asked = asking.text();
    assert!(!asked.contains("Remote control —"), "{asked}");
    assert!(
        asked.contains("1. Take over") && asked.contains("2. Cancel"),
        "{asked}"
    );
    assert!(
        asked.contains(
            "(remote control is not offered: only terminal, REPL and background sessions take remotes)"
        ),
        "{asked}"
    );
    asking.line("2");
    assert_eq!(asking.exit(), EXIT_CANCELLED);
    // `serve --attach` is told the same.
    let (code, out, err) = run(&mock, &dir, &["serve", "--attach"], "");
    assert_eq!(code, EXIT_IN_USE, "{err}");
    assert!(
        out.is_empty() && err.contains("it takes no remote"),
        "{err}"
    );
    owner.result("shutdown", json!({}));
    assert_eq!(owner.piped.exit(), 0);

    let mut alone = Term::start(&mock, &dir, &["--attach", "--foreground"]);
    alone.wait_for("/help for commands");
    wait_owner(&dir, alone.pid());
    alone.line("/quit");
    assert_eq!(alone.exit(), 0);
}

/// A program attaches through `serve`: with `--attach`, or by choosing
/// `session/attach` when its `initialize` was refused. From there it speaks
/// to the owner, and its going away ends nothing.
#[test]
fn serve_attaches_its_client_to_the_running_session() {
    let mock = echo();
    let dir = project("serve-attach");
    let mut owner = Term::owner(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_idle(&dir);

    let mut client = Client::spawn(&mock, &dir, &[]);
    let refused = client.call("initialize", json!({}));
    assert_eq!(refused["error"]["code"], SESSION_IN_USE, "{refused}");
    let data = &refused["error"]["data"];
    assert_eq!(data["choices"], json!(["attach", "take_over", "cancel"]));
    assert_eq!(data["owner"]["remote"], true);
    assert_eq!(
        client.result("session/attach", json!({})),
        json!({"attached": true})
    );
    let hello = client.result(
        "initialize",
        json!({"client": {"name": "ui", "version": "2"}}),
    );
    assert_eq!(hello["capabilities"]["shared"], true, "{hello}");
    assert_eq!(hello["shared"]["owner"]["pid"], owner.pid());
    owner.wait_for("attached (ui 2)");
    let history = client.result("session/history", json!({}));
    assert_eq!(history["total"], 2);
    let started = client.result("turn/start", json!({"text": "say two"}));
    assert_eq!(started["turn"], 2);
    assert_eq!(
        client.notification("turn/started")["from"],
        hello["shared"]["remote"]
            .as_u64()
            .map(|n| format!("remote-{n}"))
            .unwrap()
    );
    assert_eq!(client.notification("event/text")["text"], "re: two");
    assert_eq!(client.notification("turn/ended")["status"], "completed");
    owner.wait_for("re: two");
    // Its shutdown is a detach.
    client.result("shutdown", json!({}));
    assert_eq!(client.piped.exit(), 0);
    owner.wait_for("detached");
    assert_eq!(record(&dir).unwrap()["pid"], owner.pid());

    // With the flag there is nothing to choose; and a client that just
    // goes away is a remote that left.
    let mut client = Client::spawn(&mock, &dir, &["--attach"]);
    let hello = client.result("initialize", json!({}));
    assert_eq!(hello["shared"]["owner"]["kind"], "terminal");
    assert_eq!(client.piped.finish(), 0);
    owner.wait_times("detached", 2);
    // And the owner's end is the relay's.
    let mut client = Client::spawn(&mock, &dir, &["--attach"]);
    client.result("initialize", json!({}));
    owner.line("/quit");
    assert_eq!(client.notification("session/closed")["reason"], "ended");
    assert_eq!(client.piped.exit(), 0);
    assert_eq!(owner.exit(), 0);
}

/// What claiming the session adds to a start, measured: `--print` runs
/// against the mock, each to its end, with and without the claim. Ignored,
/// since it only prints numbers (`docs/coordinator.md` has them):
///
/// ```sh
/// cargo test --release --test own the_claim_adds -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: prints how long starts take, asserts nothing tight"]
fn the_claim_adds_little_to_a_start() {
    const RUNS: usize = 25;
    let mock = echo();
    let dir = project("timing");
    let time = |args: &[&str], off: bool| -> Duration {
        let mut cmd = atelier(&mock.base_url(), &dir, args);
        if off {
            cmd.env("ATELIER_NO_COORDINATOR", "1");
        }
        let started = Instant::now();
        let out = cmd.stdin(Stdio::null()).output().expect("run atelier");
        let took = started.elapsed();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        took
    };
    let report = |what: &str, mut runs: Vec<Duration>| -> Duration {
        runs.sort();
        let median = runs[runs.len() / 2];
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        eprintln!(
            "{what:<52} median {:6.1} ms   min {:6.1} ms   max {:6.1} ms",
            ms(median),
            ms(runs[0]),
            ms(runs[runs.len() - 1])
        );
        median
    };
    // Warm everything up once: the binary in the page cache, a coordinator.
    time(&["--print", "--continue", "say warm"], false);

    let off = report(
        "no coordinator at all (ATELIER_NO_COORDINATOR)",
        (0..RUNS)
            .map(|_| time(&["--print", "--continue", "say x"], true))
            .collect(),
    );
    let unclaimed = report(
        "coordinator running, one-shot --print (no claim)",
        (0..RUNS)
            .map(|_| time(&["--print", "say x"], false))
            .collect(),
    );
    let warm = report(
        "coordinator running, --print --continue (claim)",
        (0..RUNS)
            .map(|_| time(&["--print", "--continue", "say x"], false))
            .collect(),
    );
    let cold = report(
        "no coordinator yet, --print --continue (starts one)",
        (0..RUNS)
            .map(|_| {
                stop_coordinator(&dir);
                time(&["--print", "--continue", "say x"], false)
            })
            .collect(),
    );
    let ms = |a: Duration, b: Duration| (a.as_secs_f64() - b.as_secs_f64()) * 1000.0;
    eprintln!(
        "the claim, coordinator running:  {:+.1} ms",
        ms(warm, unclaimed)
    );
    eprintln!(
        "the claim, starting coordinator: {:+.1} ms",
        ms(cold, unclaimed)
    );
    eprintln!("coordinator on vs off:           {:+.1} ms", ms(warm, off));
    // Loose bounds only: this is a measurement, not a race.
    assert!(warm < unclaimed + Duration::from_millis(500));
    assert!(cold < unclaimed + Duration::from_secs(2));
}

fn board(mock: &Mock, dir: &Path) -> Value {
    let out = atelier(&mock.base_url(), dir, &["manager", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn manager_observes_each_owner_once_without_registering_or_attaching() {
    let mock = echo();
    let dir = project("board");
    assert_eq!(board(&mock, &dir), json!({"connected":false,"sessions":[]}));
    assert!(coordinator_pid(&dir).is_none());
    let mut owner = Term::owner(&mock, &dir, &[]);
    let other = project("second");
    let mut cmd = atelier(&mock.base_url(), &other, &[]);
    cmd.env("ATELIER_COORDINATOR_DIR", coord_dir(&dir));
    let mut repl = Piped::spawn(cmd);
    repl.wait_for("type a message");
    wait_until("two sessions", || {
        board(&mock, &dir)["sessions"].as_array().unwrap().len() == 2
    });
    let view = board(&mock, &dir);
    let entries = view["sessions"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let a = entries.iter().find(|e| e["pid"] == owner.pid()).unwrap();
    let b = entries.iter().find(|e| e["pid"] == repl.pid()).unwrap();
    assert_eq!(a["kind"], "terminal");
    assert_eq!(a["remote"], true);
    assert_eq!(a["model"], "mock");
    assert_eq!(b["kind"], "repl");
    assert_eq!(b["remote"], true);
    assert!(!owner.text().contains("attached"));
    assert_eq!(mock.requests(), 0);
    repl.line("/quit");
    assert_eq!(repl.exit(), 0);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

#[test]
fn remote_work_cannot_consume_a_repl_line_as_approval() {
    let mock = Mock::scripted(|_, body| {
        if last_user(body).ends_with("another turn") {
            return answer("piped prompt");
        }
        if after_tool(body) {
            return answer("handled");
        }
        tool_calls(&[("cmd", "bash", json!({"command":"echo ran > unexpected"}))])
    });
    let dir = project("repl-approval");
    let mut cmd = atelier(&mock.base_url(), &dir, &[]);
    cmd.env_remove("ATELIER_APPROVE");
    let mut owner = Piped::spawn(cmd);
    owner.wait_for("type a message");
    let mut remote = Remote::attach(&dir, false);
    remote.result("turn/start", json!({"text":"run"}));
    let ask = remote.request("approval/request");
    owner.line("another turn"); // 'a' would approve for all future calls too
    owner.wait_for("Reply from Atelier Manager");
    remote.answer(&ask, json!({"decision":"deny"}));
    assert_eq!(remote.turn().0, "handled");
    assert_eq!(remote.turn().0, "piped prompt");
    assert_eq!(owner.finish(), 0);
    assert!(!dir.join("unexpected").exists());
}

#[test]
fn manager_answers_repl_and_leaves_piped_prompts_in_order() {
    let mock = Mock::scripted(|_, body| {
        let prompt = last_user(body);
        if !prompt.ends_with("pick") {
            let text = prompt.lines().last().unwrap_or_default();
            return answer(&format!("received {text}"));
        }
        if after_tool(body) {
            return answer("answer recorded");
        }
        tool_calls(&[(
            "q",
            "ask",
            json!({"question":"Which one?", "options":["first", "second"]}),
        )])
    });
    let dir = project("manager-repl");
    let mut owner = Piped::repl(&mock, &dir, &[]);
    owner.line("pick");
    owner.wait_for("? Which one?");
    let mut manager = Term::start(&mock, &dir, &["manager"]);
    manager.wait_for("1 waiting");
    manager.keys(b"\r");
    manager.wait_for("? Which one?");
    manager.line("2");
    owner.wait_for("answered at remote");
    manager.wait_for("answer recorded");
    manager.line("remote work");
    owner.wait_for("received remote work");
    manager.keys(b"\x04");
    manager.wait_for("Back in Manager");
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
    owner.line("local one");
    owner.line("local two");
    owner.line("/config");
    assert_eq!(owner.finish(), 0);
    let output = owner.stdout();
    assert!(output.contains("received local one"), "{output}");
    assert!(output.contains("received local two"), "{output}");
    assert!(output.contains("settings:"), "{output}");
    assert!(!output.contains("\x1b[?25"), "{output}");
    assert_eq!(mock.requests(), 5);
    assert!(mock.body(1).contains("second"));
}

#[test]
fn manager_answers_an_existing_question_detaches_and_starts_another_turn() {
    let mock = Mock::scripted(|_, body| {
        if last_user(body).contains("another") {
            return answer("second reply");
        }
        if after_tool(body) {
            return answer("answer recorded");
        }
        tool_calls(&[(
            "q",
            "ask",
            json!({"question":"Which database?", "options":["SQLite", "Postgres"]}),
        )])
    });
    let dir = project("manager");
    let mut owner = Term::owner(&mock, &dir, &[]);
    owner.line("first");
    owner.wait_for("? Which database?");
    let mut manager = Term::start(&mock, &dir, &["manager"]);
    manager.wait_for("Atelier Manager");
    manager.wait_for("Which database?");
    manager.wait_for("1 waiting");
    manager.keys(b"\r");
    manager.wait_for("remote control of the session");
    manager.wait_for("? Which database?");
    manager.line("2");
    owner.wait_for("answered at remote");
    manager.wait_for("answer recorded");
    manager.keys(b"\x04");
    owner.wait_for("remote 1 detached");
    manager.wait_for("Back in Manager");
    manager.wait_for("Last prompt   first");
    manager.line("manother");
    owner.wait_for("second reply");
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
    assert!(alive(owner.pid()));
    assert!(mock.body(1).contains("Postgres"));
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

#[test]
fn manager_opens_a_waiting_approval_and_leaves_the_decision_to_the_user() {
    let mock = Mock::scripted(|_, body| match after_tool(body) {
        false => tool_calls(&[("cmd", "bash", json!({"command":"echo approval > decision"}))]),
        true => answer("done"),
    });
    let dir = project("decision");
    let mut cmd = atelier(&mock.base_url(), &dir, &["--foreground"]);
    cmd.env_remove("ATELIER_APPROVE");
    let mut owner = Term::spawn(cmd);
    owner.wait_for("/help for commands");
    owner.line("please run");
    owner.wait_for("allow tool 'bash'?");
    let mut manager = Term::start(&mock, &dir, &["manager"]);
    manager.wait_for("Allow tool 'bash'?");
    assert!(!dir.join("decision").exists());
    manager.keys(b"\r");
    manager.wait_for("approval needed [y/a/n]");
    manager.keys(b"n");
    owner.wait_for("denied at remote");
    manager.wait_for("done");
    manager.keys(b"\x04q");
    assert_eq!(manager.exit(), 0);
    assert!(!dir.join("decision").exists());
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

/// Keep a detached owner from outliving a failed test.
struct Managed<'a>(&'a Path);

impl Drop for Managed<'_> {
    fn drop(&mut self) {
        if let Some(owner) = record(self.0)
            && owner["kind"] == "managed"
            && let Some(socket) = owner["socket"].as_str()
            && let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket)
        {
            let request = json!({"id":1,"jsonrpc":"2.0","method":"session/yield","params":{"by":"test cleanup"}});
            let _ = writeln!(stream, "{request}");
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline && record(self.0).is_some() {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[test]
fn manager_launches_a_session_that_survives_the_dashboard_and_closes_only_when_idle() {
    let mock = echo();
    let dir = project("launch");
    let _guard = Managed(&dir);
    let mut first = Term::start(&mock, &dir, &["manager"]);
    first.wait_for("Atelier Manager");
    first.keys(b"n\r");
    first.wait_for("Background session ready");
    let owner = record(&dir).unwrap();
    assert_eq!(owner["kind"], "managed");
    first.keys(b"n\r");
    first.wait_for("Project already open");
    assert_eq!(record(&dir).unwrap(), owner);
    first.line("mhello");
    first.wait_for("Sent to pid");
    first.wait_for("Last reply   re: hello");
    first.keys(b"q");
    assert_eq!(first.exit(), 0);
    let view = board(&mock, &dir);
    assert_eq!(view["sessions"][0]["pid"], owner["pid"]);
    assert_eq!(view["sessions"][0]["kind"], "managed");

    let mut second = Term::start(&mock, &dir, &["manager"]);
    second.wait_for("Last prompt   hello");
    second.keys(b"\r");
    second.wait_for("remote control of the session");
    second.wait_for("re: hello");
    let mut other = Term::start(&mock, &dir, &["manager"]);
    other.wait_for("Last prompt   hello");
    other.keys(b"xy");
    other.wait_for("session is busy or has attached clients");
    other.keys(b"q");
    assert_eq!(other.exit(), 0);
    second.keys(b"\x04");
    second.wait_for("Back in Manager");
    second.keys(b"x");
    second.wait_for("y confirm");
    second.keys(b"y");
    second.wait_for("Closing background session");
    wait_until("managed project released", || record(&dir).is_none());
    second.keys(b"q");
    assert_eq!(second.exit(), 0);
}

#[test]
fn manager_can_leave_a_question_pending_and_answer_it_on_return() {
    let mock = Mock::scripted(|_, body| {
        if after_tool(body) {
            return answer("selected project ready");
        }
        tool_calls(&[(
            "q",
            "ask",
            json!({"question":"Select a project", "options":["A", "B"]}),
        )])
    });
    let dir = project("waiting");
    let _guard = Managed(&dir);
    let mut first = Term::start(&mock, &dir, &["manager"]);
    first.wait_for("Atelier Manager");
    first.keys(b"n\r");
    first.wait_for("Background session ready");
    first.line("mprojects");
    first.wait_for("Select a project");
    first.keys(b"xy");
    first.wait_for("session is busy or has attached clients");
    first.keys(b"q");
    assert_eq!(first.exit(), 0);

    let mut next = Term::start(&mock, &dir, &["manager"]);
    next.wait_for("Select a project");
    next.keys(b"w\r");
    next.wait_for("? Select a project");
    next.line("2");
    next.wait_for("selected project ready");
    next.keys(b"\x04");
    next.wait_for("Last reply   selected project ready");
    next.keys(b"xy");
    next.wait_for("Closing background session");
    wait_until("managed session gone", || record(&dir).is_none());
    next.keys(b"q");
    assert_eq!(next.exit(), 0);
}

#[test]
fn manager_opens_a_different_project_and_recovers_its_detached_codex_reply() {
    use std::os::unix::fs::PermissionsExt;

    let mock = echo();
    let dir = project("manager-codex");
    let _guard = Managed(&dir);
    let codex = dir.join("codex");
    std::fs::write(
        &codex,
        r#"#!/bin/sh
set -eu
test "$1" = app-server
read -r line
echo '{"id":1,"result":{}}'
read -r line
read -r line
echo '{"id":2,"result":{"thread":{"id":"abc"},"model":"mock"}}'
read -r line
echo '{"id":3,"result":{"turn":{"id":"t"}}}'
echo '{"method":"item/completed","params":{"threadId":"abc","turnId":"t","item":{"type":"agentMessage","id":"a","text":"detached reply"}}}'
echo '{"method":"turn/completed","params":{"threadId":"abc","turn":{"id":"t","status":"completed"}}}'
read -r line
"#,
    )
    .unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = atelier(&mock.base_url(), &dir, &["manager"]);
    cmd.current_dir(dir.parent().unwrap())
        .env("ATELIER_BACKEND", "codex")
        .env("ATELIER_CODEX_BIN", codex);
    let mut term = Term::spawn(cmd);
    term.wait_for("Atelier Manager");
    term.line(&format!("n{}", dir.display()));
    term.wait_for("Background session ready");
    term.line("minspect");
    term.wait_for("Last reply   detached reply");
    let view = board(&mock, &dir);
    assert_eq!(view["sessions"][0]["backend"], "codex");
    assert_eq!(view["sessions"][0]["project"], dir.to_str().unwrap());
    term.keys(b"\r");
    term.wait_for("latest managed reply");
    term.wait_for("detached reply");
    term.line("/new");
    term.wait_for("previous session cleared");
    wait_until("dashboard excerpts cleared", || {
        let row = &board(&mock, &dir)["sessions"][0];
        row["preview"] == "" && row["reply"] == ""
    });
    term.keys(b"\x04");
    term.wait_for("Back in Manager");
    term.keys(b"xy");
    term.wait_for("Closing background session");
    wait_until("Codex project released", || record(&dir).is_none());
    term.keys(b"q");
    assert_eq!(term.exit(), 0);
    assert_eq!(mock.requests(), 0);
}

/// Launch an actual managed process, leave the dashboard immediately after
/// submission, then reopen both the dashboard and the attached transcript.
fn manager_cli_round_trip(
    mut cmd: Command,
    backend: &str,
    dir: &Path,
    mock: &Mock,
    departed: &AtomicBool,
) {
    let _guard = Managed(dir);
    cmd.arg("manager")
        .current_dir(dir)
        .env("TERM", "xterm")
        .env("ATELIER_BACKEND", backend)
        .env("ATELIER_BASE_URL", mock.base_url())
        .env("ATELIER_MODE", "plan")
        .env_remove("ATELIER_APPROVE")
        .env_remove("ATELIER_NO_COORDINATOR")
        .env("ATELIER_NO_UPDATE", "1")
        .env("ATELIER_COORDINATOR_DIR", coord_dir(dir))
        .env("ATELIER_STATE_DIR", dir.with_extension("state"))
        .env(
            "XDG_CONFIG_HOME",
            dir.with_extension("home").join(".config"),
        );
    let mut first = Term::spawn(cmd);
    first.wait_for("Atelier Manager");
    first.keys(b"n\r");
    first.wait_for("Background session ready");
    let owner = record(dir).expect("managed owner");
    assert_eq!(owner["kind"], "managed");
    first.line("mDo not use tools. Reply with just the word ORCHID.");
    first.wait_for("Sent to pid");
    first.keys(b"q");
    assert_eq!(first.exit(), 0);
    departed.store(true, Ordering::SeqCst);

    let mut probe = Remote::connect(dir);
    wait_until("detached CLI reply", || {
        let status = probe.result("owner/status", json!({}));
        assert_eq!(status["error"], "", "{status}");
        status["busy"] == false
            && status["reply"]
                .as_str()
                .is_some_and(|text| text.contains("ORCHID"))
    });
    let snapshot = board(mock, dir);
    let row = &snapshot["sessions"][0];
    assert_eq!(row["backend"], backend);
    assert_eq!(row["pid"], owner["pid"]);
    assert!(row["reply"].as_str().unwrap().contains("ORCHID"), "{row}");

    let mut next = Term::start(mock, dir, &["manager"]);
    next.wait_for("Last reply");
    next.keys(b"\r");
    next.wait_for("latest managed reply");
    wait_until("the reply in the attached transcript", || {
        next.text()
            .split_once("latest managed reply")
            .is_some_and(|(_, history)| {
                history.lines().any(|line| {
                    line.trim().contains("ORCHID") && !line.contains("Do not use tools")
                })
            })
    });
    next.keys(b"\x04");
    next.wait_for("Back in Manager");
    next.keys(b"xy");
    next.wait_for("Closing background session");
    wait_until("managed CLI project released", || record(dir).is_none());
    next.keys(b"q");
    assert_eq!(next.exit(), 0);
}

#[test]
#[ignore = "uses a signed-in CLI only with ATELIER_LIVE_MANAGER=codex or claude"]
fn manager_live_cli_detached_reply() {
    let Ok(backend) = std::env::var("ATELIER_LIVE_MANAGER") else {
        eprintln!("skipping signed-in check without ATELIER_LIVE_MANAGER");
        return;
    };
    assert!(matches!(backend.as_str(), "codex" | "claude"));
    let dir = project("live-manager");
    let probe = echo(); // Handles Atelier's endpoint discovery only.
    manager_cli_round_trip(
        Command::new(BIN),
        &backend,
        &dir,
        &probe,
        &AtomicBool::new(false),
    );
    assert_eq!(probe.requests(), 0);
}

/// Only the provider endpoint is simulated. In particular, neither CLI's
/// process, streaming protocol, tool relay, nor managed owner is a stub.
#[test]
#[ignore = "requires installed Linux Codex and Claude Code CLIs, no accounts"]
fn manager_installed_clis_detached_replies() {
    for (backend, executable, fallback) in [
        ("codex", "ATELIER_CODEX_BIN", ".npm-global/bin/codex"),
        ("claude", "ATELIER_CLAUDE_BIN", ".local/bin/claude"),
    ] {
        let dir = project(backend);
        let home = dir.with_extension("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = Command::new(BIN);
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &home);
        if let Some(bin) = std::env::var_os(executable) {
            cmd.env(executable, bin);
        } else if let Some(real) = std::env::var_os("HOME") {
            let bin = PathBuf::from(real).join(fallback);
            if bin.is_file() {
                cmd.env(executable, bin);
            }
        }

        let departed = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&departed);
        let mock = Mock::scripted(move |_, body| {
            if !body.contains("ORCHID") {
                return b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_vec();
            }
            wait_until("dashboard exit before sending any model output", || {
                gate.load(Ordering::SeqCst)
            });
            manager_cli_stream(backend)
        });
        if backend == "codex" {
            cmd.env("CODEX_HOME", &home);
            std::fs::write(
                home.join("config.toml"),
                format!(
                    r#"
model = "test-model"
model_provider = "mock"
[model_providers.mock]
name = "Mock"
base_url = "{}"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
"#,
                    mock.base_url()
                ),
            )
            .unwrap();
        } else {
            cmd.env("ATELIER_MODEL", "sonnet")
                .env(
                    "ANTHROPIC_BASE_URL",
                    format!("http://127.0.0.1:{}", mock.port),
                )
                .env("ANTHROPIC_API_KEY", "dummy-local")
                .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
                .env("DISABLE_AUTOUPDATER", "1");
        }
        manager_cli_round_trip(cmd, backend, &dir, &mock, &departed);
        assert!(mock.requests() > 0);
    }
}

fn manager_cli_stream(backend: &str) -> Vec<u8> {
    let frames = if backend == "codex" {
        let mut item = json!({"type":"message","role":"assistant","id":"msg_1","content":[],"phase":"final_answer"});
        let added = json!({"type":"response.output_item.added","output_index":0,"item":item});
        item["content"] = json!([{"type":"output_text","text":"ORCHID"}]);
        vec![
            json!({"type":"response.created","response":{"id":"resp_1"}}),
            added,
            json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"ORCHID"}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp_1","usage":{"input_tokens":50,"output_tokens":4,"total_tokens":54}}}),
        ]
    } else {
        vec![
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"sonnet","content":[],"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ORCHID"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":6}}),
            json!({"type":"message_stop"}),
        ]
    };
    let mut s = SSE_HEAD.to_owned();
    for frame in frames {
        s.push_str(&format!(
            "event: {}\ndata: {frame}\n\n",
            frame["type"].as_str().unwrap()
        ));
    }
    s.into_bytes()
}

#[test]
fn manager_history_picker_can_fork_a_saved_session_without_changing_the_source() {
    let mock = echo();
    let dir = project("managed-history");
    let _guard = Managed(&dir);
    let run = |args: &[&str]| {
        let out = atelier(&mock.base_url(), &dir, args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    run(&["-p", "savedviolet"]);
    let sessions = || serde_json::from_slice::<Vec<Value>>(&run(&["sessions", "--json"])).unwrap();
    let original = sessions()[0]["id"].clone();
    let mut term = Term::start(&mock, &dir, &["manager"]);
    term.wait_for("Atelier Manager");
    term.keys(b"h\r");
    term.wait_for("Saved conversations");
    term.wait_for("savedviolet");
    term.keys(b"f");
    term.wait_for("Background session ready");
    let id = board(&mock, &dir)["sessions"][0]["conversation_id"].clone();
    assert!(id.is_string() && id != original);
    term.line("mbranchviolet");
    term.wait_for("Last reply   re: branchviolet");
    let all = sessions();
    assert_eq!(all.len(), 2);
    assert!(
        all.iter()
            .any(|s| s["id"] == id && s["parent"] == original && s["turns"] == 2)
    );
    assert!(all.iter().any(|s| s["id"] == original && s["turns"] == 1));
    term.keys(b"xy");
    term.wait_for("Closing background session");
    wait_until("managed project released", || record(&dir).is_none());
    term.keys(b"q");
    assert_eq!(term.exit(), 0);
}

fn manager_question_mock() -> Mock {
    Mock::scripted(|_, body| {
        if after_tool(body) {
            answer("got selection")
        } else {
            tool_calls(&[(
                "q",
                "ask",
                json!({"question":"Which fruit?", "options":["Apple","Orange"]}),
            )])
        }
    })
}

#[test]
fn manager_answers_headless_requests_without_consuming_the_print_stream() {
    let mock = manager_question_mock();
    let dir = project("print-manager");
    let mut run = Piped::spawn(atelier(
        &mock.base_url(),
        &dir,
        &[
            "--manager-requests",
            "-p",
            "pick",
            "--output-format",
            "json",
            "--approval-timeout",
            "30",
        ],
    ));
    let mut manager = Term::start(&mock, &dir, &["manager"]);
    manager.wait_for("Which fruit?");
    let snapshot = board(&mock, &dir);
    let row = &snapshot["sessions"][0];
    assert_eq!(row["request_only"], true, "{snapshot}");
    manager.keys(b"\r");
    manager.wait_for("Orange");
    manager.line("2");
    assert_eq!(run.exit(), 0);
    let output: Value = serde_json::from_str(&run.stdout()).unwrap();
    assert_eq!(output["result"], "got selection");
    assert!(mock.body(1).contains("Orange"));
    manager.wait_for("Back in Manager");
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
}

#[test]
fn serve_keeps_the_prompt_stream_and_can_cancel_an_outstanding_manager_request() {
    let mock = Mock::scripted(|_, body| {
        if after_tool(body) {
            answer("tool returned")
        } else {
            tool_calls(&[("cmd", "bash", json!({"command":"echo managed > result"}))])
        }
    });
    let dir = project("serve-manager");
    let mut client = Client::spawn(
        &mock,
        &dir,
        &["--manager-requests", "--approval-timeout", "30"],
    );
    client.result("initialize", json!({}));
    let mut remote = Remote::attach(&dir, false);
    for method in [
        "command/run",
        "turn/start",
        "turn/steer",
        "turn/interrupt",
        "settings/set",
    ] {
        let m = remote.call(method, json!({"text":"hello","line":"/new"}));
        assert!(m["error"].is_object(), "{method}: {m}");
    }
    client.result("turn/start", json!({"text":"try a tool"}));
    let req = remote.request("approval/request");
    assert_eq!(req["params"]["tool"], "bash");
    remote.answer(&req, json!({"decision":"deny"}));
    assert_eq!(client.notification("turn/ended")["status"], "completed");
    assert!(!dir.join("result").exists());
    client.result("turn/start", json!({"text":"try again"}));
    let _req = remote.request("approval/request");
    client.result("turn/interrupt", json!({}));
    assert_eq!(client.notification("turn/ended")["status"], "interrupted");
    assert!(!dir.join("result").exists());
    assert!(!client.piped.stdout().contains("approval/request"));
    assert_eq!(client.piped.finish(), 0);
}

#[test]
fn manager_can_answer_an_acp_question_for_an_editor_without_forms() {
    let mock = manager_question_mock();
    let dir = project("acp-manager");
    let mut client = Client {
        piped: Piped::spawn(atelier(
            &mock.base_url(),
            &dir,
            &["acp", "--manager-requests", "--approval-timeout", "30"],
        )),
        seen: 0,
        next_id: 0,
    };
    client.result("initialize", json!({"protocolVersion":1}));
    let s = client.result("session/new", json!({"cwd":&*dir,"mcpServers":[]}));
    let mut remote = Remote::attach(&dir, false);
    client.send(json!({"jsonrpc":"2.0","id":52,"method":"session/prompt","params":{"sessionId":s["sessionId"],"prompt":[{"type":"text","text":"choose"}]}}));
    let req = remote.request("question/request");
    remote.answer(&req, json!({"labels":["Orange"]}));
    let answer = client.next("prompt response", |v| v["id"] == 52);
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert!(mock.body(1).contains("Orange"));
    assert_eq!(client.piped.finish(), 0);
}

#[test]
fn manager_timeout_refuses_an_unanswered_headless_approval() {
    let mock = Mock::scripted(|_, body| {
        if after_tool(body) {
            answer("returned")
        } else {
            tool_calls(&[("cmd", "bash", json!({"command":"echo managed > result"}))])
        }
    });
    let dir = project("refuse-manager");
    let mut cmd = atelier(
        &mock.base_url(),
        &dir,
        &["--manager-requests", "-p", "try", "--approval-timeout", "1"],
    );
    cmd.env_remove("ATELIER_APPROVE");
    let mut run = Piped::spawn(cmd);
    assert_eq!(run.exit(), 0);
    assert!(mock.body(1).contains("denied"), "{}", mock.body(1));
    assert!(!dir.join("result").exists());
}

// ============================================ a session in the background

/// The process hosting the background session of `dir`, once the session
/// is its: its pid.
fn background(dir: &Path) -> u32 {
    let mut host = 0;
    wait_until("a background session to own the directory", || {
        record(dir).is_some_and(|owner| {
            host = owner["pid"].as_u64().unwrap_or(0) as u32;
            owner["kind"] == "managed"
        })
    });
    host
}

/// The process group of `pid`.
fn group_of(pid: u32) -> Option<u32> {
    stat_of(pid, 2)
}

/// The session `pid` is in: the pid of its leader.
fn session_of(pid: u32) -> Option<u32> {
    stat_of(pid, 3)
}

/// The controlling terminal of `pid`, as the system numbers it: 0 when
/// it has none.
fn terminal_of(pid: u32) -> Option<u32> {
    stat_of(pid, 4)
}

/// A field of `/proc/<pid>/stat`, counted after the command's name: its
/// state, its parent, its group, its session, its terminal.
fn stat_of(pid: u32, field: usize) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit(')').next()?;
    rest.split_whitespace().nth(field)?.parse().ok()
}

/// What a session's process wrote while starting, and nobody took away.
fn startup_logs(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(coord_dir(dir)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with("host-"))
        .collect()
}

/// Plain `atelier` at a terminal: the session starts in a process of its
/// own, in the background, and the terminal is a front end of it. Leaving
/// — Ctrl-D, `/quit`, or the terminal closing — ends nothing, and says so;
/// `atelier` again is back in the same session, with what was said, and
/// asks nothing; `/stop` ends it.
#[test]
fn plain_atelier_runs_the_session_in_the_background_and_comes_back_to_it() {
    let mock = echo();
    let dir = project("bg");
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    let owner = record(&dir).unwrap();
    assert_ne!(host, term.pid());
    assert!(owner["tty"].is_null(), "{owner}");
    // In a process group of its own: the terminal's signals are not its.
    assert_eq!(group_of(host), Some(host));
    assert_ne!(group_of(term.pid()), Some(host));
    term.wait_for(&format!("remote control of the session of pid {host}"));
    term.wait_for("Ctrl-D leaves, and the session goes on · /stop ends it");
    assert!(startup_logs(&dir).is_empty(), "{:?}", startup_logs(&dir));
    term.line("say one");
    term.wait_for("re: one");
    wait_idle(&dir);

    // Ctrl-D leaves, and the last line says what became of the session.
    term.keys(b"\x04");
    assert_eq!(term.exit(), 0);
    term.wait_for("`/stop` there ends it");
    let left = term.text();
    assert!(
        left.contains(&format!(
            "The session keeps running in the background (pid {host})"
        )),
        "{left}"
    );
    assert!(
        left.contains("`atelier` in this directory comes back to it"),
        "{left}"
    );
    assert!(alive(host));
    assert_eq!(record(&dir).unwrap(), owner);

    // Back, with no question asked, in the conversation as it was left.
    let mut back = Term::start(&mock, &dir, &[]);
    back.wait_for("── the conversation so far ──");
    back.wait_for("› say one");
    back.wait_for("re: one");
    back.wait_for("── now ──");
    assert!(!back.text().contains("What do you want to do?"));
    back.line("say two");
    back.wait_for("re: two");
    assert!(mock.body(1).contains("re: one"), "{}", mock.body(1));
    wait_idle(&dir);
    // The terminal closing — its process killed — is no more than that.
    drop(back);
    assert!(alive(host));
    assert_eq!(record(&dir).unwrap(), owner);

    // `/quit` leaves too.
    let mut again = Term::start(&mock, &dir, &[]);
    again.wait_for("re: two");
    again.wait_for("── now ──");
    again.line("/quit");
    assert_eq!(again.exit(), 0);
    again.wait_for("keeps running in the background");
    assert!(alive(host));

    // `/stop` ends it: the process, its claim, and the terminal with it.
    let mut last = Term::start(&mock, &dir, &[]);
    last.wait_for("── now ──");
    last.line("/stop");
    assert_eq!(last.exit(), 0);
    last.wait_for("the session was stopped: it has ended");
    assert!(!last.text().contains("keeps running"), "{}", last.text());
    wait_until("the session's process to be gone", || !alive(host));
    wait_until("the session to be nobody's", || record(&dir).is_none());
    assert!(ateliers_in(&dir).is_empty());
    assert_eq!(mock.requests(), 2);
}

/// `/stop` in the middle of a turn: the turn, the command it runs and the
/// background job it started end with the session; every front end is
/// told, and by whom; and the conversation is there for `--continue`,
/// which says so at the terminal that asked.
#[test]
fn stop_ends_a_background_session_mid_turn_for_every_front_end() {
    let mock = Mock::scripted(|_, body| {
        let said = last_user(body);
        if !said.contains("work") {
            let word = said.split_whitespace().last().unwrap_or("");
            return answer(&format!("re: {word}"));
        }
        match after_tool(body) {
            false => tool_calls(&[(
                "call_bg",
                "bash",
                json!({"command": "echo $$ > bg.pid; exec sleep 600", "background": true}),
            )]),
            true => tool_calls(&[(
                "call_fg",
                "bash",
                json!({"command": "sleep 600 & echo $! > child.pid; echo $$ > fg.pid; wait"}),
            )]),
        }
    });
    let dir = project("bg-stop");
    let mut first = Term::start(&mock, &dir, &[]);
    first.wait_for("remote control of the session of pid");
    let host = background(&dir);
    first.line("say one");
    first.wait_for("re: one");
    wait_idle(&dir);
    let mut second = Term::start(&mock, &dir, &[]);
    second.wait_for("re: one");
    second.wait_for("── now ──");

    first.line("work");
    let (bg, fg, child) = (
        pid_in(&dir.join("bg.pid")),
        pid_in(&dir.join("fg.pid")),
        pid_in(&dir.join("child.pid")),
    );
    assert!(alive(bg) && alive(fg) && alive(child));

    second.line("/stop");
    assert_eq!(second.exit(), 0);
    assert_eq!(first.exit(), 0);
    second.wait_for("the session was stopped: it has ended");
    first.wait_for("the session was stopped at remote 2: it has ended");
    wait_until("the session's process to be gone", || !alive(host));
    wait_until("what the session ran to be gone", || {
        !alive(bg) && !alive(fg) && !alive(child)
    });
    wait_until("the session to be nobody's", || record(&dir).is_none());
    assert!(ateliers_in(&dir).is_empty());

    // What the new session's process says while it starts is said here.
    let mut next = Term::start(&mock, &dir, &["--continue"]);
    next.wait_for("resumed session (");
    next.wait_for("── the conversation so far ──");
    next.wait_for("re: one");
    next.wait_for("── now ──");
    let host = background(&dir);
    next.line("/stop");
    assert_eq!(next.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
}

/// `/stop` ends a background session for every front end on it — a
/// terminal, Atelier Manager's view of it, a program — whichever of them
/// asks. Each is told that the session was stopped, and where; the
/// terminal exits, and Manager is back at its dashboard, where the session
/// is no longer listed.
#[test]
fn stop_is_told_to_every_front_end_whichever_asks() {
    for from_manager in [false, true] {
        let mock = echo();
        let dir = project(if from_manager {
            "stop-mgr"
        } else {
            "stop-term"
        });
        let _guard = Managed(&dir);
        let mut term = Term::start(&mock, &dir, &[]);
        term.wait_for("remote control of the session of pid");
        let host = background(&dir);
        term.line("say one");
        term.wait_for("re: one");
        wait_idle(&dir);

        let mut manager = Term::start(&mock, &dir, &["manager"]);
        manager.wait_for("Atelier Manager");
        manager.wait_for(&host.to_string());
        manager.keys(b"\r");
        manager.wait_for("remote control of the session of pid");
        manager.wait_for("re: one");
        let mut program = Remote::attach(&dir, false);
        wait_until("the three front ends to be attached", || {
            Remote::connect(&dir).result("owner/status", json!({}))["remotes"] == 3
        });

        let (asks, other) = match from_manager {
            true => (&mut manager, &term),
            false => (&mut term, &manager),
        };
        asks.line("/stop");
        let closed = program.notification("session/closed");
        assert_eq!(closed["reason"], "stopped", "{closed}");
        let by = closed["by"].as_str().expect("who stopped it");
        let number = by.strip_prefix("remote-").expect(by);
        other.wait_for(&format!(
            "the session was stopped at remote {number}: it has ended"
        ));
        asks.wait_for("the session was stopped: it has ended");
        program.closed();

        assert_eq!(term.exit(), 0);
        manager.wait_for("Back in Manager");
        wait_until("the session's process to be gone", || !alive(host));
        wait_until("the session to be nobody's", || record(&dir).is_none());
        wait_until("Manager to list it no longer", || {
            board(&mock, &dir)["sessions"]
                .as_array()
                .is_some_and(|sessions| sessions.iter().all(|s| s["pid"] != host))
        });
        manager.keys(b"q");
        assert_eq!(manager.exit(), 0);
        assert!(ateliers_in(&dir).is_empty());
    }
}

/// The review screen at a terminal of a session in the background, where
/// every terminal is a remote and the list is read by a process that has
/// no terminal: the screen, its refresh and its reports; an action as a
/// line; and the question a merge asks, put to every terminal on the
/// session and answered at one.
#[test]
fn a_terminal_of_a_background_session_reviews_the_workers() {
    let mock = echo();
    let dir = project("bg-review");
    let result = a_workers_commit(&dir);
    let id = "0123456789abcdef0123456789abcdef";
    let mut term = Term::start(&mock, &dir, &["--mode", "delegate"]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    let mut second = Term::start(&mock, &dir, &[]);
    second.wait_for("remote control of the session of pid");

    term.line("/workers");
    term.wait_for("Azusa workers  ·  main");
    term.wait_for("No jobs or Git results yet.");
    // `r` reads the list again: the result that came meanwhile is on it.
    git(
        &dir,
        &["update-ref", &format!("refs/atelier/workers/{id}"), &result],
    );
    term.keys(b"r");
    term.wait_for("add the second note");
    term.wait_for("t test   b rebase   m merge");
    // Enter reads its review, Esc is back on the list.
    let listed = drawn(&term, "Enter review");
    term.keys(b"\r");
    term.wait_for("Commits");
    term.wait_for("+two");
    term.keys(b"\x1b");
    term.wait_times("Enter review", listed + 1);
    // Nothing of the screen is the other terminal's.
    assert_eq!(drawn(&second, "Azusa workers"), 0);

    // The merge is a command on the input line; what it asks is asked at
    // both terminals, and answered at the other one.
    term.keys(b"m");
    term.wait_for(&format!("› /workers merge {id}"));
    term.keys(b"\r");
    term.wait_for("Fast-forward your checkout from");
    second.wait_for("Fast-forward your checkout from");
    second.line("2");
    wait_until("the checkout to have the result", || {
        std::fs::read_to_string(dir.join("notes")).is_ok_and(|notes| notes == "one\ntwo\n")
    });
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]), result);
    term.wait_for("↳ answered: ");
    term.wait_for(" at remote 2");

    // Without delegate mode there is nothing to browse: the screen does
    // not open, and the reason is said.
    wait_idle(&dir);
    term.line("/mode auto-edit");
    term.wait_for("mode: auto-edit");
    term.line("/workers");
    term.wait_for("Azusa workers need delegate mode");

    second.keys(b"\x04");
    assert_eq!(second.exit(), 0);
    term.line("/stop");
    assert_eq!(term.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
}

/// The user's own settings file of the test whose project is `dir`.
fn user_settings(dir: &Path, text: &str) {
    let config = dir.join(".no-user-config/atelier");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("atelier.toml"), text).unwrap();
}

/// `[session] idle_exit`: a session in the background that nobody is
/// attached to, and in which nothing runs, ends by itself after that long
/// — saved, as `/stop` leaves it — and not before: not with a terminal or
/// a program on it, nor while a job it started is running. Whoever looks
/// is told when it will (`owner/status`, Manager's list). The next
/// `atelier` in the directory is told what became of it, once, and
/// `--continue` picks its conversation up.
#[test]
fn a_background_session_left_alone_ends_by_itself_when_it_is_set_to() {
    let mock = Mock::scripted(|n, body| {
        let said = last_user(body);
        match said.split_whitespace().last() {
            _ if after_tool(body) => answer("started"),
            Some(gate) if gate.starts_with("go-") => tool_calls(&[(
                &format!("call_{n}"),
                "bash",
                json!({
                    "command": format!("while [ ! -e {gate} ]; do sleep 0.02; done"),
                    "background": true,
                }),
            )]),
            _ => answer("re"),
        }
    });
    let dir = project("idle");
    user_settings(&dir, "[session]\nidle_exit = \"3s\"\n");
    let allowed = Duration::from_secs(3);
    // Nothing ends it for a good while longer than it may be left alone.
    let stays = |host: u32, why: &str| {
        let mut asking = Remote::connect(&dir);
        let until = Instant::now() + allowed + Duration::from_secs(2);
        while Instant::now() < until {
            assert!(alive(host), "the session ended {why}");
            let status = asking.result("owner/status", json!({}));
            assert_eq!(status["idle_exit"], 3, "{status}");
            assert!(status["ends_in"].is_null(), "{why}: {status}");
            thread::sleep(Duration::from_millis(100));
        }
    };

    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    term.line("work go-job");
    term.wait_for("started");
    wait_idle(&dir);
    stays(host, "with a terminal on it");
    assert!(board(&mock, &dir)["sessions"][0]["ends_in"].is_null());

    // The terminal leaves, and the job is still running.
    term.keys(b"\x04");
    assert_eq!(term.exit(), 0);
    let mut asking = Remote::connect(&dir);
    wait_until("the terminal to have left", || {
        asking.result("owner/status", json!({}))["remotes"] == 0
    });
    stays(host, "while a job it started was running");

    // The job ends: the time runs from here, and is said.
    std::fs::write(dir.join("go-job"), "").unwrap();
    wait_until("the session to say when it ends", || {
        asking.result("owner/status", json!({}))["ends_in"].is_u64()
    });
    let status = asking.result("owner/status", json!({}));
    assert!(status["ends_in"].as_u64().unwrap() <= 3, "{status}");
    let listed = board(&mock, &dir);
    assert!(listed["sessions"][0]["ends_in"].is_u64(), "{listed}");
    let out = atelier(&mock.base_url(), &dir, &["manager", "list"])
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.contains("s if nobody attaches and nothing starts ([session] idle_exit)"),
        "{out}"
    );

    // A program on it holds it too, and its leaving starts the time again.
    let program = Remote::attach(&dir, false);
    stays(host, "with a program on it");
    let left = Instant::now();
    drop(program);
    wait_until("the session to end by itself", || !alive(host));
    assert!(left.elapsed() + Duration::from_millis(500) >= allowed);
    wait_until("the session to be nobody's", || record(&dir).is_none());
    assert!(ateliers_in(&dir).is_empty());

    // The next one there is told, and starts a conversation of its own.
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for("the session that ran here in the background ended by itself ");
    term.wait_for(
        "nobody had been attached to it, and nothing had run in it, for 3s ([session] idle_exit). \
         `atelier --continue` picks its conversation up.",
    );
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    assert!(!term.text().contains("── now ──"));
    term.line("/stop");
    assert_eq!(term.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));

    // Told once; and the conversation it had is there to continue.
    let mut term = Term::start(&mock, &dir, &["--continue"]);
    term.wait_for("resumed session (");
    term.wait_for("remote control of the session of pid");
    term.wait_for("› work go-job");
    term.wait_for("── now ──");
    assert!(!term.text().contains("ended by itself"), "{}", term.text());
    let host = background(&dir);
    term.line("/stop");
    assert_eq!(term.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
}

/// A `[session] idle_exit` that is no time ends nothing, and is said to
/// the first terminal; and without the setting a session that is left
/// alone stays, with nothing said of an end.
#[test]
fn a_session_stays_when_idle_exit_is_unset_or_no_time() {
    let mock = echo();
    for setting in [Some("soon"), None] {
        let dir = project(if setting.is_some() {
            "idle-no"
        } else {
            "idle-off"
        });
        if let Some(value) = setting {
            user_settings(&dir, &format!("[session]\nidle_exit = \"{value}\"\n"));
        }
        let mut term = Term::start(&mock, &dir, &[]);
        term.wait_for("remote control of the session of pid");
        let host = background(&dir);
        if setting.is_some() {
            term.wait_for(
                "[session] idle_exit = \"soon\" is not a time (90s, 30m, 8h, 2d, or never): \
                 the session stays until it is stopped",
            );
        }
        term.keys(b"\x04");
        assert_eq!(term.exit(), 0);
        let mut asking = Remote::connect(&dir);
        wait_until("the terminal to have left", || {
            asking.result("owner/status", json!({}))["remotes"] == 0
        });
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            let status = asking.result("owner/status", json!({}));
            assert!(alive(host) && status["idle_exit"].is_null(), "{status}");
            assert!(status["ends_in"].is_null(), "{status}");
            thread::sleep(Duration::from_millis(100));
        }
        let mut term = Term::start(&mock, &dir, &[]);
        term.wait_for(&format!("remote control of the session of pid {host}"));
        term.line("/stop");
        assert_eq!(term.exit(), 0);
        wait_until("the session's process to be gone", || !alive(host));
    }
}

/// `--foreground`, or `ATELIER_FOREGROUND=1`: the session is the
/// terminal's own process's, as it was before sessions ran in the
/// background, and ends with it.
#[test]
fn foreground_keeps_the_session_in_the_terminals_own_process() {
    let mock = echo();
    let dir = project("fg");
    for by_flag in [true, false] {
        let mut cmd = match by_flag {
            true => atelier(&mock.base_url(), &dir, &["--foreground"]),
            false => atelier(&mock.base_url(), &dir, &[]),
        };
        if !by_flag {
            cmd.env("ATELIER_FOREGROUND", "1");
        }
        let mut term = Term::spawn(cmd);
        term.wait_for("atelier — /help for commands, /quit to exit");
        let owner = wait_owner(&dir, term.pid());
        assert_eq!(owner["kind"], "terminal");
        assert_eq!(ateliers_in(&dir), vec![term.pid()]);
        term.line("say hi");
        term.wait_for("re: hi");
        term.line("/quit");
        assert_eq!(term.exit(), 0);
        assert!(!term.text().contains("keeps running"), "{}", term.text());
        wait_until("the session to be nobody's", || record(&dir).is_none());
        assert!(ateliers_in(&dir).is_empty());
    }
    // The flag is the interactive interface's.
    let (code, _, err) = run(&mock, &dir, &["-p", "--foreground", "hi"], "");
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains("--foreground only applies to the interactive interface"),
        "{err}"
    );
}

/// With the coordinator switched off there is nobody to say whose a
/// session is, and nowhere to find one in the background: the session
/// runs in the terminal's process as it always did, no other process is
/// started, and `/stop` there is `/quit`.
#[test]
fn without_a_coordinator_the_session_runs_in_the_terminal() {
    let mock = echo();
    let dir = project("bg-alone");
    let mut cmd = atelier(&mock.base_url(), &dir, &[]);
    cmd.env("ATELIER_NO_COORDINATOR", "1");
    let mut term = Term::spawn(cmd);
    term.wait_for("atelier — /help for commands, /quit to exit");
    assert_eq!(ateliers_in(&dir), vec![term.pid()]);
    term.line("say hi");
    term.wait_for("re: hi");
    term.line("/stop");
    assert_eq!(term.exit(), 0);
    assert!(!term.text().contains("keeps running"), "{}", term.text());
    assert_eq!(coordinator_pid(&dir), None);
    assert!(ateliers_in(&dir).is_empty());
}

/// What shapes a session reaches the process it runs in — the mode, the
/// conversation to continue or to open — and what that process says while
/// it starts is said at the terminal; a terminal that joins a session
/// already running is told that its flags are not that session's.
#[test]
fn the_flags_that_shape_a_session_reach_its_background_process() {
    let mock = echo();
    let dir = project("bg-flags");
    let mode = || board(&mock, &dir)["sessions"][0]["mode"].clone();
    let stop = |term: &mut Term, host: u32| {
        term.line("/stop");
        assert_eq!(term.exit(), 0);
        wait_until("the session's process to be gone", || !alive(host));
        wait_until("the session to be nobody's", || record(&dir).is_none());
    };

    let mut term = Term::start(&mock, &dir, &["--mode", "plan"]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    assert_eq!(mode(), "plan");
    assert!(!term.text().contains("joining the session"));
    term.line("say one");
    term.wait_for("re: one");
    wait_idle(&dir);
    let id = board(&mock, &dir)["sessions"][0]["conversation_id"]
        .as_str()
        .expect("a conversation")
        .to_string();
    term.keys(b"\x04");
    assert_eq!(term.exit(), 0);

    // Joining changes nothing of the session, and says so.
    let mut joined = Term::start(&mock, &dir, &["--mode", "yolo", "--continue"]);
    joined.wait_for("joining the session already running here");
    joined.wait_for("`--mode yolo` applies to a session that starts, not to this one");
    joined.wait_for("re: one");
    joined.wait_for("── now ──");
    assert_eq!(mode(), "plan");
    stop(&mut joined, host);

    // Plain `atelier` starts afresh, in the mode of the day.
    let mut fresh = Term::start(&mock, &dir, &[]);
    fresh.wait_for("remote control of the session of pid");
    let host = background(&dir);
    assert_ne!(mode(), "plan");
    let shown = fresh.text();
    assert!(
        !shown.contains("resumed session") && !shown.contains("the conversation so far"),
        "{shown}"
    );
    stop(&mut fresh, host);

    // `--continue` carries on, and `--resume ID` opens the one named.
    for args in [&["--continue"][..], &["--resume", &id]] {
        let mut next = Term::start(&mock, &dir, args);
        next.wait_for("resumed session (2 message(s))");
        next.wait_for("── the conversation so far ──");
        next.wait_for("re: one");
        next.wait_for("── now ──");
        let host = background(&dir);
        stop(&mut next, host);
    }
    assert!(ateliers_in(&dir).is_empty());
    assert_eq!(mock.requests(), 1);
}

/// A session that cannot start says why at the terminal that asked for
/// it, in the words of the process that could not, and leaves nothing
/// behind: no process, no owner, no file.
#[test]
fn a_background_session_that_cannot_start_says_why_at_the_terminal() {
    let mock = echo();
    let dir = project("bg-error");
    let mut term = Term::start(&mock, &dir, &["--resume", "no-such-conversation"]);
    assert_eq!(term.exit(), 1, "{}", term.text());
    term.wait_for("Error: use a session ID from /sessions");
    let said = term.text();
    assert!(!said.contains("remote control of the session"), "{said}");
    wait_until("the session to be nobody's", || record(&dir).is_none());
    wait_until("its process to be gone", || ateliers_in(&dir).is_empty());
    assert!(startup_logs(&dir).is_empty(), "{:?}", startup_logs(&dir));
}

/// "Take over", answered at the question, with sessions in the
/// background: the old terminal is left with its line, the session
/// continues in a process of its own, and this terminal is on it.
#[test]
fn take_over_from_the_question_continues_the_session_in_the_background() {
    let mock = echo();
    let dir = project("bg-take");
    let mut owner = Term::owner(&mock, &dir, &[]);
    owner.line("say one");
    owner.wait_for("re: one");
    wait_until("the session to be saved", || {
        state_dir(&dir).join("session.json").exists()
    });

    let mut next = Term::start(&mock, &dir, &[]);
    next.wait_for("(answer with a number)");
    next.line("take over");
    assert_eq!(owner.exit(), 0);
    owner.wait_for("took this session over");
    next.wait_for("took over the session of pid");
    next.wait_for("resumed session (2 message(s))");
    next.wait_for("remote control of the session of pid");
    let host = background(&dir);
    assert_ne!(host, next.pid());
    next.wait_for("re: one");
    next.wait_for("── now ──");
    next.line("say two");
    next.wait_for("re: two");
    assert!(mock.body(1).contains("re: one"));
    wait_idle(&dir);
    next.line("/stop");
    assert_eq!(next.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
}

/// Two terminals started in a directory at the same moment: one session,
/// in one process, and both of them on it.
#[test]
fn two_terminals_started_together_share_one_background_session() {
    let mock = echo();
    let dir = project("bg-race");
    let mut a = Term::start(&mock, &dir, &[]);
    let mut b = Term::start(&mock, &dir, &[]);
    let host = background(&dir);
    for term in [&a, &b] {
        term.wait_for(&format!("remote control of the session of pid {host}"));
        assert!(!term.text().contains("What do you want to do?"));
    }
    wait_until("the processes that lost the race to be gone", || {
        let mut left = ateliers_in(&dir);
        left.sort_unstable();
        let mut expected = vec![host, a.pid(), b.pid()];
        expected.sort_unstable();
        left == expected
    });
    a.line("say one");
    a.wait_for("re: one");
    b.wait_for("› say one  ← remote");
    b.wait_for("re: one");
    wait_idle(&dir);
    b.keys(b"\x04");
    assert_eq!(b.exit(), 0);
    a.line("/stop");
    assert_eq!(a.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
    assert!(startup_logs(&dir).is_empty(), "{:?}", startup_logs(&dir));
}

/// Manager closes a session a terminal started, as one of its own — once
/// it is idle and nobody is on it; and a session Manager started is one a
/// terminal comes back to without a question.
#[test]
fn manager_and_terminals_share_background_sessions() {
    let mock = echo();
    let dir = project("bg-manager");
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);

    let mut manager = Term::start(&mock, &dir, &["manager"]);
    manager.wait_for("Atelier Manager");
    manager.wait_for(&host.to_string());
    // Not while a terminal is on it.
    manager.keys(b"xy");
    manager.wait_for("Cannot close · session is busy or has attached clients");
    assert!(alive(host));
    term.keys(b"\x04");
    assert_eq!(term.exit(), 0);
    wait_until("the terminal to have left", || {
        board(&mock, &dir)["sessions"][0]["state"] == "idle"
            && Remote::connect(&dir).result("owner/status", json!({}))["remotes"] == 0
    });
    manager.keys(b"xy");
    manager.wait_for("Closing background session");
    wait_until("the session's process to be gone", || !alive(host));
    wait_until("the session to be nobody's", || record(&dir).is_none());

    // The other way round.
    manager.keys(b"n\r");
    manager.wait_for("Background session ready");
    let host = background(&dir);
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for(&format!("remote control of the session of pid {host}"));
    assert!(!term.text().contains("What do you want to do?"));
    term.line("/stop");
    assert_eq!(term.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
    assert!(ateliers_in(&dir).is_empty());
}

/// A coordinator that cannot be had — its directory is no directory — is
/// found out by the process that would have hosted the session: the
/// terminal says so and runs the session itself.
#[test]
fn a_coordinator_that_cannot_be_started_leaves_the_session_in_the_terminal() {
    let mock = echo();
    let dir = project("bg-nowhere");
    let nowhere = dir.with_extension("file");
    std::fs::write(&nowhere, "").unwrap();
    let mut cmd = atelier(&mock.base_url(), &dir, &[]);
    cmd.env("ATELIER_COORDINATOR_DIR", &nowhere);
    let mut term = Term::spawn(cmd);
    term.wait_for("no background session can be started here");
    term.wait_for("the session runs in this terminal, and ends with it");
    term.wait_for("atelier — /help for commands, /quit to exit");
    wait_until("the process that could not host it to be gone", || {
        ateliers_in(&dir) == vec![term.pid()]
    });
    term.line("say hi");
    term.wait_for("re: hi");
    term.line("/quit");
    assert_eq!(term.exit(), 0);
    assert!(ateliers_in(&dir).is_empty());
    let _ = std::fs::remove_file(&nowhere);
}

/// A project file with a hook in it, which waits to be trusted.
fn with_a_hook(dir: &Path, command: &str) {
    let toml = format!("[[hooks]]\nevent = \"session_start\"\ncommand = {command:?}\n");
    std::fs::write(dir.join("atelier.toml"), toml).unwrap();
}

/// What a session has to say as it starts — here, that the project's
/// settings wait to be trusted — is said at the terminal that started it,
/// before its interface; and of a session nobody was at a terminal for
/// (Manager's), to the first terminal that comes to it.
#[test]
fn what_a_starting_session_says_reaches_a_terminal() {
    let mock = echo();
    let dir = project("bg-says");
    with_a_hook(&dir, "true");
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    let shown = term.text();
    let (said, interface) = (
        shown.find("project trust:").expect("the trust line"),
        shown.find("remote control of the session").unwrap(),
    );
    assert!(said < interface, "{shown}");
    term.line("/stop");
    assert_eq!(term.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));

    let mut manager = Term::start(&mock, &dir, &["manager"]);
    manager.wait_for("Atelier Manager");
    manager.keys(b"n\r");
    manager.wait_for("Background session ready");
    let host = background(&dir);
    manager.keys(b"q");
    assert_eq!(manager.exit(), 0);
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for(&format!("remote control of the session of pid {host}"));
    term.wait_for("project trust:");
    // Once: the next terminal is not told again.
    term.keys(b"\x04");
    assert_eq!(term.exit(), 0);
    let mut next = Term::start(&mock, &dir, &[]);
    next.wait_for(&format!("remote control of the session of pid {host}"));
    next.line("say hi");
    next.wait_for("re: hi");
    assert!(!next.text().contains("project trust:"), "{}", next.text());
    wait_idle(&dir);
    next.line("/stop");
    assert_eq!(next.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
}

/// A terminal that goes away while its session is still starting — here
/// it is killed while a `session_start` hook runs — leaves no session
/// behind: nobody would ever have been shown it.
#[test]
fn a_terminal_gone_before_its_session_is_up_leaves_none_behind() {
    let mock = echo();
    let dir = project("bg-gone");
    with_a_hook(&dir, "echo started > hook; sleep 5");
    let mut cmd = atelier(&mock.base_url(), &dir, &[]);
    cmd.env("ATELIER_TRUST_HOOKS", "1");
    let term = Term::spawn(cmd);
    wait_until("the hook to run", || dir.join("hook").exists());
    let host = background(&dir);
    assert!(alive(host));
    drop(term);
    wait_until("the session's process to be gone", || !alive(host));
    wait_until("the session to be nobody's", || record(&dir).is_none());
    assert!(ateliers_in(&dir).is_empty());
    // What it wrote while starting, which the terminal could not take
    // away, goes with the next start.
    assert_eq!(startup_logs(&dir).len(), 1, "{:?}", startup_logs(&dir));
    with_a_hook(&dir, "true");
    let mut next = Term::start(&mock, &dir, &[]);
    next.wait_for("remote control of the session of pid");
    assert!(startup_logs(&dir).is_empty(), "{:?}", startup_logs(&dir));
    let host = background(&dir);
    next.line("/stop");
    assert_eq!(next.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
}

/// `/stop` in a turn that will not end — the model has not answered — is
/// not waited for at the terminal, and the session ends where it is; an
/// `atelier` started in that moment waits for it to be gone instead of
/// joining it, and carries the conversation on in a session of its own.
#[test]
fn a_session_stopped_in_a_turn_that_will_not_end_makes_way_for_the_next() {
    let release = Arc::new(AtomicBool::new(false));
    let held = Arc::clone(&release);
    let mock = Mock::start(Arc::new(move |_, body, stream| {
        let said = last_user(body);
        if !said.contains("forever") {
            let word = said.split_whitespace().last().unwrap_or("");
            let _ = stream.write_all(&answer(&format!("re: {word}")));
            return;
        }
        // The model that never answers.
        while !held.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(20));
        }
    }));
    let dir = project("bg-stuck");
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    term.line("say one");
    term.wait_for("re: one");
    wait_idle(&dir);
    term.line("think forever");
    wait_until("the request to reach the model", || mock.requests() == 2);
    term.line("/stop");
    assert_eq!(term.exit(), 0);
    term.wait_for("the session was stopped: it has ended");

    let mut next = Term::start(&mock, &dir, &["--continue"]);
    next.wait_for("resumed session (");
    next.wait_for("remote control of the session of pid");
    assert!(!alive(host));
    let after = background(&dir);
    assert_ne!(after, host);
    next.wait_for("re: one");
    next.wait_for("── now ──");
    next.line("say two");
    next.wait_for("re: two");
    wait_idle(&dir);
    next.line("/stop");
    assert_eq!(next.exit(), 0);
    release.store(true, Ordering::SeqCst);
    wait_until("the session's process to be gone", || !alive(after));
    assert!(ateliers_in(&dir).is_empty());
}

/// A session goes on when the directory its sockets are in is taken away
/// under it — what a login manager does to a user's runtime directory once
/// their last login has ended — and nobody can reach it for as long as
/// there is no such directory. Once there is one again, as at the next
/// login, it puts its socket back where it said it is and claims its
/// session at the coordinator that starts there: the next `atelier` in the
/// directory comes back to it, in its conversation.
#[test]
fn a_session_whose_sockets_were_removed_is_reached_again_once_they_can_be_there() {
    let mock = echo();
    let dir = project("bg-rundir");
    let mut term = Term::start(&mock, &dir, &[]);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    term.line("say one");
    term.wait_for("re: one");
    wait_idle(&dir);
    term.line("/quit");
    assert_eq!(term.exit(), 0);
    let owner = record(&dir).unwrap();
    let socket = PathBuf::from(owner["socket"].as_str().unwrap());
    assert!(socket.starts_with(coord_dir(&dir)), "{owner}");

    // The last logout: the directory goes with all that is in it, and
    // there is none to be had (a file is in its place).
    std::fs::remove_dir_all(coord_dir(&dir)).unwrap();
    std::fs::write(coord_dir(&dir), "").unwrap();
    // Longer than the session takes to look for its socket, twice.
    thread::sleep(Duration::from_secs(5));
    assert!(alive(host));
    assert!(record(&dir).is_none());

    // The next login: there is a directory to be had again.
    std::fs::remove_file(coord_dir(&dir)).unwrap();
    wait_until("the session to be where it said it is", || {
        socket.exists()
            && record(&dir)
                .is_some_and(|now| now["pid"] == host && now["socket"] == owner["socket"])
    });
    let mut back = Term::start(&mock, &dir, &[]);
    back.wait_for("re: one");
    back.wait_for("── now ──");
    back.line("say two");
    back.wait_for("re: two");
    assert_eq!(background(&dir), host);
    wait_idle(&dir);
    back.line("/stop");
    assert_eq!(back.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
    // What it put back went with it.
    assert!(!socket.exists());
}

/// A terminal that really goes away: the atelier at it is the leader of a
/// session whose controlling terminal the pseudo-terminal is — as it is
/// under no shell at all, or `exec`'d from one — and it is hung up. It
/// dies, as the terminal's foreground job does, and the session in the
/// background does not: it was started as the leader of a session of its
/// own, with no controlling terminal — nothing a terminal's end signals
/// reaches it, and neither it nor what it runs finds that terminal behind
/// `/dev/tty`. The hangup here goes to the terminal's whole process group,
/// which is all there is in its session.
#[test]
fn a_background_session_survives_its_terminal_hanging_up() {
    if Command::new("setsid").arg("--version").output().is_err() {
        eprintln!("skipped: no setsid(1) to give the terminal a session with");
        return;
    }
    let mock = echo();
    let dir = project("bg-hup");
    let plain = atelier(&mock.base_url(), &dir, &[]);
    let mut cmd = Command::new("setsid");
    cmd.arg("--ctty").arg(BIN).current_dir(&*dir);
    for (key, value) in plain.get_envs() {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    let mut term = Term::spawn(cmd);
    term.wait_for("remote control of the session of pid");
    let host = background(&dir);
    // (`setsid` became the atelier: the session's leader is the terminal's.)
    let exe = std::fs::read_link(format!("/proc/{}/exe", term.pid())).unwrap();
    assert_eq!(exe, Path::new(BIN));
    assert_eq!(group_of(term.pid()), Some(term.pid()));
    assert_eq!(session_of(term.pid()), Some(term.pid()));
    assert_ne!(terminal_of(term.pid()), Some(0));
    // The session's process: its own group, its own session, no terminal.
    assert_eq!(group_of(host), Some(host));
    assert_eq!(session_of(host), Some(host));
    assert_eq!(terminal_of(host), Some(0));
    term.line("say one");
    term.wait_for("re: one");
    wait_idle(&dir);

    Command::new("kill")
        .args(["-HUP", "--", &format!("-{}", term.pid())])
        .status()
        .unwrap();
    assert_eq!(term.exit(), -1);
    wait_until("the terminal to be off the session", || {
        Remote::connect(&dir).result("owner/status", json!({}))["remotes"] == 0
    });
    assert!(alive(host));

    let mut back = Term::start(&mock, &dir, &[]);
    back.wait_for("re: one");
    back.wait_for("── now ──");
    back.line("say two");
    back.wait_for("re: two");
    wait_idle(&dir);
    back.line("/stop");
    assert_eq!(back.exit(), 0);
    wait_until("the session's process to be gone", || !alive(host));
    assert!(ateliers_in(&dir).is_empty());
}

// ------------------------------------------- a session outlives its binary

/// A session in the background outlives the atelier it was started from.
/// Once the program on disk is another one, every terminal on the session
/// is told, once — and so is one that attaches later — with what to do
/// about it: `/restart`. That says what it would interrupt and does
/// nothing, unless it is forced; then the process that hosts the session
/// starts it again on the program that is installed, with the flags it had
/// and in the conversation and the mode it was in, what it had started is
/// stopped, and every terminal comes back to it by itself. A program is
/// told the session is restarting, and finds it again where it was.
#[test]
fn a_background_session_is_told_of_a_newer_atelier_and_restarts_on_it() {
    let mock = Mock::scripted(|n, body| {
        let said = last_user(body);
        match said.split_whitespace().last() {
            _ if after_tool(body) => answer("started"),
            Some(gate) if gate.starts_with("go-") => tool_calls(&[(
                &format!("call_{n}"),
                "bash",
                json!({
                    "command": format!(
                        "echo $$ > job.pid; while [ ! -e {gate} ]; do sleep 0.02; done"
                    ),
                    "background": true,
                }),
            )]),
            Some(word) => answer(&format!("re: {word}")),
            None => answer("re"),
        }
    });
    let dir = project("outlive");
    let _managed = Managed(&dir);
    // The atelier that is installed: a copy of this one, where the test
    // can put another in its place.
    let bin = dir.with_extension("home").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let installed = bin.join("atelier");
    std::fs::copy(BIN, &installed).unwrap();

    let mut first = Term::spawn(atelier_at(&installed, &mock.base_url(), &dir, &[]));
    first.wait_for("remote control of the session of pid");
    let host = background(&dir);
    let exe = |pid: u32| std::fs::read_link(format!("/proc/{pid}/exe")).unwrap();
    assert_eq!(exe(host), installed);
    first.line("say one");
    first.wait_for("re: one");
    wait_idle(&dir);
    let before = Remote::connect(&dir).result("owner/status", json!({}));
    assert!(before["conversation_id"].is_string(), "{before}");
    assert_eq!(before["mode"], "yolo", "{before}");

    // Another atelier is installed over it, as an update installs one: a
    // new file, renamed into place. (It says it is a later version, and is
    // this one for the rest.)
    let newer = bin.join("atelier.new");
    std::fs::write(
        &newer,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n--version) echo 'atelier 99.0.0 (a test)';;\n\
             *) exec '{BIN}' \"$@\";;\nesac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&newer, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::rename(&newer, &installed).unwrap();
    let told = "atelier 99.0.0 is installed, and this session runs";
    first.wait_for(told);
    first.wait_for("/restart starts this session again on it, in the conversation it holds");

    // A terminal that attaches later is told too, and a program is not
    // (it reads `initialize`); nobody is told twice.
    let mut second = Term::start(&mock, &dir, &[]);
    second.wait_for("remote control of the session of pid");
    second.wait_for(told);
    let mut program = Remote::attach(&dir, false);
    let hello = Remote::connect(&dir).result(
        "initialize",
        json!({"client": {"name": "test", "version": "1"}}),
    );
    assert_eq!(hello["capabilities"]["restart"], true, "{hello}");
    thread::sleep(Duration::from_secs(5));
    for (term, which) in [(&first, "first"), (&second, "second")] {
        assert_eq!(term.raw().matches(told).count(), 1, "the {which} terminal");
    }
    assert!(
        !program
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.to_string().contains("99.0.0")),
        "a program was sent a line that is for terminals"
    );

    // Something is running, and the mode is another than it started in.
    first.line("work go-job");
    first.wait_for("started");
    wait_idle(&dir);
    wait_until("the job to say which process it is", || {
        std::fs::read_to_string(dir.join("job.pid")).is_ok_and(|pid| pid.ends_with('\n'))
    });
    let job: u32 = std::fs::read_to_string(dir.join("job.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(job));
    first.line("/mode auto-edit");
    wait_until("the mode to be the one asked for", || {
        Remote::connect(&dir).result("owner/status", json!({}))["mode"] == "auto-edit"
    });

    // A restart would interrupt the job: it says so, and nothing happens.
    let refused = program.call("session/restart", json!({}));
    assert_eq!(refused["error"]["code"], -32001, "{refused}");
    assert_eq!(
        refused["error"]["data"]["running"],
        json!(["1 background job"]),
        "{refused}"
    );
    second.line("/restart");
    second.wait_for(
        "not restarted: it would interrupt 1 background job. `/restart --force` restarts all \
         the same",
    );
    second.line("/restart now");
    second.wait_for("usage: /restart [--force]");
    assert!(alive(host) && alive(job));
    assert_eq!(background(&dir), host);

    // Forced, it restarts: everybody is told, and the terminals come back.
    second.line("/restart --force");
    let closed = program.notification("session/closed");
    assert_eq!(closed["reason"], "restarting", "{closed}");
    let by = closed["by"].as_str().unwrap_or_default();
    assert!(
        by.starts_with("remote-") && by != format!("remote-{}", program.number),
        "{closed}"
    );
    program.closed();
    first.wait_for("the session is restarting (asked at remote ");
    second.wait_for("the session is restarting: this terminal comes back to it by itself");
    first.wait_for("── the session is back: atelier ");
    second.wait_for("── the session is back: atelier ");
    wait_until("the process that hosted it to be gone", || !alive(host));
    wait_until("what it had started to be stopped", || !alive(job));
    let again = background(&dir);
    assert_ne!(again, host);
    // On the program that is installed now, in the conversation and the
    // mode it was in, with both terminals on it.
    assert_eq!(exe(again), Path::new(BIN));
    let mut asking = Remote::connect(&dir);
    wait_until("both terminals to be back on the session", || {
        asking.result("owner/status", json!({}))["remotes"] == 2
    });
    let after = asking.result("owner/status", json!({}));
    assert_eq!(
        after["conversation_id"], before["conversation_id"],
        "{after}"
    );
    assert_eq!(after["mode"], "auto-edit", "{after}");
    assert_eq!(after["kind"], "managed", "{after}");
    let requests = mock.requests();
    first.line("say two");
    first.wait_for("re: two");
    second.wait_for("re: two");
    wait_idle(&dir);
    let sent = mock.body(requests);
    assert!(
        sent.contains("say one") && sent.contains("re: one"),
        "{sent}"
    );
    // It runs what is installed: there is nothing to tell any more.
    thread::sleep(Duration::from_secs(5));
    for term in [&first, &second] {
        assert_eq!(term.raw().matches(told).count(), 1);
    }

    second.line("/stop");
    assert_eq!(second.exit(), 0);
    assert_eq!(first.exit(), 0);
    wait_until("the session's process to be gone", || !alive(again));
    assert!(ateliers_in(&dir).is_empty());
}

/// A turn that runs is what a restart would interrupt, and it says which.
/// Forced, the turn is stopped as `/stop` stops one, with the command it
/// was running, and the session comes back in the conversation the turn
/// was in, the terminals with it.
#[test]
fn a_forced_restart_interrupts_the_turn_that_runs() {
    let mock = Mock::scripted(|n, body| {
        if after_tool(body) {
            return answer("finished");
        }
        let said = last_user(body);
        match said.split_whitespace().last() {
            Some("hold") => gated_bash(&format!("call_{n}")),
            Some(word) => answer(&format!("re: {word}")),
            None => answer("re"),
        }
    });
    let dir = project("restart-turn");
    let _managed = Managed(&dir);
    let mut first = Term::start(&mock, &dir, &[]);
    first.wait_for("remote control of the session of pid");
    let host = background(&dir);
    first.line("say one");
    first.wait_for("re: one");
    wait_idle(&dir);
    let mut second = Term::start(&mock, &dir, &[]);
    second.wait_for("remote control of the session of pid");
    let held = Remote::connect(&dir).result("owner/status", json!({}))["conversation_id"].clone();

    first.line("please hold");
    wait_until("the command to start", || dir.join("started").exists());
    second.line("/restart");
    second.wait_for("not restarted: it would interrupt turn 2. `/restart --force` restarts");
    assert_eq!(background(&dir), host);
    assert!(alive(host));

    second.line("/restart --force");
    first.wait_for("── the session is back: atelier ");
    second.wait_for("── the session is back: atelier ");
    wait_until("the process that hosted it to be gone", || !alive(host));
    let again = background(&dir);
    assert_ne!(again, host);
    // The command went with the turn: letting it go now changes nothing.
    std::fs::write(dir.join("go"), "").unwrap();
    let mut asking = Remote::connect(&dir);
    wait_until("both terminals to be back on the session", || {
        asking.result("owner/status", json!({}))["remotes"] == 2
    });
    let after = asking.result("owner/status", json!({}));
    assert_eq!(after["conversation_id"], held, "{after}");
    assert_eq!(after["busy"], false, "{after}");
    let requests = mock.requests();
    second.line("say two");
    second.wait_for("re: two");
    first.wait_for("re: two");
    wait_idle(&dir);
    let sent = mock.body(requests);
    assert!(
        sent.contains("say one") && sent.contains("please hold"),
        "{sent}"
    );
    assert!(!first.text().contains("finished"), "{}", first.text());

    first.line("/stop");
    assert_eq!(first.exit(), 0);
    assert_eq!(second.exit(), 0);
    wait_until("the session's process to be gone", || !alive(again));
    assert!(ateliers_in(&dir).is_empty());
}

/// A session that runs in a terminal of its own is not started again from
/// a front end: it says so in `initialize`, refuses `session/restart`, and
/// `/restart` typed there, or at a terminal attached to it, says what to do
/// instead. It is told of a newer atelier all the same, with that.
#[test]
fn a_session_in_its_own_terminal_is_restarted_by_hand() {
    let mock = echo();
    let dir = project("outlive-fg");
    let bin = dir.with_extension("home").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let installed = bin.join("atelier");
    std::fs::copy(BIN, &installed).unwrap();
    let mut owner = Term::spawn(atelier_at(
        &installed,
        &mock.base_url(),
        &dir,
        &["--foreground"],
    ));
    wait_owner(&dir, owner.pid());
    owner.wait_for("/help for commands");

    let mut program = Remote::connect(&dir);
    let hello = program.result(
        "initialize",
        json!({"client": {"name": "test", "version": "1"}}),
    );
    assert_eq!(hello["capabilities"]["restart"], false, "{hello}");
    let refused = program.call("session/restart", json!({"force": true}));
    assert_eq!(refused["error"]["code"], -32601, "{refused}");
    owner.line("/restart");
    owner.wait_for("is not restarted from inside");
    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session of pid");
    remote.line("/restart --force");
    remote.wait_for("this session is not restarted from here");
    assert!(alive(owner.pid()));

    // Another build of the same version takes its place on disk.
    let newer = bin.join("atelier.new");
    std::fs::copy(BIN, &newer).unwrap();
    std::fs::rename(&newer, &installed).unwrap();
    let told = "has been installed since this session started: quit and start `atelier \
                --continue`";
    owner.wait_for(told);
    remote.wait_for(told);

    remote.keys(b"\x04");
    assert_eq!(remote.exit(), 0);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

// ------------------------------------------------- the owner's own terminal

/// A session in its own terminal that is made to exit where it is — ended
/// from a remote in a turn that will not end — gives the terminal back as
/// a quit does: the modes it had, pasting unmarked again, the cursor on a
/// line of its own with nothing under it of a draft of several rows, and
/// then the line that says what happened.
#[test]
fn a_terminal_made_to_exit_is_given_back_as_a_quit_leaves_it() {
    let release = Arc::new(AtomicBool::new(false));
    let held = Arc::clone(&release);
    let mock = Mock::start(Arc::new(move |_, _, _| {
        // The model that never answers.
        while !held.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(20));
        }
    }));
    let dir = project("forced-exit");
    let mut owner = Term::owner(&mock, &dir, &[]);
    owner.line("think forever");
    wait_until("the request to reach the model", || mock.requests() == 1);
    // A draft of three rows is on the input line (Ctrl-J starts a row).
    owner.keys(b"row one\nrow two\nrow three");
    owner.wait_for("row three");

    let mut remote = Remote::attach(&dir, false);
    remote.result("session/stop", json!({}));
    assert_eq!(owner.exit(), 0);
    release.store(true, Ordering::SeqCst);
    let raw = owner.raw();
    let said = raw
        .rfind("this session was stopped (/stop at remote 1); it has ended.")
        .unwrap_or_else(|| panic!("no last word in {raw:?}"));
    // Out of what was drawn: a fresh line, and nothing below it.
    let left = "\x1b[0m\x1b[?25h\r\n\x1b[J";
    let cleared = raw
        .rfind(left)
        .unwrap_or_else(|| panic!("the terminal was not cleared below the cursor: {raw:?}"));
    assert!(cleared < said, "{raw:?}");
    assert!(
        !raw[cleared + left.len()..].contains("row t"),
        "the draft was drawn again after the terminal was given back: {raw:?}"
    );
    // Pasting is unmarked again, and that is the last word on it.
    let off = raw.rfind("\x1b[?2004l").expect("paste marks turned off");
    assert!(
        raw.rfind("\x1b[?2004h").is_some_and(|on| on < off),
        "{raw:?}"
    );
    assert!(cleared < off, "{raw:?}");
    assert!(ateliers_in(&dir).is_empty());
}

/// A question asked between turns — here by `/workers merge` — is answered
/// on the input line of the terminal that owns the session, and what is
/// pasted there is part of the answer: text for the line, which a paste
/// never enters, and which Enter gives.
#[test]
fn what_is_pasted_answers_a_question_asked_between_turns() {
    let mock = echo();
    let dir = project("paste-answer");
    let result = a_workers_commit(&dir);
    let id = "0123456789abcdef0123456789abcdef";
    git(
        &dir,
        &["update-ref", &format!("refs/atelier/workers/{id}"), &result],
    );
    let mut owner = Term::owner(&mock, &dir, &["--mode", "delegate"]);
    owner.line(&format!("/workers merge {id}"));
    owner.wait_for("Fast-forward your checkout from");
    let notes = || std::fs::read_to_string(dir.join("notes")).unwrap_or_default();

    // The second choice, pasted with the line end a copied line has: it
    // is on the line, drawn there, and not given.
    let lines = drawn(&owner, "› 2");
    owner.keys(b"\x1b[200~2\r\x1b[201~");
    owner.wait_times("› 2", lines + 1);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(notes(), "one\n");
    assert!(!owner.text().contains("answered"), "{}", owner.text());
    // Enter gives it.
    owner.keys(b"\r");
    wait_until("the checkout to have the result", || {
        notes() == "one\ntwo\n"
    });
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]), result);

    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}

// ------------------------------------- what a backend says between turns

/// A stand-in for the `claude` CLI: it answers one prompt, and then, when
/// the test says, reports twice on work it had left running — each report
/// a turn of its own, whose text ends without a line end.
const REPORTING_CLAUDE: &str = r#"#!/bin/sh
set -eu
here=$(dirname "$0")
IFS= read -r user
uuid=$(printf '%s' "$user" | sed 's/.*"uuid":"\([^"]*\)".*/\1/')
say() {
    echo "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"$1\"}}}"
    echo "{\"type\":\"assistant\",\"uuid\":\"$2\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"$1\"}]}}"
    echo "{\"type\":\"result\",\"result\":\"$1\",\"num_turns\":1}"
}
echo '{"type":"system","subtype":"init","session_id":"fixture","model":"fixture"}'
echo "{\"type\":\"command_lifecycle\",\"state\":\"started\",\"command_uuid\":\"$uuid\"}"
say "on it" a
echo "{\"type\":\"command_lifecycle\",\"state\":\"completed\",\"command_uuid\":\"$uuid\"}"
for n in 1 2; do
    # (Not for good: not once its atelier is gone, in a test that failed.)
    while [ ! -e "$here/report-$n" ]; do
        kill -0 $PPID 2>/dev/null || exit 0
        sleep 0.02
    done
    say "report $n: the build is done" "r$n"
done
read -r next || exit 0
"#;

/// What a backend says by itself between two turns — claude reporting on
/// work it left running — is whole at every front end once it is said: a
/// terminal attached to the session ends the line and leaves a blank one,
/// as the owner's terminal does, so the next report does not go on where
/// the last one stopped; and a program is told where each one ends.
#[test]
fn what_a_backend_says_between_turns_is_whole_at_every_front_end() {
    use std::os::unix::fs::PermissionsExt;
    let mock = echo();
    let dir = project("idle-report");
    let cli = dir.join("claude-cli");
    std::fs::write(&cli, REPORTING_CLAUDE).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = atelier(&mock.base_url(), &dir, &["--foreground", "--claude"]);
    cmd.env("ATELIER_CLAUDE_BIN", &cli);
    let mut owner = Term::spawn(cmd);
    wait_owner(&dir, owner.pid());
    owner.wait_for("/help for commands");
    owner.line("start the build");
    owner.wait_for("on it");
    wait_idle(&dir);

    let mut remote = Term::start(&mock, &dir, &["--attach"]);
    remote.wait_for("remote control of the session of pid");
    let mut program = Remote::attach(&dir, false);
    for n in 1..=2 {
        std::fs::write(dir.join(format!("report-{n}")), "").unwrap();
        let said = format!("report {n}: the build is done");
        owner.wait_for(&said);
        remote.wait_for(&said);
        // A program is sent the text, and then where it ends.
        let idle = |program: &mut Remote, what: &str| {
            program.next(what, |m| m["method"] == "event/idle")["params"].clone()
        };
        let text = idle(&mut program, "the report");
        assert_eq!(text["kind"], "text", "{text}");
        assert_eq!(text["text"], said, "{text}");
        let end = idle(&mut program, "its end");
        assert_eq!(end["kind"], "end", "{end}");
    }
    // The second report did not go on where the first one stopped, at the
    // owner's terminal or at the remote one: each is a line of its own,
    // with a blank one after it.
    wait_idle(&dir);
    thread::sleep(Duration::from_millis(500));
    // (And the owner's transcript has who was there for them before them.)
    let shown = owner.raw();
    let at = |needle: &str| {
        shown
            .find(needle)
            .unwrap_or_else(|| panic!("no {needle}: {shown:?}"))
    };
    assert!(
        at("· remote 2 attached") < at("report 1: the build is done"),
        "{shown:?}"
    );
    for (term, which) in [(&owner, "the owner's"), (&remote, "the remote")] {
        let raw = term.raw();
        assert!(!raw.contains("donereport"), "{which} terminal: {raw:?}");
        for n in 1..=2 {
            // (As the interface writes a line it will not draw again:
            // to its end, and the blank one.)
            let whole = format!("report {n}: the build is done\x1b[0m\r\n\x1b[0m\r\n");
            assert!(
                raw.contains(&whole),
                "report {n} is not a line of its own with a blank one after it at {which} \
                 terminal: {raw:?}"
            );
        }
    }

    remote.keys(b"\x04");
    assert_eq!(remote.exit(), 0);
    owner.line("/quit");
    assert_eq!(owner.exit(), 0);
}
