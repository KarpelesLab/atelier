//! Fakes for the MCP tests: a server reached in-process through the
//! [`JsonRpc`] trait, and one reached over real HTTP on a loopback port.
//!
//! Neither needs an interpreter or a real MCP server installed. Both are
//! driven by a closure from method and params to the result, so each test
//! states the server it wants in a few lines.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::conn::Conn;
use super::jsonrpc::JsonRpc;

/// What a fake server does with a request: `Some(result)`, or `None` for
/// "method not found" (how a server without resources answers
/// `resources/list`).
pub(crate) type Handler = dyn Fn(&str, &Value) -> Option<Value> + Send + Sync;

/// An in-process MCP server: every request goes straight to the handler.
pub(crate) struct FakeRpc {
    handler: Box<Handler>,
    /// The methods requested so far, shared so a test can keep looking
    /// after the connection has been handed to the tools.
    pub(crate) seen: Arc<Mutex<Vec<String>>>,
}

impl FakeRpc {
    pub(crate) fn new(
        handler: impl Fn(&str, &Value) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        Self {
            handler: Box::new(handler),
            seen: Arc::default(),
        }
    }
}

impl JsonRpc for FakeRpc {
    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seen.lock().unwrap().push(method.to_string());
        match (self.handler)(method, &params) {
            Some(result) => Ok(result),
            None => bail!("MCP server returned an error for `{method}`: Method not found"),
        }
    }

    fn notify(&mut self, _method: &str, _params: Value) -> Result<()> {
        Ok(())
    }
}

/// A handler for a server offering `tools` (raw `tools/list` entries) and
/// nothing else, whose every tool call answers with the called tool's name.
pub(crate) fn tools_only(tools: Value) -> impl Fn(&str, &Value) -> Option<Value> + Send + Sync {
    move |method, params| match method {
        "initialize" => Some(json!({ "capabilities": {} })),
        "tools/list" => Some(json!({ "tools": tools })),
        "tools/call" => Some(json!({
            "content": [{ "type": "text", "text": format!("called {}", params["name"]) }],
        })),
        _ => None,
    }
}

/// A stdio MCP server played inside the test process, over a pair of pipes
/// to a real [`Conn`]: requests are answered by a handler, like
/// [`FakeRpc`]'s, and the test speaks for the server whenever it likes —
/// a notification, a `ping`, the answer to a request it had held back.
///
/// Everything atelier writes can be waited for ([`next`](Self::next)), which
/// is how a test puts what happens on atelier's threads in order without
/// sleeping.
pub(crate) struct FakeStdio {
    say: Arc<Mutex<std::io::PipeWriter>>,
    seen: std::sync::mpsc::Receiver<Value>,
    /// Messages received while waiting for another.
    passed: std::cell::RefCell<std::collections::VecDeque<Value>>,
    /// Methods whose requests the test answers itself.
    held: Arc<Mutex<Vec<String>>>,
    /// The method of every request and notification received.
    log: Arc<Mutex<Vec<String>>>,
}

