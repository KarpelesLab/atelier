//! JSON-RPC 2.0 connection to an MCP server over stdio (newline-delimited
//! JSON on the child's stdin/stdout).
//!
//! # The reader
//!
//! The server's stdout is read by a thread of its own, from the moment the
//! server is started until its output closes. For each line it deals with
//! what the server sent on its own initiative right there — a `ping` is
//! answered, a request atelier does not serve refused, a notification put
//! in the connection's inbox (`jsonrpc.rs` and `live.rs` say what becomes of
//! each) — whether or not a request of atelier's is waiting: a server that
//! pings between two tool calls gets its answer at once. Only the responses
//! go on to whoever made a request, over a channel.
//!
//! That channel is also what lets a request give up: waiting on it can time
//! out, where a blocking read of the pipe could not, and a server that
//! never answers would hold the session forever. A request that times out
//! leaves the connection usable — its answer, should it still come, carries
//! an id nobody is waiting for and is skipped like any other stray line.
//!
//! There is one request in flight at a time, as before: callers share the
//! connection behind a mutex, and [`Conn::request`] returns only with its
//! own answer or its failure. The writes — a request, the reader's answer
//! to a `ping` — go through one lock, a whole line each.
//!
//! # A server that exits
//!
//! The end of the server's output is the server exiting: the reader records
//! it in the inbox, with the exit status (waited for up to
//! [`EXIT_WAIT`](super::live::EXIT_WAIT), since the output of a process
//! closes a moment before it can be reaped), where the session finds it and
//! reports it once. A request waiting at that moment fails with it at once,
//! and so does every later one, without being written. A connection that is
//! dropped — the server removed, the session over — kills the child itself,
//! and that is not reported as the server leaving.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::Child;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use super::jsonrpc::{self, JsonRpc};
use super::live::{EXIT_WAIT, Inbox};

/// Where lines for the server are written, by the caller and by the reader.
type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

