//! MCP "Streamable HTTP" transport.
//!
//! Written against the `2025-03-26` revision of the protocol, the one asked
//! for in `initialize`, with the later revisions' additions to the transport
//! where they cost a server of that revision nothing (see below).
//!
//! # Sending
//!
//! Each JSON-RPC message is one HTTP POST (via [`rsurl`]) to the server's
//! endpoint URL, with `Content-Type: application/json` and
//! `Accept: application/json, text/event-stream`. A request is answered
//! with either:
//!
//! - `Content-Type: application/json` — the response, or a batch (an array)
//!   holding it;
//! - `Content-Type: text/event-stream` — an SSE stream, read as it arrives
//!   until the response does. What the server sends before it — a `ping`, a
//!   notification, alone or in a batch — is dealt with on the way
//!   ([`jsonrpc::reply_to`]), so a server that waits for the answer to its
//!   `ping` before it answers ours is not kept waiting.
//!
//! atelier never sends a batch (see `jsonrpc.rs`).
//!
//! # The session
//!
//! The `initialize` response may carry an `Mcp-Session-Id`; it is then sent
//! with every later request, along with the revision the server answered
//! `initialize` with as `MCP-Protocol-Version` (which revisions from
//! `2025-06-18` on require, and an earlier server ignores).
//!
//! A `404` to a request carrying the session id means the server ended the
//! session. [`HttpConn`] then starts another — `initialize` without a
//! session id, with the parameters of the first, and
//! `notifications/initialized` — and sends the request again, once. The
//! server's lists are then read again like after a `list_changed`
//! (`live.rs`): a server that lost the session may be back offering
//! something else.
//!
//! Dropping the connection (the last tool of the server is gone: the
//! session ended, or `/mcp remove`) ends the session with an HTTP `DELETE`
//! where the server gave an id, waiting [`GOODBYE_TIMEOUT`] at most for it.
//!
//! # Listening
//!
//! Once the handshake is done a thread opens the server's stream of its own
//! messages with a `GET` (`Link::listen`) and handles what arrives on it
//! like the above. A server that answers `405` — or anything else that is
//! not a stream nor a passing failure — offers none, and is used without.
//! When the stream ends it is reopened: after the time the server's last
//! `retry:` named, one second if it named none, and longer each time in a
//! row that a stream could not be opened or brought nothing, up to a
//! minute. The thread ends with the connection; no request waits on it.
//!
//! # Resuming
//!
//! The `id:` of the last SSE event of each stream is remembered, and sent
//! as `Last-Event-ID` when that stream is reopened: the `GET` stream above,
//! and the stream answering a POST when it ends before the response has
//! arrived. That one is taken up with a `GET` carrying the id, as the
//! protocol says, again and again (a server may close the connection on
//! purpose to be polled) until the response arrives or the request's time
//! is up. A response stream that ends having given no event id cannot be
//! resumed, and fails the request.
//!
//! # Authorization
//!
//! A connection given a token store ([`HttpServer::tokens`]) sends the
//! server's stored OAuth access token as `Authorization: Bearer`, refreshed
//! first if it has expired (see `oauth.rs`). A `401` is answered with one
//! refresh and one retry — the server may have revoked the token early —
//! and, failing that, with [`LoginRequired`]: connecting never opens a
//! browser. A server whose configured `headers` already carry an
//! `Authorization` is left to them.
//!
//! That goes for every exchange, the `GET` of a stream included: a stream
//! that is refused when it is opened or reopened — the token it was opened
//! with has since been revoked or has run out — is opened again with the
//! renewed token. The listening thread and a request refused at the same
//! moment renew the token once between them (`oauth.rs`). When the token
//! cannot be renewed the thread stops asking for the stream: the next
//! request fails with [`LoginRequired`], and `/mcp login` connects the
//! server anew, stream and all.
//!
//! # Timeouts
//!
//! Every request is given the connection's current timeout (the server's
//! startup timeout during the handshake, its tool timeout afterwards) from
//! start to end, resumptions included. The exchange runs on a thread of its
//! own and the caller waits on a channel for that long (`HttpConn::within`):
//! the bound then holds whatever the HTTP client is blocked in — connecting,
//! a response that never starts, one that trickles. A request given up on
//! has its connection shut and, unless it was `initialize`, is followed by
//! `notifications/cancelled`. Nothing needs resetting afterwards: each
//! message is its own HTTP exchange, and a connection that was shut is not
//! one the next exchange can be given, so the next call starts clean.
//!
//! # Connections
//!
//! Exchanges go over HTTP/1.1 and share connections: [`rsurl`] (0.1.24 and
//! later) takes one from its keep-alive pool for the server's address and
//! puts it back when the response has been read to the end the server gave
//! it — its `Content-Length`, its last chunk — so a server reached over TLS
//! costs a handshake when it is first used, not at every call. One that has
//! sat unused for about two minutes is closed instead of used again, and
//! one the server turns out to have closed meanwhile is replaced, the
//! request being sent again only if nothing of a response had arrived.
//!
//! What that asks of this module is to read each response to its end:
//!
//! - a JSON body is read whole anyway;
//! - a body that is not wanted — the answer to a notification, a refusal —
//!   is read if the server said how long it is and that is short
//!   ([`spare`]);
//! - a stream that has given the response it was read for is read on
//!   ([`Link::finish`]) until the server ends it, as it should then, for
//!   [`LINGER`] at most and after the response has been handed over, so
//!   the caller does not wait for it. What else it brings is dealt with
//!   like the rest of the stream.
//!
//! A response left unfinished — a stream the server keeps open, a request
//! given up on — has its connection closed, as does one whose end is the
//! connection's (`Connection: close`, no length). The `GET` stream holds a
//! connection for as long as it lasts.
//!
//! HTTP/2 is not asked for, although `rsurl` could put the `GET` stream and
//! the POSTs on one connection: it keeps such a connection for as long as
//! the server does, without a limit on idle time or a check that it is
//! still alive, and re-sends only requests that are safe to repeat when a
//! kept connection fails. One that died unnoticed — the network changed —
//! would fail every call until the system gave up on it, minutes later.
//!
//! # What is not covered
//!
//! - Serving the server's requests other than `ping`: sampling, elicitation
//!   and roots are refused, and their capabilities not declared.
//! - Progress: `notifications/progress` is read and dropped (`live.rs` says
//!   what is done with the other notifications).
//! - HTTP/2 (see above).

use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use super::jsonrpc::{self, JsonRpc};
use super::live::Inbox;
use super::oauth::{self, LoginRequired, TokenStore};
use super::{Connection, ServerOptions};

/// The protocol revision asked for in `initialize`: the one that introduced
/// Streamable HTTP. A server speaking only the older `2024-11-05` still
/// accepts this value and negotiates down itself per the spec.
const PROTOCOL_VERSION: &str = "2025-03-26";

/// The longest dropping a connection waits for the server to take the
/// `DELETE` that ends its session.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a message that is not a request of ours may take to send: the
/// answer to a server's `ping`, a cancellation.
const ASIDE_TIMEOUT: Duration = Duration::from_secs(10);

/// Silence on the `GET` stream after which it is taken for dead and
/// reopened. A stream may well have nothing to say for longer; a connection
/// that died without a word would otherwise never be noticed.
const LISTEN_IDLE: Duration = Duration::from_secs(300);

/// The wait before reopening the `GET` stream when the server named none.
const DEFAULT_RETRY: Duration = Duration::from_secs(1);

/// The longest wait between two attempts at a stream that keeps failing.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Failed attempts in a row after which a server that never opened a `GET`
/// stream is taken to have none. One that did is retried without end: the
/// network coming back should bring the stream back.
const LISTEN_ATTEMPTS: u32 = 5;

/// The most bytes of one SSE line or one JSON body that are read.
const MAX_MESSAGE_BYTES: u64 = 64 << 20;

/// How long a stream that has given its response is still read for the
/// server to end it, which is what leaves its connection to the next
/// request (see the module docs).
const LINGER: Duration = Duration::from_secs(1);

/// The longest body nobody wants that is still read, for the same reason.
const SPARE_BYTES: u64 = 64 << 10;

/// A stream being read event by event.
type Events = BufReader<rsurl::BodyReader>;

/// Configuration for one Streamable-HTTP MCP server.
pub struct HttpServer {
    /// Logical server name, used for the `mcp__<server>__<tool>` prefix.
    pub name: String,
    /// The server's MCP endpoint URL.
    pub url: String,
    /// Extra headers to send on every request (e.g. `Authorization`).
    pub headers: Vec<(String, String)>,
    /// Tool filters and timeouts.
    pub options: ServerOptions,
    /// A client id registered with the server's authorization server, for
    /// `/mcp login`; without one atelier registers itself.
    pub client_id: Option<String>,
    /// Where OAuth tokens for servers are kept; `None` sends none.
    pub tokens: Option<TokenStore>,
}

impl HttpServer {
    /// Whether the user configured the `Authorization` header themselves.
    fn has_own_authorization(&self) -> bool {
        let is_auth = |(name, _): &(String, String)| name.eq_ignore_ascii_case("authorization");
        self.headers.iter().any(is_auth)
    }
}

/// Connect to an MCP server over Streamable HTTP and return its tools and
/// instructions.
///
/// Performs the `initialize` / `notifications/initialized` handshake against
/// `server.url`, then calls `tools/list` and wraps each advertised tool as a
/// [`Tool`]. The connection (and any session id the server assigned) is
/// shared across every returned tool; calls are serialized through it. It
/// lasts as long as any of them does, and with it the thread listening for
/// the server's own messages (see the module docs).
pub fn connect_http(server: &HttpServer) -> Result<Connection> {
    let options = &server.options;
    let auth = server.tokens.clone();
    let mut conn = HttpConn::new(
        server.url.clone(),
        server.headers.clone(),
        options.startup_timeout,
        auth.filter(|_| !server.has_own_authorization()),
    );

    let found = super::discover(&mut conn, &server.name, PROTOCOL_VERSION)?;
    conn.timeout = options.tool_timeout;
    Ok(super::assemble(
        Arc::new(Mutex::new(conn)),
        &server.name,
        options,
        found,
    ))
}

