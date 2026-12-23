//! A running session's socket, spoken by a program: the client the Manager
//! tools ([`super::tools`]) reach a session through.
//!
//! It is the remote of `docs/protocol.md` ("A session shared with its
//! terminal") without a terminal: attach, ask one thing or answer one
//! request, detach. Nothing is kept open between two tool calls, so a
//! session is never held by an agent that went quiet, and a background
//! session can still be closed (its owner refuses while a client is
//! attached).
//!
//! - [`Link::open`] checks that the socket is still the process the board
//!   described (`owner/status` against the [`Record`]), attaches
//!   (`initialize`), and reads until the owner has sent what it replays to a
//!   newcomer: the events of the turn in progress and every request nobody
//!   has answered yet.
//! - [`Link::call`] is a request and its answer; a refusal comes back as
//!   [`Refused`], with the protocol's code for the caller to tell a busy
//!   session from a broken one.
//! - [`Link::answer`] answers one of the owner's requests and waits to be
//!   told it counted: on a shared session the first valid answer settles a
//!   request, an invalid one is ignored, and somebody else may have been
//!   faster.
//! - [`Link::close`] detaches and waits for the owner to have noticed.
//! - [`Link::stop`] ends the session, whatever it is doing.
//!
//! No method here is `session/yield`: nothing in Manager takes a session
//! over.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::own::Record;

/// How long the owner has to answer what its socket's own thread answers:
/// the handshake, a status, the history.
const PROMPT: Duration = Duration::from_secs(5);
/// How long it has to take a request its interface must look at (a prompt
/// waits for the session's loop to come round).
pub(crate) const PATIENT: Duration = Duration::from_secs(30);
/// How long an answer may go unconfirmed.
const CONFIRM: Duration = Duration::from_secs(10);
/// How long the owner has to let a remote go.
const LEAVE: Duration = Duration::from_secs(2);

/// The name this client attaches under: what the owner's terminal shows
/// next to "remote N attached".
const CLIENT: &str = "atelier-manager-tools";

/// The owner refused a request: the protocol's error, as it gave it.
#[derive(Debug)]
pub(crate) struct Refused {
    pub code: i64,
    pub message: String,
    pub data: Value,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// What kind of decision the owner is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asking {
    /// `question/request`: the model's `ask` tool.
    Question,
    /// `approval/request`: a tool call that needs a yes.
    Approval,
}

impl Asking {
    pub fn name(self) -> &'static str {
        match self {
            Asking::Question => "question",
            Asking::Approval => "approval",
        }
    }
}

/// A request the owner put to its front ends and nobody has answered.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    /// The owner's id for it, which an answer carries.
    pub id: u64,
    pub kind: Asking,
    /// The request's `params`, as `docs/protocol.md` gives them.
    pub params: Value,
    /// Read from the owner's status, which cut it short: the session
    /// itself has all of it.
    pub clipped: bool,
}

impl Request {
    /// A request as `owner/status` lists it (`requests`): read without
    /// attaching to anything.
    pub fn listed(listed: &Value) -> Option<Request> {
        let kind = match listed["kind"].as_str()? {
            "question" => Asking::Question,
            "approval" => Asking::Approval,
            _ => return None,
        };
        Some(Request {
            id: listed["id"].as_u64()?,
            kind,
            params: listed["params"].clone(),
            clipped: listed["clipped"] == true,
        })
    }
}

/// How a request this client answered was settled.
pub(crate) struct Settled {
    /// This client's answer was the one that counted.
    pub ours: bool,
    /// `request/cancelled`'s params: who answered and what, or why the
    /// request was given up on.
    pub how: Value,
}

/// An attachment to one session, for the length of one tool call.
pub(crate) struct Link {
    out: UnixStream,
    /// Messages from the owner; `None` once it closed the connection.
    incoming: Receiver<Option<Value>>,
    /// Everything received that was not the answer being waited for, in
    /// the order it came: notifications, and the owner's requests.
    seen: Vec<Value>,
    next_id: u64,
    /// This remote, as the owner's events name it (`remote-2`).
    me: String,
    /// A program drives the session: only its requests can be answered.
    pub request_only: bool,
    /// The turn that was running when this attached.
    pub turn: Option<u64>,
    /// `session/status`, asked right after attaching.
    pub status: Value,
    /// How much of `seen` [`Link::read`] has handed out.
    read: usize,
    gone: bool,
}

// The reader has another descriptor for this socket: closing ours wakes it.
impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.out.shutdown(std::net::Shutdown::Both);
    }
}