/// A live JSON-RPC connection to an MCP server child process.
///
/// Owns the child so it stays alive (and keeps running) for as long as this
/// connection — and therefore any [`McpTool`](crate::mcp::tool::McpTool)
/// holding an `Arc<Mutex<Conn>>` — exists.
pub(crate) struct Conn {
    /// `None` inside only in tests, which talk to an in-process fake over
    /// pipes. Shared with the reader, which asks it for the exit status.
    child: Arc<Mutex<Option<Child>>>,
    writer: Writer,
    /// The responses among the server's output; disconnected once it closes.
    answers: Receiver<Value>,
    /// What the server sent on its own, and whether it is gone.
    inbox: Arc<Inbox>,
    next_id: u64,
    /// How long a request waits for its answer.
    timeout: Duration,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn write_line(writer: &Writer, v: &Value) -> Result<()> {
    let mut s = serde_json::to_string(v)?;
    s.push('\n');
    let mut writer = lock(writer);
    writer.write_all(s.as_bytes())?;
    writer.flush()?;
    Ok(())
}

/// How the server whose output just closed went: its exit status, waited
/// for briefly, or that it has none yet.
fn exit_of(child: &Mutex<Option<Child>>) -> String {
    let deadline = Instant::now() + EXIT_WAIT;
    loop {
        match lock(child).as_mut().map(Child::try_wait) {
            Some(Ok(Some(status))) => return status.to_string(),
            Some(Ok(None)) if Instant::now() < deadline => {}
            Some(_) => return "still running".to_string(),
            None => return "no exit status".to_string(),
        }
        thread::sleep(Duration::from_millis(10));
    }
}

impl Conn {
    /// A connection writing requests to `writer` and reading answers from
    /// `reader`, each request waiting up to `timeout`.
    pub(crate) fn new(
        child: Option<Child>,
        writer: impl Write + Send + 'static,
        reader: impl Read + Send + 'static,
        timeout: Duration,
    ) -> Self {
        let child = Arc::new(Mutex::new(child));
        let writer: Writer = Arc::new(Mutex::new(Box::new(writer)));
        let inbox = Arc::new(Inbox::default());
        let (tx, answers) = channel();
        let (theirs, pen, process) = (inbox.clone(), writer.clone(), child.clone());
        // Ends when the server closes its output: it exited, or `Drop`
        // killed it.
        thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                // Stray non-JSON output on stdout from a misbehaving server
                // is skipped.
                let Ok(payload) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                // One message, or a batch of them, in the order sent.
                for msg in jsonrpc::messages(&payload) {
                    if jsonrpc::is_from_server(msg) {
                        if let Some(reply) = jsonrpc::reply_to(msg) {
                            let _ = write_line(&pen, &reply);
                        }
                        theirs.note(msg);
                    } else {
                        // Nobody is asking any more once the connection is
                        // dropped; the output is still read to its end.
                        let _ = tx.send(msg.clone());
                    }
                }
            }
            theirs.ended(exit_of(&process));
            // Only now may a waiting request find the channel closed: it
            // then finds the reason too.
            drop(tx);
        });
        Self {
            child,
            writer,
            answers,
            inbox,
            next_id: 0,
            timeout,
        }
    }

    /// Change how long requests wait from here on: the handshake and a tool
    /// call are given different patience.
    pub(crate) fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Send a JSON-RPC request and block until the matching response arrives
    /// or the connection's timeout passes. Responses to other (unexpected)
    /// ids are skipped.
    pub(crate) fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_within(method, params, self.timeout)
    }

    /// [`request`](Self::request), waiting `limit` at most.
    pub(crate) fn request_within(
        &mut self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value> {
        // A server that is gone is not written to: say what happened to it
        // rather than that a pipe broke.
        self.alive()
            .with_context(|| format!("sending `{method}` to MCP server"))?;
        let id = self.next_id;
        self.next_id += 1;

        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(e) = write_line(&self.writer, &msg) {
            // The server may be going, and the reader about to learn how:
            // that is the thing to report, if it is so.
            let patience = Instant::now() + 2 * EXIT_WAIT;
            while self.inbox.how_ended().is_none() {
                let wait = patience.saturating_duration_since(Instant::now());
                if self.answers.recv_timeout(wait).is_err() {
                    break;
                }
            }
            self.alive()
                .and(Err(e))
                .with_context(|| format!("writing `{method}` request to MCP server"))?;
        }

        let deadline = Instant::now() + limit;
        loop {
            let wait = deadline.saturating_duration_since(Instant::now());
            let v = match self.answers.recv_timeout(wait) {
                Ok(v) => v,
                Err(RecvTimeoutError::Timeout) => {
                    // Tell the server to stop working on it; whatever it
                    // still sends for this id is skipped by later requests.
                    let cancel = json!({ "requestId": id, "reason": "timed out" });
                    let _ = self.notify("notifications/cancelled", cancel);
                    bail!(
                        "MCP server did not answer `{method}` within {}s",
                        limit.as_secs()
                    );
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let gone = match self.alive() {
                        Err(gone) => gone,
                        Ok(()) => anyhow!("MCP server process closed its stdout"),
                    };
                    let reading = format!("reading response to `{method}` from MCP server");
                    return Err(gone.context(reading));
                }
            };
            // Anything else is the answer to a request that was given up on.
            if v.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = v.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                bail!("MCP server returned an error for `{method}`: {msg} ({err})");
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Send a JSON-RPC notification (no response expected).
    pub(crate) fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        write_line(&self.writer, &msg)
            .with_context(|| format!("writing `{method}` notification to MCP server"))
    }

    /// An error saying how the server went, if it did.
    fn alive(&self) -> Result<()> {
        match self.inbox.how_ended() {
            Some(how) => bail!("MCP server process closed its stdout ({how})"),
            None => Ok(()),
        }
    }
}

impl JsonRpc for Conn {
    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        // Fully-qualified so this calls the inherent method above, not
        // itself (see the trait's doc comment for why both exist).
        Conn::request(self, method, params)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        Conn::notify(self, method, params)
    }

    fn request_within(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        Conn::request_within(self, method, params, limit)
    }

    fn inbox(&self) -> Option<Arc<Inbox>> {
        Some(self.inbox.clone())
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // What happens to the server from here on is our doing.
        self.inbox.close();
        // Best-effort cleanup: don't leave the child running once every tool
        // referencing this connection has been dropped.
        if let Some(child) = lock(&self.child).as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::pipe;

    /// A connection to an in-process "server": a thread that reads request
    /// lines and answers each through `answer`, which may sleep (a slow
    /// server) or return `None` (one that never answers).
    fn fake(timeout: Duration, answer: impl Fn(&Value) -> Option<Value> + Send + 'static) -> Conn {
        let (server_in, client_out) = pipe().unwrap();
        let (client_in, mut server_out) = pipe().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(server_in).lines() {
                let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if let Some(result) = answer(&req) {
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    if writeln!(server_out, "{resp}").is_err() {
                        break;
                    }
                }
            }
        });
        Conn::new(None, client_out, client_in, timeout)
    }

    #[test]
    fn a_request_that_is_not_answered_times_out() {
        let mut conn = fake(Duration::from_millis(100), |_| None);
        let started = Instant::now();
        let err = conn.request("initialize", json!({})).unwrap_err();
        assert!(
            err.to_string()
                .contains("did not answer `initialize` within")
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_connection_survives_a_timed_out_call() {
        // `slow` answers after the timeout; the late answer must not be
        // taken for the next request's.
        let mut conn = fake(Duration::from_millis(150), |req| {
            match req["method"].as_str()? {
                "slow" => {
                    thread::sleep(Duration::from_millis(400));
                    Some(json!("late"))
                }
                "fast" => Some(json!("on time")),
                // `notifications/cancelled`, sent when `slow` timed out.
                _ => None,
            }
        });
        assert!(conn.request("slow", json!({})).is_err());
        conn.set_timeout(Duration::from_secs(5));
        assert_eq!(conn.request("fast", json!({})).unwrap(), "on time");
    }

    #[test]
    fn the_servers_own_requests_are_answered_and_not_taken_for_the_answer() {
        let (server_in, client_out) = pipe().unwrap();
        let (client_in, mut server_out) = pipe().unwrap();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let mut lines = BufReader::new(server_in).lines();
            let mut next =
                move || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
            let req = next();
            // A ping numbered like the request it interrupts, then a batch:
            // a request atelier does not serve, and a notification.
            let ping = json!({ "jsonrpc": "2.0", "id": req["id"], "method": "ping" });
            writeln!(server_out, "{ping}").unwrap();
            let batch = json!([
                { "jsonrpc": "2.0", "id": "s2", "method": "sampling/createMessage", "params": {} },
                { "jsonrpc": "2.0", "method": "notifications/tools/list_changed" },
            ]);
            writeln!(server_out, "{batch}").unwrap();
            let replies = (next(), next());
            // The answer, itself in a batch.
            let answer = json!([{ "jsonrpc": "2.0", "id": req["id"], "result": "done" }]);
            writeln!(server_out, "{answer}").unwrap();
            tx.send(replies).unwrap();
        });
        let mut conn = Conn::new(None, client_out, client_in, Duration::from_secs(5));
        assert_eq!(conn.request("tools/call", json!({})).unwrap(), "done");
        let (pong, refused) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(pong, json!({ "jsonrpc": "2.0", "id": 0, "result": {} }));
        assert_eq!(refused["id"], "s2");
        assert_eq!(refused["error"]["code"], -32601);
    }

    #[test]
    fn a_closed_output_is_reported_as_the_server_exiting() {
        let (_server_in, client_out) = pipe().unwrap();
        let (client_in, server_out) = pipe().unwrap();
        drop(server_out);
        let mut conn = Conn::new(None, client_out, client_in, Duration::from_secs(5));
        let err = conn.request("initialize", json!({})).unwrap_err();
        assert!(format!("{err:#}").contains("closed its stdout"));
    }

    /// The two ends of an in-process "server" the test plays itself: what
    /// atelier writes comes out of `said`, and `say` writes to atelier.
    struct Played {
        said: std::io::Lines<BufReader<std::io::PipeReader>>,
        say: std::io::PipeWriter,
    }

    impl Played {
        fn say(&mut self, msg: Value) {
            writeln!(self.say, "{msg}").unwrap();
        }

        fn said(&mut self) -> Value {
            serde_json::from_str(&self.said.next().unwrap().unwrap()).unwrap()
        }
    }

    fn played() -> (Conn, Played) {
        let (server_in, client_out) = pipe().unwrap();
        let (client_in, server_out) = pipe().unwrap();
        let conn = Conn::new(None, client_out, client_in, Duration::from_secs(5));
        let played = Played {
            said: BufReader::new(server_in).lines(),
            say: server_out,
        };
        (conn, played)
    }

    #[test]
    fn a_ping_is_answered_with_no_request_of_ours_waiting() {
        let (conn, mut server) = played();
        server.say(json!({ "jsonrpc": "2.0", "id": "p1", "method": "ping" }));
        // No request is made: the answer is the reader's doing.
        let pong = server.said();
        assert_eq!(pong, json!({ "jsonrpc": "2.0", "id": "p1", "result": {} }));
        drop(conn);
    }

    #[test]
    fn notifications_are_taken_in_with_no_request_of_ours_waiting() {
        let (conn, mut server) = played();
        server.say(json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }));
        server.say(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
        // Lines are dealt with in order: once the ping is answered, the
        // notification before it has been.
        server.said();
        assert!(conn.inbox.wait_stale(), "the list is marked");
    }

    #[test]
    fn an_answer_is_still_matched_to_its_request_among_the_servers_own_messages() {
        let (mut conn, mut server) = played();
        let asked = thread::spawn(move || {
            let req = server.said();
            // The answer to a request long given up on, a notification, and
            // then the answer.
            server.say(json!({ "jsonrpc": "2.0", "id": 99, "result": "stale" }));
            server.say(json!({ "jsonrpc": "2.0", "method": "notifications/progress" }));
            server.say(json!({ "jsonrpc": "2.0", "id": req["id"], "result": "mine" }));
            server
        });
        assert_eq!(conn.request("tools/call", json!({})).unwrap(), "mine");
        drop(asked.join().unwrap());
    }

    #[test]
    fn a_server_that_exits_is_noticed_at_once_and_every_request_then_says_so() {
        use std::process::{Command, Stdio};
        // Exits as soon as it is spoken to.
        let mut child = Command::new("sh")
            .args(["-c", "read line; exit 3"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut conn = Conn::new(Some(child), stdin, stdout, Duration::from_secs(30));
        let started = Instant::now();
        let err = conn.request("tools/call", json!({})).unwrap_err();
        let said = format!("{err:#}");
        assert!(
            said.contains("closed its stdout (exit status: 3)"),
            "{said}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the request did not wait out its timeout"
        );
        // Later requests are not written at all, and say the same.
        let again = format!("{:#}", conn.request("tools/list", json!({})).unwrap_err());
        assert!(again.contains("exit status: 3"), "{again}");
        // The session is told once.
        assert!(!conn.inbox.wait_stale(), "the connection is over");
        let look = (conn.inbox.take_ended(), conn.inbox.take_ended());
        assert_eq!(look, (Some("exit status: 3".to_string()), None));
    }

    #[test]
    fn a_connection_that_is_dropped_does_not_report_its_server_as_gone() {
        use std::process::{Command, Stdio};
        let mut child = Command::new("sh")
            .args(["-c", "while read line; do :; done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let conn = Conn::new(Some(child), stdin, stdout, Duration::from_secs(30));
        let inbox = conn.inbox.clone();
        drop(conn);
        // The child was killed and reaped by the drop; its output closing
        // is no news.
        assert!(!inbox.wait_stale());
        assert_eq!(inbox.take_ended(), None);
    }
}