/// A JSON-RPC connection to an MCP server over Streamable HTTP (see the
/// module docs): the caller's side of it, used by one request at a time.
pub(crate) struct HttpConn {
    link: Arc<Link>,
    next_id: u64,
    /// How long one request may take, start to end.
    timeout: Duration,
    /// The parameters of the `initialize` that opened the session, to open
    /// another with when the server ends this one.
    hello: Option<Value>,
    /// Ends the thread reading the server's `GET` stream.
    listener: Option<Arc<Stop>>,
}

impl HttpConn {
    pub(crate) fn new(
        url: String,
        headers: Vec<(String, String)>,
        timeout: Duration,
        auth: Option<TokenStore>,
    ) -> Self {
        Self {
            link: Arc::new(Link {
                url,
                headers,
                auth,
                session: Mutex::default(),
                inbox: Arc::default(),
            }),
            next_id: 0,
            timeout,
            hello: None,
            listener: None,
        }
    }

    /// POST `msg` on a thread of its own and wait for the outcome — for a
    /// request, the response whose id is `want` — giving up once the
    /// connection's timeout has passed (see the module docs).
    fn within(&self, msg: Value, want: Option<Value>) -> Result<Option<Value>> {
        // What to tell the server if the request is given up on; the one
        // request that must not be cancelled is `initialize`.
        let cancel = want.as_ref().filter(|_| msg["method"] != "initialize");
        let cancel = cancel.map(|id| {
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": id, "reason": "timed out" },
            })
        });
        let stop = Arc::new(Stop::default());
        let (tx, rx) = channel();
        let (link, theirs, patience) = (self.link.clone(), stop.clone(), self.timeout);
        thread::spawn(move || {
            let (outcome, rest) = match link.post(&msg, want.as_ref(), patience, &theirs) {
                Ok((answer, rest)) => (Ok(answer), rest),
                Err(e) => (Err(e), None),
            };
            // Nobody is listening any more if the caller gave up.
            let _ = tx.send(outcome);
            // The caller has its answer: what the stream it came on still
            // has to say is this thread's to read.
            if let Some(rest) = rest {
                link.finish(rest, &theirs);
            }
        });
        match rx.recv_timeout(self.timeout) {
            Ok(outcome) => outcome,
            Err(_) => {
                stop.stop();
                if let Some(cancel) = cancel {
                    // Not waited for: the server may be past hearing it.
                    let link = self.link.clone();
                    thread::spawn(move || {
                        let _ = link.post(&cancel, None, ASIDE_TIMEOUT, &Stop::default());
                    });
                }
                bail!(
                    "no answer from the MCP HTTP server within {}s",
                    self.timeout.as_secs_f32()
                )
            }
        }
    }

    /// One request and its answer, in the session as it stands.
    fn call(&mut self, method: &str, params: &Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;

        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let v = self
            .within(msg, Some(json!(id)))
            .with_context(|| format!("sending `{method}` to MCP HTTP server"))?
            .unwrap_or(Value::Null);

        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            bail!("MCP server returned an error for `{method}`: {msg} ({err})");
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }

    /// `initialize`, in a session of its own: whatever session there was is
    /// forgotten first, and the revision the server answers with is kept
    /// for the requests that follow.
    fn open_session(&mut self, params: Value) -> Result<Value> {
        self.forget_session();
        let result = self.call("initialize", &params)?;
        let version = result.get("protocolVersion").and_then(Value::as_str);
        self.link.session().version = version.map(str::to_string);
        self.hello = Some(params);
        Ok(result)
    }

    /// Stop listening to the session and send nothing more in its name.
    fn forget_session(&mut self) {
        if let Some(listener) = self.listener.take() {
            listener.stop();
        }
        *self.link.session() = Session::default();
    }

    /// Open the server's stream of its own messages on a thread, in place
    /// of the one reading it so far.
    fn listen(&mut self) {
        let stop = Arc::new(Stop::default());
        if let Some(old) = self.listener.replace(stop.clone()) {
            old.stop();
        }
        let link = self.link.clone();
        thread::spawn(move || link.listen(&stop));
    }
}

impl JsonRpc for HttpConn {
    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        if method == "initialize" {
            return self.open_session(params);
        }
        match self.call(method, &params) {
            Err(e) if e.downcast_ref::<SessionGone>().is_some() => {
                // The server ended the session: start another and ask
                // again, once.
                let Some(hello) = self.hello.clone() else {
                    return Err(e);
                };
                let reopen = |conn: &mut Self| -> Result<()> {
                    conn.open_session(hello)?;
                    conn.notify("notifications/initialized", json!({}))
                };
                reopen(self).with_context(|| {
                    format!("starting a new session after the MCP HTTP server ended the one `{method}` was sent in")
                })?;
                // A server that lost the session may have come back
                // offering something else: have its lists read again.
                self.link.inbox.mark_all();
                self.call(method, &params)
            }
            outcome => outcome,
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        // Notifications get no matching response; a compliant server answers
        // with an empty `202 Accepted` body. A non-compliant server that
        // echoes something back is fine too — it is not read.
        self.within(msg, None)
            .with_context(|| format!("sending `{method}` notification to MCP HTTP server"))?;
        if method == "notifications/initialized" {
            // The handshake is done: the server may now speak first.
            self.listen();
        }
        Ok(())
    }

    fn request_within(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let usual = std::mem::replace(&mut self.timeout, limit);
        let outcome = self.request(method, params);
        self.timeout = usual;
        outcome
    }

    fn inbox(&self) -> Option<Arc<Inbox>> {
        Some(self.link.inbox.clone())
    }
}

impl Drop for HttpConn {
    fn drop(&mut self) {
        self.link.inbox.close();
        if let Some(listener) = self.listener.take() {
            listener.stop();
        }
        if self.link.session().id.is_none() {
            return;
        }
        // The server gave the session a name: tell it the session is over.
        // It may refuse (`405`), or be gone; neither matters here.
        let stop = Arc::new(Stop::default());
        let (tx, rx) = channel();
        let (link, theirs) = (self.link.clone(), stop.clone());
        thread::spawn(move || {
            let delete = Outgoing {
                method: "DELETE",
                body: None,
                last_event_id: None,
                patience: GOODBYE_TIMEOUT,
            };
            if let Ok(resp) = link.open(&delete, &theirs) {
                spare(resp);
            }
            let _ = tx.send(());
        });
        if rx.recv_timeout(GOODBYE_TIMEOUT).is_err() {
            stop.stop();
        }
    }
}

/// What the server knows the connection by, once `initialize` is answered.
#[derive(Default, Clone)]
struct Session {
    /// The `Mcp-Session-Id` it assigned, if it assigned one.
    id: Option<String>,
    /// The protocol revision it answered with.
    version: Option<String>,
}

/// The server said `404` to a request carrying the session id: the session
/// is gone, by the server's doing.
#[derive(Debug)]
struct SessionGone;

impl std::fmt::Display for SessionGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the MCP HTTP server no longer knows this session (HTTP 404)")
    }
}

impl std::error::Error for SessionGone {}

/// How a thread is told that what it is doing is no longer wanted — a
/// request that timed out, the stream of a connection that was dropped:
/// the socket it reads is shut, and the wait it is in ends.
#[derive(Default)]
struct Stop {
    stopped: Mutex<bool>,
    wake: Condvar,
    cancel: rsurl::CancelToken,
}

impl Stop {
    fn stop(&self) {
        *self.flag() = true;
        self.wake.notify_all();
        self.cancel.cancel();
    }

    fn flag(&self) -> MutexGuard<'_, bool> {
        self.stopped.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait for `time`; `false` if stopped before or meanwhile.
    fn pause(&self, time: Duration) -> bool {
        let wait = self.wake.wait_timeout_while(self.flag(), time, |s| !*s);
        !*wait.unwrap_or_else(|e| e.into_inner()).0
    }
}

/// One HTTP exchange to make.
struct Outgoing<'a> {
    /// `POST`, `GET` or `DELETE`.
    method: &'a str,
    /// The JSON-RPC message of a `POST`.
    body: Option<&'a [u8]>,
    /// Where to take a stream up again.
    last_event_id: Option<&'a str>,
    /// How long connecting, and any silence afterwards, may last.
    patience: Duration,
}

/// Where a stream stands, for reopening it.
#[derive(Default)]
struct Cursor {
    /// The id of the last event that had one.
    id: Option<String>,
    /// The server's last `retry:`.
    retry: Option<Duration>,
    /// How many events arrived, on all the stream's connections.
    events: u64,
}

/// The wait before reopening a stream: what the server asked for with
/// `retry:`, else `default`, and at least a time that doubles with each of
/// the `idle` attempts in a row that brought nothing.
fn delay(retry: Option<Duration>, default: Duration, idle: u32) -> Duration {
    let backoff = match idle {
        0 => Duration::ZERO,
        n => DEFAULT_RETRY
            .saturating_mul(1 << (n - 1).min(16))
            .min(MAX_BACKOFF),
    };
    retry.unwrap_or(default).max(backoff)
}

/// What a connection's threads share: where the server is, how to be let
/// in, and the session. Every method is one or more whole HTTP exchanges,
/// and none of them waits on another thread.
struct Link {
    url: String,
    headers: Vec<(String, String)>,
    /// Where this server's OAuth token is looked up before each request.
    auth: Option<TokenStore>,
    session: Mutex<Session>,
    /// What the server sent on its own initiative (see `live.rs`).
    inbox: Arc<Inbox>,
}