impl FakeStdio {
    /// How long a test waits for atelier to say something.
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);

    /// Start the server and connect to it; requests wait `timeout`.
    pub(crate) fn serve(
        timeout: std::time::Duration,
        handler: impl Fn(&str, &Value) -> Option<Value> + Send + 'static,
    ) -> (Conn, FakeStdio) {
        let (server_in, client_out) = std::io::pipe().unwrap();
        let (client_in, server_out) = std::io::pipe().unwrap();
        let say = Arc::new(Mutex::new(server_out));
        let (tx, seen) = std::sync::mpsc::channel();
        let held: Arc<Mutex<Vec<String>>> = Arc::default();
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        // The server's end of the output is the test's alone: dropping the
        // fake closes it, which ends the connection's reader.
        let (pen, holding, logging) = (Arc::downgrade(&say), held.clone(), log.clone());
        thread::spawn(move || {
            for line in BufReader::new(server_in).lines() {
                let Ok(line) = line else { break };
                let msg: Value = serde_json::from_str(&line).expect("atelier writes JSON");
                let method = msg["method"].as_str().map(str::to_string);
                if let Some(method) = &method {
                    logging.lock().unwrap().push(method.clone());
                }
                let reply = match (&method, msg.get("id")) {
                    (Some(method), Some(id)) if !holding.lock().unwrap().contains(method) => {
                        Some(match handler(method, &msg["params"]) {
                            Some(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                            None => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32601, "message": "Method not found" },
                            }),
                        })
                    }
                    _ => None,
                };
                // Answered before the test is told, so that a test which
                // waited for a request finds it answered.
                if let (Some(reply), Some(pen)) = (reply, pen.upgrade()) {
                    let _ = writeln!(pen.lock().unwrap(), "{reply}");
                }
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        let conn = Conn::new(None, client_out, client_in, timeout);
        let fake = FakeStdio {
            say,
            seen,
            passed: Default::default(),
            held,
            log,
        };
        (conn, fake)
    }

    /// Send `msg` to atelier as the server.
    pub(crate) fn say(&self, msg: Value) {
        writeln!(self.say.lock().unwrap(), "{msg}").unwrap();
    }

    /// Send the notification `method`.
    pub(crate) fn notify(&self, method: &str, params: Value) {
        self.say(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// The next message from atelier that `wanted` accepts, waiting for it.
    fn next_where(&self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let mut passed = self.passed.borrow_mut();
        if let Some(at) = passed.iter().position(&wanted) {
            return passed.remove(at).unwrap();
        }
        loop {
            let msg = self
                .seen
                .recv_timeout(Self::PATIENCE)
                .unwrap_or_else(|_| panic!("atelier did not send {what}"));
            if wanted(&msg) {
                return msg;
            }
            passed.push_back(msg);
        }
    }

    /// The next request or notification `method` from atelier, waiting for
    /// it. One that the handler answers has been answered by then.
    pub(crate) fn next(&self, method: &str) -> Value {
        self.next_where(method, |msg| msg["method"] == method)
    }

    /// `ping` atelier and wait for the answer. The connection deals with
    /// the server's messages in order, so everything said before this has
    /// been dealt with when it returns.
    pub(crate) fn ping(&self) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = format!("ping-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        self.say(json!({ "jsonrpc": "2.0", "id": id, "method": "ping" }));
        let pong = self.next_where("the answer to a ping", |msg| msg["id"] == id.as_str());
        assert_eq!(pong["result"], json!({}), "a ping is answered with nothing");
    }

    /// From here on, requests `method` are left for the test to
    /// [`answer`](Self::answer).
    pub(crate) fn hold(&self, method: &str) {
        self.held.lock().unwrap().push(method.to_string());
    }

    /// Requests `method` are the handler's to answer again.
    pub(crate) fn release(&self, method: &str) {
        self.held.lock().unwrap().retain(|m| m != method);
    }

    /// Forget what atelier sent so far, so that [`next`](Self::next) is
    /// about what comes from here on.
    pub(crate) fn forget(&self) {
        self.passed.borrow_mut().clear();
        while self.seen.try_recv().is_ok() {}
    }

    /// Answer `request`, which was held back.
    pub(crate) fn answer(&self, request: &Value, result: Value) {
        self.say(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }));
    }

    /// How many requests or notifications `method` atelier has sent.
    pub(crate) fn count(&self, method: &str) -> usize {
        let log = self.log.lock().unwrap();
        log.iter().filter(|m| m.as_str() == method).count()
    }
}

/// A shell "server" that connects, offers one tool, `quit`, and exits with
/// status 7 when that tool is called.
const QUITTER: &str = r#"
IFS= read -r _init
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"capabilities":{}}}'
IFS= read -r _initialized
IFS= read -r _tools
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"quit"}]}}'
IFS= read -r _resources
printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"no"}}'
IFS= read -r _prompts
printf '%s\n' '{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"no"}}'
IFS= read -r _call
exit 7
"#;

/// A stdio server, `name`, that exits when its one tool is called (see
/// [`QUITTER`]).
pub(crate) fn quitter(name: &str) -> super::StdioServer {
    super::StdioServer {
        name: name.into(),
        command: "sh".into(),
        args: vec!["-c".into(), QUITTER.into()],
        env: Vec::new(),
        options: super::ServerOptions::default(),
    }
}