impl Link {
    /// Attach to the session `record` describes, and catch up.
    pub fn open(record: &Record) -> Result<Link> {
        let stream = crate::own::connect(record)?;
        stream.set_write_timeout(Some(PROMPT))?;
        let reader = stream.try_clone()?;
        let (tx, incoming) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if tx.send(Some(message)).is_err() {
                    return;
                }
            }
            let _ = tx.send(None);
        });
        let mut link = Link {
            out: stream,
            incoming,
            seen: Vec::new(),
            next_id: 0,
            me: String::new(),
            request_only: false,
            turn: None,
            status: Value::Null,
            read: 0,
            gone: false,
        };
        // The pid may be another process's by now, on a socket path that
        // was reused: nothing is said to a session the board did not name.
        let status = link.call("owner/status", json!({}), PROMPT)?;
        ensure!(record.matches(&status), "that session has ended");
        let hello = link
            .call(
                "initialize",
                json!({
                    "client": { "name": CLIENT, "version": env!("CARGO_PKG_VERSION") },
                    "protocol": crate::serve::PROTOCOL,
                    "terminal": false,
                }),
                PROMPT,
            )
            .context("attaching to the session")?;
        link.me = format!("remote-{}", hello["shared"]["remote"]);
        link.request_only = hello["shared"]["request_only"] == true;
        link.turn = hello["shared"]["turn"].as_u64();
        // The owner writes what it replays right behind its answer to
        // `initialize`, so the answer to anything asked now comes after
        // all of it.
        link.status = link.call("session/status", json!({}), PROMPT)?;
        Ok(link)
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        self.out
            .write_all(format!("{message}\n").as_bytes())
            .context("the session closed the connection")
    }

    /// The next message, waiting until `deadline` for one.
    fn next(&mut self, deadline: Instant) -> Result<Option<Value>> {
        if self.gone {
            bail!("the session closed the connection");
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match self.incoming.recv_timeout(left) {
            Ok(Some(message)) => Ok(Some(message)),
            Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                self.gone = true;
                bail!("the session closed the connection")
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
        }
    }

    /// Send a request and wait up to `within` for its answer. An error the
    /// owner answered with is a [`Refused`] (see [`refusal`]).
    pub fn call(&mut self, method: &str, params: Value, within: Duration) -> Result<Value> {
        self.next_id += 1;
        // Ids of our own, apart from the small numbers the owner gives its
        // requests: an answer of ours can never be taken for one of its.
        let id = format!("m{}", self.next_id);
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        let deadline = Instant::now() + within;
        loop {
            let Some(message) = self.next(deadline)? else {
                bail!(
                    "the session did not answer {method} within {} s",
                    within.as_secs()
                );
            };
            if message["id"] == id.as_str() && message.get("method").is_none() {
                if let Some(error) = message.get("error") {
                    return Err(Refused {
                        code: error["code"].as_i64().unwrap_or(0),
                        message: error["message"].as_str().unwrap_or("refused").to_string(),
                        data: error["data"].clone(),
                    }
                    .into());
                }
                return Ok(message["result"].clone());
            }
            self.seen.push(message);
        }
    }

    /// Take in what has arrived without waiting for more.
    fn drain(&mut self) {
        loop {
            match self.incoming.try_recv() {
                Ok(Some(message)) => self.seen.push(message),
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.gone = true;
                    return;
                }
                Err(TryRecvError::Empty) => return,
            }
        }
    }

    /// The owner's next message that this has not handed out yet — a
    /// notification, or one of its requests — in the order they came, from
    /// what it replayed on attaching onwards; waiting up to `within` for
    /// one. `None` when none came. For a caller that follows a turn.
    pub fn read(&mut self, within: Duration) -> Result<Option<Value>> {
        if self.read == self.seen.len() {
            let deadline = Instant::now() + within;
            match self.next(deadline)? {
                Some(message) => self.seen.push(message),
                None => return Ok(None),
            }
        }
        self.read += 1;
        Ok(Some(self.seen[self.read - 1].clone()))
    }

    /// `request/cancelled` for the request `id`, if it has come.
    fn cancelled(&self, id: u64) -> Option<&Value> {
        let cancelled = |m: &&Value| m["method"] == "request/cancelled" && m["params"]["id"] == id;
        self.seen.iter().find(cancelled).map(|m| &m["params"])
    }

    /// The owner's requests that are still waiting for an answer, oldest
    /// first.
    pub fn pending(&mut self) -> Vec<Request> {
        self.drain();
        let mut pending = Vec::new();
        for message in &self.seen {
            let kind = match message["method"].as_str() {
                Some("question/request") => Asking::Question,
                Some("approval/request") => Asking::Approval,
                _ => continue,
            };
            let Some(id) = message["id"].as_u64() else {
                continue;
            };
            if self.cancelled(id).is_none() {
                pending.push(Request {
                    id,
                    kind,
                    params: message["params"].clone(),
                    clipped: false,
                });
            }
        }
        pending
    }

    /// What the turn in progress has said so far: its `event/text`, as the
    /// owner replayed and then streamed it.
    pub fn said(&mut self) -> String {
        self.drain();
        let Some(turn) = self.turn else {
            return String::new();
        };
        let text = |m: &Value| -> Option<String> {
            (m["method"] == "event/text" && m["params"]["turn"] == turn)
                .then(|| m["params"]["text"].as_str().unwrap_or_default().to_string())
        };
        self.seen.iter().filter_map(text).collect()
    }

    /// Answer the owner's request `id` with `result`, and wait to learn
    /// whose answer settled it. An answer the owner cannot use is ignored
    /// there and the request stays up: that is the error here.
    pub fn answer(&mut self, id: u64, result: Value) -> Result<Settled> {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))?;
        let deadline = Instant::now() + CONFIRM;
        loop {
            if let Some(how) = self.cancelled(id) {
                return Ok(Settled {
                    ours: how["reason"] == "answered" && how["by"] == self.me.as_str(),
                    how: how.clone(),
                });
            }
            let Some(message) = self.next(deadline)? else {
                bail!(
                    "the session did not confirm the answer within {} s: it is not known to \
                     have counted",
                    CONFIRM.as_secs()
                );
            };
            self.seen.push(message);
        }
    }

    /// Detach, and wait until the owner has let this remote go: it counts
    /// its attached clients, and one that has only just hung up is still
    /// one.
    pub fn close(mut self) {
        if self.gone {
            return;
        }
        let bye = json!({ "jsonrpc": "2.0", "id": "bye", "method": "shutdown", "params": {} });
        if self.send(&bye).is_err() {
            return;
        }
        let deadline = Instant::now() + LEAVE;
        while let Ok(Some(_)) = self.next(deadline) {}
    }
}