impl Link {
    fn session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make the exchange `out` up to the response's head, with the access
    /// token if there is one — refreshed once, and the exchange made again,
    /// if the server refuses it.
    fn open(&self, out: &Outgoing<'_>, stop: &Stop) -> Result<rsurl::BodyReader> {
        let token = match &self.auth {
            Some(store) => oauth::bearer(store, &self.url)?,
            None => None,
        };
        let mut resp = self.send(out, token.as_deref(), stop)?;
        if resp.status() == 401
            && let Some(store) = &self.auth
        {
            // A token the server no longer takes although it has not
            // expired by our reckoning: one refresh, one more try.
            if let Some(refused) = &token
                && let Some(fresh) = oauth::refresh(store, &self.url, refused)?
            {
                spare(resp);
                resp = self.send(out, Some(&fresh), stop)?;
            }
            if resp.status() == 401 {
                return Err(anyhow!(LoginRequired));
            }
        }
        Ok(resp)
    }

    /// One exchange: the configured headers, the session's once there is
    /// one, and `bearer` as the access token if there is one. The response
    /// is read by the caller, as it arrives.
    fn send(
        &self,
        out: &Outgoing<'_>,
        bearer: Option<&str>,
        stop: &Stop,
    ) -> Result<rsurl::BodyReader> {
        let mut req = rsurl::Request::new(out.method, &self.url)
            .context("building HTTP request")?
            .connect_timeout(out.patience)
            .read_timeout(Some(out.patience))
            .cancel_token(stop.cancel.clone())
            // On a connection kept from one exchange to the next (see the
            // module docs for why not HTTP/2).
            .http11_only()
            // The body is read as it comes off the wire, undecoded.
            .header("accept-encoding", "identity");
        req = match out.body {
            Some(body) => req
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(body),
            None => req.header("accept", "text/event-stream"),
        };
        for (name, value) in &self.headers {
            req = req.header(name, value);
        }
        if let Some(token) = bearer {
            req = req.header("authorization", &format!("Bearer {token}"));
        }
        let session = self.session().clone();
        if let Some(id) = &session.id {
            req = req.header("mcp-session-id", id);
        }
        if let Some(version) = &session.version {
            req = req.header("mcp-protocol-version", version);
        }
        if let Some(id) = out.last_event_id {
            req = req.header("last-event-id", id);
        }
        req.send_reader()
            .context("sending request to MCP HTTP server")
    }

    /// POST `msg`. For a request — `want` is its id — the response to it is
    /// returned, wherever the server put it: the body, a stream, or a
    /// stream taken up again after it broke. With a response that came on a
    /// stream comes the stream, for [`Self::finish`].
    fn post(
        &self,
        msg: &Value,
        want: Option<&Value>,
        patience: Duration,
        stop: &Stop,
    ) -> Result<(Option<Value>, Option<Events>)> {
        let body = serde_json::to_vec(msg).context("encoding JSON-RPC message")?;
        let in_session = self.session().id.is_some();
        let post = Outgoing {
            method: "POST",
            body: Some(&body),
            last_event_id: None,
            patience,
        };
        let mut resp = self.open(&post, stop)?;
        let status = resp.status();
        if status == 404 && in_session {
            spare(resp);
            return Err(anyhow!(SessionGone));
        }
        if !(200..300).contains(&status) {
            let said = read_all(&mut resp).unwrap_or_default();
            bail!(
                "MCP HTTP server returned HTTP {status}: {}",
                String::from_utf8_lossy(&said)
            );
        }
        if msg["method"] == "initialize"
            && let Some(id) = resp.header("mcp-session-id")
        {
            self.session().id = Some(id.to_string());
        }
        let Some(want) = want else {
            // Not read for what it says: a compliant server says nothing.
            spare(resp);
            return Ok((None, None));
        };

        if is_event_stream(&resp) {
            let mut cursor = Cursor::default();
            let mut events = BufReader::new(resp);
            let (answer, rest) = match self.read_stream(&mut events, Some(want), &mut cursor, stop)
            {
                Some(answer) => (answer, events),
                None => {
                    // The stream is over: its connection is not kept while
                    // another is asked for the rest.
                    drop(events);
                    self.resume(want, cursor, patience, stop)?
                }
            };
            return Ok((Some(answer), Some(rest)));
        }
        // Anything else is taken for JSON — most servers that don't stream
        // just answer `application/json`, but a missing or odd content type
        // is no reason to fail if the body still parses.
        let said = read_all(&mut resp).context("reading the response body")?;
        let payload: Value =
            serde_json::from_slice(&said).context("parsing JSON-RPC response body")?;
        match payload {
            Value::Array(_) => match self.incoming(&payload, Some(want), stop) {
                Some(answer) => Ok((Some(answer), None)),
                None => bail!("no JSON-RPC response with id {want} in the server's batch"),
            },
            single => Ok((Some(single), None)),
        }
    }

    /// Read `rest`, a stream that has given the response it was read for,
    /// until the server ends it — it should, there — and deal with what
    /// else it brings: a connection whose response was read to its end is
    /// kept for the next request (see the module docs). A server that
    /// leaves the stream open has it closed after [`LINGER`].
    fn finish(&self, mut rest: Events, stop: &Arc<Stop>) {
        let ended = Arc::new(Stop::default());
        let (wait, theirs) = (ended.clone(), stop.clone());
        // Reading cannot be given a time of its own, so the time is kept
        // here, and the stream is shut when it is up.
        thread::spawn(move || {
            if wait.pause(LINGER) {
                theirs.stop();
            }
        });
        self.read_stream(&mut rest, None, &mut Cursor::default(), stop);
        ended.stop();
    }

    /// Read the SSE stream `lines` until the response whose id is `want`
    /// arrives, which is returned, or until the stream ends — by its end, by
    /// an error, or by `stop` — which is `None`. Everything else that
    /// arrives is dealt with ([`Self::incoming`]), and `cursor` kept up to
    /// date for whoever reopens the stream.
    fn read_stream(
        &self,
        lines: &mut impl BufRead,
        want: Option<&Value>,
        cursor: &mut Cursor,
        stop: &Stop,
    ) -> Option<Value> {
        let mut parser = SseParser::default();
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = lines
                .by_ref()
                .take(MAX_MESSAGE_BYTES)
                .read_until(b'\n', &mut line);
            // An unfinished line is the end too: of the stream, or of what
            // we are prepared to read of it.
            if read.is_err() || line.last() != Some(&b'\n') {
                return None;
            }
            let text = String::from_utf8_lossy(&line);
            let Some(event) = parser.line(text.trim_end_matches(['\n', '\r'])) else {
                continue;
            };
            cursor.events += 1;
            if let Some(id) = event.id {
                // An empty id resets it, as in a browser.
                cursor.id = Some(id).filter(|id| !id.is_empty());
            }
            if event.retry.is_some() {
                cursor.retry = event.retry;
            }
            // No data: an event sent for its id or its `retry:` alone.
            let Ok(payload) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            if let Some(answer) = self.incoming(&payload, want, stop) {
                return Some(answer);
            }
        }
    }

    /// Deal with what one SSE event or one JSON body carried: a message, or
    /// a batch of them. The response whose id is `want` is returned. What
    /// the server sent on its own initiative is answered where an answer is
    /// due (see `jsonrpc.rs`); responses nobody waits for are dropped.
    fn incoming(&self, payload: &Value, want: Option<&Value>, stop: &Stop) -> Option<Value> {
        let mut answer = None;
        for msg in jsonrpc::messages(payload) {
            if jsonrpc::is_from_server(msg) {
                if let Some(reply) = jsonrpc::reply_to(msg) {
                    // Sent before reading on: the server may be waiting.
                    let _ = self.post(&reply, None, ASIDE_TIMEOUT, stop);
                }
                self.inbox.note(msg);
            } else if answer.is_none() && want.is_some() && msg.get("id") == want {
                answer = Some(msg.clone());
            }
        }
        answer
    }

    /// Take up the stream that was answering a POST and ended before the
    /// response whose id is `want`: `GET` with the last event id, as often
    /// as it takes (see the module docs). Ends with the response and the
    /// stream that brought it, with a server that will not resume the
    /// stream, or with `stop`.
    fn resume(
        &self,
        want: &Value,
        mut cursor: Cursor,
        patience: Duration,
        stop: &Stop,
    ) -> Result<(Value, Events)> {
        let ended = format!("the response stream ended before the response with id {want}");
        // Attempts in a row that brought no event.
        let mut idle = 0;
        loop {
            let Some(last) = cursor.id.clone() else {
                bail!("{ended}, and without an event id to resume it from");
            };
            if !stop.pause(delay(cursor.retry, Duration::ZERO, idle)) {
                bail!("{ended}, and resuming it was given up on");
            }
            let before = cursor.events;
            let get = Outgoing {
                method: "GET",
                body: None,
                last_event_id: Some(&last),
                patience,
            };
            match self.open(&get, stop) {
                Ok(resp) if is_event_stream(&resp) => {
                    let mut events = BufReader::new(resp);
                    let answer = self.read_stream(&mut events, Some(want), &mut cursor, stop);
                    if let Some(answer) = answer {
                        return Ok((answer, events));
                    }
                }
                Ok(resp) => {
                    let status = resp.status();
                    spare(resp);
                    if !is_passing(status) {
                        bail!("{ended}, and the server would not resume it (HTTP {status})");
                    }
                    // Busy: try again while there is time.
                }
                Err(e) if e.downcast_ref::<LoginRequired>().is_some() => return Err(e),
                // Not reached: try again while there is time.
                Err(_) => {}
            }
            idle = if cursor.events > before { 0 } else { idle + 1 };
        }
    }

    /// Read the server's stream of its own messages until `stop`, reopening
    /// it when it ends (see the module docs). Returns at once for a server
    /// that offers none.
    fn listen(&self, stop: &Stop) {
        let mut cursor = Cursor::default();
        let mut opened = false;
        let mut idle = 0;
        loop {
            let before = cursor.events;
            let last = cursor.id.clone();
            let get = Outgoing {
                method: "GET",
                body: None,
                last_event_id: last.as_deref(),
                patience: LISTEN_IDLE,
            };
            match self.open(&get, stop) {
                Ok(resp) if is_event_stream(&resp) => {
                    opened = true;
                    self.read_stream(&mut BufReader::new(resp), None, &mut cursor, stop);
                }
                Ok(resp) => {
                    let status = resp.status();
                    spare(resp);
                    // `405`: the server offers no stream. So does any other
                    // answer that is not one, unless it is a passing failure.
                    if !is_passing(status) {
                        return;
                    }
                }
                Err(e) if e.downcast_ref::<LoginRequired>().is_some() => return,
                Err(_) => {}
            }
            idle = if cursor.events > before { 0 } else { idle + 1 };
            if !opened && idle >= LISTEN_ATTEMPTS {
                return;
            }
            if !stop.pause(delay(cursor.retry, DEFAULT_RETRY, idle)) {
                return;
            }
        }
    }
}

