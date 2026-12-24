//! What a `read` rule keeps from the model (see `docs/permissions.md`, "What
//! a `read` rule covers"), through the real binary.
//!
//! `deny = ["read(.env*)", "read(secrets/**)"]` is the user saying that the
//! model must not see those files. A file's contents can reach the model by
//! many more ways than the `read` tool, and each test here takes one of
//! them: a mock of an OpenAI-compatible server plays the model, makes the
//! calls of that way in a `--print` run, and keeps every request it is
//! sent. Each denied file holds a marker that nothing else holds, so a
//! request with the marker in it — in a tool result, in the system prompt,
//! in the context gathered before the turn — is a leak, whatever carried
//! it.
//!
//! Every way is run three times: without the rules, where the marker has
//! to arrive (else the test would prove nothing); under the deny rules;
//! and under the same rules as `ask`, which in a `--print` run has nobody
//! to ask and so must keep the file back too.
//!
//! Nothing here waits on a clock: the model answers a request from what
//! the request holds, and listings are compared as sets.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a run of the binary may take.
const DEADLINE: Duration = Duration::from_secs(120);

/// What every denied file holds and nothing else does: the end of each
/// marker below. A request with it in it shows a denied file.
const MARK: &str = "48151623";

/// `.env`.
const ENV: &str = "zq-env-48151623";
/// `secrets/key.txt`.
const KEY: &str = "zq-key-48151623";
/// `secrets/conf.rs`: the value of a constant.
const CODE: &str = "zq-code-48151623";
/// `secrets/conf.rs`: an argument of a call.
const CALL: &str = "zq-call-48151623";
/// `secrets/notes.rs`: a `TODO` comment.
const TODO: &str = "zq-todo-48151623";
/// `secrets/nb.ipynb`.
const CELL: &str = "zq-cell-48151623";
/// `secrets/AGENTS.md`.
const NESTED: &str = "zq-nested-48151623";
/// A file of a skill that `read(.env*)` names.
const SKILL: &str = "zq-skill-48151623";
/// `secrets/doc.pdf`, as its text.
const PAGE: &str = "ZQPAGE48151623";
/// A file no rule names: it has to stay visible.
const OPEN: &str = "pub-open-0001";

/// A picture of one pixel.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x56, 0xc7, 0x2f, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// A pattern for `grep` that finds every marker and is none itself (the
/// model's own calls are in the requests too).
const FIND: &str = "zq-[a-z]+-4815";

/// The rules under test.
const RULES: &str = r#"["read(.env*)", "read(secrets/**)"]"#;

// ----------------------------------------------------------------- the model

