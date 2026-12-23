//! Real sessions for a test to act on: the `atelier` binary against a
//! scripted stand-in for an OpenAI-compatible server, each test with a
//! project directory and a coordinator of its own. The same fixtures as
//! `tests/own.rs` has for itself, for the tests that drive sessions from
//! outside (`tests/manager_tools.rs`, `tests/manager_agent.rs`).
//!
//! Included with `#[path = "support/sessions.rs"] mod sessions;`: it is not
//! part of `support/mod.rs`, which other tests compile whole.
//!
//! Nothing sleeps to let something happen: a test waits for a line, an
//! answer, a process to be gone, each with a deadline. The process table is
//! read from `/proc`, so this is Linux's.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

pub const BIN: &str = env!("CARGO_BIN_EXE_atelier");

/// How long a test waits for something that should happen at once (the
/// machine may be busy with other work).
pub const PATIENCE: Duration = Duration::from_secs(60);

pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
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
pub type Responder = Arc<dyn Fn(usize, &str, &mut TcpStream) + Send + Sync>;

pub struct Mock {
    port: u16,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Mock {
    pub fn scripted(script: impl Fn(usize, &str) -> Vec<u8> + Send + Sync + 'static) -> Mock {
        Mock::start(Arc::new(move |n, body, stream| {
            let _ = stream.write_all(&script(n, body));
        }))
    }

    /// Each request on a thread of its own, so that one held open does not
    /// keep the next from being answered.
    pub fn start(responder: Responder) -> Mock {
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

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    /// Every chat request's body so far.
    pub fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }

    /// How many chat requests the model was sent.
    pub fn requests(&self) -> usize {
        self.bodies.lock().unwrap().len()
    }

    /// What the user said last in each chat request so far.
    pub fn prompts(&self) -> Vec<String> {
        self.bodies().iter().map(|body| last_user(body)).collect()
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

/// The model says `text`.
pub fn answer(text: &str) -> Vec<u8> {
    let chunk = json!({"choices": [{"index": 0, "delta": {"content": text}}]});
    sse(&[format!("data: {chunk}\n\n")])
}

/// The model calls a tool.
pub fn tool_call(id: &str, name: &str, arguments: Value) -> Vec<u8> {
    let call = json!({"index": 0, "id": id, "type": "function",
                      "function": {"name": name, "arguments": arguments.to_string()}});
    let chunk = json!({"choices": [{"index": 0, "delta": {"tool_calls": [call]}}]});
    sse(&[format!("data: {chunk}\n\n")])
}

/// A `bash` call that says it started (its shell's pid in the file
/// `started`) and waits for the test to let it go (the file `go`): a turn
/// held open for as long as the test wants, in the session's directory. It
/// gives up by itself after a minute, so that a session killed under it
/// leaves no loop behind.
pub fn gated_bash(id: &str) -> Vec<u8> {
    let command = "echo $$ > started; i=0; while [ ! -e go ] && [ $i -lt 3000 ]; do sleep 0.02; \
                   i=$((i+1)); done; echo released";
    tool_call(id, "bash", json!({ "command": command }))
}

/// Whether a request ends on a tool's result: the step after a call,
/// rather than a prompt's first.
pub fn after_tool(body: &str) -> bool {
    let request: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let last = request["messages"]
        .as_array()
        .and_then(|m| m.last().cloned());
    last.is_some_and(|m| m["role"] == "tool")
}

/// What the user said last in a request.
pub fn last_user(body: &str) -> String {
    let request: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let last = messages.iter().rev().find(|m| m["role"] == "user");
    last.and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

// ------------------------------------------------------------ the project

/// A project directory of a test's own, removed — with the directories
/// beside it that stand for the user's — when the test has passed.
pub struct Project(PathBuf);

impl std::ops::Deref for Project {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        // A session in the background is detached from whoever started it,
        // by design: none outlives its test, passed or not. The Manager
        // agent is one, in a directory of its own.
        end_ateliers_in(&self.0);
        end_ateliers_in(&agent_dir(&self.0));
        // The test's coordinator goes with it, passed or not.
        stop_coordinator(&self.0);
        if thread::panicking() {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.0);
        for beside in ["run", "state", "data", "home", "config"] {
            let _ = std::fs::remove_dir_all(self.0.with_extension(beside));
        }
    }
}

pub fn project(name: &str) -> Project {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    // Short: the owner's socket goes in a directory beside it.
    let dir = std::env::temp_dir().join(format!("atl-mt-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // By its real path: what sessions are claimed and listed under.
    Project(dir.canonicalize().unwrap())
}

/// Where the Manager agent of the test whose project is `home` runs: its
/// directory in the state that stands for the user's.
pub fn agent_dir(home: &Path) -> PathBuf {
    home.with_extension("state").join("atelier").join("manager")
}

/// Where the coordinator of the project in `dir` is, and its owners'
/// sockets: a directory of the test's own.
pub fn coord_dir(dir: &Path) -> PathBuf {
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
pub fn coordinator_pid(dir: &Path) -> Option<u32> {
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
/// sockets in the directory beside `home` — the project whose coordinator
/// the test's sessions share.
pub fn atelier(mock: &Mock, home: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .current_dir(cwd)
        .env("ATELIER_BASE_URL", mock.base_url())
        .env("ATELIER_MODEL", "mock")
        .env("ATELIER_APPROVE", "all")
        .env("ATELIER_COORDINATOR_DIR", coord_dir(home))
        .env("ATELIER_NO_UPDATE", "1")
        .env("XDG_RUNTIME_DIR", home.with_extension("run"))
        .env("XDG_STATE_HOME", home.with_extension("state"))
        // What it keeps for the project: next to it, not in the real home.
        .env(
            "ATELIER_STATE_DIR",
            home.with_extension("state").join("atelier"),
        )
        .env("XDG_CONFIG_HOME", home.with_extension("config"))
        .env("XDG_DATA_HOME", home.with_extension("data"))
        .env("HOME", home.with_extension("home"))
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

/// The record of the owner of the session in `dir`, as the coordinator of
/// `home` has it — if the session has one.
pub fn record(home: &Path, dir: &Path) -> Option<Value> {
    let claims = ask_coordinator(home, "claims", json!({ "dir": dir }))?;
    let owner = claims["claims"][0]["owner"].clone();
    owner.is_object().then_some(owner)
}

/// What the owner `record` describes says of itself (`owner/status`), asked
/// on its socket without attaching.
pub fn owner_status(record: &Value) -> Option<Value> {
    use std::os::unix::net::UnixStream;
    let stream = UnixStream::connect(record["socket"].as_str()?).ok()?;
    stream.set_read_timeout(Some(PATIENCE)).ok()?;
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "owner/status", "params": {}});
    (&stream)
        .write_all(format!("{request}\n").as_bytes())
        .ok()?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).ok()?;
    let answer: Value = serde_json::from_str(&line).ok()?;
    answer.get("result").cloned()
}

/// Close the background session in `dir` as Atelier Manager does
/// (`managed/close`, which an idle one accepts), and see it gone: its
/// process too.
pub fn close_background(home: &Path, dir: &Path) {
    use std::os::unix::net::UnixStream;
    let owner = record(home, dir).expect("a session to close");
    assert_eq!(owner["kind"], "managed", "{owner}");
    let pid = owner["pid"].as_u64().unwrap() as u32;
    let mut answer = Value::Null;
    // (Asked again while it says it is busy: a turn's end is said a moment
    // before the session is idle.)
    wait_until("the background session to accept closing", || {
        let stream = UnixStream::connect(owner["socket"].as_str().unwrap()).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let request =
            json!({"jsonrpc": "2.0", "id": 1, "method": "managed/close", "params": owner});
        (&stream)
            .write_all(format!("{request}\n").as_bytes())
            .unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        answer = serde_json::from_str(&line).unwrap_or(Value::Null);
        answer.get("result").is_some()
    });
    wait_until("the background session to be gone", || {
        record(home, dir).is_none() && !alive(pid)
    });
}

/// Whether `pid` is a process that is still running (a zombie is not).
pub fn alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rsplit(')')
        .next()
        .and_then(|rest| rest.split_whitespace().next());
    state.is_some_and(|s| s != "Z")
}

/// Every `atelier` process started from this test binary that is still
/// running in `dir`.
pub fn ateliers_in(dir: &Path) -> Vec<u32> {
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
pub fn end_ateliers_in(dir: &Path) {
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
}

/// The pid a process wrote to `file`, once it has.
pub fn pid_in(file: &Path) -> u32 {
    let mut pid = None;
    wait_until(&format!("a pid in {}", file.display()), || {
        pid = std::fs::read_to_string(file)
            .ok()
            .and_then(|text| text.trim().parse().ok());
        pid.is_some()
    });
    pid.unwrap()
}

// ------------------------------------------------- a process on pipes

/// An `atelier` on pipes whose output the test can watch while it runs.
/// Killed when dropped: no test leaves one behind.
pub struct Piped {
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
    pub fn spawn(mut cmd: Command) -> Piped {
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

    /// The line REPL in `dir`, up and the session its: a session that takes
    /// work from Manager without a terminal to run it on.
    pub fn repl(mock: &Mock, home: &Path, dir: &Path) -> Piped {
        Piped::owner(atelier(mock, home, dir, &[]), home, dir)
    }

    /// `cmd`, once it owns the session in `dir` and takes remotes: a claim
    /// comes first, and until the interface is up the session is one that
    /// can only be looked at.
    pub fn owner(cmd: Command, home: &Path, dir: &Path) -> Piped {
        let piped = Piped::spawn(cmd);
        wait_until("the process to own its session and take remotes", || {
            let Some(owner) = record(home, dir).filter(|r| r["pid"] == piped.pid()) else {
                return false;
            };
            owner_status(&owner).is_some_and(|status| status["remote"] == true)
        });
        piped
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn line(&mut self, text: &str) {
        writeln!(self.child.stdin.as_mut().expect("stdin open"), "{text}").expect("write a line");
    }

    pub fn stdout(&self) -> String {
        self.stdout.lock().unwrap().clone()
    }

    pub fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    pub fn wait_for(&self, needle: &str) {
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
    pub fn exit(&mut self) -> i32 {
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
    pub fn finish(&mut self) -> i32 {
        drop(self.child.stdin.take());
        self.exit()
    }

    /// Kill the process outright, and see it gone.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Piped {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
/// read as a person would. Killed when dropped.
pub struct Term {
    child: Child,
    master: File,
    screen: Arc<Mutex<Vec<u8>>>,
}

impl Term {
    pub fn spawn(mut cmd: Command) -> Term {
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
        Term {
            child,
            master,
            screen,
        }
    }

    /// `atelier <args>` on a terminal, in `cwd`.
    pub fn start(mock: &Mock, home: &Path, cwd: &Path, args: &[&str]) -> Term {
        Term::spawn(atelier(mock, home, cwd, args))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Everything the terminal was sent, less the escape sequences.
    pub fn text(&self) -> String {
        let raw = String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned();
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

    pub fn wait_for(&self, needle: &str) {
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

    pub fn keys(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("type");
    }

    /// Type a line and Enter.
    pub fn line(&mut self, text: &str) {
        self.keys(text.as_bytes());
        self.keys(b"\r");
    }

    /// Wait for the process to end by itself: its exit status.
    pub fn exit(&mut self) -> i32 {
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
    }
}

// ------------------------------------------- a JSON-RPC client on pipes

/// The client end of an `atelier` that speaks JSON-RPC on its pipes, one
/// message per line: `serve`, `acp`, `manager mcp`.
pub struct Client {
    pub piped: Piped,
    seen: usize,
    next_id: u64,
}

impl Client {
    pub fn over(piped: Piped) -> Client {
        Client {
            piped,
            seen: 0,
            next_id: 0,
        }
    }

    /// `atelier serve <args>` in `dir`: a program driving a session of its
    /// own, which asks for approval as its client tells it to.
    pub fn serve(mock: &Mock, home: &Path, dir: &Path, args: &[&str]) -> Client {
        let mut all = vec!["serve"];
        all.extend_from_slice(args);
        let mut cmd = atelier(mock, home, dir, &all);
        cmd.env_remove("ATELIER_APPROVE");
        Client::over(Piped::spawn(cmd))
    }

    /// The next message for which `want` holds, skipping the others.
    pub fn next(&mut self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(message) = self.look(&want) {
                return message;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\nstdout:\n{}\nstderr:\n{}",
                self.piped.stdout(),
                self.piped.stderr()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The next message already here for which `want` holds, if any.
    pub fn look(&mut self, want: impl Fn(&Value) -> bool) -> Option<Value> {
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
                return Some(message);
            }
        }
        None
    }

    /// Send a request, and return its id without waiting for the answer.
    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.piped.line(&request.to_string());
        id
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.piped.line(&message.to_string());
    }

    /// The answer to the request `id`: its result, or its error.
    pub fn answer_to(&mut self, id: u64) -> Value {
        self.next(&format!("the answer to request {id}"), |m| {
            m["id"] == id && m.get("method").is_none()
        })
    }

    /// Send a request and wait for its result.
    pub fn result(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let answer = self.answer_to(id);
        assert!(answer.get("error").is_none(), "{method} failed: {answer}");
        answer["result"].clone()
    }

    pub fn notification(&mut self, method: &str) -> Value {
        self.next(method, |m| m["method"] == method)["params"].clone()
    }
}

// ------------------------------------------------- a managed session

/// Let a background session — detached from the test by design — end in
/// good order when its test failed before ending it: asked to yield, which
/// no tool under test ever does. ([`Project`] kills what is left after.)
pub struct Managed<'a>(pub &'a Path);

impl Drop for Managed<'_> {
    fn drop(&mut self) {
        if let Some(owner) = record(self.0, self.0)
            && owner["kind"] == "managed"
            && let Some(socket) = owner["socket"].as_str()
            && let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket)
        {
            let request = json!({"id":1,"jsonrpc":"2.0","method":"session/yield","params":{"by":"test cleanup"}});
            let _ = writeln!(stream, "{request}");
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline && record(self.0, self.0).is_some() {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}
