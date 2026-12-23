//! End-to-end tests of `[plan] reads` (see `docs/permissions.md`, "Commands
//! you vouch for"), through the real binary: the list as the user's own
//! file holds it, as a project's file holds it — which counts once the
//! project is trusted — and as `atelier permissions check` reports it.
//!
//! A mock of an OpenAI-compatible server plays the model and has it call
//! `bash` in a `--print --mode plan` run; what came of the call is read
//! where the model reads it, in the tool result of its next request. The
//! command is `expr 40 + 2`: a program atelier does not know to only read,
//! found on every machine, whose output says that it ran.
//!
//! The helpers are those of `tests/redirects.rs` in their smallest form.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

/// How long a run of the binary may take.
const DEADLINE: Duration = Duration::from_secs(30);

/// The command the model runs, and what it prints.
const COMMAND: &str = "expr 40 + 2";
const PRINTED: &str = "42";

// ----------------------------------------------------------------- the model

/// The mock model: it calls `bash` with [`COMMAND`] when the user has
/// spoken and says `done` once it has the result. Keeps what it was sent.
struct Model {
    port: u16,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Model {
    fn start() -> Model {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the mock model");
        let port = listener.local_addr().expect("local addr").port();
        // Non-blocking accept so the loop can see the stop flag.
        listener.set_nonblocking(true).expect("non-blocking");
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (stopped, seen) = (Arc::clone(&stop), Arc::clone(&requests));
        let handle = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = answer(stream, &seen);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Model {
            port,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    /// The tool results the model was given, in the order it got them.
    fn tool_results(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        let Some(last) = requests.last() else {
            return Vec::new();
        };
        let messages = last["messages"].as_array().expect("messages");
        (messages.iter())
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Read one HTTP request and answer it as the model.
fn answer(stream: TcpStream, seen: &Mutex<Vec<Value>>) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let (mut content_length, mut request_line) = (0usize, String::new());
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
            break;
        }
        if request_line.is_empty() {
            request_line = line.trim_end().to_string();
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    // atelier's startup asks every provider whether it is an oxinfer
    // server; a mock is not one.
    if request_line.starts_with("GET ") {
        writer.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")?;
        return Ok(());
    }
    let request: Value = serde_json::from_slice(&body).expect("a chat request is JSON");
    let messages = request["messages"].as_array().expect("messages");
    let delta = match messages.last().and_then(|m| m["role"].as_str()) {
        Some("tool") => json!({"content": "done"}),
        _ => json!({"tool_calls": [{
            "index": 0, "id": "call_1", "type": "function",
            "function": {
                "name": "bash",
                "arguments": json!({ "command": COMMAND }).to_string(),
            },
        }]}),
    };
    seen.lock().unwrap().push(request);
    let chunk = json!({"choices": [{"index": 0, "delta": delta}]});
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
         Connection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n"
    );
    writer.write_all(response.as_bytes())?;
    writer.flush()?;
    let _ = writer.shutdown(Shutdown::Write);
    Ok(())
}

// --------------------------------------------------------------- the project

/// A project directory of the test's own, with everything atelier keeps
/// for it next to it. Removed when dropped.
struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Project {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "atelier-reads-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create the project");
        // As atelier names it: the working directory, symlinks resolved.
        Project(dir.canonicalize().expect("the project's real path"))
    }

    /// The user's own `atelier.toml`, which needs nobody's trust.
    fn user_file(&self) -> PathBuf {
        let dir = self.0.join(".user-config").join("atelier");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("atelier.toml")
    }

    /// The project's `atelier.toml`.
    fn file(&self) -> PathBuf {
        self.0.join("atelier.toml")
    }

    /// The `atelier` binary, set up to talk to the model at `base_url` from
    /// this project with nothing of the outer environment or the real home
    /// leaking in.
    fn atelier(&self, base_url: &str) -> Command {
        let dir = &self.0;
        let mut command = Command::new(env!("CARGO_BIN_EXE_atelier"));
        command
            .current_dir(dir)
            .env("ATELIER_BASE_URL", base_url)
            .env("ATELIER_MODEL", "mock")
            .env("ATELIER_NO_COORDINATOR", "1")
            .env("XDG_STATE_HOME", dir.with_extension("state"))
            .env(
                "ATELIER_STATE_DIR",
                dir.with_extension("state").join("atelier"),
            )
            .env("XDG_RUNTIME_DIR", dir.with_extension("run"))
            .env("XDG_CONFIG_HOME", dir.join(".user-config"))
            .env("XDG_DATA_HOME", dir.with_extension("data"))
            .env("HOME", dir.with_extension("home"));
        for name in [
            "ATELIER_APPROVE",
            "ATELIER_TRUST_HOOKS",
            "ATELIER_TRUST_PROJECT",
            "ATELIER_API_KEY",
            "ATELIER_TRACE",
            "ATELIER_DEBUG",
            "ATELIER_BACKEND",
            "ATELIER_CONTEXT_LIMIT",
            "ATELIER_REVIEW",
            "ATELIER_MODE",
            "ATELIER_PARALLEL_TOOLS",
            "ATELIER_SANDBOX",
        ] {
            command.env_remove(name);
        }
        command
    }

    /// Run `atelier <args>` here to its end, with `env` added.
    fn run(&self, base_url: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut child = self
            .atelier(base_url)
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn atelier");
        // Read the pipes while it runs: it must not wait on a full one.
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let out = thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stdout.read_to_end(&mut text);
            text
        });
        let err = thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text);
            text
        });
        let deadline = Instant::now() + DEADLINE;
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                break child.wait().expect("wait for atelier");
            }
            thread::sleep(Duration::from_millis(20));
        };
        Output {
            status,
            stdout: out.join().unwrap(),
            stderr: err.join().unwrap(),
        }
    }

    /// One `--print` run in plan mode, in which the model runs
    /// [`COMMAND`]: what the model was told came of it, and the run's
    /// stderr.
    fn plan(&self, env: &[(&str, &str)]) -> (String, String) {
        let model = Model::start();
        let out = self.run(
            &model.base_url(),
            &["--print", "--mode", "plan", "look into it"],
            env,
        );
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "atelier --print failed: {stderr}");
        let results = model.tool_results();
        assert_eq!(results.len(), 1, "{results:?}\n{stderr}");
        (results[0].clone(), stderr)
    }

    /// `atelier permissions check --mode plan -- <COMMAND>`: its lines.
    fn check(&self) -> Vec<String> {
        let mut args = vec!["permissions", "check", "--mode", "plan", "--"];
        args.extend(COMMAND.split(' '));
        let out = self.run("http://127.0.0.1:9/v1", &args, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "permissions check failed: {stderr}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout.lines().map(str::to_string).collect()
    }

    /// `atelier trust accept`, as a user does it for scripts.
    fn trust(&self) {
        let out = self.run("http://127.0.0.1:9/v1", &["trust", "accept"], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "trust accept failed: {stderr}");
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        for kept in ["", "state", "run", "data", "home"] {
            let dir = match kept {
                "" => self.0.clone(),
                extension => self.0.with_extension(extension),
            };
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// What plan mode answers a `bash` call it does not run.
const REFUSED: &str = "error: plan mode: bash is not available";

// ----------------------------------------------------------------- the tests

/// **The user's own file.** A command an allow rule covers is refused in
/// plan mode while nobody says it only reads, and runs once the user's
/// `[plan] reads` names it. The entry alone runs nothing: the allow rule is
/// what says the command may run.
#[test]
fn a_command_the_users_file_vouches_for_runs_in_plan_mode() {
    let project = Project::new("user");
    let rule = "[permissions]\nallow = [\"bash(expr *)\"]\n";
    let reads = "[plan]\nreads = [\"expr *\"]\n";

    std::fs::write(project.user_file(), rule).unwrap();
    let (result, _) = project.plan(&[]);
    assert!(result.starts_with(REFUSED), "{result}");
    assert!(
        result.contains(
            "known to only read. A rule covers this one, but `expr 40 + 2` is not known to only \
             read: `expr` is not a program known to only read.)"
        ),
        "{result}"
    );

    std::fs::write(project.user_file(), format!("{rule}\n{reads}")).unwrap();
    let (result, _) = project.plan(&[]);
    assert!(!result.starts_with("error:"), "{result}");
    assert!(result.contains(PRINTED), "{result}");

    std::fs::write(project.user_file(), reads).unwrap();
    let (result, _) = project.plan(&[]);
    assert!(result.starts_with(REFUSED), "{result}");
    assert!(
        result.contains(
            "on the user's word, which these have: `expr *`; no such rule covers this one.)"
        ),
        "{result}"
    );
}

/// **A project's file.** Its `[plan] reads` is a gated setting: the entry
/// counts once the project is trusted — for good with `atelier trust
/// accept`, for a run with `ATELIER_TRUST_PROJECT=1` — and until then the
/// command is refused, and the run says what it skipped.
#[test]
fn a_projects_entries_count_once_the_project_is_trusted() {
    let project = Project::new("project");
    // The allow rule is the user's own, so that it is in force either way.
    std::fs::write(
        project.user_file(),
        "[permissions]\nallow = [\"bash(expr *)\"]\n",
    )
    .unwrap();
    std::fs::write(project.file(), "[plan]\nreads = [\"expr *\"]\n").unwrap();

    let (result, stderr) = project.plan(&[]);
    assert!(result.starts_with(REFUSED), "{result}");
    assert!(!result.contains("on the user's word"), "{result}");
    assert!(
        stderr.contains("project trust: skipped 1 command taken to only read"),
        "{stderr}"
    );

    let (result, _) = project.plan(&[("ATELIER_TRUST_PROJECT", "1")]);
    assert!(result.contains(PRINTED), "{result}");
    let (result, _) = project.plan(&[]);
    assert!(result.starts_with(REFUSED), "{result}");

    project.trust();
    let (result, stderr) = project.plan(&[]);
    assert!(result.contains(PRINTED), "{result}");
    assert!(!stderr.contains("project trust:"), "{stderr}");

    // Another entry is another decision: none of the list counts until it
    // is taken.
    std::fs::write(project.file(), "[plan]\nreads = [\"expr *\", \"make *\"]\n").unwrap();
    let (result, _) = project.plan(&[]);
    assert!(result.starts_with(REFUSED), "{result}");
}

/// **`permissions check`** says what the list has in force — the user's
/// entries, and a trusted project's — which entry a command runs on, and
/// that an untrusted project's are not counted.
#[test]
fn permissions_check_lists_what_is_taken_to_only_read() {
    let project = Project::new("check");
    let user = project.user_file();
    std::fs::write(
        &user,
        "[permissions]\nallow = [\"bash(expr *)\"]\n\n[plan]\nreads = [\"kubectl get *\", \"*\"]\n",
    )
    .unwrap();
    std::fs::write(project.file(), "[plan]\nreads = [\"expr *\"]\n").unwrap();
    let ignored = "! ignored `[plan] reads` entry `*` (user): it has to start with the name of a \
                   program, as the pattern of a `bash(…)` rule does";

    assert_eq!(
        project.check(),
        [
            "decision: deny",
            &format!("rule:     bash(expr *) (user, {})", user.display()),
            "mode:     plan — read-only: `bash` runs only what an allow rule with a pattern \
             covers and is known to only read",
            "  `expr 40 + 2` is allowed by `bash(expr *)`",
            "  `expr 40 + 2` is not known to only read: `expr` is not a program known to only \
             read",
            "  a command you know to only read runs in plan mode once `[plan] reads` names it",
            "  taken to only read, besides what atelier knows to ([plan] reads): `kubectl get \
             *` (user)",
            ignored,
            "note: this project is not trusted, so its allow rules, its `[plan] reads` and its \
             mode default are not counted (atelier trust status)",
        ]
    );

    project.trust();
    assert_eq!(
        project.check(),
        [
            "decision: allow",
            &format!("rule:     bash(expr *) (user, {})", user.display()),
            "  `expr 40 + 2` is allowed by `bash(expr *)`",
            &format!(
                "  `expr 40 + 2` is taken to only read: `expr *` in [plan] reads (project, {})",
                project.file().display()
            ),
            "  taken to only read, besides what atelier knows to ([plan] reads): `kubectl get \
             *` (user), `expr *` (project)",
            ignored,
        ]
    );
}
