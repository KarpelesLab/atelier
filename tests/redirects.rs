//! End-to-end tests of what a `web_fetch` does about a redirect (see
//! `docs/permissions.md`, "Redirects"), through the real binary.
//!
//! Three things are local to each test and nothing else is touched: a mock
//! of an OpenAI-compatible server, which plays the model and has it call
//! `web_fetch`; a small web site that answers some paths with a redirect;
//! and the `atelier` process — `atelier serve` where somebody has to answer
//! an approval (the test is the client, and answers `approval/request`),
//! `atelier --print` where nobody can.
//!
//! What a fetch came to is read where the model reads it: the tool result
//! in the next request the mock receives. What the site was asked for says
//! whether an address was fetched at all — a refused redirect must not have
//! been.
//!
//! The helpers are those of `tests/serve.rs` and `tests/e2e.rs` in their
//! smallest form. Nothing sleeps to let something happen: every wait is for
//! a message, with a deadline.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

/// How long any single wait may take.
const DEADLINE: Duration = Duration::from_secs(30);

// ------------------------------------------------------------ a local server

/// A background HTTP server on a port of its own: one request per
/// connection, answered by `answer` from the request line and the body.
struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    fn start(answer: impl Fn(&str, &str) -> Vec<u8> + Send + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a local server");
        let port = listener.local_addr().expect("local addr").port();
        // Non-blocking accept so the loop can see the stop flag.
        listener.set_nonblocking(true).expect("non-blocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve_one(stream, &answer);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Server {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Read one HTTP request (headers, then the `Content-Length` body) and
/// write what `answer` makes of it.
fn serve_one(stream: TcpStream, answer: &dyn Fn(&str, &str) -> Vec<u8>) -> std::io::Result<()> {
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
    writer.write_all(&answer(&request_line, &String::from_utf8_lossy(&body)))?;
    writer.flush()?;
    let _ = writer.shutdown(Shutdown::Write);
    Ok(())
}

// ----------------------------------------------------------------- the model

/// The mock model: what it answers to a chat request, given the request.
/// Keeps every request it received.
struct Model {
    server: Server,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    fn start(script: impl Fn(&Value) -> Vec<u8> + Send + 'static) -> Model {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let server = Server::start(move |request_line, body| {
            // atelier's startup asks every provider whether it is an
            // oxinfer server; a mock is not one.
            if request_line.starts_with("GET ") {
                return b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_vec();
            }
            let request: Value = serde_json::from_str(body).expect("a chat request is JSON");
            let response = script(&request);
            seen.lock().unwrap().push(request);
            response
        });
        Model { server, requests }
    }

    /// A model that calls `web_fetch` on `url` whenever the user has just
    /// spoken, and says `done` once it has the result.
    fn fetching(url: &str) -> Model {
        let url = url.to_string();
        Model::start(move |request| match last_role(request) {
            "tool" => answer("done"),
            _ => tool_call("web_fetch", json!({ "url": url })),
        })
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.server.port)
    }

    /// Every tool result the model was given, in the order it got them:
    /// those of the last request whose system message contains `marker`.
    fn results(&self, marker: &str) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        let last = requests.iter().rev().find(|r| system(r).contains(marker));
        last.map(|request| contents(request, "tool"))
            .unwrap_or_default()
    }

    /// The tool results of the main conversation.
    fn tool_results(&self) -> Vec<String> {
        self.results("")
    }
}

/// The role of the last message of a chat request.
fn last_role(request: &Value) -> &str {
    let messages = request["messages"].as_array().expect("messages");
    messages
        .last()
        .and_then(|m| m["role"].as_str())
        .unwrap_or("")
}

/// The system message of a chat request.
fn system(request: &Value) -> &str {
    request["messages"][0]["content"].as_str().unwrap_or("")
}