impl Link {
    /// End the session this is attached to, whatever it is doing
    /// (`session/stop`): the turn in progress, the command it runs and what
    /// it started in the background stop, the session is saved, and its
    /// process exits. Returns how long the owner gives itself to let go
    /// before it ends where it is.
    ///
    /// The one place the Manager tools end a session that is at work:
    /// what `/stop` does at a terminal on it.
    pub fn stop(mut self) -> Result<Duration> {
        let said = self.call("session/stop", json!({}), PROMPT)?;
        let grace = Duration::from_millis(said["grace_ms"].as_u64().unwrap_or(2000));
        // Its answer is the last thing the owner says before it closes on
        // every front end (`session/closed`), this one included.
        let deadline = Instant::now() + LEAVE;
        while let Ok(Some(_)) = self.next(deadline) {}
        Ok(grace)
    }
}

/// The owner's refusal behind `error`, when that is what it is.
pub(crate) fn refusal(error: &anyhow::Error) -> Option<&Refused> {
    error.downcast_ref::<Refused>()
}

/// Ask a background session to end (`managed/close`). The owner refuses
/// while it is busy, has work in the background or a client attached, and
/// when it is not the session the record describes.
///
/// The one place the Manager tools end a session that has nothing left to
/// do: whoever changes what closing allows changes this function.
#[cfg(tui)]
pub(crate) fn close(record: &Record) -> Result<()> {
    crate::own::close_managed(record)
}

/// Whether the process `record` describes is still running.
pub(crate) fn alive(record: &Record) -> bool {
    match crate::own::proc::start_token(record.pid) {
        Some(token) => record.started.is_empty() || token == record.started,
        None => false,
    }
}

/// Start a background session in `directory`, resuming (`false`) or forking
/// (`true`) the saved conversation `saved` when one is named, and wait up to
/// `within` for it to be ready. Returns its pid.
///
/// The one place the Manager tools start a session, on today's
/// `manager::launch`: whoever changes how sessions are started changes this
/// function.
#[cfg(tui)]
pub(crate) fn start(directory: &str, saved: Option<(&str, bool)>, within: Duration) -> Result<u32> {
    let ready = super::launch(directory, saved)?;
    match ready.recv_timeout(within) {
        Ok(started) => started,
        Err(RecvTimeoutError::Timeout) => bail!(
            "the session did not say it was ready within {} s. It may still be starting",
            within.as_secs()
        ),
        Err(RecvTimeoutError::Disconnected) => bail!("the session ended before starting"),
    }
}