/// Whether the server answered with an SSE stream.
fn is_event_stream(resp: &rsurl::BodyReader) -> bool {
    let content_type = resp.header("content-type").unwrap_or("");
    let content_type = content_type.split(';').next().unwrap_or("").trim();
    (200..300).contains(&resp.status()) && content_type.eq_ignore_ascii_case("text/event-stream")
}

/// Whether `status` is a failure that may be gone at the next attempt.
fn is_passing(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

/// Read the body of a response that is not wanted, if the server said how
/// long it is and that is short: a connection whose response was read to
/// its end is kept for the next request, any other is closed (see the module
/// docs). A body of unknown length is not read — it may have no end.
fn spare(mut resp: rsurl::BodyReader) {
    let length = resp.header("content-length");
    let length = length.and_then(|n| n.trim().parse::<u64>().ok());
    if length.is_some_and(|n| n <= SPARE_BYTES) {
        let _ = std::io::copy(&mut resp, &mut std::io::sink());
    }
}

/// The whole of a body, up to [`MAX_MESSAGE_BYTES`].
fn read_all(body: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut all = Vec::new();
    body.take(MAX_MESSAGE_BYTES).read_to_end(&mut all)?;
    Ok(all)
}

/// One event of an SSE stream.
#[derive(Default, Debug, PartialEq)]
struct SseEvent {
    /// Its `id:`, if it had one (empty for `id:` alone).
    id: Option<String>,
    /// Its `retry:`, if it had one.
    retry: Option<Duration>,
    /// Its `data:` lines, joined by newlines; empty if it had none.
    data: String,
}

/// Puts the lines of an SSE stream together into events, as the HTML
/// standard's "event stream interpretation" does. The `event:` field is
/// not kept: MCP names every event `message`, when it names them at all.
#[derive(Default)]
struct SseParser {
    event: SseEvent,
    /// A field of `event` was set, or a `data:` line seen.
    pending: bool,
    has_data: bool,
}

impl SseParser {
    /// Take one line, without its line ending. The blank line that ends an
    /// event returns it.
    fn line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            self.has_data = false;
            return std::mem::take(&mut self.pending).then(|| std::mem::take(&mut self.event));
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => {
                if std::mem::replace(&mut self.has_data, true) {
                    self.event.data.push('\n');
                }
                self.event.data.push_str(value);
            }
            "id" if !value.contains('\0') => self.event.id = Some(value.to_string()),
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                self.event.retry = value.parse().ok().map(Duration::from_millis);
            }
            // A comment (the field is empty), `event:`, or nothing we know.
            _ => return None,
        }
        self.pending = true;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::testutil::{FakeHttp, HttpReply, HttpRequest, Sse, mcp_reply, tools_only};
    use crate::tools::Tool;
    use std::net::TcpStream;
    use std::sync::mpsc::{Receiver, Sender};
    use std::time::Instant;

    /// The events of an SSE stream given as text.
    fn events(text: &str) -> Vec<SseEvent> {
        let mut parser = SseParser::default();
        text.split('\n')
            .filter_map(|line| parser.line(line.trim_end_matches('\r')))
            .collect()
    }

    #[test]
    fn sse_lines_are_put_together_into_events() {
        let got = events(
            ": a comment\n\
             event: message\n\
             id: 7\n\
             data: {\"a\":\n\
             data:  1}\n\
             \n\
             data:no space\r\n\
             \r\n\
             \n\
             unknown: field\n\
             \n",
        );
        let event = |id: Option<&str>, data: &str| SseEvent {
            id: id.map(str::to_string),
            retry: None,
            data: data.to_string(),
        };
        // Two events: blank lines and unknown fields make none.
        assert_eq!(
            got,
            [event(Some("7"), "{\"a\":\n 1}"), event(None, "no space")]
        );
    }

    #[test]
    fn an_event_may_carry_only_an_id_or_a_retry() {
        // What a server sends first so that the stream can be resumed, and
        // before it closes the connection to be polled.
        let got = events("id: prime\ndata:\n\nretry: 1500\n\nretry: soon\n\nid\n\n");
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].id.as_deref(), Some("prime"));
        assert_eq!(got[0].data, "");
        assert_eq!(got[1].retry, Some(Duration::from_millis(1500)));
        assert_eq!(got[1].id, None);
        // `retry: soon` is not a number of milliseconds: no event at all.
        // A bare `id` resets the id.
        assert_eq!(got[2].id.as_deref(), Some(""));
    }

    #[test]
    fn a_stream_is_reopened_when_the_server_says_and_later_when_it_keeps_failing() {
        let ms = Duration::from_millis;
        // The server's word, or the default when it gave none.
        assert_eq!(delay(Some(ms(50)), DEFAULT_RETRY, 0), ms(50));
        assert_eq!(delay(None, DEFAULT_RETRY, 0), DEFAULT_RETRY);
        assert_eq!(delay(None, Duration::ZERO, 0), Duration::ZERO);
        // Attempts that bring nothing wait longer and longer, to a limit...
        assert_eq!(delay(Some(ms(50)), DEFAULT_RETRY, 1), ms(1_000));
        assert_eq!(delay(None, Duration::ZERO, 3), ms(4_000));
        assert_eq!(delay(None, DEFAULT_RETRY, 40), MAX_BACKOFF);
        // ...but never less than the server asked for.
        assert_eq!(delay(Some(ms(90_000)), DEFAULT_RETRY, 2), ms(90_000));
    }

    /// Every request a fake server received, in arrival order.
    type Log = Arc<Mutex<Vec<HttpRequest>>>;

    /// A fake server that records each request before `handler` answers it.
    fn recording(
        handler: impl Fn(&HttpRequest, &mut TcpStream) + Send + Sync + 'static,
    ) -> (FakeHttp, Log) {
        let log = Log::default();
        let seen = log.clone();
        let fake = FakeHttp::raw(move |request, out| {
            seen.lock().unwrap().push(request.clone());
            handler(request, out);
        });
        (fake, log)
    }

    /// Like [`recording`], for a server that keeps its connections
    /// ([`FakeHttp::keeping`]).
    fn keeping(
        handler: impl Fn(&HttpRequest, &mut TcpStream) + Send + Sync + 'static,
    ) -> (FakeHttp, Log) {
        let log = Log::default();
        let seen = log.clone();
        let fake = FakeHttp::keeping(move |request, out| {
            seen.lock().unwrap().push(request.clone());
            handler(request, out);
        });
        (fake, log)
    }

    /// The connections that brought the tool calls received so far, in the
    /// order the calls came.
    fn calls_came_on(log: &Log) -> Vec<usize> {
        let log = log.lock().unwrap();
        let calls = log.iter().filter(|r| r.message()["method"] == "tools/call");
        calls.map(|r| r.connection).collect()
    }

    /// Connect to `fake` and wait until the `GET` asking for its stream has
    /// arrived: from then on no connection is opened but for a call.
    fn connected(fake: &FakeHttp, log: &Log) -> Vec<Box<dyn Tool>> {
        let tools = connect_http(&server_at(fake)).unwrap().tools;
        eventually("the GET for the server's stream", || {
            !received(log, "GET").is_empty()
        });
        tools
    }

    /// What a server with one tool, `echo`, answers to `request` when it
    /// has nothing special to say: JSON for a request, `202` for anything
    /// else POSTed, `405` for other methods. `initialize` names the session
    /// `session` if one is given.
    fn plainly(request: &HttpRequest, session: Option<&str>) -> HttpReply {
        let mut reply = mcp_reply(request, &tools_only(json!([{ "name": "echo" }])));
        if request.message()["method"] == "initialize"
            && let Some(session) = session
        {
            let header = ("Mcp-Session-Id".to_string(), session.to_string());
            reply.headers.push(header);
        }
        reply
    }

    /// The JSON-RPC response to `request` with `result`.
    fn result_for(request: &HttpRequest, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": request.message()["id"], "result": result })
    }

    /// The result of a tool call saying `text`.
    fn said(text: &str) -> Value {
        json!({ "content": [{ "type": "text", "text": text }] })
    }

    /// The JSON-RPC messages POSTed so far that are responses of ours to
    /// the server's own requests.
    fn replies(log: &Log) -> Vec<Value> {
        let log = log.lock().unwrap();
        let posted = log.iter().filter(|r| r.method == "POST");
        posted
            .map(HttpRequest::message)
            .filter(|msg| msg.get("method").is_none())
            .collect()
    }

    /// The requests of HTTP method `method` received so far.
    fn received(log: &Log, method: &str) -> Vec<HttpRequest> {
        let log = log.lock().unwrap();
        log.iter().filter(|r| r.method == method).cloned().collect()
    }

    /// Wait until `check` holds: what a background thread does has no
    /// moment a test could wait for otherwise.
    fn eventually(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(Instant::now() < deadline, "never happened: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A channel a fake server's handler waits on to keep a stream open:
    /// it ends when the test drops the sender.
    fn held_open() -> (Sender<()>, Arc<Mutex<Receiver<()>>>) {
        let (tx, rx) = channel();
        (tx, Arc::new(Mutex::new(rx)))
    }

    fn hold(open: &Arc<Mutex<Receiver<()>>>) {
        let _ = open.lock().unwrap().recv_timeout(Duration::from_secs(30));
    }

    fn server_at(fake: &FakeHttp) -> HttpServer {
        server(fake, 5_000, 5_000)
    }

    /// Call the connection's tool `name` (as the server names it).
    fn call_tool(tools: &[Box<dyn Tool>], name: &str, args: Value) -> Result<String> {
        let mut fstate = crate::tools::FileState::new();
        let mut ctx = crate::tools::ToolCtx {
            project_root: std::path::Path::new("/"),
            fstate: &mut fstate,
            approved: true,
        };
        let name = format!("mcp__fake__{name}");
        let tool = tools.iter().find(|t| t.name() == name).expect("the tool");
        tool.call(&mut ctx, args)
    }

    /// End-to-end exercise of [`connect_http`] against a hand-rolled
    /// HTTP/1.1 server (no real MCP server needed): the full `initialize` →
    /// `notifications/initialized` → `tools/list` → `resources/list` →
    /// `prompts/list` → `tools/call` → `resources/read` → `prompts/get`
    /// sequence over real TCP sockets, with plain `application/json`
    /// answers. The `Mcp-Session-Id` and the protocol revision returned by
    /// `initialize` are sent with every later request, and the session is
    /// ended with a `DELETE` when the tools are dropped.
    #[test]
    fn connect_http_end_to_end_with_session_id() {
        let (fake, log) = recording(|request, out| {
            if request.method != "POST" {
                // No stream to listen to, and sessions end when they end.
                return HttpReply::empty(405).send(out);
            }
            let msg = request.message();
            let result = match msg["method"].as_str().unwrap_or("") {
                "initialize" => json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "serverInfo": { "name": "fake", "version": "0.0.0" },
                }),
                "tools/list" => json!({ "tools": [{
                    "name": "echo",
                    "description": "Echoes the input",
                    "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } },
                }] }),
                "resources/list" => json!({ "resources": [{
                    "uri": "file:///hello.txt",
                    "name": "hello",
                    "mimeType": "text/plain",
                }] }),
                "prompts/list" => json!({ "prompts": [{
                    "name": "greet",
                    "description": "Greets someone",
                    "arguments": [{ "name": "who", "description": "Who to greet", "required": true }],
                }] }),
                "tools/call" => {
                    assert_eq!(msg["params"]["name"], "echo");
                    said("hello http")
                }
                "resources/read" => {
                    assert_eq!(msg["params"]["uri"], "file:///hello.txt");
                    json!({ "contents": [{
                        "uri": "file:///hello.txt",
                        "mimeType": "text/plain",
                        "text": "hello resource",
                    }] })
                }
                "prompts/get" => {
                    assert_eq!(msg["params"]["name"], "greet");
                    assert_eq!(msg["params"]["arguments"]["who"], "http world");
                    json!({ "messages": [{
                        "role": "user",
                        "content": { "type": "text", "text": "Hello, http world!" },
                    }] })
                }
                _ => return HttpReply::empty(202).send(out),
            };
            let mut reply = HttpReply::json(200, &result_for(request, result));
            if msg["method"] == "initialize" {
                let session = ("Mcp-Session-Id".to_string(), "sess-123".to_string());
                reply.headers.push(session);
            }
            reply.send(out);
        });

        let tools = connect_http(&server_at(&fake))
            .expect("connect_http should succeed")
            .tools;
        assert_eq!(tools.len(), 3);
        let echo = &tools[0];
        assert_eq!(echo.name(), "mcp__fake__echo");
        assert_eq!(echo.spec().description, "Echoes the input");
        assert_eq!(
            call_tool(&tools, "echo", json!({ "text": "hi" })).unwrap(),
            "hello http"
        );

        let read_resource = &tools[1];
        assert_eq!(read_resource.name(), "mcp__fake__read_resource");
        assert!(
            read_resource
                .spec()
                .description
                .contains("file:///hello.txt")
        );
        let uri = json!({ "uri": "file:///hello.txt" });
        assert_eq!(
            call_tool(&tools, "read_resource", uri).unwrap(),
            "hello resource"
        );

        let get_prompt = &tools[2];
        assert_eq!(get_prompt.name(), "mcp__fake__get_prompt");
        assert!(get_prompt.spec().description.contains("greet"));
        let args = json!({ "name": "greet", "arguments": { "who": "http world" } });
        assert_eq!(
            call_tool(&tools, "get_prompt", args).unwrap(),
            "user: Hello, http world!"
        );

        // The stream is asked for on a thread of its own, which may not
        // have got that far yet.
        eventually("the GET for the server's stream", || {
            !received(&log, "GET").is_empty()
        });
        // Dropping the last tool ends the session, and waits for the
        // server to have heard.
        drop(tools);
        let log = log.lock().unwrap();
        let posted: Vec<String> = log
            .iter()
            .filter(|r| r.method == "POST")
            .map(|r| r.message()["method"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(
            posted,
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "resources/list",
                "prompts/list",
                "tools/call",
                "resources/read",
                "prompts/get",
            ]
        );
        for request in log.iter() {
            let first = request.message()["method"] == "initialize";
            let what = format!("{} {}", request.method, request.message()["method"]);
            assert_eq!(
                request.header("mcp-session-id"),
                if first { "" } else { "sess-123" },
                "{what}"
            );
            assert_eq!(
                request.header("mcp-protocol-version"),
                if first { "" } else { "2025-03-26" },
                "{what}"
            );
        }
        let methods: Vec<&str> = log.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(methods.iter().filter(|m| **m == "GET").count(), 1);
        assert_eq!(methods.last(), Some(&"DELETE"));
    }

    #[test]
    fn the_servers_stream_is_read_and_what_it_asks_is_answered() {
        let (done, open) = held_open();
        let (fake, log) = recording(move |request, out| {
            if request.method != "GET" {
                return plainly(request, Some("s1")).send(out);
            }
            let mut stream = Sse::open(out, &[]);
            stream.raw(": hello\n\n");
            stream.event(
                None,
                &json!({ "jsonrpc": "2.0", "id": "srv-1", "method": "ping" }),
            );
            // The rest in one batch, as the 2025-03-26 revision allows.
            stream.event(
                None,
                &json!([
                    { "jsonrpc": "2.0", "method": "notifications/tools/list_changed" },
                    { "jsonrpc": "2.0", "id": 2, "method": "sampling/createMessage", "params": {} },
                    { "jsonrpc": "2.0", "method": "notifications/message", "params": { "level": "info", "data": "x" } },
                    { "jsonrpc": "2.0", "id": "srv-3", "method": "elicitation/create", "params": {} },
                ]),
            );
            hold(&open);
        });

        let tools = connect_http(&server_at(&fake)).unwrap().tools;
        eventually("the server's requests are answered", || {
            replies(&log).len() == 3
        });
        let answers = replies(&log);
        assert_eq!(
            answers[0],
            json!({ "jsonrpc": "2.0", "id": "srv-1", "result": {} })
        );
        // Neither sampling nor elicitation is offered: refused, by name.
        assert_eq!(answers[1]["id"], 2);
        assert_eq!(answers[1]["error"]["code"], -32601);
        assert_eq!(answers[2]["id"], "srv-3");
        assert_eq!(answers[2]["error"]["code"], -32601);
        // The stream is the session's, and asked for as a stream.
        let get = &received(&log, "GET")[0];
        assert_eq!(get.header("mcp-session-id"), "s1");
        assert_eq!(get.header("accept"), "text/event-stream");
        assert_eq!(get.header("last-event-id"), "");
        // A call does not wait for the stream, which is still open.
        assert_eq!(
            call_tool(&tools, "echo", json!({})).unwrap(),
            "called \"echo\""
        );
        drop(done);
    }

    #[test]
    fn a_list_changed_on_the_servers_stream_has_the_tools_listed_again() {
        use crate::mcp::{Catalog, News};
        use crate::tools::ToolRegistry;

        let (done, open) = held_open();
        let (announce, announced) = held_open();
        let (listed, asked) = channel();
        let listed = Mutex::new(listed);
        let offered = Arc::new(Mutex::new(json!([{ "name": "echo" }])));
        let theirs = offered.clone();
        let fake = FakeHttp::raw(move |request, out| {
            if request.method == "GET" {
                let mut stream = Sse::open(out, &[]);
                // Says so when the test says to, then stays open.
                hold(&announced);
                let changed =
                    json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
                stream.event(None, &changed);
                return hold(&open);
            }
            let tools = theirs.lock().unwrap().clone();
            if request.message()["method"] == "tools/list" {
                let _ = listed.lock().unwrap().send(());
            }
            mcp_reply(request, &tools_only(tools)).send(out)
        });

        let connection = connect_http(&server_at(&fake)).unwrap();
        let catalog = Catalog::default();
        let mut registry = ToolRegistry::new();
        catalog.insert("fake", &connection);
        for tool in connection.tools {
            registry.register(tool);
        }
        let wait = Duration::from_secs(20);
        asked
            .recv_timeout(wait)
            .expect("the handshake lists the tools");

        *offered.lock().unwrap() = json!([{ "name": "echo" }, { "name": "extra" }]);
        announce.send(()).unwrap();
        asked
            .recv_timeout(wait)
            .expect("the tools are listed again");
        // The connection is the listing's until its result is left for the
        // session: a call made now returns after that.
        let mut fstate = crate::tools::FileState::new();
        let mut ctx = crate::tools::ToolCtx {
            project_root: std::path::Path::new("/"),
            fstate: &mut fstate,
            approved: true,
        };
        let echo = registry.get("mcp__fake__echo").unwrap();
        echo.call(&mut ctx, json!({})).unwrap();

        let news = catalog.refresh(&mut registry);
        let expected = News::Changed {
            server: "fake".into(),
            what: "tools added extra".into(),
        };
        assert_eq!(news, [expected]);
        assert!(registry.get("mcp__fake__extra").is_some());
        drop((done, announce));
    }

    #[test]
    fn a_server_with_no_stream_to_offer_is_used_without_one() {
        let (fake, log) = recording(|request, out| plainly(request, None).send(out));
        let tools = connect_http(&server_at(&fake)).unwrap().tools;
        assert_eq!(
            call_tool(&tools, "echo", json!({})).unwrap(),
            "called \"echo\""
        );
        // Asked once, told `405`, and not asked again: longer than the wait
        // before a stream that ended would be reopened.
        thread::sleep(DEFAULT_RETRY + Duration::from_millis(500));
        assert_eq!(received(&log, "GET").len(), 1);
        // No session id was given, so there is no session to end.
        drop(tools);
        assert!(received(&log, "DELETE").is_empty());
    }

    #[test]
    fn a_stream_that_drops_is_reopened_from_the_last_event_it_brought() {
        let (done, open) = held_open();
        let dropped = Arc::new(Mutex::new(None::<Instant>));
        let reopened = Arc::new(Mutex::new(None::<Duration>));
        let (at, after) = (dropped.clone(), reopened.clone());
        let (fake, log) = recording(move |request, out| {
            if request.method != "GET" {
                return plainly(request, Some("s1")).send(out);
            }
            let ping = |id: &str| json!({ "jsonrpc": "2.0", "id": id, "method": "ping" });
            let mut stream = Sse::open(out, &[]);
            match request.header("last-event-id") {
                "" => {
                    stream.raw("retry: 300\n\n");
                    stream.event(Some("e1"), &ping("first"));
                    // An event with an id and nothing else moves the cursor.
                    stream.raw("id: e2\n\n");
                    *at.lock().unwrap() = Some(Instant::now());
                    // The connection drops here.
                }
                "e2" => {
                    let since = at.lock().unwrap().expect("the first stream");
                    *after.lock().unwrap() = Some(since.elapsed());
                    stream.event(Some("e3"), &ping("second"));
                    hold(&open);
                }
                other => panic!("resumed from {other:?}"),
            }
        });

        let _tools = connect_http(&server_at(&fake)).unwrap().tools;
        eventually("both pings are answered", || replies(&log).len() == 2);
        let ids: Vec<Value> = replies(&log).iter().map(|r| r["id"].clone()).collect();
        assert_eq!(ids, ["first", "second"]);
        // Not before the server's `retry:` had passed.
        let waited = reopened.lock().unwrap().expect("the stream was reopened");
        assert!(waited >= Duration::from_millis(300), "{waited:?}");
        drop(done);
    }

    #[test]
    fn a_response_stream_that_breaks_is_taken_up_where_it_stopped() {
        let call_id = Arc::new(Mutex::new(Value::Null));
        let (fake, log) = recording(move |request, out| {
            let msg = request.message();
            if request.method == "POST" && msg["method"] == "tools/call" {
                *call_id.lock().unwrap() = msg["id"].clone();
                // The way a server makes itself polled: an event to resume
                // from, how long to wait, and the connection is closed.
                let mut stream = Sse::open(out, &[]);
                stream.raw("id: r1\ndata:\n\n");
                stream.raw("retry: 20\n\n");
                return;
            }
            if request.method != "GET" {
                return plainly(request, Some("s1")).send(out);
            }
            let answer = json!({
                "jsonrpc": "2.0",
                "id": *call_id.lock().unwrap(),
                "result": said("resumed"),
            });
            match request.header("last-event-id") {
                // The stream of the server's own messages: there is none.
                "" => HttpReply::empty(405).send(out),
                // Not ready yet: a notification, and closed again.
                "r1" => {
                    let progress = json!({ "jsonrpc": "2.0", "method": "notifications/progress" });
                    Sse::open(out, &[]).event(Some("r2"), &progress);
                }
                "r2" => Sse::open(out, &[]).event(Some("r3"), &answer),
                other => panic!("resumed from {other:?}"),
            }
        });

        let tools = connect_http(&server_at(&fake)).unwrap().tools;
        assert_eq!(call_tool(&tools, "echo", json!({})).unwrap(), "resumed");
        let resumed: Vec<String> = received(&log, "GET")
            .iter()
            .map(|r| r.header("last-event-id").to_string())
            .filter(|id| !id.is_empty())
            .collect();
        assert_eq!(resumed, ["r1", "r2"]);
        // The session's, like every other request.
        assert!(
            received(&log, "GET")
                .iter()
                .all(|r| r.header("mcp-session-id") == "s1")
        );
    }

    #[test]
    fn a_response_stream_that_ends_with_nothing_to_resume_from_fails_the_call() {
        let (fake, log) = recording(|request, out| {
            let msg = request.message();
            if msg["method"] == "tools/call" && msg["params"]["name"] == "cut" {
                let progress = json!({ "jsonrpc": "2.0", "method": "notifications/progress" });
                return Sse::open(out, &[]).event(None, &progress);
            }
            mcp_reply(
                request,
                &tools_only(json!([{ "name": "cut" }, { "name": "echo" }])),
            )
            .send(out)
        });
        let tools = connected(&fake, &log);
        let err = format!("{:#}", call_tool(&tools, "cut", json!({})).unwrap_err());
        assert!(err.contains("the response stream ended before"), "{err}");
        assert!(err.contains("without an event id"), "{err}");
        // No attempt at resuming, and the connection is as usable as before.
        assert_eq!(received(&log, "GET").len(), 1);
        assert_eq!(
            call_tool(&tools, "echo", json!({})).unwrap(),
            "called \"echo\""
        );
    }

    #[test]
    fn what_the_server_asks_inside_a_response_stream_is_answered_before_the_response() {
        let (ponged, pong) = channel::<Value>();
        let (ponged, pong) = (Mutex::new(ponged), Mutex::new(pong));
        let (fake, _log) = recording(move |request, out| {
            let msg = request.message();
            if request.method == "POST" && msg.get("method").is_none() {
                // Our answer to the server's ping.
                let _ = ponged.lock().unwrap().send(msg);
                return HttpReply::empty(202).send(out);
            }
            if msg["method"] != "tools/call" {
                return plainly(request, None).send(out);
            }
            let mut stream = Sse::open(out, &[]);
            stream.event(
                None,
                &json!({ "jsonrpc": "2.0", "id": "mid", "method": "ping" }),
            );
            // The server holds its answer back until ours has arrived.
            let waited = pong.lock().unwrap().recv_timeout(Duration::from_secs(4));
            let text = match waited {
                Ok(pong) if pong["id"] == "mid" && pong["result"].is_object() => "after the pong",
                _ => "no pong",
            };
            stream.event(None, &result_for(request, said(text)));
        });
        let tools = connect_http(&server_at(&fake)).unwrap().tools;
        assert_eq!(
            call_tool(&tools, "echo", json!({})).unwrap(),
            "after the pong"
        );
    }

    #[test]
    fn a_batch_from_the_server_is_accepted_in_a_body_and_in_a_stream() {
        let (fake, log) = recording(|request, out| {
            let msg = request.message();
            if msg["method"] != "tools/call" {
                return plainly(request, None).send(out);
            }
            let batch = json!([
                { "jsonrpc": "2.0", "method": "notifications/progress" },
                { "jsonrpc": "2.0", "id": "b1", "method": "ping" },
                // Somebody else's answer, then ours.
                { "jsonrpc": "2.0", "id": "other", "result": said("not this one") },
                result_for(request, said("from a batch")),
            ]);
            if msg["params"]["arguments"]["how"] == "stream" {
                Sse::open(out, &[]).event(None, &batch);
            } else {
                HttpReply::json(200, &batch).send(out);
            }
        });
        let tools = connect_http(&server_at(&fake)).unwrap().tools;
        for how in ["body", "stream"] {
            let said = call_tool(&tools, "echo", json!({ "how": how })).unwrap();
            assert_eq!(said, "from a batch", "{how}");
        }
        // The ping of each batch was answered.
        let ids: Vec<Value> = replies(&log).iter().map(|r| r["id"].clone()).collect();
        assert_eq!(ids, ["b1", "b1"]);
        // Nothing atelier sent was a batch.
        assert!(
            received(&log, "POST")
                .iter()
                .all(|r| r.message().is_object())
        );
    }

    #[test]
    fn a_session_the_server_ended_is_replaced_and_the_call_sent_again() {
        // The server names its sessions s1, s2, …, and once `ended` is set
        // no longer knows s1.
        let ended = Arc::new(Mutex::new(false));
        let sessions = Arc::new(Mutex::new(0));
        let over = ended.clone();
        let (fake, log) = recording(move |request, out| {
            if request.header("mcp-session-id") == "s1" && *over.lock().unwrap() {
                return HttpReply::empty(404).send(out);
            }
            if request.message()["method"] != "initialize" {
                return plainly(request, None).send(out);
            }
            let mut sessions = sessions.lock().unwrap();
            *sessions += 1;
            plainly(request, Some(&format!("s{sessions}"))).send(out)
        });

        // Kept whole: a server the session let go of is not listed again.
        let connection = connect_http(&server_at(&fake)).unwrap();
        let tools = &connection.tools;
        assert_eq!(
            call_tool(tools, "echo", json!({})).unwrap(),
            "called \"echo\""
        );
        let before = received(&log, "POST").len();
        *ended.lock().unwrap() = true;

        assert_eq!(
            call_tool(tools, "echo", json!({ "n": 2 })).unwrap(),
            "called \"echo\""
        );
        // (What follows these four is the lists being read again.)
        let since: Vec<(String, String)> = received(&log, "POST")[before..before + 4]
            .iter()
            .map(|r| {
                let method = r.message()["method"].as_str().unwrap_or("").to_string();
                (method, r.header("mcp-session-id").to_string())
            })
            .collect();
        let step = |method: &str, session: &str| (method.to_string(), session.to_string());
        assert_eq!(
            since,
            [
                step("tools/call", "s1"),
                step("initialize", ""),
                step("notifications/initialized", "s2"),
                step("tools/call", "s2"),
            ]
        );
        // The new session is listened to like the first, and is the one
        // that is ended when the tools go.
        eventually("the new session's stream is asked for", || {
            let gets = received(&log, "GET");
            gets.iter().any(|r| r.header("mcp-session-id") == "s2")
        });
        // What the server offers is asked again in it: it may not be what
        // the lost session's server offered.
        // The last of the three lists: the connection is then free.
        eventually("the lists are read again in the new session", || {
            let posts = received(&log, "POST");
            let again = |r: &HttpRequest| {
                r.message()["method"] == "prompts/list" && r.header("mcp-session-id") == "s2"
            };
            posts.iter().any(again)
        });
        call_tool(tools, "echo", json!({ "n": 3 })).unwrap();
        drop(connection);
        let delete = &received(&log, "DELETE")[0];
        assert_eq!(delete.header("mcp-session-id"), "s2");
    }

    #[test]
    fn a_404_outside_a_session_is_an_ordinary_error() {
        let (fake, log) = recording(|request, out| {
            if request.message()["method"] == "tools/call" {
                return HttpReply::json(404, &json!({ "error": "no such thing" })).send(out);
            }
            plainly(request, None).send(out)
        });
        let tools = connect_http(&server_at(&fake)).unwrap().tools;
        let err = format!("{:#}", call_tool(&tools, "echo", json!({})).unwrap_err());
        assert!(err.contains("HTTP 404"), "{err}");
        assert!(err.contains("no such thing"), "{err}");
        let initialized = received(&log, "POST")
            .iter()
            .filter(|r| r.message()["method"] == "initialize")
            .count();
        assert_eq!(initialized, 1);
    }

    #[test]
    fn a_call_that_is_given_up_on_is_cancelled() {
        let (fake, log) = recording(|request, out| {
            let msg = request.message();
            if msg["method"] == "tools/call" && msg["params"]["name"] == "slow" {
                thread::sleep(Duration::from_secs(2));
            }
            mcp_reply(
                request,
                &tools_only(json!([{ "name": "slow" }, { "name": "fast" }])),
            )
            .send(out)
        });
        let tools = connect_http(&server(&fake, 5_000, 300)).unwrap().tools;
        assert!(call_tool(&tools, "slow", json!({})).is_err());
        let cancelled = || {
            let posted = received(&log, "POST");
            let mut messages = posted.iter().map(HttpRequest::message);
            messages.find(|msg| msg["method"] == "notifications/cancelled")
        };
        eventually("the server is told", || cancelled().is_some());
        let slow = received(&log, "POST")
            .iter()
            .map(HttpRequest::message)
            .find(|msg| msg["params"]["name"] == "slow")
            .unwrap();
        assert_eq!(cancelled().unwrap()["params"]["requestId"], slow["id"]);
        assert_eq!(
            call_tool(&tools, "fast", json!({})).unwrap(),
            "called \"fast\""
        );
    }

    fn server(fake: &FakeHttp, startup_ms: u64, tool_ms: u64) -> HttpServer {
        HttpServer {
            name: "fake".into(),
            url: fake.url("/mcp"),
            headers: vec![],
            options: ServerOptions {
                startup_timeout: Duration::from_millis(startup_ms),
                tool_timeout: Duration::from_millis(tool_ms),
                ..ServerOptions::default()
            },
            client_id: None,
            tokens: None,
        }
    }

    /// The protected fake server, as configured with the token store `store`.
    fn protected(fake: &oauth::testutil::FakeAuth, store: &TokenStore) -> HttpServer {
        HttpServer {
            name: "guarded".into(),
            url: fake.url(),
            headers: vec![],
            options: ServerOptions::default(),
            client_id: None,
            tokens: Some(store.clone()),
        }
    }

    fn whoami(connection: &Connection) -> Result<String> {
        let mut fstate = crate::tools::FileState::new();
        let mut ctx = crate::tools::ToolCtx {
            project_root: std::path::Path::new("/"),
            fstate: &mut fstate,
            approved: true,
        };
        connection.tools[0].call(&mut ctx, json!({}))
    }

    #[test]
    fn a_server_wanting_sign_in_fails_with_login_required_until_signed_in() {
        use oauth::testutil::{fake_auth, sign_in, temp_store};
        let fake = fake_auth();
        let store = temp_store("http-connect");

        let err = match connect_http(&protected(&fake, &store)) {
            Ok(_) => panic!("connected without credentials"),
            Err(e) => e,
        };
        assert!(err.downcast_ref::<LoginRequired>().is_some(), "{err:#}");
        // Without a token store a 401 is just a failed request.
        let mut plain = protected(&fake, &store);
        plain.tokens = None;
        let err = connect_http(&plain).err().expect("still refused");
        assert!(err.downcast_ref::<LoginRequired>().is_none());
        assert!(format!("{err:#}").contains("HTTP 401"), "{err:#}");

        sign_in(&store, &fake, None).unwrap();
        let connection = connect_http(&protected(&fake, &store)).expect("connects once signed in");
        assert_eq!(connection.tools[0].name(), "mcp__guarded__whoami");
        assert_eq!(whoami(&connection).unwrap(), "called \"whoami\"");
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.bearers.last().map(String::as_str), Some("Bearer at-1"));
    }

    #[test]
    fn a_rejected_token_is_refreshed_once_and_the_call_retried() {
        use oauth::testutil::{fake_auth, sign_in, temp_store};
        let fake = fake_auth();
        let store = temp_store("http-refresh");
        sign_in(&store, &fake, None).unwrap();
        let connection = connect_http(&protected(&fake, &store)).unwrap();

        // The server stops taking the token although it has not expired.
        let url = fake.url();
        let mut grant = store.get(&url).unwrap();
        grant.access_token = "revoked".into();
        store
            .update(|grants| grants.insert(url.clone(), grant))
            .unwrap();
        assert_eq!(whoami(&connection).unwrap(), "called \"whoami\"");
        assert_eq!(store.get(&url).unwrap().access_token, fake.valid_token());
        {
            let seen = fake.seen.lock().unwrap();
            let last: Vec<&str> = seen
                .bearers
                .iter()
                .rev()
                .take(2)
                .map(String::as_str)
                .collect();
            assert_eq!(last, ["Bearer at-2", "Bearer revoked"]);
        }

        // Nothing left to refresh with: the call says to sign in again.
        let mut grant = store.get(&url).unwrap();
        grant.access_token = "revoked".into();
        grant.refresh_token = None;
        store
            .update(|grants| grants.insert(url.clone(), grant))
            .unwrap();
        let err = whoami(&connection).unwrap_err();
        assert!(err.downcast_ref::<LoginRequired>().is_some(), "{err:#}");
    }

    /// A protected server with a stream to `GET`. Each stream that is
    /// opened — the token was taken — is announced on the returned channel;
    /// the first stays open until `first` is dropped, the later ones until
    /// `rest` is. Each asks to be reopened ten milliseconds after it ends.
    fn guarded_stream(
        first: Arc<Mutex<Receiver<()>>>,
        rest: Arc<Mutex<Receiver<()>>>,
    ) -> (oauth::testutil::FakeAuth, Receiver<()>) {
        let (opened, streams) = channel();
        let opened = Mutex::new((opened, 0));
        let fake = oauth::testutil::fake_auth_streaming(move |_, out| {
            let mut stream = Sse::open(out, &[]);
            stream.raw("retry: 10\n\n");
            let nth = {
                let mut opened = opened.lock().unwrap();
                opened.1 += 1;
                let _ = opened.0.send(());
                opened.1
            };
            hold(if nth == 1 { &first } else { &rest });
        });
        (fake, streams)
    }

    /// Change the stored grant for `url`.
    fn regrant(store: &TokenStore, url: &str, change: impl FnOnce(&mut oauth::Grant)) {
        let mut grant = store.get(url).unwrap();
        change(&mut grant);
        store
            .update(|grants| grants.insert(url.to_string(), grant))
            .unwrap();
    }

    const STREAM_WAIT: Duration = Duration::from_secs(20);

    #[test]
    fn a_stream_refused_for_its_token_is_reopened_with_a_renewed_one() {
        use oauth::testutil::{sign_in, temp_store};
        let (end_first, first) = held_open();
        let (done, rest) = held_open();
        let (fake, streams) = guarded_stream(first, rest);
        let store = temp_store("http-stream-renew");
        sign_in(&store, &fake, None).unwrap();
        let connection = connect_http(&protected(&fake, &store)).unwrap();
        streams.recv_timeout(STREAM_WAIT).expect("the stream opens");

        // The server stops taking the token although it has not expired,
        // and ends the stream that was opened with it.
        fake.revoke();
        drop(end_first);
        streams
            .recv_timeout(STREAM_WAIT)
            .expect("the stream is opened again");
        {
            let seen = fake.seen.lock().unwrap();
            // Opened, refused, and opened with the token the refusal had
            // atelier ask for — once.
            assert_eq!(seen.streams, ["Bearer at-1", "Bearer at-1", "Bearer at-2"]);
            assert_eq!(seen.renewals(), 1);
        }
        assert_eq!(store.get(&fake.url()).unwrap().access_token, "at-2");
        // The requests use what the stream obtained: nothing is renewed twice.
        assert_eq!(whoami(&connection).unwrap(), "called \"whoami\"");
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.bearers.last().map(String::as_str), Some("Bearer at-2"));
        assert_eq!(seen.renewals(), 1);
        drop(done);
    }

    #[test]
    fn a_stream_and_a_call_refused_together_renew_the_token_once_between_them() {
        use oauth::testutil::{sign_in, temp_store};
        let (end_first, first) = held_open();
        let (done, rest) = held_open();
        let (fake, streams) = guarded_stream(first, rest);
        let store = temp_store("http-stream-race");
        sign_in(&store, &fake, None).unwrap();
        let connection = connect_http(&protected(&fake, &store)).unwrap();
        streams.recv_timeout(STREAM_WAIT).expect("the stream opens");

        // Both the stream's thread and the caller's now meet a refusal, in
        // whichever order. A second renewal would spend a refresh token the
        // first had already spent, or make the first's new token the wrong
        // one: either way one of the two would be told to sign in.
        fake.revoke();
        drop(end_first);
        assert_eq!(whoami(&connection).unwrap(), "called \"whoami\"");
        streams
            .recv_timeout(STREAM_WAIT)
            .expect("the stream is opened again");
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.renewals(), 1);
        assert_eq!(seen.streams.last().map(String::as_str), Some("Bearer at-2"));
        assert_eq!(seen.bearers.last().map(String::as_str), Some("Bearer at-2"));
        drop(done);
    }

    #[test]
    fn a_stream_whose_token_cannot_be_renewed_is_given_up_on_not_asked_for_in_a_loop() {
        use oauth::testutil::{sign_in, temp_store};
        let (end_first, first) = held_open();
        let (done, rest) = held_open();
        let (fake, streams) = guarded_stream(first, rest);
        let store = temp_store("http-stream-dead");
        sign_in(&store, &fake, None).unwrap();
        let connection = connect_http(&protected(&fake, &store)).unwrap();
        streams.recv_timeout(STREAM_WAIT).expect("the stream opens");

        // The token is refused and the grant can no longer be renewed.
        fake.revoke();
        regrant(&store, &fake.url(), |grant| {
            grant.refresh_token = Some("spent".into())
        });
        drop(end_first);
        fake.wait_for("the stream refused and the renewal too", |seen| {
            seen.streams.len() == 2 && seen.renewals() == 1
        });
        // That was the end of it for the stream. A call says what is to be
        // done, having tried the renewal for itself...
        let err = whoami(&connection).unwrap_err();
        assert!(err.downcast_ref::<LoginRequired>().is_some(), "{err:#}");
        // ...and by then the stream has not been asked for again.
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.streams.len(), 2);
        assert_eq!(seen.renewals(), 2);
        drop(done);
    }

    #[test]
    fn a_configured_authorization_header_is_left_alone() {
        use oauth::testutil::{fake_auth, sign_in, temp_store};
        let fake = fake_auth();
        let store = temp_store("http-own-header");
        sign_in(&store, &fake, None).unwrap();
        let mut server = protected(&fake, &store);
        server.headers = vec![("Authorization".into(), "Bearer mine".into())];
        // The user's header is sent as is, and its rejection is not turned
        // into a sign-in request.
        let err = connect_http(&server).err().expect("the fake rejects it");
        assert!(err.downcast_ref::<LoginRequired>().is_none(), "{err:#}");
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.bearers.last().map(String::as_str), Some("Bearer mine"));
    }

    #[test]
    fn a_server_that_does_not_answer_initialize_is_given_up_on() {
        let fake = FakeHttp::mcp(|method, params| {
            if method == "initialize" {
                thread::sleep(Duration::from_secs(2));
            }
            tools_only(json!([]))(method, params)
        });
        let started = std::time::Instant::now();
        let err = match connect_http(&server(&fake, 200, 5_000)) {
            Ok(_) => panic!("the handshake should have timed out"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("initializing MCP server `fake`"), "{err}");
        assert!(started.elapsed() < Duration::from_millis(1_500), "{err}");
    }

    #[test]
    fn a_tool_call_past_its_timeout_fails_and_the_next_one_works() {
        let fake = FakeHttp::mcp(|method, params| {
            if method == "tools/call" && params["name"] == "slow" {
                thread::sleep(Duration::from_secs(2));
            }
            tools_only(json!([{ "name": "slow" }, { "name": "fast" }]))(method, params)
        });
        let tools = connect_http(&server(&fake, 5_000, 300))
            .expect("connects")
            .tools;
        let call = |name: &str| {
            let mut fstate = crate::tools::FileState::new();
            let mut ctx = crate::tools::ToolCtx {
                project_root: std::path::Path::new("/"),
                fstate: &mut fstate,
                approved: true,
            };
            let tool = tools.iter().find(|t| t.name() == name).unwrap();
            tool.call(&mut ctx, json!({}))
        };
        let started = std::time::Instant::now();
        let err = call("mcp__fake__slow").unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(1_500));
        assert!(format!("{err:#}").contains("no answer from the MCP HTTP server within"));
        assert_eq!(call("mcp__fake__fast").unwrap(), "called \"fast\"");
    }

    #[test]
    fn a_server_that_keeps_its_connections_is_not_connected_to_again_for_each_call() {
        let (fake, log) = keeping(|request, out| plainly(request, None).send_keeping(out));
        let tools = connected(&fake, &log);
        // One connection carried the handshake and the lists. The `GET`
        // found it busy or took it, and one more was opened for whichever of
        // the two came second.
        let before = fake.connections();
        assert!(before <= 2, "{before} connections for the handshake");
        for _ in 0..5 {
            assert_eq!(
                call_tool(&tools, "echo", json!({})).unwrap(),
                "called \"echo\""
            );
        }
        assert_eq!(fake.connections(), before);
    }

    #[test]
    fn a_response_that_came_on_a_stream_leaves_its_connection_to_a_later_call() {
        let (fake, log) = keeping(|request, out| {
            if request.message()["method"] != "tools/call" {
                return plainly(request, None).send_keeping(out);
            }
            let mut stream = Sse::chunked(out, &[]);
            stream.event(None, &result_for(request, said("streamed")));
            // The end comes on its own, after the response: the client has
            // to have read on for it.
            thread::sleep(Duration::from_millis(20));
            stream.end();
        });
        let tools = connected(&fake, &log);
        // The stream is read to its end once the call has its answer, so a
        // call made at once may come too early for the connection. One made
        // later does not: it comes on a connection that brought a call
        // before, which one that was closed after its response never does.
        eventually("a call on a connection that brought one before", || {
            assert_eq!(call_tool(&tools, "echo", json!({})).unwrap(), "streamed");
            let mut came_on = calls_came_on(&log);
            let calls = came_on.len();
            came_on.sort_unstable();
            came_on.dedup();
            came_on.len() < calls
        });
    }

    #[test]
    fn a_stream_the_server_leaves_open_after_the_response_holds_nothing_up_and_is_closed() {
        let (closed, was_closed) = channel();
        let closed = Mutex::new(closed);
        let (fake, log) = keeping(move |request, out| {
            if request.message()["method"] != "tools/call" {
                return plainly(request, None).send_keeping(out);
            }
            let started = Instant::now();
            let mut stream = Sse::chunked(out, &[]);
            stream.event(None, &result_for(request, said("streamed")));
            // No end: the server waits for the client to go.
            let gone = out.read(&mut [0u8; 1]);
            assert!(matches!(gone, Ok(0) | Err(_)), "{gone:?}");
            let _ = closed.lock().unwrap().send(started.elapsed());
        });
        let tools = connected(&fake, &log);
        assert_eq!(call_tool(&tools, "echo", json!({})).unwrap(), "streamed");
        // The call had its answer while the stream was still open...
        assert!(was_closed.try_recv().is_err());
        // ...which it is for a while, and no longer.
        let open_for = was_closed.recv_timeout(Duration::from_secs(10));
        assert!(open_for.expect("the stream to be closed") >= LINGER);
        // A connection closed that way is not one a call is given.
        assert_eq!(call_tool(&tools, "echo", json!({})).unwrap(), "streamed");
        let came_on = calls_came_on(&log);
        assert_ne!(came_on[0], came_on[1], "{came_on:?}");
    }

    #[test]
    fn a_connection_the_server_closed_meanwhile_is_replaced_and_the_call_sent_once() {
        let (fake, log) = keeping(|request, out| {
            plainly(request, None).send_keeping(out);
            if request.message()["method"] == "tools/call" {
                // Answered, and closed: what a server does with a
                // connection it has kept for long enough.
                let _ = out.shutdown(std::net::Shutdown::Both);
            }
        });
        let tools = connected(&fake, &log);
        // Three calls find at most two connections left from connecting, so
        // one of them at least is given a connection the server has closed.
        for _ in 0..3 {
            assert_eq!(
                call_tool(&tools, "echo", json!({})).unwrap(),
                "called \"echo\""
            );
        }
        let mut came_on = calls_came_on(&log);
        assert_eq!(came_on.len(), 3, "each call reached the server once");
        came_on.dedup();
        assert_eq!(came_on.len(), 3, "and none on a closed connection");
    }

    #[test]
    fn a_call_given_up_on_does_not_leave_its_answer_to_the_next_one() {
        let (fake, log) = keeping(|request, out| {
            let msg = request.message();
            if msg["method"] == "tools/call" && msg["params"]["name"] == "slow" {
                thread::sleep(Duration::from_millis(400));
            }
            let tools = tools_only(json!([{ "name": "slow" }, { "name": "fast" }]));
            mcp_reply(request, &tools).send_keeping(out);
        });
        let tools = connect_http(&server(&fake, 5_000, 100)).unwrap().tools;
        let err = call_tool(&tools, "slow", json!({})).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("no answer from the MCP HTTP server"), "{err}");
        // The server answers the slow call while these are made. A call
        // given the connection it does that on would take that answer for
        // its own.
        let slow_came_on = calls_came_on(&log)[0];
        for _ in 0..6 {
            assert_eq!(
                call_tool(&tools, "fast", json!({})).unwrap(),
                "called \"fast\""
            );
            thread::sleep(Duration::from_millis(80));
        }
        assert!(!calls_came_on(&log)[1..].contains(&slow_came_on));
    }
}