/// The text of every message with `role` in a chat request.
fn contents(request: &Value, role: &str) -> Vec<String> {
    let messages = request["messages"].as_array().expect("messages");
    (messages.iter())
        .filter(|m| m["role"] == role)
        .map(|m| m["content"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// A streamed response holding `chunk` as its one delta.
fn sse(chunk: Value) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
         Connection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n"
    )
    .into_bytes()
}

/// A streamed plain answer.
fn answer(text: &str) -> Vec<u8> {
    sse(json!({"choices": [{"index": 0, "delta": {"content": text}}]}))
}

/// A streamed call of `tool` with the given arguments.
fn tool_call(tool: &str, arguments: Value) -> Vec<u8> {
    sse(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
        "index": 0, "id": "call_1", "type": "function",
        "function": {"name": tool, "arguments": arguments.to_string()},
    }]}}]}))
}

// ------------------------------------------------------------------ the site

/// A web site some of whose paths answer with a redirect. Every other path
/// is a page that says which it is. Keeps the paths it was asked for.
struct Site {
    server: Server,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Site {
    /// A site whose path `from` redirects to `to` for each pair of `moved`.
    /// `{me}` in a `to` is the site's own `host:port`.
    fn start(moved: &[(&str, &str)]) -> Site {
        let moved: Vec<(String, String)> = moved
            .iter()
            .map(|(from, to)| (from.to_string(), to.to_string()))
            .collect();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        // The port is known only once the server is up.
        let me = Arc::new(Mutex::new(String::new()));
        let mine = Arc::clone(&me);
        let server = Server::start(move |request_line, _| {
            let path = request_line.split_whitespace().nth(1).unwrap_or("");
            seen.lock().unwrap().push(path.to_string());
            match moved.iter().find(|(from, _)| from == path) {
                Some((_, to)) => format!(
                    "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\n\
                     Connection: close\r\n\r\n",
                    to.replace("{me}", &mine.lock().unwrap())
                ),
                None => {
                    let body = format!("landed on {path}");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
            }
            .into_bytes()
        });
        *me.lock().unwrap() = format!("127.0.0.1:{}", server.port);
        Site { server, asked }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.server.port)
    }

    /// The paths asked for so far.
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

// ------------------------------------------------------------- the project

/// A project directory of the test's own, with everything atelier keeps
/// for it next to it. Removed when dropped.
struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Project {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("atelier-hop-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the project");
        Project(dir)
    }

    /// The user's own configuration directory (`$XDG_CONFIG_HOME/atelier`),
    /// whose rules count without the project being trusted.
    fn user(&self) -> PathBuf {
        self.0.join(".user-config").join("atelier")
    }

    /// Write the user's `[permissions]`: `rules` is the table's body.
    fn user_rules(&self, rules: &str) {
        std::fs::create_dir_all(self.user()).unwrap();
        let text = format!("[permissions]\n{rules}\n");
        std::fs::write(self.user().join("atelier.toml"), text).unwrap();
    }

    /// Define the agent `name` in the user's own agents directory, with
    /// the front matter lines `front`. Its prompt is `<NAME>-PROMPT`.
    fn user_agent(&self, name: &str, front: &str) {
        let agents = self.user().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        let text = format!(
            "---\ndescription: fetches a page\n{front}---\n{}-PROMPT",
            name.to_uppercase()
        );
        std::fs::write(agents.join(format!("{name}.md")), text).unwrap();
    }

    /// The `atelier` binary, set up to talk to `model` from this project
    /// with nothing of the outer environment or the real home leaking in.
    fn atelier(&self, model: &Model) -> Command {
        let dir = &self.0;
        let mut command = Command::new(env!("CARGO_BIN_EXE_atelier"));
        command
            .current_dir(dir)
            .env("ATELIER_BASE_URL", model.base_url())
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
            "ATELIER_SEARCH_KEY",
        ] {
            command.env_remove(name);
        }
        command
    }

    /// Run `atelier <args>` here to its end, where nobody can be asked
    /// anything, with `env` added.
    fn run(&self, model: &Model, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut child = self
            .atelier(model)
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn atelier");
        let deadline = Instant::now() + DEADLINE;
        while child.try_wait().expect("try_wait").is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().expect("collect the output")
    }