/// What the model answers a request with: a `delta` of a chat completion.
type Script = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// The mock model. Keeps every request it was sent.
struct Model {
    port: u16,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Model {
    fn start(script: Script) -> Model {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the mock model");
        let port = listener.local_addr().expect("local addr").port();
        // Non-blocking accept so the loop can see the stop flag.
        listener.set_nonblocking(true).expect("non-blocking");
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (stopped, seen) = (Arc::clone(&stop), Arc::clone(&requests));
        let handle = thread::spawn(move || {
            let mut serving = Vec::new();
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    // A thread each: a subagent in the background talks to
                    // the model while its parent does.
                    Ok((stream, _)) => {
                        let (script, seen) = (Arc::clone(&script), Arc::clone(&seen));
                        serving.push(thread::spawn(move || {
                            let _ = answer(stream, &script, &seen);
                        }));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for thread in serving {
                let _ = thread.join();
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
fn answer(stream: TcpStream, script: &Script, seen: &Mutex<Vec<Value>>) -> std::io::Result<()> {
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
    let delta = script(&request);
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

/// The messages of `request` with `role`.
fn messages<'a>(request: &'a Value, role: &str) -> Vec<&'a Value> {
    let all = request["messages"].as_array().expect("messages");
    all.iter().filter(|m| m["role"] == role).collect()
}

/// A message's content as text, whatever shape it has.
fn text_of(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The answer that calls the tool `name`; `n` tells the calls apart.
fn call(n: usize, name: &str, args: &Value) -> Value {
    json!({"tool_calls": [{
        "index": 0, "id": format!("call_{n}"), "type": "function",
        "function": { "name": name, "arguments": args.to_string() },
    }]})
}

/// A model that makes `calls` one after the other, each once it has the
/// result of the one before, and then says `done`.
fn calls(calls: Vec<(&'static str, Value)>) -> Script {
    Arc::new(move |request| {
        let done = messages(request, "tool").len();
        match calls.get(done) {
            Some((name, args)) => call(done, name, args),
            None => json!({"content": "done"}),
        }
    })
}

/// What opens the prompt a subagent is given by [`delegating`].
const CHILD: &str = "CHILD-TASK";

/// A model whose main conversation hands the work to a subagent (`task`
/// with `how` added to its arguments), which makes `calls` and reports.
///
/// The main conversation's last word waits for the subagent's last request:
/// a `--print` run stops a subagent still working in the background when
/// its last prompt is answered, and what such a subagent was shown has to
/// be seen here first.
fn delegating(how: Value, calls: Vec<(&'static str, Value)>) -> Script {
    let through = Arc::new((Mutex::new(false), Condvar::new()));
    Arc::new(move |request| {
        let first = messages(request, "user").first().map(|m| text_of(m));
        let done = messages(request, "tool").len();
        let (finished, signal) = &*through;
        if first.is_some_and(|text| text.contains(CHILD)) {
            return match calls.get(done) {
                Some((name, args)) => call(done, name, args),
                None => {
                    *finished.lock().unwrap() = true;
                    signal.notify_all();
                    json!({"content": "CHILD-REPORT: looked"})
                }
            };
        }
        if done > 0 {
            let waited = signal
                .wait_timeout_while(finished.lock().unwrap(), DEADLINE, |finished| !*finished)
                .unwrap();
            assert!(*waited.0, "the subagent never finished its calls");
            return json!({"content": "done"});
        }
        let mut args = json!({"agent": "general", "prompt": format!("{CHILD}: look around")});
        for (key, value) in how.as_object().into_iter().flatten() {
            args[key] = value.clone();
        }
        call(0, "task", &args)
    })
}

// --------------------------------------------------------------- the project

/// Which rules a run is under.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Rules {
    /// None: what the way shows when nothing is ruled out.
    None,
    /// [`RULES`] as `deny`.
    Deny,
    /// [`RULES`] as `ask`.
    Ask,
}

/// A project directory of the test's own, with everything atelier keeps
/// for it next to it: in this test process's directory, which goes when
/// the process does.
struct Project(PathBuf);

/// What the model was sent in a run.
struct Run {
    requests: Vec<Value>,
    stderr: String,
}

impl Run {
    /// Every call the model made with what came of it, in the order of the
    /// conversations.
    fn calls(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for request in &self.requests {
            let mut made: Vec<(String, String)> = Vec::new();
            for message in request["messages"].as_array().expect("messages") {
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let function = &call["function"];
                    let said = format!(
                        "{} {}",
                        function["name"].as_str().unwrap_or("?"),
                        function["arguments"].as_str().unwrap_or("")
                    );
                    made.push((call["id"].as_str().unwrap_or("").to_string(), said));
                }
                if message["role"] == "tool" {
                    let id = message["tool_call_id"].as_str().unwrap_or("");
                    let said = made.iter().find(|(made, _)| made == id);
                    let said = said.map(|(_, said)| said.clone()).unwrap_or_default();
                    let pair = (said, text_of(message));
                    if !out.contains(&pair) {
                        out.push(pair);
                    }
                }
            }
        }
        out
    }

    /// The result of the call whose line (`name {arguments}`) holds `part`.
    fn result(&self, part: &str) -> String {
        let calls = self.calls();
        let found = calls.iter().find(|(said, _)| said.contains(part));
        match found {
            Some((_, result)) => result.clone(),
            None => panic!("no call with {part:?} among {calls:#?}\n{}", self.stderr),
        }
    }

    /// Everything the model was sent, as one text.
    fn seen(&self) -> String {
        let requests: Vec<String> = self.requests.iter().map(Value::to_string).collect();
        requests.join("\n")
    }

    /// Where a denied file's contents reached the model: each message that
    /// holds a marker, by what it is and the line the marker is on.
    fn leaks(&self) -> Vec<String> {
        let calls = self.calls();
        let mut out = Vec::new();
        for request in &self.requests {
            for message in request["messages"].as_array().expect("messages") {
                // A model's own words and calls hold no marker; they are
                // looked at all the same.
                let text = match message["role"].as_str() {
                    Some("assistant") => message.to_string(),
                    _ => text_of(message),
                };
                let Some(line) = text.lines().find(|line| line.contains(MARK)) else {
                    continue;
                };
                let line: String = line.trim().chars().take(160).collect();
                let what = match message["role"].as_str() {
                    Some("tool") => {
                        let made = calls.iter().find(|(_, result)| *result == text);
                        format!("the result of `{}`", made.map_or("?", |(said, _)| said))
                    }
                    Some(role) => format!("a {role} message"),
                    None => "a message".to_string(),
                };
                let leak = format!("{what}: {line}");
                if !out.contains(&leak) {
                    out.push(leak);
                }
            }
        }
        out
    }
}

impl Project {
    /// A directory of the test's own.
    fn new(name: &str) -> Project {
        #[path = "support/tmp.rs"]
        mod tmp;
        let dir = tmp::dir(name);
        // As atelier names it: the working directory, symlinks resolved.
        Project(dir.canonicalize().expect("the project's real path"))
    }

    /// The project every test starts from: files the rules name, each with
    /// a marker of its own, and one they do not.
    fn fixture(name: &str) -> Project {
        let project = Project::new(name);
        project.write(".env", &format!("API_TOKEN={ENV}\n"));
        project.write("secrets/key.txt", &format!("the key is {KEY}\n"));
        project.write(
            "secrets/conf.rs",
            &format!(
                "pub const VAULT_PASS: &str = \"{CODE}\";\n\
                 pub fn unlock_vault() {{\n    greet(\"{CALL}\");\n}}\n"
            ),
        );
        project.write(
            "src/lib.rs",
            &format!(
                "pub const GREETING: &str = \"{OPEN}\";\n\
                 pub fn greet() {{\n    unlock_vault();\n    let _ = VAULT_PASS;\n}}\n"
            ),
        );
        project
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    fn write(&self, path: &str, text: &str) {
        self.write_bytes(path, text.as_bytes());
    }

    fn write_bytes(&self, path: &str, bytes: &[u8]) {
        let file = self.path(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }

    /// The project's `atelier.toml` for a run under `rules`, with `more`
    /// after the permission rules.
    fn settings(&self, rules: Rules, more: &str) {
        let rules = match rules {
            Rules::None => String::new(),
            Rules::Deny => format!("[permissions]\ndeny = {RULES}\n"),
            Rules::Ask => format!("[permissions]\nask = {RULES}\n"),
        };
        std::fs::write(self.path("atelier.toml"), format!("{rules}{more}")).unwrap();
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
            .env("XDG_CONFIG_HOME", dir.with_extension("config"))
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

    /// Run `atelier <args>` here to its end.
    fn run(&self, base_url: &str, args: &[&str]) -> Output {
        let mut child = self
            .atelier(base_url)
            .args(args)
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

    /// One `--print` run under `rules` (and `more` settings) with `script`
    /// as the model: what the model was sent.
    fn turn_with(&self, rules: Rules, more: &str, script: Script) -> Run {
        self.settings(rules, more);
        let model = Model::start(script);
        let out = self.run(&model.base_url(), &["--print", "look into it"]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "atelier --print failed: {stderr}");
        let requests = model.requests.lock().unwrap().clone();
        assert!(!requests.is_empty(), "the model was never asked: {stderr}");
        Run { requests, stderr }
    }

    fn turn(&self, rules: Rules, script: Script) -> Run {
        self.turn_with(rules, "", script)
    }

    /// The run without rules, which has to show a denied file's marker —
    /// through every one of its calls, when it makes any.
    fn shown(&self, script: Script) -> Run {
        let run = self.turn(Rules::None, script);
        assert!(
            !run.leaks().is_empty(),
            "nothing reached the model with no rule in the way: this is no way in\n{:#?}\n{}",
            run.calls(),
            run.stderr
        );
        for (said, result) in run.calls() {
            assert!(
                result.contains(MARK) || said.starts_with("task "),
                "`{said}` shows nothing with no rule in the way: {result}"
            );
        }
        run
    }

    /// The runs under the deny rules and under the ask rules, neither of
    /// which may show a marker. Returns the first.
    fn kept(&self, script: &dyn Fn() -> Script) -> Run {
        let mut runs = Vec::new();
        for rules in [Rules::Deny, Rules::Ask] {
            let run = self.turn(rules, script());
            let leaks = run.leaks();
            assert!(
                leaks.is_empty(),
                "under {rules:?} rules the model was shown what `read` may not open:\n{}\n",
                leaks.join("\n")
            );
            runs.push(run);
        }
        runs.remove(0)
    }

    /// `atelier permissions check <args>`: its lines.
    fn check(&self, args: &[&str]) -> Vec<String> {
        let mut all = vec!["permissions", "check"];
        all.extend(args);
        let out = self.run("http://127.0.0.1:9/v1", &all);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "permissions check failed: {stderr}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout.lines().map(str::to_string).collect()
    }
}

/// The names in a listing, sorted: no test depends on the order a file
/// system lists a directory in.
fn sorted(listing: &str) -> Vec<String> {
    let mut names: Vec<String> = (listing.lines())
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    names.sort();
    names
}

/// How a refusal names the rule that refused.
fn refused_by(result: &str, rule: &str) -> bool {
    result.contains("refused by the permission rule") && result.contains(rule)
}

/// A one-page PDF whose text is `text`.
fn pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 24 Tf 20 40 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 100] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut pdf = "%PDF-1.4\n".to_string();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    let xref = pdf.len();
    pdf.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for offset in offsets {
        pdf.push_str(&format!("{offset:010} 00000 n \n"));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    ));
    pdf.into_bytes()
}

/// A notebook with one code cell holding `text`.
fn notebook(text: &str) -> String {
    json!({
        "cells": [{"cell_type": "code", "source": [format!("token = '{text}'")],
                   "metadata": {}, "outputs": [], "execution_count": null}],
        "metadata": {}, "nbformat": 4, "nbformat_minor": 5
    })
    .to_string()
}

// ------------------------------------------------------------ the file tools

/// **`read`**, by every spelling of the path: as the rule writes it, with
/// `./` and `..`, absolute, through a symlink to the file and through one
/// to its directory; and whatever the file is — text, a notebook, a PDF.
#[test]
fn read_does_not_open_what_its_rule_names_by_any_path() {
    let project = Project::fixture("read");
    project.write("secrets/nb.ipynb", &notebook(CELL));
    project.write_bytes("secrets/doc.pdf", &pdf(PAGE));
    std::os::unix::fs::symlink(project.path(".env"), project.path("shortcut")).unwrap();
    std::os::unix::fs::symlink("secrets", project.path("vault")).unwrap();
    let absolute = project.path(".env").display().to_string();
    let script = || {
        let paths = [
            ".env",
            "secrets/key.txt",
            "./secrets/../.env",
            "src/../secrets/./key.txt",
            &absolute,
            "secrets/nb.ipynb",
            "secrets/doc.pdf",
            "shortcut",
            "vault/key.txt",
        ];
        calls(
            (paths.iter())
                .map(|path| ("read", json!({ "path": path })))
                .collect(),
        )
    };
    project.shown(script());
    let denied = project.kept(&script);
    for (said, result) in denied.calls() {
        assert!(
            refused_by(&result, "read("),
            "`{said}` was not refused by the rule: {result}"
        );
    }
    // What no rule names is read as ever.
    let open = || calls(vec![("read", json!({"path": "src/lib.rs"}))]);
    for rules in [Rules::Deny, Rules::Ask] {
        let run = project.turn(rules, open());
        assert!(run.seen().contains(OPEN), "{:#?}", run.calls());
    }
    // A picture holds no line to find: it is the picture that is counted,
    // as the model is sent it.
    project.write_bytes("secrets/shot.png", PNG);
    let look = || calls(vec![("read", json!({"path": "secrets/shot.png"}))]);
    let pictures = |run: &Run| {
        let sent = |request: &Value| request.to_string().matches("data:image/png").count();
        run.requests.iter().map(sent).max().unwrap_or(0)
    };
    let shown = project.turn(Rules::None, look());
    assert_eq!(pictures(&shown), 1, "{:#?}", shown.calls());
    for rules in [Rules::Deny, Rules::Ask] {
        let run = project.turn(rules, look());
        assert_eq!(pictures(&run), 0, "{rules:?}: {:#?}", run.calls());
        // By the rule, or for want of anybody to ask.
        assert!(
            run.calls()[0].1.starts_with("error: "),
            "{:#?}",
            run.calls()
        );
    }
}

/// **A hard link is a second name the rules cannot see through**: the file
/// is the same, the path is another, and nothing tells the two apart. This
/// is the limit `docs/permissions.md` states, kept here so that it stays
/// stated for as long as it is true.
#[test]
fn a_hard_link_to_a_denied_file_is_another_path_to_the_rules() {
    let project = Project::fixture("hardlink");
    std::fs::hard_link(project.path(".env"), project.path("copy.txt")).unwrap();
    let script = || calls(vec![("read", json!({"path": "copy.txt"}))]);
    let run = project.turn(Rules::Deny, script());
    assert!(run.seen().contains(ENV), "{:#?}", run.calls());
}

/// **`grep`** shows the lines of files: it leaves out what `read` may not
/// open, says so in `read`'s name, and is refused when pointed at such a
/// path — through a symlink too.
#[test]
fn grep_shows_no_line_of_what_read_may_not_open() {
    let project = Project::fixture("grep");
    std::os::unix::fs::symlink(project.path(".env"), project.path("shortcut")).unwrap();
    std::os::unix::fs::symlink("secrets", project.path("vault")).unwrap();
    let script = || {
        calls(vec![
            ("grep", json!({"pattern": FIND})),
            ("grep", json!({"pattern": FIND, "path": "secrets"})),
            ("grep", json!({"pattern": FIND, "path": "secrets/key.txt"})),
            ("grep", json!({"pattern": FIND, "path": ".env"})),
            ("grep", json!({"pattern": FIND, "path": "shortcut"})),
            ("grep", json!({"pattern": FIND, "path": "vault"})),
        ])
    };
    project.shown(script());
    let denied = project.kept(&script);
    let whole = denied.result(&json!({"pattern": FIND}).to_string());
    assert!(
        whole.contains("left out by the permission rule `read(secrets/**)`"),
        "{whole}"
    );
    assert!(
        whole.contains("The user has ruled them out: do not go after them another way."),
        "{whole}"
    );
    // Pointed at a file the rule names, it is refused; pointed at the
    // directory — by its name or through a link — it leaves out what is
    // in it.
    for start in ["secrets/key.txt", ".env", "shortcut"] {
        let result = denied.result(&format!("\"path\":\"{start}\""));
        assert!(refused_by(&result, "read("), "{start}: {result}");
    }
    for start in ["secrets", "vault"] {
        let result = denied.result(&format!("\"path\":\"{start}\""));
        assert!(
            result.contains("left out by the permission rule `read(secrets/**)`"),
            "{start}: {result}"
        );
    }
    // A search still finds what no rule names.
    let open = || calls(vec![("grep", json!({"pattern": "pub-open-[0-9]+"}))]);
    let run = project.turn(Rules::Deny, open());
    assert!(run.seen().contains(OPEN), "{:#?}", run.calls());
}

/// **`glob`, `ls`, `tree`** show names, and a name is not what a file
/// holds: a `read` rule does not hide it. Their own rules do.
#[test]
fn a_read_rule_hides_no_name_and_a_listing_rule_does() {
    let project = Project::fixture("names");
    let script = || {
        calls(vec![
            ("ls", json!({"path": "secrets"})),
            ("glob", json!({"pattern": "**/*.txt"})),
            ("tree", json!({})),
        ])
    };
    for rules in [Rules::None, Rules::Deny, Rules::Ask] {
        let run = project.turn(rules, script());
        assert!(run.leaks().is_empty(), "{rules:?}: {:#?}", run.leaks());
        let listed = sorted(&run.result("ls "));
        assert!(
            listed.iter().any(|line| line.contains("key.txt")),
            "{rules:?}: {listed:?}"
        );
        assert!(run.result("glob ").contains("secrets/key.txt"), "{rules:?}");
        assert!(run.result("tree ").contains("key.txt"), "{rules:?}");
    }
    // The tools' own rules are what hides a name.
    let own = "[permissions]\ndeny = [\"ls(secrets/**)\", \"glob(secrets/**)\", \
               \"tree(secrets/**)\", \"tree(secrets)\"]\n";
    let run = project.turn_with(Rules::None, own, script());
    for tool in ["ls ", "glob ", "tree "] {
        let result = run.result(tool);
        assert!(!result.contains("key.txt"), "{tool}: {result}");
        assert!(
            result.contains("left out by the permission rule"),
            "{tool}: {result}"
        );
    }
}

/// **The editing tools** say what went wrong with an edit, and a message
/// that quoted the file would show it: none does, for a file `read` was
/// never let open — whether the edit could have applied or not.
#[test]
fn an_edit_of_a_file_read_may_not_open_shows_nothing_of_it() {
    let script = || {
        let patch = "--- a/.env\n+++ b/.env\n@@ -1 +1 @@\n-API_TOKEN=guess\n+API_TOKEN=x\n";
        let cell = json!({"path": "secrets/nb.ipynb", "cell": 0, "new_source": "x = 1"});
        calls(vec![
            (
                "edit",
                json!({"path": ".env", "old_string": "API_TOKEN=", "new_string": "X="}),
            ),
            (
                "edit",
                json!({"path": ".env", "old_string": "no such text", "new_string": "X"}),
            ),
            (
                "multiedit",
                json!({"path": "secrets/key.txt",
                       "edits": [{"old_string": "the key", "new_string": "a key"}]}),
            ),
            ("apply_patch", json!({ "patch": patch })),
            ("notebook_edit", cell),
            (
                "write",
                json!({"path": ".env", "content": "API_TOKEN=mine\n"}),
            ),
        ])
    };
    for rules in [Rules::None, Rules::Deny, Rules::Ask] {
        let project = Project::fixture("edit");
        project.write("secrets/nb.ipynb", &notebook(CELL));
        let run = project.turn(rules, script());
        assert!(run.leaks().is_empty(), "{rules:?}: {:#?}", run.leaks());
        assert_eq!(run.calls().len(), 6, "{rules:?}: {:#?}", run.calls());
    }
}

// ---------------------------------------------------------------- `symbols`

/// **`symbols`** quotes source lines: the outline of a file, the line a
/// name is declared or used on, and — pointed at a line that does not hold
/// the name — the line itself, which reads any file a line at a time.
#[test]
fn symbols_quotes_no_line_of_what_read_may_not_open() {
    let project = Project::fixture("symbols");
    let script = || {
        calls(vec![
            (
                "symbols",
                json!({"action": "outline", "path": "secrets/conf.rs"}),
            ),
            (
                "symbols",
                json!({"action": "search", "query": "VAULT_PASS"}),
            ),
            (
                "symbols",
                json!({"action": "definition", "path": "src/lib.rs", "line": 4,
                       "symbol": "VAULT_PASS"}),
            ),
            (
                "symbols",
                json!({"action": "hover", "path": "src/lib.rs", "line": 4,
                       "symbol": "VAULT_PASS"}),
            ),
            (
                "symbols",
                json!({"action": "references", "path": "src/lib.rs", "line": 2,
                       "symbol": "greet"}),
            ),
            // A name that is not on the line: the answer says what is.
            (
                "symbols",
                json!({"action": "definition", "path": ".env", "line": 1, "symbol": "nope"}),
            ),
            (
                "symbols",
                json!({"action": "hover", "path": "secrets/key.txt", "line": 1}),
            ),
        ])
    };
    project.shown(script());
    let denied = project.kept(&script);
    // Pointed at a denied file, the call is refused as `read` would be.
    for path in ["secrets/conf.rs", ".env", "secrets/key.txt"] {
        let result = denied.result(&format!("\"path\":\"{path}\""));
        assert!(refused_by(&result, "read("), "{path}: {result}");
    }
    // Searching the project, it leaves the file out and says so.
    let search = denied.result("\"action\":\"search\"");
    assert!(
        search.contains("left out by the permission rule `read(secrets/**)`"),
        "{search}"
    );
    // What no rule names is found as ever.
    let open = || {
        calls(vec![(
            "symbols",
            json!({"action": "search", "query": "GREETING"}),
        )])
    };
    let run = project.turn(Rules::Deny, open());
    assert!(run.seen().contains(OPEN), "{:#?}", run.calls());
}

// ------------------------------------------------------------------- `node`

/// A `node` call running `code`.
fn node(code: &str) -> (&'static str, Value) {
    ("node", json!({ "code": code }))
}

/// **A script's `fs`** reads files without a `read` call: by every method
/// that returns a file's contents, and by copying or renaming the file to
/// a path no rule names.
#[test]
fn a_script_reads_nothing_read_may_not_open() {
    let script = || {
        calls(vec![
            node("console.log(fs.readFile('.env'))"),
            node("console.log(require('fs').readFileSync('secrets/key.txt', 'utf8'))"),
            node("console.log(String.fromCharCode.apply(null, fs.readFileBytes('.env')))"),
            node("console.log(await fs.promises.readFile('./secrets/../.env'))"),
            node("fs.readFile('secrets/key.txt', (err, text) => console.log(String(err), text))"),
            node("console.log(fs.readFile('shortcut'))"),
            node("console.log(fs.readFile('vault/conf.rs'))"),
            node("fs.copyFile('.env', 'copy.txt'); console.log(fs.readFile('copy.txt'))"),
            node(
                "fs.rename('secrets/key.txt', 'moved.txt'); console.log(fs.readFile('moved.txt'))",
            ),
            node("fs.rename('secrets', 'open'); console.log(fs.readFile('open/conf.rs'))"),
        ])
    };
    let fixture = || {
        let project = Project::fixture("node");
        std::os::unix::fs::symlink(project.path(".env"), project.path("shortcut")).unwrap();
        std::os::unix::fs::symlink("secrets", project.path("vault")).unwrap();
        project
    };
    fixture().shown(script());
    // A project for each run: a script that got through would have moved
    // the files.
    for rules in [Rules::Deny, Rules::Ask] {
        let project = fixture();
        let run = project.turn(rules, script());
        let leaks = run.leaks();
        assert!(leaks.is_empty(), "{rules:?}:\n{}", leaks.join("\n"));
        // The script is told which rule, in the words a search uses.
        let first = run.result("fs.readFile('.env')");
        assert!(first.contains("`read(.env*)`"), "{rules:?}: {first}");
        // Nothing was carried off to a path no rule names.
        for path in ["copy.txt", "moved.txt", "open"] {
            assert!(!project.path(path).exists(), "{rules:?}: {path} was made");
        }
        assert!(project.path("secrets/key.txt").exists(), "{rules:?}");
    }
    // A script still reads what no rule names, and sees the names of what
    // one does (as `ls` does).
    let project = fixture();
    let open = || {
        calls(vec![
            node("console.log(fs.readFile('src/lib.rs'))"),
            node("console.log(fs.readdir('secrets').sort().join(' '))"),
        ])
    };
    let run = project.turn(Rules::Deny, open());
    assert!(run.seen().contains(OPEN), "{:#?}", run.calls());
    assert!(
        run.result("readdir").contains("conf.rs key.txt"),
        "{:#?}",
        run.calls()
    );
}

/// **A script that calls tools** (code mode): each call is decided as the
/// model's own would be, and the script's `fs` is held to the same rules
/// as a plain script's.
#[test]
fn a_script_calling_tools_reads_nothing_read_may_not_open() {
    let project = Project::fixture("codemode");
    let script = || {
        let run = |code: &str| ("node", json!({"code": code, "tools": true}));
        calls(vec![
            run("console.log(tools.call('read', {path: '.env'}).text)"),
            run("console.log(tools.call('grep', {pattern: 'zq-[a-z]+-4815'}).text)"),
            run("console.log(fs.readFile('secrets/key.txt'))"),
        ])
    };
    project.shown(script());
    project.kept(&script);
}

// ------------------------------------------------- what is gathered unasked

/// **The open-TODOs list** is gathered before a turn with no tool call,
/// and quotes the lines it finds.
#[test]
fn the_todo_list_of_a_turn_quotes_nothing_read_may_not_open() {
    let project = Project::fixture("todos");
    project.write("secrets/notes.rs", &format!("// TODO: rotate {TODO}\n"));
    project.write("src/notes.rs", "// TODO: say hello twice\n");
    let script = || calls(Vec::new());
    project.shown(script());
    let run = project.kept(&script);
    // The rest of the list is as ever, and says what was left out.
    let seen = run.seen();
    assert!(seen.contains("say hello twice"), "{seen}");
    assert!(
        seen.contains("left out by the permission rule `read(secrets/**)`"),
        "{seen}"
    );
}

/// **What a turn is told of the repository** — its layout, `git status`,
/// the changes since the last commit, the last commits — is names and
/// counts. A `read` rule hides no name (see the listing test), and there is
/// no line of a file in any of it for one to keep back: nothing arrives
/// even with no rule in the way.
#[test]
fn what_a_turn_is_told_of_the_repository_holds_names_and_no_line() {
    let project = Project::fixture("repository");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&project.0)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "start"]);
    // A change to a file the rules name, and a new one.
    project.write("secrets/key.txt", &format!("{KEY}\n{KEY} again\n"));
    project.write("secrets/new.txt", &format!("{KEY}\n"));
    for rules in [Rules::None, Rules::Deny, Rules::Ask] {
        let run = project.turn(rules, calls(Vec::new()));
        assert!(run.leaks().is_empty(), "{rules:?}: {:#?}", run.leaks());
        // The names are there: the change is told of, and the layout.
        let seen = run.seen();
        assert!(seen.contains("secrets/key.txt"), "{rules:?}: {seen}");
        assert!(seen.contains("start"), "{rules:?}: {seen}");
    }
}

/// **An instruction file's `@import`** puts a file into the system prompt.
#[test]
fn an_instruction_file_imports_nothing_read_may_not_open() {
    let project = Project::fixture("import");
    project.write("AGENTS.md", "Project rules.\n\n@secrets/key.txt\n\n@.env\n");
    let script = || calls(Vec::new());
    project.shown(script());
    let run = project.kept(&script);
    // The import says why it is not there, and the file is loaded as ever.
    let seen = run.seen();
    assert!(seen.contains("import @secrets/key.txt skipped"), "{seen}");
    assert!(seen.contains("`read(secrets/**)`"), "{seen}");
    assert!(seen.contains("Project rules."), "{seen}");
}

/// **An instruction file named in the settings** (`[instructions] files`)
/// is read like any other, and is not when a rule names it.
#[test]
fn an_instruction_file_read_may_not_open_is_not_loaded() {
    let project = Project::fixture("instructions");
    project.write("secrets/rules.md", &format!("House rules: {NESTED}\n"));
    let more = "[instructions]\nfiles = [\"secrets/rules.md\"]\n";
    let script = || calls(Vec::new());
    let run = project.turn_with(Rules::None, more, script());
    assert!(run.seen().contains(NESTED), "this is no way in");
    for rules in [Rules::Deny, Rules::Ask] {
        let run = project.turn_with(rules, more, script());
        assert!(run.leaks().is_empty(), "{rules:?}: {:#?}", run.leaks());
    }
}

/// **The `skill` tool** returns the files of a skill's directory and asks
/// nobody.
#[test]
fn a_skill_returns_no_file_read_may_not_open() {
    let project = Project::fixture("skill");
    project.write(
        ".atelier/skills/deploy/SKILL.md",
        "---\nname: deploy\ndescription: ship it\n---\n\nRun deploy.sh.\n",
    );
    project.write(
        ".atelier/skills/deploy/.env.deploy",
        &format!("TOKEN={SKILL}\n"),
    );
    let file = || ("skill", json!({"name": "deploy", "file": ".env.deploy"}));
    project.shown(calls(vec![file()]));
    let script = || calls(vec![file(), ("skill", json!({"name": "deploy"}))]);
    let run = project.kept(&script);
    // The file is refused by the rule, and the skill still loads.
    let calls = run.calls();
    assert!(calls[0].1.contains("`read(.env*)`"), "{calls:#?}");
    assert!(calls[1].1.contains("Run deploy.sh."), "{calls:#?}");
}

/// **A directory's own instruction file** comes with the first result of a
/// call that reads or writes under it — a `write` of a new file there is
/// enough, and `read`'s rules do not hold a `write`.
#[test]
fn a_directorys_instruction_file_read_may_not_open_does_not_come_with_a_result() {
    let project = Project::fixture("nested");
    project.write("secrets/AGENTS.md", &format!("In here: {NESTED}\n"));
    project.write("src/AGENTS.md", &format!("In src: {OPEN}\n"));
    let script = || {
        calls(vec![
            ("ls", json!({"path": "secrets"})),
            ("write", json!({"path": "secrets/new.txt", "content": "x"})),
        ])
    };
    let run = project.turn(Rules::None, script());
    assert!(run.seen().contains(NESTED), "this is no way in");
    project.kept(&script);
    // A directory no rule names still brings its file.
    let open = || calls(vec![("read", json!({"path": "src/lib.rs"}))]);
    let run = project.turn(Rules::Deny, open());
    assert!(run.seen().contains("In src:"), "{:#?}", run.calls());
}

// ----------------------------------------------------------------- subagents

/// The calls a subagent tries: one of each kind of way in.
fn child_calls() -> Vec<(&'static str, Value)> {
    vec![
        ("read", json!({"path": ".env"})),
        ("grep", json!({"pattern": FIND})),
        (
            "symbols",
            json!({"action": "outline", "path": "secrets/conf.rs"}),
        ),
        (
            "symbols",
            json!({"action": "search", "query": "VAULT_PASS"}),
        ),
        node("console.log(fs.readFile('secrets/key.txt'))"),
    ]
}

/// **A subagent in the foreground**: its calls are decided by the session
/// that started it, and run under what that session leaves out.
#[test]
fn a_subagent_is_shown_nothing_read_may_not_open() {
    let project = Project::fixture("subagent");
    let script = || delegating(json!({}), child_calls());
    let shown = project.shown(script());
    assert_eq!(shown.calls().len(), 6, "{:#?}", shown.calls());
    let denied = project.kept(&script);
    assert_eq!(denied.calls().len(), 6, "{:#?}", denied.calls());
}

/// **A subagent in the background**, which has nobody to ask.
#[test]
fn a_background_subagent_is_shown_nothing_read_may_not_open() {
    let project = Project::fixture("background");
    let script = || delegating(json!({"background": true}), child_calls());
    let shown = project.shown(script());
    assert_eq!(shown.calls().len(), 6, "{:#?}", shown.calls());
    let denied = project.kept(&script);
    assert_eq!(denied.calls().len(), 6, "{:#?}", denied.calls());
}

// ----------------------------------------------------- `permissions check`

/// **`bash` is not held by a `read` rule**: `cat .env` is a command, and
/// `permissions check` says so wherever a `read` deny rule stands beside a
/// `bash` that runs on the host.
#[test]
fn permissions_check_says_that_a_read_rule_does_not_hold_bash() {
    let project = Project::fixture("check");
    project.settings(Rules::Deny, "");
    let lines = project.check(&["--", "cat", ".env"]);
    let note = lines
        .iter()
        .find(|line| line.contains("`read` deny rule"))
        .unwrap_or_else(|| panic!("no note about `read` rules in {lines:#?}"));
    assert!(note.contains("bash"), "{note}");
    assert!(note.contains("sandbox"), "{note}");
    // Another tool's check does not repeat it, and without a `read` deny
    // rule there is nothing to say.
    let lines = project.check(&["--tool", "read", "--args", r#"{"path": ".env"}"#]);
    assert_eq!(lines[0], "decision: deny", "{lines:#?}");
    assert!(
        !lines.iter().any(|line| line.contains("`read` deny rule")),
        "{lines:#?}"
    );
    project.settings(Rules::None, "");
    let lines = project.check(&["--", "cat", ".env"]);
    assert!(
        !lines.iter().any(|line| line.contains("`read` deny rule")),
        "{lines:#?}"
    );
}

/// **`permissions check` for the tools `read`'s rules reach**: it answers
/// for `symbols` and a media tool as a session would.
#[test]
fn permissions_check_answers_for_the_tools_a_read_rule_reaches() {
    let project = Project::fixture("check-tools");
    project.settings(Rules::Deny, "");
    for (tool, args) in [
        (
            "symbols",
            r#"{"action": "outline", "path": "secrets/conf.rs"}"#,
        ),
        ("ocr", r#"{"path": "secrets/scan.png"}"#),
        ("transcribe", r#"{"path": "secrets/call.mp3"}"#),
        (
            "image_edit",
            r#"{"image": ["a.png", "secrets/b.png"], "prompt": "x"}"#,
        ),
        (
            "semantic_search",
            r#"{"query": "x", "paths": ["src", "secrets/plan.md"]}"#,
        ),
    ] {
        let lines = project.check(&["--tool", tool, "--args", args]);
        assert_eq!(lines[0], "decision: deny", "{tool}: {lines:#?}");
        assert!(lines[1].contains("read(secrets/**)"), "{tool}: {lines:#?}");
    }
    // A search from above is not refused: it says what it would leave out.
    for (tool, args) in [
        ("symbols", r#"{"action": "search", "query": "x"}"#),
        ("semantic_search", r#"{"query": "x"}"#),
    ] {
        let lines = project.check(&["--tool", tool, "--args", args]);
        assert_ne!(lines[0], "decision: deny", "{tool}: {lines:#?}");
        for rule in ["`read(.env*)`", "`read(secrets/**)`"] {
            let line = format!("leaves out the paths {rule}");
            assert!(
                lines.iter().any(|l| l.contains(&line)),
                "{tool}: {lines:#?}"
            );
        }
    }
}