/// One HTTP request as a fake server sees it.
#[derive(Clone)]
pub(crate) struct HttpRequest {
    /// `GET`, `POST`, `DELETE`.
    pub(crate) method: String,
    /// Path and query.
    pub(crate) target: String,
    /// Header names lower-cased.
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: Vec<u8>,
    /// Which of the server's connections brought it: `1` for the first to
    /// bring a request. Two requests with the same number came one after
    /// the other on one connection.
    pub(crate) connection: usize,
}

/// What a fake server answers.
pub(crate) struct HttpReply {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: String,
}

impl HttpReply {
    pub(crate) fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.to_string(),
        }
    }

    /// A status and nothing else: `202` for a notification, `405` for a
    /// method the server does not offer.
    pub(crate) fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: String::new(),
        }
    }

    /// Write the reply to `out`, which then has nothing more to say.
    pub(crate) fn send(&self, out: &mut TcpStream) {
        write_reply(out, self, true);
    }

    /// Write the reply to `out` and leave the connection to the client for
    /// its next request: for a server that keeps its connections
    /// ([`FakeHttp::keeping`]).
    pub(crate) fn send_keeping(&self, out: &mut TcpStream) {
        write_reply(out, self, false);
    }
}

impl HttpRequest {
    /// The body as a JSON-RPC message; `Null` when it is not one (a `GET`).
    pub(crate) fn message(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// The header `name` (lower-case), or `""`.
    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }
}

/// An SSE response a fake server writes event by event. It has no length:
/// it ends when the handler returns and the connection closes, which is
/// also what a stream that breaks looks like to the client — or, written in
/// chunks ([`Sse::chunked`]), when the server says so ([`Sse::end`]), the
/// connection staying open.
pub(crate) struct Sse<'a> {
    out: &'a mut TcpStream,
    chunked: bool,
}

impl<'a> Sse<'a> {
    /// Start the stream: the head, with `headers` after the content type.
    pub(crate) fn open(out: &'a mut TcpStream, headers: &[(&str, &str)]) -> Self {
        Self::start(out, headers, false)
    }

    /// Start a stream that can end without the connection closing, for a
    /// server that keeps its connections ([`FakeHttp::keeping`]).
    pub(crate) fn chunked(out: &'a mut TcpStream, headers: &[(&str, &str)]) -> Self {
        Self::start(out, headers, true)
    }

    fn start(out: &'a mut TcpStream, headers: &[(&str, &str)], chunked: bool) -> Self {
        let framing = match chunked {
            true => "Transfer-Encoding: chunked",
            false => "Connection: close",
        };
        let mut head =
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{framing}\r\n");
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        // The head is not part of the body, so not in a chunk.
        let _ = out.write_all(head.as_bytes());
        let _ = out.flush();
        Sse { out, chunked }
    }

    /// End a [`chunked`](Self::chunked) stream: the connection is the
    /// client's again for its next request.
    pub(crate) fn end(self) {
        let _ = self.out.write_all(b"0\r\n\r\n");
        let _ = self.out.flush();
    }

    /// One event carrying `message`, with an event id if `id` is given.
    pub(crate) fn event(&mut self, id: Option<&str>, message: &Value) {
        let id = id.map(|id| format!("id: {id}\n")).unwrap_or_default();
        self.raw(&format!("event: message\n{id}data: {message}\n\n"));
    }

    /// Anything else, as written: a `retry:` line, a comment, an event
    /// without data.
    pub(crate) fn raw(&mut self, text: &str) {
        let bytes = match self.chunked {
            true => format!("{:x}\r\n{text}\r\n", text.len()),
            false => text.to_string(),
        };
        // The client may have gone (a timeout test): nothing to do then.
        let _ = self.out.write_all(bytes.as_bytes());
        let _ = self.out.flush();
    }
}

/// An HTTP/1.1 server on a loopback port, answering every request through
/// one closure — each connection on a thread of its own, so a handler that
/// sleeps (a slow server) doesn't hold up the next request. Stops when
/// dropped.
pub(crate) struct FakeHttp {
    pub(crate) addr: SocketAddr,
    stop: Arc<AtomicBool>,
    /// How many connections have brought a request.
    connections: Arc<AtomicUsize>,
    /// The connections of a server that keeps them, to close when it stops.
    kept: Arc<Mutex<Vec<TcpStream>>>,
}

impl FakeHttp {
    pub(crate) fn serve(
        handler: impl Fn(&HttpRequest) -> HttpReply + Send + Sync + 'static,
    ) -> Self {
        Self::raw(move |request, out| handler(request).send(out))
    }