    /// `atelier --print`: one prompt, nobody to answer a question.
    fn print(&self, model: &Model, env: &[(&str, &str)]) -> Output {
        let out = self.run(model, &["--print", "fetch it"], env);
        assert!(
            out.status.success(),
            "atelier --print failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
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

// ---------------------------------------------------------------- the client

/// The client end of an `atelier serve` process: the one who is asked.
struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Messages off the child's stdout, parsed; `None` once it has ended.
    incoming: Receiver<Option<Value>>,
    /// Messages read while waiting for another one, not yet asked for.
    backlog: VecDeque<Value>,
    /// Everything received, in order.
    log: Vec<Value>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
}

impl Client {
    /// A served session in `project`, past its handshake.
    fn ready(project: &Project, model: &Model) -> Client {
        let mut child = project
            .atelier(model)
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn atelier serve");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, incoming) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let message: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line:?}"));
                if tx.send(Some(message)).is_err() {
                    return;
                }
            }
            let _ = tx.send(None);
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut child_stderr = child.stderr.take().expect("piped stderr");
        let sink = Arc::clone(&stderr);
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = child_stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                sink.lock().unwrap().push_str(&text);
            }
        });
        let mut client = Client {
            stdin: child.stdin.take(),
            child,
            incoming,
            backlog: VecDeque::new(),
            log: Vec::new(),
            stderr,
            next_id: 0,
        };
        let handshake = json!({"client": {"name": "test", "version": "0"}});
        client.call("initialize", handshake);
        client
    }

    fn fail(&self, why: &str) -> ! {
        let received: Vec<String> = self.log.iter().map(Value::to_string).collect();
        panic!(
            "{why}\n--- received ---\n{}\n--- stderr ---\n{}",
            received.join("\n"),
            self.stderr.lock().unwrap()
        );
    }

    fn write(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{message}").expect("write to atelier");
        stdin.flush().expect("flush");
    }

    /// The first message matching `wanted` not taken yet: one read while
    /// waiting for something else, or the next to arrive.
    fn take(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        if let Some(i) = self.backlog.iter().position(&wanted) {
            return self.backlog.remove(i).unwrap();
        }
        loop {
            let message = match self.incoming.recv_timeout(DEADLINE) {
                Ok(Some(message)) => message,
                Ok(None) => self.fail(&format!("atelier exited while waiting for {what}")),
                Err(_) => self.fail(&format!("timed out waiting for {what}")),
            };
            self.log.push(message.clone());
            if wanted(&message) {
                return message;
            }
            self.backlog.push_back(message);
        }
    }

    /// Call a method that must succeed; its result.
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = json!(format!("c{}", self.next_id));
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let response = self.take(&format!("the response to {method}"), |m| {
            m.get("method").is_none() && m["id"] == id
        });
        if response.get("result").is_none() {
            self.fail(&format!("{method} failed: {response}"));
        }
        response["result"].clone()
    }

    /// Start a turn. It runs until [`ended`](Self::ended).
    fn turn(&mut self, text: &str) {
        self.call("turn/start", json!({ "text": text }));
    }

    /// The next `approval/request`: the call atelier asks about.
    fn asked(&mut self) -> Value {
        self.take("an approval/request", |m| {
            m["method"] == "approval/request" && m.get("id").is_some()
        })
    }

    /// Answer an approval: `once`, `always` or `deny`.
    fn decide(&mut self, request: &Value, decision: &str) {
        let id = &request["id"];
        self.write(json!({"jsonrpc": "2.0", "id": id, "result": {"decision": decision}}));
    }

    /// Wait for the running turn to end.
    fn ended(&mut self) {
        let ended = self.take("turn/ended", |m| m["method"] == "turn/ended");
        assert_eq!(ended["params"]["status"], "completed", "{ended}");
    }

    /// How many approvals were asked for so far.
    fn approvals(&self) -> usize {
        let asks = |m: &&Value| m["method"] == "approval/request";
        self.log.iter().filter(asks).count()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ----------------------------------------------------------------- the tests

/// **Allowed, and denied.** A redirect to an address an allow rule covers
/// is followed without anybody being asked, and the result says where the
/// page came from. One to an address a deny rule names ends the fetch with
/// an error that names both addresses and the rule — and the address is
/// never asked for.
#[test]
fn a_redirect_is_followed_where_a_rule_allows_it_and_refused_where_one_denies_it() {
    let site = Site::start(&[("/start", "/next"), ("/go", "/secret")]);
    let (start, next) = (site.url("/start"), site.url("/next"));
    let project = Project::new("rules");
    project
        .user_rules("allow = [\"web_fetch(domain:127.0.0.1)\"]\ndeny = [\"web_fetch(*/secret)\"]");

    let model = Model::fetching(&start);
    let mut client = Client::ready(&project, &model);
    client.turn("fetch it");
    client.ended();
    assert_eq!(
        model.tool_results(),
        [format!(
            "HTTP 200 OK [redirected to {next}]\n\nlanded on /next"
        )]
    );
    assert_eq!(site.asked(), ["/start", "/next"]);
    assert_eq!(client.approvals(), 0);
    drop(client);

    let (go, secret) = (site.url("/go"), site.url("/secret"));
    let model = Model::fetching(&go);
    let mut client = Client::ready(&project, &model);
    client.turn("fetch it");
    client.ended();
    let results = model.tool_results();
    let rules = project.user().join("atelier.toml");
    assert_eq!(
        results,
        [format!(
            "error: the redirect from {go} to {secret} was not followed: refused by the \
             permission rule `web_fetch(*/secret)` (user, {}). The user has ruled this out: do \
             not retry it in another form — take an approach the rule does not cover, or ask \
             the user.",
            rules.display()
        )]
    );
    assert_eq!(site.asked()[2..], ["/go"]);
    assert_eq!(client.approvals(), 0);
}

/// **Asked, and answered.** A redirect no rule covers is put to the client
/// while the fetch waits: as the `web_fetch` it amounts to, marked with the
/// address that answered, and said to be a redirect. Nothing is sent to
/// the new address before the answer. `once` lets the fetch go on, `deny`
/// ends it, and `always` saves a rule for the host the redirect leads to.
#[test]
fn a_redirect_no_rule_covers_is_asked_about_while_the_fetch_waits() {
    let site = Site::start(&[("/start", "/next")]);
    let (start, next) = (site.url("/start"), site.url("/next"));
    let landed = format!("HTTP 200 OK [redirected to {next}]\n\nlanded on /next");
    let project = Project::new("asked");
    let model = Model::fetching(&start);
    let mut client = Client::ready(&project, &model);

    // The call is asked about, as ever; then its redirect.
    client.turn("fetch it");
    let call = client.asked();
    assert_eq!(call["params"]["tool"], "web_fetch");
    assert_eq!(call["params"]["arguments"], json!({ "url": start }));
    assert_eq!(call["params"]["risk"], json!([]));
    client.decide(&call, "once");
    let hop = client.asked();
    assert_eq!(hop["params"]["tool"], "web_fetch");
    assert_eq!(
        hop["params"]["arguments"],
        json!({ "url": next, "redirected_from": start })
    );
    assert_eq!(
        hop["params"]["risk"],
        json!([format!(
            "a redirect met by a fetch that was approved: {start} redirects to {next}"
        )])
    );
    assert_eq!(hop["params"]["turn"], call["params"]["turn"]);
    // The fetch waits: the address has not been asked for.
    assert_eq!(site.asked(), ["/start"]);
    client.decide(&hop, "once");
    client.ended();
    assert_eq!(model.tool_results(), std::slice::from_ref(&landed));
    assert_eq!(site.asked(), ["/start", "/next"]);

    // A no to the redirect ends the fetch.
    client.turn("fetch it again");
    let call = client.asked();
    client.decide(&call, "once");
    let hop = client.asked();
    client.decide(&hop, "deny");
    client.ended();
    assert_eq!(
        model.tool_results()[1],
        format!(
            "error: the redirect from {start} to {next} was not followed: the user refused it. \
             Do not fetch that address in a call of its own either: go on without it, or ask \
             the user."
        )
    );
    assert_eq!(site.asked()[2..], ["/start"]);

    // `always` at the redirect: a rule for its host, from then on.
    client.turn("and again");
    let call = client.asked();
    client.decide(&call, "once");
    let hop = client.asked();
    client.decide(&hop, "always");
    client.ended();
    assert_eq!(model.tool_results()[2], landed);
    let saved = std::fs::read_to_string(project.0.join("atelier.toml")).unwrap();
    assert!(saved.contains("web_fetch(domain:127.0.0.1)"), "{saved}");
    client.turn("once more");
    client.ended();
    assert_eq!(model.tool_results()[3], landed);
    assert_eq!(client.approvals(), 6);
}

/// **Asked, with nobody to ask.** In a headless run a redirect that would
/// ask is refused, and the result says that nobody could be asked — the
/// address is not fetched. A rule that covers it, or approving everything,
/// lets it through.
#[test]
fn a_redirect_that_would_ask_is_refused_where_nobody_can_be_asked() {
    let site = Site::start(&[("/start", "/next")]);
    let (start, next) = (site.url("/start"), site.url("/next"));
    let landed = format!("HTTP 200 OK [redirected to {next}]\n\nlanded on /next");
    let project = Project::new("headless");

    // A rule for the first address alone.
    project.user_rules("allow = [\"web_fetch(*/start)\"]");
    let model = Model::fetching(&start);
    project.print(&model, &[]);
    assert_eq!(
        model.tool_results(),
        [format!(
            "error: the redirect from {start} to {next} was not followed: it needs the user's \
             approval, and nobody can be asked here. It goes ahead only where a permission \
             rule, a hook or the approval reviewer allows it: go on without it, and say what \
             you needed."
        )]
    );
    assert_eq!(site.asked(), ["/start"]);

    // A rule for both.
    project.user_rules("allow = [\"web_fetch(*/start)\", \"web_fetch(*/next)\"]");
    let model = Model::fetching(&start);
    project.print(&model, &[]);
    assert_eq!(model.tool_results(), std::slice::from_ref(&landed));

    // No rule, and every prompt answered yes — but never a deny rule.
    project.user_rules("");
    let model = Model::fetching(&start);
    project.print(&model, &[("ATELIER_APPROVE", "all")]);
    assert_eq!(model.tool_results(), [landed]);
    project.user_rules("deny = [\"web_fetch(*/next)\"]");
    let model = Model::fetching(&start);
    project.print(&model, &[("ATELIER_APPROVE", "all")]);
    let results = model.tool_results();
    assert!(
        results[0].contains("was not followed: refused by the permission rule"),
        "{results:?}"
    );
    assert_eq!(site.asked().iter().filter(|p| *p == "/next").count(), 2);
}

/// **The same resource.** A redirect that only adds a trailing slash names
/// the resource the fetch was approved for: it is followed under that
/// approval, with one question and not two. `https` for `http` is the same
/// resource on the default ports only — which no local server is on, so
/// what can be shown here is the other half: on another port it is asked
/// about like any redirect. What the rules make of a real upgrade is asked
/// of `permissions check`.
#[test]
fn a_redirect_to_the_same_resource_is_followed_under_the_first_approval() {
    let site = Site::start(&[("/docs", "/docs/"), ("/up", "https://{me}/up")]);
    let docs = site.url("/docs");
    let project = Project::new("same");
    let model = Model::fetching(&docs);
    let mut client = Client::ready(&project, &model);
    client.turn("fetch it");
    let call = client.asked();
    assert_eq!(call["params"]["arguments"], json!({ "url": docs }));
    client.decide(&call, "once");
    client.ended();
    assert_eq!(
        model.tool_results(),
        [format!(
            "HTTP 200 OK [redirected to {docs}/]\n\nlanded on /docs/"
        )]
    );
    assert_eq!(client.approvals(), 1);
    drop(client);

    // Nobody to ask, and a rule for the first address alone: it still
    // lands.
    project.user_rules("allow = [\"web_fetch(*/docs)\"]");
    let model = Model::fetching(&docs);
    project.print(&model, &[]);
    assert_eq!(model.tool_results().len(), 1);
    assert!(model.tool_results()[0].ends_with("landed on /docs/"));
    project.user_rules("");

    // `https` on a port that is not its default: another service.
    let up = site.url("/up");
    let model = Model::fetching(&up);
    let mut client = Client::ready(&project, &model);
    client.turn("fetch it");
    let call = client.asked();
    client.decide(&call, "once");
    let hop = client.asked();
    let secure = up.replace("http://", "https://");
    assert_eq!(
        hop["params"]["arguments"],
        json!({ "url": secure, "redirected_from": up })
    );
    client.decide(&hop, "deny");
    client.ended();
    assert!(
        model.tool_results()[0].contains("was not followed: the user refused it"),
        "{:?}",
        model.tool_results()
    );
    drop(client);

    // The upgrade proper, as the rules see it.
    let check = |to: &str| {
        let args = json!({ "url": to, "redirected_from": "http://example.com/docs" });
        let args = args.to_string();
        let out = project.run(
            &model,
            &[
                "permissions",
                "check",
                "--tool",
                "web_fetch",
                "--args",
                &args,
            ],
            &[],
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let upgraded = check("https://example.com/docs");
    assert!(upgraded.starts_with("decision: allow\n"), "{upgraded}");
    assert!(
        upgraded.contains("a redirect to the same resource"),
        "{upgraded}"
    );
    for other in [
        "https://www.example.com/docs",
        "https://example.com:8443/docs",
        "https://example.com/other",
    ] {
        let asked = check(other);
        assert!(asked.starts_with("decision: ask\n"), "{other}: {asked}");
    }
    project.user_rules("deny = [\"web_fetch(https://example.com/*)\"]");
    let denied = check("https://example.com/docs");
    assert!(denied.starts_with("decision: deny\n"), "{denied}");
}

/// **A hook that blocks a hop.** `pre_tool` hooks are run for a redirect as
/// for a call, and see the address it leads to: one that refuses it ends
/// the fetch with its reason, and nothing is sent there. A hook that is
/// about something else leaves the redirect to the rules.
#[cfg(unix)]
#[test]
fn a_pre_tool_hook_is_run_for_a_redirect_and_can_block_it() {
    let site = Site::start(&[("/start", "/next")]);
    let (start, next) = (site.url("/start"), site.url("/next"));
    let project = Project::new("hook");
    project.user_rules("allow = [\"web_fetch(domain:127.0.0.1)\"]");
    let hooks = |command: &str| {
        let text = format!(
            "[[hooks]]\nevent = \"pre_tool\"\nmatch = \"web_fetch\"\ncommand = '''{command}'''\n"
        );
        std::fs::write(project.0.join("atelier.toml"), text).unwrap();
    };
    let trusted = [("ATELIER_TRUST_HOOKS", "1")];

    // A hook that looks and lets everything through: it saw the call, and
    // then the redirect as a call of its own; the fetch landed.
    hooks("cat >> seen.jsonl; echo >> seen.jsonl");
    let model = Model::fetching(&start);
    project.print(&model, &trusted);
    assert_eq!(
        model.tool_results(),
        [format!(
            "HTTP 200 OK [redirected to {next}]\n\nlanded on /next"
        )]
    );
    let seen = std::fs::read_to_string(project.0.join("seen.jsonl")).unwrap();
    let seen: Vec<Value> = (seen.lines())
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("the hook's input is JSON"))
        .collect();
    let arguments: Vec<&Value> = seen.iter().map(|event| &event["arguments"]).collect();
    assert_eq!(
        arguments,
        [
            &json!({ "url": start }),
            &json!({ "url": next, "redirected_from": start }),
        ]
    );
    assert!(seen.iter().all(|event| event["tool"] == "web_fetch"));

    // A hook that refuses the address the redirect leads to.
    hooks("grep -q /next && { echo 'not that way' >&2; exit 2; }; exit 0");
    let before = site.asked().len();
    let model = Model::fetching(&start);
    project.print(&model, &trusted);
    assert_eq!(
        model.tool_results(),
        [format!(
            "error: the redirect from {start} to {next} was not followed: blocked by a pre_tool \
             hook: not that way"
        )]
    );
    assert_eq!(site.asked()[before..], ["/start"]);
}

/// A model cannot have a call decided as a redirect by writing the mark
/// itself: `web_fetch` refuses the call, whatever approved it, and nothing
/// is fetched.
#[test]
fn a_call_that_claims_to_be_a_redirect_is_refused() {
    let site = Site::start(&[]);
    let (from, to) = (
        site.url("/docs").replace("127.0.0.1", "localhost"),
        site.url("/docs/"),
    );
    let project = Project::new("forged");
    let model = Model::start(move |request| match last_role(request) {
        "tool" => answer("done"),
        _ => tool_call("web_fetch", json!({ "url": to, "redirected_from": from })),
    });
    project.print(&model, &[("ATELIER_APPROVE", "all")]);
    let results = model.tool_results();
    assert!(
        results[0].starts_with("error: `redirected_from` is not an argument of web_fetch."),
        "{results:?}"
    );
    assert!(site.asked().is_empty(), "{:?}", site.asked());
}

/// **A subagent's redirect** is decided by the session that started it,
/// under the rules that session judges the subagent's calls by — its own
/// with those of the agent's file added. So an agent whose file denies an
/// address is not sent there by a redirect, one whose file allows a host
/// is redirected within it unasked, and for one with no rules of its own
/// the redirect is asked of the user, as the call was.
#[test]
fn a_subagents_redirect_is_decided_under_the_rules_its_calls_are() {
    let site = Site::start(&[("/start", "/next")]);
    let (start, next) = (site.url("/start"), site.url("/next"));
    let landed = format!("HTTP 200 OK [redirected to {next}]\n\nlanded on /next");
    let project = Project::new("subagent");
    // The session itself has no rule about fetching.
    project.user_rules("allow = [\"task\"]");
    project.user_agent(
        "strict",
        "allow: web_fetch(*/start)\ndeny: web_fetch(*/next)\n",
    );
    project.user_agent("trusting", "allow: web_fetch(domain:127.0.0.1)\n");
    project.user_agent("plain", "");

    let url = start.clone();
    let model = Model::start(move |request| {
        let child = system(request).contains("-PROMPT");
        match (child, last_role(request)) {
            (true, "tool") => answer("child done"),
            (true, _) => tool_call("web_fetch", json!({ "url": url })),
            (false, "tool") => answer("parent done"),
            (false, _) => {
                // The agent to start is the last line the user wrote (the
                // first message opens with the project's context).
                let users = contents(request, "user");
                let agent = users.last().unwrap().lines().last().unwrap_or("");
                tool_call(
                    "task",
                    json!({ "agent": agent, "prompt": "fetch the page" }),
                )
            }
        }
    });
    let mut client = Client::ready(&project, &model);

    // Its file allows the first address and denies the second: the
    // redirect is refused by the agent's own rule, and nobody is asked.
    client.turn("strict");
    client.ended();
    let results = model.results("STRICT-PROMPT");
    assert_eq!(
        results.len(),
        1,
        "{results:?}; the session was told {:?}",
        model.tool_results()
    );
    assert!(
        results[0].starts_with(&format!(
            "error: the redirect from {start} to {next} was not followed: refused by the \
             permission rule `web_fetch(*/next)` of the agent strict ("
        )),
        "{results:?}"
    );
    assert_eq!(site.asked(), ["/start"]);
    assert_eq!(client.approvals(), 0);

    // Its file allows the host: call and redirect both go through unasked.
    client.turn("trusting");
    client.ended();
    assert_eq!(
        model.results("TRUSTING-PROMPT"),
        std::slice::from_ref(&landed)
    );
    assert_eq!(client.approvals(), 0);

    // No rule anywhere: the user is asked about the call, then about the
    // redirect, which says what it is.
    client.turn("plain");
    let call = client.asked();
    assert_eq!(call["params"]["arguments"], json!({ "url": start }));
    client.decide(&call, "once");
    let hop = client.asked();
    assert_eq!(
        hop["params"]["arguments"],
        json!({ "url": next, "redirected_from": start })
    );
    assert_eq!(hop["params"]["risk"].as_array().map(Vec::len), Some(1));
    client.decide(&hop, "once");
    client.ended();
    assert_eq!(model.results("PLAIN-PROMPT"), [landed]);
}