    /// A server whose handler writes the response itself, so it can stream
    /// one ([`Sse`]), keep the connection open while something else
    /// happens, or drop it half-way. The connection closes when the handler
    /// returns.
    pub(crate) fn raw(
        handler: impl Fn(&HttpRequest, &mut TcpStream) + Send + Sync + 'static,
    ) -> Self {
        Self::start(false, handler)
    }

    /// A server that keeps its connections: when the handler returns, the
    /// next request is read from the same connection, until the client or
    /// the handler closes it. The handler leaves the connection in a state
    /// to carry on with: a reply with its length
    /// ([`HttpReply::send_keeping`]), or a stream that says where it ends
    /// ([`Sse::chunked`], [`Sse::end`]).
    pub(crate) fn keeping(
        handler: impl Fn(&HttpRequest, &mut TcpStream) + Send + Sync + 'static,
    ) -> Self {
        Self::start(true, handler)
    }

    fn start(
        keep: bool,
        handler: impl Fn(&HttpRequest, &mut TcpStream) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = connections.clone();
        let kept: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let held = kept.clone();
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let (handler, counted) = (handler.clone(), counted.clone());
                if keep && let Ok(ours) = stream.try_clone() {
                    held.lock().unwrap().push(ours);
                }
                thread::spawn(move || {
                    let Ok(input) = stream.try_clone() else {
                        return;
                    };
                    let mut input = BufReader::new(input);
                    let mut number = None;
                    while let Some(mut request) = read_request(&mut input) {
                        let first = || counted.fetch_add(1, Ordering::SeqCst) + 1;
                        request.connection = *number.get_or_insert_with(first);
                        handler(&request, &mut stream);
                        if !keep {
                            break;
                        }
                    }
                });
            }
        });
        Self {
            addr,
            stop,
            connections,
            kept,
        }
    }

    /// How many connections have brought a request so far: what tells a
    /// client that uses a connection again from one that opens another.
    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// An MCP server over Streamable HTTP: JSON-RPC requests go to
    /// `handler`, notifications get the `202` the spec asks for, and there
    /// is no stream to `GET` nor session to `DELETE` (`405`).
    pub(crate) fn mcp(
        handler: impl Fn(&str, &Value) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        Self::serve(move |request| mcp_reply(request, &handler))
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for FakeHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so it sees the flag.
        let _ = TcpStream::connect(self.addr);
        // A server that stops closes the connections it kept. The client
        // may be keeping them too, in a pool the whole test process shares:
        // left open, one would still be answered by this server's handler
        // if a later test's server were given the same port.
        for connection in self.kept.lock().unwrap().drain(..) {
            let _ = connection.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Answer one request the way an MCP server would that answers each POSTed
/// JSON-RPC message with JSON and offers nothing else.
pub(crate) fn mcp_reply(request: &HttpRequest, handler: &Handler) -> HttpReply {
    if request.method != "POST" {
        return HttpReply::empty(405);
    }
    let msg = request.message();
    // A notification, or the client's answer to a request of the server's.
    let (Some(id), Some(_)) = (msg.get("id"), msg.get("method")) else {
        return HttpReply::empty(202);
    };
    let method = msg["method"].as_str().unwrap_or("");
    let body = match handler(method, &msg["params"]) {
        Some(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        None => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "Method not found" },
        }),
    };
    HttpReply::json(200, &body)
}

/// Read one request: the head, then exactly `Content-Length` body bytes.
/// `None` for a connection that has nothing (more) to say: the wake-up on
/// drop, a client that closed it.
fn read_request(reader: &mut BufReader<TcpStream>) -> Option<HttpRequest> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace();
    let method = words.next()?.to_string();
    let target = words.next()?.to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    Some(HttpRequest {
        method,
        target,
        headers,
        body,
        // The caller's to say.
        connection: 0,
    })
}

fn write_reply(stream: &mut TcpStream, reply: &HttpReply, close: bool) {
    let mut head = format!(
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\n",
        reply.status,
        reply.body.len()
    );
    if close {
        head.push_str("Connection: close\r\n");
    }
    for (k, v) in &reply.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    // The client may have given up (a timeout test): nothing to do then.
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(reply.body.as_bytes());
    let _ = stream.flush();
}
