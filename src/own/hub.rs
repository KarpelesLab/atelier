//! The owner's socket: what a session's owner answers to the atelier that
//! was started next to it, and the session it shares with attached remotes.
//! Programs can opt into [`Hub::enable_requests`] to share questions,
//! approvals, status and history while retaining control of their input.
//!
//! JSON-RPC 2.0, one message per line, as everywhere else in atelier (see
//! [`crate::rpc`], `docs/protocol.md`). Two methods are every owner's:
//!
//! | method          | params        | result                                   |
//! |-----------------|---------------|------------------------------------------|
//! | `owner/status`  | —             | who the owner is and what it is doing    |
//! | `session/yield` | `{by}`        | `{}`: it will stop, save and exit        |
//!
//! A thread accepts connections and one thread serves each; the session's
//! own thread is never waited for, so an owner in the middle of a turn
//! answers as fast as an idle one.
//!
//! # Remotes
//!
//! A connection that says `initialize` is a *remote*: a second front end of
//! the owner's live session, speaking the embedding protocol of
//! [`crate::serve`] — the same methods, events and error codes — with the
//! one difference that the session is not its own. This module is that
//! protocol's server for a session several front ends share; the session
//! itself stays where it was, with the interface that owns it (the *front*,
//! [`Hub::serve_remotes`]), and the two meet here:
//!
//! - **What the session reports goes to everybody.** The front calls
//!   [`Hub::event`] next to drawing each thing itself, and every remote is
//!   sent the notification. The events of the turn in progress are kept
//!   ([`Replay`]) — all but what a command printed on its terminal — so a
//!   remote that attaches in the middle of one is sent it from its start; what came before that it asks for
//!   (`session/history`), answered from the copy the front leaves here
//!   whenever the session comes to rest ([`Hub::publish`]).
//! - **What a remote asks is answered here when it can be** — the status,
//!   the history, steering and interrupting a turn (noted for the front) —
//!   by the connection's own thread, turn or no turn. What needs the
//!   session (a prompt, a slash command, a query, a setting) is left in the
//!   [inbox](Hub::inbox) for the front, which looks there wherever it looks
//!   at its keyboard, does it as if it had been typed, and answers
//!   ([`Hub::respond`]).
//! - **What the session asks is put to everybody**, and whoever answers
//!   first has answered: [`Hub::request`] sends an `approval/request` or a
//!   `question/request` to every remote and hands the front a channel their
//!   answers arrive on, to wait on next to its own keyboard;
//!   [`Hub::settle`] then tells the others (`request/cancelled`, reason
//!   `answered`, and by whom).
//! - **A command's terminal** is shown to the remotes that asked for it
//!   ([`Hub::command_event`]), and what they type reaches the command
//!   through the queue the front already polls for its own keys
//!   ([`Hub::command_input`]). What is typed is passed on and kept nowhere:
//!   no event repeats it, to the owner's terminal or to another remote.
//!
//! A remote that goes away takes nothing with it: the turn it started goes
//! on, and what it had not answered is still everybody else's to answer.
//!
//! # Yielding
//!
//! `session/yield` is the first step of a take-over (see
//! [`super::takeover`]). The owner notes who asked ([`Hub::yielding`], which
//! every interface looks at where it waits), wakes what has to be woken
//! ([`Hub::on_yield`]), and from there ends as it would on a quit: the turn
//! in progress is interrupted, the session saved and dropped, background
//! work stopped. An interface that has not let go after
//! [`YIELD_GRACE`](super::YIELD_GRACE) — a tool that will not return, a
//! model that has not answered — is not waited for: background work is
//! stopped and the process ends there. The remotes are told at once
//! (`session/closed`) and let go.

// Only the terminal interface offers full control of a shared session.
#![cfg_attr(not(tui), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::Record;
use crate::rpc::{self, Failure, Id, lock};
use crate::serve::{self, code, history::Page, query::Query};
use crate::tools::terminal::{CommandEvent, CommandInput};

/// How long a newcomer waits for an owner's answer.
const ANSWER: Duration = Duration::from_secs(2);
/// How long a remote that does not read may hold up what it is sent before
/// it is let go.
const WRITE: Duration = Duration::from_secs(5);
/// How often an owner looks whether its socket is still where it bound it
/// ([`Hub::keep_socket`]).
const SOCKET_CHECK: Duration = Duration::from_secs(2);
/// The most of a turn's events kept for a remote that attaches during it.
const REPLAY_BYTES: usize = 2 << 20;

type Hook = Box<dyn Fn() + Send + Sync>;

/// What a remote asked for that the front has to do, or to know.
pub(crate) enum Inbound {
    /// A remote attached.
    Joined { remote: u64, name: String },
    /// A remote went away.
    Left { remote: u64 },
    /// `turn/start`: a prompt to send as it is. Answered by
    /// [`Hub::begin_turn`], or refused with [`Hub::fail`].
    Prompt {
        remote: u64,
        id: Id,
        text: String,
        images: Vec<String>,
    },
    /// `command/run`: a line as if typed. `start`: when it is a prompt, or
    /// stands for one, the turn is to be started rather than handed back.
    Line {
        remote: u64,
        id: Id,
        line: String,
        start: bool,
    },
    /// `turn/steer`, already answered: a message for the running turn.
    Steer { remote: u64, text: String },
    /// `turn/interrupt`, already answered.
    Interrupt { remote: u64 },
    /// A query (`models/list`, …), to answer from the session.
    Query { remote: u64, id: Id, query: Query },
    /// `settings/get` or `settings/set`.
    Settings {
        remote: u64,
        id: Id,
        set: bool,
        params: Value,
    },
    /// `workers/list` (no `view`) or `workers/view` (which one, and of
    /// what): what the `/workers` screen shows, to read through the
    /// session's worker tools.
    Workers {
        remote: u64,
        id: Id,
        view: Option<(String, String)>,
    },
    /// `turn/unsteer`: drop what is queued for the turn `turn`, and answer
    /// with how much that was.
    Unsteer { remote: u64, id: Id, turn: u64 },
    /// `loops/stop`: end the `/loop`s, as Ctrl-C at an empty prompt does.
    StopLoops { remote: u64, id: Id },
}

/// A remote's answer to a request put to all ([`Hub::request`]).
pub(crate) enum Answered {
    Result(Value),
    Error,
}

/// A request put to the remotes: its id, and their answers as they come,
/// each with the remote it is from.
pub(crate) struct Asked {
    pub id: u64,
    pub answers: Receiver<(u64, Answered)>,
}

/// The session as the front last left it, for what is answered here.
#[derive(Default)]
pub(crate) struct Snapshot {
    /// `initialize`'s `session`.
    pub describe: Value,
    /// `session/status`, less what is live.
    pub status: Value,
    /// The conversation's items (`session/history`).
    pub history: Vec<Value>,
    pub stored: bool,
    pub claude_session: Option<String>,
    pub codex_thread: Option<String>,
}

/// What tells the conversation a session holds from another one, between
/// two looks at the session at rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    /// The saved conversation's id; none before the first turn of one.
    pub conversation: Option<String>,
    /// Nothing has been said in it.
    pub empty: bool,
}

/// How the conversation a session holds was replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Replaced {
    /// By one in which nothing has been said: `/new`.
    New,
    /// By another one, or an earlier state of the same: `/resume`,
    /// `/fork`, `/rewind`.
    Switched,
}

impl Replaced {
    /// As `session/updated` says it (`conversation`).
    pub(crate) fn name(self) -> &'static str {
        match self {
            Replaced::New => "new",
            Replaced::Switched => "switched",
        }
    }
}

impl Held {
    /// Whether the session, which held `self`, holds another conversation
    /// in holding `now`. A turn does not make it another one — the first
    /// gives it its id, and each adds to it — and neither does a
    /// compaction, which leaves a summary where the oldest items were.
    pub(crate) fn replaced_by(&self, now: &Held) -> Option<Replaced> {
        let emptied = !self.empty && now.empty;
        if self.conversation == now.conversation && !emptied {
            return None;
        }
        Some(match now.conversation.is_none() && now.empty {
            true => Replaced::New,
            false => Replaced::Switched,
        })
    }
}

impl Snapshot {
    fn held(&self) -> Held {
        Held {
            conversation: self.status["conversation_id"].as_str().map(str::to_string),
            empty: self.history.is_empty(),
        }
    }
}

/// Who did something, as events name them: the owner's own terminal, or a
/// remote by its number.
pub(crate) fn origin(by: Option<u64>) -> String {
    match by {
        None => "terminal".to_string(),
        Some(remote) => format!("remote-{remote}"),
    }
}

/// One connection's way out.
struct Remote {
    /// Its number among the remotes, from the moment it attaches (0 until
    /// then: a connection that only asks who the owner is has none).
    number: AtomicU64,
    out: Mutex<UnixStream>,
    /// It asked for the running command's terminal (`initialize`).
    terminal: AtomicBool,
    gone: AtomicBool,
}

impl Remote {
    fn id(&self) -> u64 {
        self.number.load(Ordering::Relaxed)
    }

    /// Write one message. A remote that cannot be written to — gone, or
    /// not reading — is let go of: its reader sees the socket close.
    fn send(&self, line: &str) {
        if self.gone.load(Ordering::Relaxed) {
            return;
        }
        let mut out = lock(&self.out);
        if out.write_all(format!("{line}\n").as_bytes()).is_err() {
            self.gone.store(true, Ordering::Relaxed);
            let _ = out.shutdown(std::net::Shutdown::Both);
        }
    }

    fn respond(&self, id: &Id, result: Value) {
        if let Some(id) = id {
            self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string());
        }
    }

    fn fail(&self, id: &Id, failure: Failure) {
        let Some(id) = id else { return };
        let mut error = json!({ "code": failure.code, "message": failure.message });
        if let Some(data) = failure.data {
            error["data"] = data;
        }
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "error": error }).to_string());
    }

    fn close(&self) {
        self.gone.store(true, Ordering::Relaxed);
        let _ = lock(&self.out).shutdown(std::net::Shutdown::Both);
    }
}

/// What the session is busy with, as far as remotes are concerned.
#[derive(Clone, Copy)]
enum Running {
    Turn(u64),
    /// A command, a query, or a remote's request the front has yet to
    /// look at.
    Busy,
}

/// A notice that stands, as a remote is sent it: one of the session's own
/// between two turns.
fn standing(text: &str) -> String {
    notification("event/idle", json!({ "kind": "notice", "text": text }))
}

fn busy(running: Running) -> Failure {
    match running {
        Running::Turn(turn) => Failure {
            code: code::TURN_RUNNING,
            message: format!(
                "turn {turn} is running: steer it with turn/steer, or stop it with turn/interrupt"
            ),
            data: Some(json!({ "turn": turn })),
        },
        Running::Busy => Failure::new(code::TURN_RUNNING, "a command is running"),
    }
}

/// The running turn's notifications so far, for a remote that attaches in
/// the middle of it.
#[derive(Default)]
struct Replay {
    /// `turn/started`, kept whatever else is dropped.
    started: Option<String>,
    /// Each line, and whether it is for remotes with a terminal only.
    lines: VecDeque<(String, bool)>,
    bytes: usize,
    /// The oldest lines were dropped to stay under [`REPLAY_BYTES`].
    cut: bool,
}

impl Replay {
    fn push(&mut self, line: &str, terminal: bool) {
        self.bytes += line.len();
        self.lines.push_back((line.to_string(), terminal));
        while self.bytes > REPLAY_BYTES {
            let Some((dropped, _)) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= dropped.len();
            self.cut = true;
        }
    }
}

/// A request the remotes have been sent and nobody has answered yet.
struct Pending {
    summary: Value,
    /// The request as `owner/status` gives it ([`asked`]): read there by
    /// whoever wants to know what is asked without attaching.
    asked: Value,
    line: String,
    answers: Sender<(u64, Answered)>,
}

/// The most characters of one string of a pending request that
/// `owner/status` carries: what a list of sessions shows of a question, an
/// option or a tool call's arguments is shorter than this.
const ASKED_CHARS: usize = 2000;

/// A pending request as `owner/status` lists it, for whoever reads what a
/// session asks without attaching to it: `{"id", "kind", "params"}`, the
/// `params` as the remotes were sent them — but bounded, since a status is
/// read often and by many. Every string is cut to [`ASKED_CHARS`]
/// characters, and a tool call's `arguments` that are longer than that as
/// JSON become the start of that JSON, as one string; `"clipped": true`
/// then says that the request itself has more.
fn asked(id: u64, kind: &str, params: &Value) -> Value {
    fn cut(text: &str, clipped: &mut bool) -> String {
        match text.char_indices().nth(ASKED_CHARS) {
            Some((end, _)) => {
                *clipped = true;
                text[..end].to_string()
            }
            None => text.to_string(),
        }
    }
    fn within(value: &Value, clipped: &mut bool) -> Value {
        match value {
            Value::String(text) => Value::String(cut(text, clipped)),
            Value::Array(items) => items.iter().map(|item| within(item, clipped)).collect(),
            Value::Object(fields) => Value::Object(
                (fields.iter())
                    .map(|(key, value)| (key.clone(), within(value, clipped)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    let mut clipped = false;
    let mut bounded = within(params, &mut clipped);
    if let Some(arguments) = params.get("arguments").filter(|a| !a.is_string()) {
        let text = arguments.to_string();
        if text.chars().nth(ASKED_CHARS).is_some() {
            bounded["arguments"] = Value::String(cut(&text, &mut clipped));
        }
    }
    let mut asked = json!({ "id": id, "kind": kind, "params": bounded });
    if clipped {
        asked["clipped"] = Value::Bool(true);
    }
    asked
}

/// What remotes typed to the running command, and who of all front ends
/// has taken its keyboard (0 is the owner's own terminal).
#[derive(Default)]
struct Keys {
    queue: Vec<(u64, CommandInput)>,
    holders: BTreeSet<u64>,
    /// The end of the command's output that stops inside a character.
    partial: Vec<u8>,
}

/// This process's ownership of the session: the socket, and what the
/// interfaces told it about themselves. (The claim itself is a connection
/// to the coordinator, kept by `keep` in [`super`].)
pub(super) struct Hub {
    record: Record,
    socket: Option<PathBuf>,
    /// The socket was taken away on purpose ([`Hub::close`]): it is not
    /// put back.
    closed: AtomicBool,
    state: Mutex<State>,
    /// Held while the session is started again ([`Hub::restarted`]): the
    /// exit that does not wait for the session waits for that.
    relaunch: Mutex<()>,
}

/// A program can share pending questions and approvals while keeping
/// exclusive control of its session. Each attachment inherits this limit.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Sharing {
    #[default]
    Closed,
    Requests,
    Full,
}

#[derive(Default)]
struct State {
    /// A turn is in progress (as the session itself says, whoever drives).
    turn: bool,
    /// Who took the session over — or, with `stopped`, asked it to end.
    yielding: Option<String>,
    /// The session was asked to end (`session/stop`), not taken over: it
    /// lets go the same way, and nobody is waiting for it.
    stopped: bool,
    agents: Option<Box<dyn Fn() -> usize + Send + Sync>>,
    client: Option<String>,
    on_yield: Vec<Arc<Hook>>,
    on_forced_exit: Vec<Arc<Hook>>,

    sharing: Sharing,
    closing: bool,
    remotes: BTreeMap<u64, Arc<Remote>>,
    /// Remotes attached so far; the last one's number.
    attached: u64,
    running: Option<Running>,
    turns: u64,
    /// Bounded preview for the session list, including CLI-backed sessions.
    last_prompt: String,
    // CLI backends own their transcript. Keep the most recent managed
    // reply in memory for someone returning after a detached turn.
    last_reply: String,
    last_error: String,
    snapshot: Snapshot,
    inbox: VecDeque<Inbound>,
    pending: BTreeMap<u64, Pending>,
    requests: u64,
    replay: Replay,
    /// Steering messages accepted and not yet delivered.
    queued: usize,
    /// Those of them the front end has not put in its queue yet: answered
    /// for here, and still on their way to the turn (see
    /// [`Hub::steers_placed`]).
    unplaced: usize,
    /// While a command runs on a terminal.
    command: Option<Keys>,
    /// The remotes whose user has a line under way (`session/typing`). One
    /// that left without taking its word back is not among the remotes any
    /// more, and does not count.
    typing: BTreeSet<u64>,
    /// What the session said between turns with nobody looking — no
    /// remote that shows it to somebody — and no terminal of its own to
    /// say it on (`event/idle`'s params), and when: for the next remote
    /// that does ([`State::take_missed`], as it attaches). The last
    /// [`MISSED`] of it.
    missed: VecDeque<(Instant, Value)>,
    /// `[session] idle_exit`, while it is set ([`Hub::unattended`]).
    unattended: Option<Unattended>,
    /// The session was asked to restart (`session/restart`): it lets go
    /// as one that was asked to end, and whoever hosts it starts it again
    /// ([`Hub::on_restart`]).
    restarting: bool,
    /// How the process that hosts the session starts it again, where it
    /// can: called once the session has let go, or could not in time.
    on_restart: Option<Arc<Hook>>,
    /// Something about the session that stays true and that every
    /// terminal on it is to be told: those attached when it is found out,
    /// and each that attaches later ([`Hub::standing`]).
    standing: Option<String>,
}

/// A session that ends itself once nobody has used it for a time: what its
/// interface last said of that, and since when nothing has gone on.
struct Unattended {
    after: Duration,
    /// The session has something of its own waiting to go on — a `/loop`
    /// that will fire, a wake that is due: it is not idle, however quiet.
    standing: bool,
    /// The last moment somebody was on the session, or something went on
    /// in it.
    since: Instant,
    /// When the interface last looked: what it said of `standing` is of
    /// then, and says nothing of a session that has been busy since.
    looked: Instant,
}

/// How much of what nobody was there to hear is kept.
const MISSED: usize = 100;

impl State {
    fn busy(&self) -> bool {
        self.running.is_some() || (self.sharing == Sharing::Requests && self.turn)
    }

    /// Whether nobody is on the session and nothing goes on in it: no
    /// front end attached, no turn or command, nothing asked or queued,
    /// and — as counted by whoever asks — no background job, worker or
    /// subagent running. What Manager may close, and what `[session]
    /// idle_exit` counts the time of.
    fn quiet(&self, jobs: u64, workers: u64, agents: u64) -> bool {
        self.sharing == Sharing::Full
            && !self.turn
            && self.running.is_none()
            && self.pending.is_empty()
            && self.remotes.is_empty()
            && self.queued == 0
            && jobs == 0
            && workers == 0
            && agents == 0
            && self.snapshot.status["background"].as_u64().unwrap_or(0) == 0
    }

    /// What was said while nobody was looking (see [`State::missed`]),
    /// taken for the terminal that looks now: as `event/idle`, each with
    /// how long ago it was (`ago_ms`). A program passing a message on was
    /// sent the lines as they came, and takes them from nobody.
    fn take_missed(&mut self) -> Vec<String> {
        self.missed
            .drain(..)
            .map(|(at, mut params)| {
                let ago = u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX);
                params["ago_ms"] = Value::from(ago);
                notification("event/idle", params)
            })
            .collect()
    }

    /// Somebody came or went, or something started or ended: the time a
    /// session is left alone for counts from here.
    fn touch(&mut self) {
        if let Some(unattended) = &mut self.unattended {
            unattended.since = Instant::now();
        }
    }

    /// The remotes a message goes to.
    fn targets(&self, terminal: bool) -> Vec<Arc<Remote>> {
        let wanted = |r: &&Arc<Remote>| !terminal || r.terminal.load(Ordering::Relaxed);
        self.remotes.values().filter(wanted).cloned().collect()
    }
}

/// Open the owner's socket for the process `pid`. `None` — said once on
/// stderr — when there is nowhere to put it: the session is then owned all
/// the same, and can be taken over by signal only.
pub(super) fn bind(pid: u32) -> Option<(UnixListener, PathBuf)> {
    let dir = crate::coord::runtime_dir()?;
    sweep(&dir);
    match crate::listen::bind_unix(&dir.join(format!("session-{pid}.sock"))) {
        Ok(bound) => Some(bound),
        Err(e) => {
            eprintln!("warning: this session has no control socket: {e:#}");
            None
        }
    }
}

/// Take away the sockets of owners that are gone: one that was killed
/// could not remove its own, and the next atelier in its project, which
/// would, may never come.
fn sweep(dir: &std::path::Path) {
    use std::os::unix::fs::FileTypeExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name.to_str().and_then(|n| {
            n.strip_prefix("session-")?
                .strip_suffix(".sock")?
                .parse()
                .ok()
        });
        let Some(pid) = pid else { continue };
        if entry.file_type().is_ok_and(|t| t.is_socket()) && super::proc::start_token(pid).is_none()
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Connect to the socket the owner `record` describes.
pub(super) fn connect(record: &Record) -> Result<UnixStream> {
    let Some(path) = &record.socket else {
        bail!("the owner has no control socket");
    };
    let Some((short, _handle)) = crate::coord::short_socket(std::path::Path::new(path)) else {
        bail!("{path} is too long for a socket path");
    };
    UnixStream::connect(short).with_context(|| format!("connecting to {path}"))
}

/// Ask the owner `record` describes one thing, and wait for its answer.
pub(super) fn ask(record: &Record, method: &str, params: Value) -> Result<Value> {
    let stream = connect(record)?;
    stream.set_read_timeout(Some(ANSWER))?;
    stream.set_write_timeout(Some(ANSWER))?;
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    (&stream).write_all(format!("{request}\n").as_bytes())?;
    let mut answer = String::new();
    BufReader::new(&stream).read_line(&mut answer)?;
    let answer: Value = serde_json::from_str(&answer).context("the owner's answer")?;
    if let Some(e) = answer.get("error") {
        bail!("{}", e["message"].as_str().unwrap_or("error"));
    }
    Ok(answer["result"].clone())
}

fn notification(method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string()
}

/// What a connection's thread does about a request.
enum Accepted {
    /// Answer now.
    Reply(Value),
    /// The front answers, or it was answered already.
    Later,
    /// Answer, and close the connection.
    Bye(Value),
}

impl Hub {
    pub(super) fn start(record: Record, socket: Option<(UnixListener, PathBuf)>) -> Arc<Hub> {
        let (listener, path) = socket.unzip();
        let hub = Arc::new(Hub {
            record,
            socket: path,
            closed: AtomicBool::new(false),
            state: Mutex::new(State::default()),
            relaunch: Mutex::new(()),
        });
        if let Some(listener) = listener {
            hub.listen(listener);
            hub.keep_socket();
        }
        hub
    }

    /// Serve what connects to `listener`.
    fn listen(self: &Arc<Self>, listener: UnixListener) {
        let accepting = Arc::clone(self);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let hub = Arc::clone(&accepting);
                std::thread::spawn(move || hub.connection(stream));
            }
        });
    }

    /// Put the socket back where the session says it is when it is gone
    /// from there while the session goes on. A login manager removes a
    /// user's runtime directory once their last login has ended, with
    /// everything in it, and makes an empty one at their next login: the
    /// session ran on in between, and nobody could reach it — nor after,
    /// had it kept listening on a socket that has no name any more. (The
    /// claim finds its own way back: see `keep` in [`super`].)
    ///
    /// The listener of the socket that is gone is left where it is: nobody
    /// can connect to it, and the remotes it brought stay attached.
    fn keep_socket(self: &Arc<Self>) {
        let Some(path) = self.socket.clone() else {
            return;
        };
        let hub = Arc::downgrade(self);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(SOCKET_CHECK);
                let Some(hub) = hub.upgrade() else { return };
                if hub.closed.load(Ordering::Acquire) {
                    return;
                }
                if std::fs::symlink_metadata(&path).is_ok() {
                    continue;
                }
                // Not yet, while there is no directory to put it in.
                let Ok((listener, _)) = crate::listen::bind_unix(&path) else {
                    continue;
                };
                // Closed in the meantime: it is not to be there.
                if hub.closed.load(Ordering::Acquire) {
                    let _ = std::fs::remove_file(&path);
                    return;
                }
                hub.listen(listener);
            }
        });
    }

    /// One connection, to its end.
    fn connection(self: Arc<Self>, stream: UnixStream) {
        let Ok(out) = stream.try_clone() else {
            return;
        };
        let _ = out.set_write_timeout(Some(WRITE));
        let remote = Arc::new(Remote {
            number: AtomicU64::new(0),
            out: Mutex::new(out),
            terminal: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        });
        let mut attached = Sharing::Closed;
        let null = Some(Value::Null);
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                remote.fail(&null, Failure::new(rpc::code::PARSE_ERROR, "parse error"));
                continue;
            };
            let id: Id = message.get("id").cloned();
            let Some(method) = message["method"].as_str() else {
                // An answer to something asked of the remotes, or nothing.
                if message.get("result").is_some() || message.get("error").is_some() {
                    if attached != Sharing::Closed {
                        self.answered(&remote, &message);
                    }
                } else {
                    let why = "neither a request nor an answer";
                    remote.fail(
                        &id.or(null.clone()),
                        Failure::new(rpc::code::INVALID_REQUEST, why),
                    );
                }
                continue;
            };
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            match self.accept(&remote, &mut attached, method, &id, &params) {
                Ok(Accepted::Reply(result)) => remote.respond(&id, result),
                Ok(Accepted::Later) => {}
                Ok(Accepted::Bye(result)) => {
                    remote.respond(&id, result);
                    break;
                }
                Err(failure) => remote.fail(&id, failure),
            }
        }
        if attached != Sharing::Closed {
            self.detach(&remote);
        }
        remote.close();
    }

    /// Decide what to do about a request, without doing anything slow.
    fn accept(
        self: &Arc<Self>,
        remote: &Arc<Remote>,
        attached: &mut Sharing,
        method: &str,
        id: &Id,
        params: &Value,
    ) -> Result<Accepted, Failure> {
        if !(params.is_null() || params.is_object()) {
            return Err(Failure::params("\"params\" must be an object"));
        }
        // Apply the allowlist before even the owner control methods. An
        // explicit takeover uses its own, unattached connection.
        if *attached == Sharing::Requests
            && !matches!(method, "session/status" | "session/history" | "shutdown")
        {
            return Err(Failure::new(
                rpc::code::METHOD_NOT_FOUND,
                "requests only: this session accepts replies, status, history and shutdown",
            ));
        }
        // Every owner's, attached or not.
        match method {
            "owner/status" => return Ok(Accepted::Reply(self.status())),
            "managed/close" => {
                if self.record.kind != super::Kind::Managed || json!(self.record) != *params {
                    return Err(Failure::params("the selected background session is gone"));
                }
                let status = self.status();
                let count = |what: &str| status[what].as_u64().unwrap_or(u64::MAX);
                let mut state = lock(&self.state);
                if !state.quiet(count("jobs"), count("workers"), count("agents")) {
                    return Err(Failure::new(
                        code::TURN_RUNNING,
                        "session is busy or has attached clients",
                    ));
                }
                // Stop taking new work while the idle loop exits normally.
                state.sharing = Sharing::Closed;
                state.closing = true;
                return Ok(Accepted::Bye(json!({})));
            }
            "session/yield" => {
                let by = params["by"].as_str().unwrap_or("another process");
                self.yield_to(by, false);
                let grace = super::YIELD_GRACE.as_millis() as u64;
                return Ok(Accepted::Reply(json!({ "grace_ms": grace })));
            }
            // A front end ends the session it is attached to: what quitting
            // at the owner's own terminal does, from any of them, and in
            // the middle of a turn too. Not for one that may only answer
            // requests (refused above), nor for a connection that has not
            // attached: that one takes the session over, or leaves it.
            "session/stop" => {
                if *attached != Sharing::Full {
                    return Err(Failure::new(code::NOT_INITIALIZED, "initialize first"));
                }
                // Answered before the session closes on everybody.
                let grace = super::YIELD_GRACE.as_millis() as u64;
                remote.respond(id, json!({ "grace_ms": grace }));
                self.yield_to(&origin(Some(remote.id())), true);
                return Ok(Accepted::Later);
            }
            // A front end has the session started again by the process
            // that hosts it — on the program that is installed now, in the
            // conversation it holds: refused while something would be
            // interrupted, unless it is forced.
            "session/restart" => {
                if *attached != Sharing::Full {
                    return Err(Failure::new(code::NOT_INITIALIZED, "initialize first"));
                }
                let grace = super::YIELD_GRACE.as_millis() as u64;
                let by = origin(Some(remote.id()));
                self.restart(&by, params["force"] == true, false, || {
                    // Answered before the session closes on everybody.
                    remote.respond(id, json!({ "grace_ms": grace }));
                })?;
                return Ok(Accepted::Later);
            }
            "initialize" => return self.attach(remote, attached, id, params),
            _ => {}
        }
        if *attached == Sharing::Closed {
            return Err(Failure::new(code::NOT_INITIALIZED, "initialize first"));
        }
        let mut state = lock(&self.state);
        let from = remote.id();
        let free = |state: &State| state.running.map_or(Ok(()), |r| Err(busy(r)));
        match method {
            "turn/start" => {
                let text = serve::string_param(params, "text")?;
                let images = match &params["images"] {
                    Value::Null => Vec::new(),
                    Value::Array(list) => list
                        .iter()
                        .map(|v| v.as_str().map(str::to_string))
                        .collect::<Option<Vec<String>>>()
                        .ok_or_else(|| Failure::params("\"images\" must be strings"))?,
                    _ => return Err(Failure::params("\"images\" must be an array")),
                };
                free(&state)?;
                state.running = Some(Running::Busy);
                state.inbox.push_back(Inbound::Prompt {
                    remote: from,
                    id: id.clone(),
                    text,
                    images,
                });
                Ok(Accepted::Later)
            }
            "command/run" => {
                let line = serve::string_param(params, "line")?;
                let start = match &params["start"] {
                    Value::Null => false,
                    Value::Bool(start) => *start,
                    _ => return Err(Failure::params("\"start\" must be true or false")),
                };
                free(&state)?;
                state.running = Some(Running::Busy);
                state.inbox.push_back(Inbound::Line {
                    remote: from,
                    id: id.clone(),
                    line,
                    start,
                });
                Ok(Accepted::Later)
            }
            "turn/steer" => {
                let text = serve::string_param(params, "text")?;
                let Some(Running::Turn(turn)) = state.running else {
                    let why = "no turn is running: start one with turn/start";
                    return Err(Failure::new(code::NO_TURN, why));
                };
                if params.get("turn").is_some_and(|expected| *expected != turn) {
                    return Err(Failure::new(code::NO_TURN, "that turn has ended"));
                }
                state.queued += 1;
                state.unplaced += 1;
                state.inbox.push_back(Inbound::Steer { remote: from, text });
                Ok(Accepted::Reply(
                    json!({ "turn": turn, "queued": state.queued }),
                ))
            }
            "turn/interrupt" => {
                let Some(Running::Turn(turn)) = state.running else {
                    return Err(Failure::new(code::NO_TURN, "no turn is running"));
                };
                state.inbox.push_back(Inbound::Interrupt { remote: from });
                Ok(Accepted::Reply(json!({ "turn": turn })))
            }
            "command/input" => {
                let input = serve::command_input(params)?;
                let Some(keys) = state.command.as_mut() else {
                    let why = "no command is running that can be typed to";
                    return Err(Failure::new(code::NO_COMMAND, why));
                };
                keys.queue.extend(input.into_iter().map(|i| (from, i)));
                Ok(Accepted::Reply(json!({})))
            }
            "session/status" => {
                let mut status = state.snapshot.status.clone();
                status["turn"] = match state.running {
                    Some(Running::Turn(turn)) => Value::from(turn),
                    _ => Value::Null,
                };
                status["busy"] = Value::Bool(state.busy());
                status["queued"] = Value::from(state.queued);
                status["remotes"] = Value::from(state.remotes.len());
                Ok(Accepted::Reply(status))
            }
            // From the copy the front left when the session last came to
            // rest: while a turn runs, that is the conversation up to it,
            // and the turn itself is what the events are.
            "session/history" => {
                let page = Page::parse(params)?;
                let mut result = page.cut(state.snapshot.history.clone());
                result["stored"] = Value::Bool(state.snapshot.stored);
                if self.record.kind == super::Kind::Managed
                    && !state.snapshot.stored
                    && !matches!(state.running, Some(Running::Turn(_)))
                    && !state.last_reply.is_empty()
                {
                    result["recent"] =
                        json!({"prompt":state.last_prompt, "reply":state.last_reply});
                }
                if let Some(id) = &state.snapshot.codex_thread {
                    result["codex_thread"] = Value::from(id.as_str());
                }
                if let Some(id) = &state.snapshot.claude_session {
                    result["claude_session"] = Value::from(id.as_str());
                }
                Ok(Accepted::Reply(result))
            }
            "settings/get" | "settings/set" => {
                free(&state)?;
                state.running = Some(Running::Busy);
                state.inbox.push_back(Inbound::Settings {
                    remote: from,
                    id: id.clone(),
                    set: method == "settings/set",
                    params: params.clone(),
                });
                Ok(Accepted::Later)
            }
            // What the `/workers` screen shows. It is read with the
            // session's worker tools — its hooks and approval rules
            // included — so it is a job for the front, like a command.
            "workers/list" | "workers/view" => {
                let view = serve::workers::view(method, params)?;
                free(&state)?;
                state.running = Some(Running::Busy);
                state.inbox.push_back(Inbound::Workers {
                    remote: from,
                    id: id.clone(),
                    view,
                });
                Ok(Accepted::Later)
            }
            // The first thing Ctrl-C on an empty line does at the owner's
            // terminal: what waits for the turn is dropped, whoever queued
            // it. The front has the queue, and answers.
            "turn/unsteer" => {
                let Some(Running::Turn(turn)) = state.running else {
                    return Err(Failure::new(code::NO_TURN, "no turn is running"));
                };
                state.inbox.push_back(Inbound::Unsteer {
                    remote: from,
                    id: id.clone(),
                    turn,
                });
                Ok(Accepted::Later)
            }
            // And what it does between turns: the `/loop`s end.
            "loops/stop" => {
                free(&state)?;
                state.running = Some(Running::Busy);
                state.inbox.push_back(Inbound::StopLoops {
                    remote: from,
                    id: id.clone(),
                });
                Ok(Accepted::Later)
            }
            // Somebody is in the middle of a line at this remote, or no
            // longer: the session starts no turn of its own under their
            // fingers (see `agent::idle`).
            "session/typing" => {
                match &params["typing"] {
                    Value::Bool(true) => state.typing.insert(from),
                    Value::Bool(false) => state.typing.remove(&from),
                    _ => return Err(Failure::params("\"typing\" must be true or false")),
                };
                Ok(Accepted::Reply(json!({})))
            }
            // Leaving is all a remote's `shutdown` is: the session is not
            // its to end.
            "shutdown" => Ok(Accepted::Bye(json!({}))),
            _ => {
                let Some(query) = Query::parse(method, params)? else {
                    return Err(Failure::new(
                        rpc::code::METHOD_NOT_FOUND,
                        format!("unknown method '{method}'"),
                    ));
                };
                free(&state)?;
                state.running = Some(Running::Busy);
                state.inbox.push_back(Inbound::Query {
                    remote: from,
                    id: id.clone(),
                    query,
                });
                Ok(Accepted::Later)
            }
        }
    }

    /// `initialize`: the connection becomes a remote. Answered, brought up
    /// to date and added to the remotes under one lock, so that it misses
    /// nothing and is sent nothing twice.
    fn attach(
        &self,
        remote: &Arc<Remote>,
        attached: &mut Sharing,
        id: &Id,
        params: &Value,
    ) -> Result<Accepted, Failure> {
        if *attached != Sharing::Closed {
            let why = "initialize was already called";
            return Err(Failure::new(code::ALREADY_INITIALIZED, why));
        }
        if !(params["protocol"].is_null() || params["protocol"].as_u64().is_some()) {
            return Err(Failure::params("\"protocol\" must be a version number"));
        }
        let terminal = match &params["terminal"] {
            Value::Null => false,
            Value::Bool(terminal) => *terminal,
            _ => return Err(Failure::params("\"terminal\" must be true or false")),
        };
        let mut state = lock(&self.state);
        if state.sharing == Sharing::Closed {
            return Err(Failure::new(
                code::NO_REMOTE,
                format!(
                    "the session here is run by {} (pid {}), which takes no remote",
                    describe_kind(self.record.kind),
                    self.record.pid
                ),
            ));
        }
        if state.yielding.is_some() {
            let why = match state.stopped {
                true => "the session is stopping",
                false => "the session is being taken over",
            };
            return Err(Failure::new(code::NO_REMOTE, why));
        }
        let full = state.sharing == Sharing::Full;
        let terminal = terminal && full;
        remote.terminal.store(terminal, Ordering::Relaxed);
        state.attached += 1;
        remote.number.store(state.attached, Ordering::Relaxed);
        let turn = match state.running {
            Some(Running::Turn(turn)) => Value::from(turn),
            _ => Value::Null,
        };
        remote.respond(
            id,
            json!({
                "protocol": serve::PROTOCOL,
                "atelier": { "version": env!("CARGO_PKG_VERSION") },
                "session": state.snapshot.describe,
                "capabilities": {
                    "steer": full,
                    "interrupt": full,
                    "approvals": true,
                    "questions": true,
                    "images": full,
                    "commands": full,
                    "history": true,
                    "file_changes": full,
                    "command_input": full && crate::tools::terminal::supported(),
                    "queries": if full { &serve::query::METHODS[..] } else { &[] },
                    "approval_timeout": Value::Null,
                    "shared": true,
                    // What a terminal's keys and screens ask for: a front
                    // end asks only where the owner says it answers (one
                    // from before these methods says nothing).
                    "workers": full,
                    "unsteer": full,
                    "loops": full,
                    "typing": full,
                    "stop": full,
                    "restart": full && state.on_restart.is_some(),
                },
                "shared": {
                    "remote": remote.id(),
                    "request_only": !full,
                    "owner": {
                        "pid": self.record.pid,
                        "kind": self.record.kind.name(),
                        "tty": self.record.tty,
                    },
                    "busy": state.busy(),
                    "turn": turn,
                    "remotes": state.remotes.len() + 1,
                },
            }),
        );
        // The turn in progress, from its start; then what is waiting for
        // an answer.
        if let Some(started) = &state.replay.started {
            remote.send(started);
            if state.replay.cut {
                let text = "(the beginning of this turn is not shown: it was too long to keep)";
                let mut params = json!({ "text": text });
                params["turn"] = turn;
                remote.send(&notification("event/notice", params));
            }
            for (line, for_terminal) in &state.replay.lines {
                if !for_terminal || terminal {
                    remote.send(line);
                }
            }
        }
        for pending in state.pending.values() {
            remote.send(&pending.line);
        }
        // What was said while nobody was looking, for a remote that is
        // somebody's screen: here, in the step that makes it a remote, so
        // that whatever the session says from now on comes after it.
        if terminal {
            for line in state.take_missed() {
                remote.send(&line);
            }
            // And what stays true of the session, which those who were
            // attached when it was found out were told then.
            if let Some(text) = &state.standing {
                remote.send(&standing(text));
            }
        }
        state.remotes.insert(remote.id(), Arc::clone(remote));
        state.touch();
        *attached = state.sharing;
        // Program owners never drain the terminal's inbox.
        if !full {
            return Ok(Accepted::Later);
        }
        let name = match params["client"]["name"].as_str() {
            Some(name) => format!(
                "{name} {}",
                params["client"]["version"].as_str().unwrap_or("?")
            ),
            None => "a client".to_string(),
        };
        state.inbox.push_back(Inbound::Joined {
            remote: remote.id(),
            name,
        });
        Ok(Accepted::Later)
    }

    /// A remote went away: whatever it held is let go.
    fn detach(&self, remote: &Remote) {
        let mut state = lock(&self.state);
        state.touch();
        if state.remotes.remove(&remote.id()).is_none() || state.sharing != Sharing::Full {
            return;
        }
        if let Some(keys) = state.command.as_mut()
            && keys.holders.contains(&remote.id())
        {
            keys.queue.push((remote.id(), CommandInput::Detach));
        }
        state.inbox.push_back(Inbound::Left {
            remote: remote.id(),
        });
    }

    /// A remote's answer to a request put to all: for whoever waits.
    fn answered(&self, remote: &Remote, message: &Value) {
        let state = lock(&self.state);
        let pending = message["id"].as_u64().and_then(|id| state.pending.get(&id));
        if let Some(pending) = pending {
            let answer = match message.get("result") {
                Some(result) => Answered::Result(result.clone()),
                None => Answered::Error,
            };
            let _ = pending.answers.send((remote.id(), answer));
        }
    }

    /// Who this owner is and what it has going.
    fn status(&self) -> Value {
        let jobs = crate::tools::bash::job_list();
        let workers = std::env::current_dir().map_or(0, |dir| crate::workers::jobs::active(&dir));
        let state = lock(&self.state);
        let session = &state.snapshot.describe;
        let running = jobs.iter().filter(|j| j.running).count();
        let agents = state.agents.as_ref().map_or(0, |count| count());
        // When the session ends by itself, if nobody comes and nothing
        // starts: only while that time is running.
        let ends_in = state.unattended.as_ref().and_then(|unattended| {
            let quiet = !unattended.standing
                && unattended.looked >= unattended.since
                && state.yielding.is_none()
                && state.quiet(running as u64, workers as u64, agents as u64);
            quiet.then(|| {
                (unattended.since + unattended.after)
                    .saturating_duration_since(Instant::now())
                    .as_secs()
            })
        });
        json!({
            "pid": self.record.pid,
            "started": self.record.started,
            "backend": session["backend"],
            "conversation_id": state.snapshot.status["conversation_id"],
            "model": session["model"],
            "mode": session["mode"],
            "turn": match state.running { Some(Running::Turn(turn)) => Some(turn), _ => None },
            "pending": state.pending.values().next().map(|p| &p.summary),
            "requests": state.pending.values().map(|p| &p.asked).collect::<Vec<_>>(),
            "prompt": state.last_prompt,
            "reply": state.last_reply.chars().take(240).collect::<String>(),
            "error": state.last_error,
            "workers": workers,
            "kind": self.record.kind.name(),
            "since": self.record.since,
            "tty": self.record.tty,
            "version": self.record.version,
            "busy": state.turn || matches!(state.running, Some(Running::Turn(_))),
            "jobs": running,
            "agents": agents,
            "idle_exit": state.unattended.as_ref().map(|u| u.after.as_secs()),
            "ends_in": ends_in,
            "client": state.client,
            // (Not while it is letting go: nobody can attach then.)
            "remote": state.sharing != Sharing::Closed && state.yielding.is_none(),
            "request_only": state.sharing == Sharing::Requests,
            "remotes": state.remotes.len(),
        })
    }

    /// The session was asked for by `by` — or, with `stopped`, asked by it
    /// to end: note it, wake the interface, and see to it that the process
    /// ends even if the interface never lets go.
    fn yield_to(self: &Arc<Self>, by: &str, stopped: bool) {
        let hooks = {
            let mut state = lock(&self.state);
            if state.yielding.is_some() {
                return;
            }
            state.yielding = Some(by.to_string());
            state.stopped = stopped;
            state.on_yield.clone()
        };
        self.let_go(hooks, by, stopped);
    }

    /// `[session] idle_exit`, as the interface of a session with no
    /// terminal reads it while the session is idle: `after` that long with
    /// nobody on the session and nothing going on in it ([`State::quiet`];
    /// `standing`: something of the session's own waits to go on, which
    /// only its interface knows), the session is to end as one that was
    /// asked to (`session/stop`). Returns whether that is now: the
    /// interface then leaves, as it does when the session is asked for.
    /// Looked at and decided in one step, so that a front end attaching
    /// at this moment either stops it or finds a session that is ending.
    pub(super) fn unattended(self: &Arc<Self>, after: Option<Duration>, standing: bool) -> bool {
        let Some(after) = after else {
            lock(&self.state).unattended = None;
            return false;
        };
        let status = self.status();
        let count = |what: &str| status[what].as_u64().unwrap_or(u64::MAX);
        let hooks = {
            let mut state = lock(&self.state);
            let now = Instant::now();
            let quiet = !standing
                && !state.closing
                && state.yielding.is_none()
                && state.quiet(count("jobs"), count("workers"), count("agents"));
            let since = match &state.unattended {
                Some(was) if quiet => was.since,
                _ => now,
            };
            state.unattended = Some(Unattended {
                after,
                standing,
                since,
                looked: now,
            });
            if !quiet || now.duration_since(since) < after {
                return false;
            }
            state.yielding = Some(super::IDLE.to_string());
            state.stopped = true;
            state.on_yield.clone()
        };
        self.let_go(hooks, super::IDLE, true);
        true
    }

    /// The session is on its way out ([`yield_to`](Self::yield_to)): tell
    /// the remotes, wake the interface, and end the process if it has not
    /// ended by itself in a while.
    fn let_go(self: &Arc<Self>, hooks: Vec<Arc<Hook>>, by: &str, stopped: bool) {
        let reason = match (lock(&self.state).restarting, stopped) {
            (true, _) => "restarting",
            (false, true) => "stopped",
            (false, false) => "taken_over",
        };
        self.close_remotes(reason, Some(by));
        for hook in hooks {
            hook();
        }
        let hub = Arc::clone(self);
        let by = by.to_string();
        std::thread::spawn(move || {
            std::thread::sleep(super::YIELD_GRACE);
            let hooks = lock(&hub.state).on_forced_exit.clone();
            for hook in hooks {
                hook();
            }
            eprintln!("{}", super::taken_over_line(&by));
            hub.close();
            // What `main` does on the way out, which this exit skips.
            crate::tools::bash::kill_all();
            crate::workers::jobs::shutdown();
            crate::lsp::kill_all();
            // Whoever takes a session over stops what its owner left
            // running. Nobody comes after a session that was asked to end:
            // it does that itself.
            if stopped {
                super::takeover::stop_own();
            }
            // One that was to restart does, from where it got to.
            hub.restarted();
            // A script's run was cut short, and should hear of it; the
            // others ended as on a quit.
            let status = match hub.record.kind {
                super::Kind::Print => crate::headless::EXIT_ERROR,
                _ => 0,
            };
            std::process::exit(status.into());
        });
    }

    /// Have `hook` start the session again when it is asked to restart
    /// (`session/restart`): by a process that hosts a session in the
    /// background, which is the kind that can — the hook runs once the
    /// session has let go, in this process's last moments.
    pub(super) fn on_restart(&self, hook: Hook) {
        lock(&self.state).on_restart = Some(Arc::new(hook));
    }

    /// Whether the session is on its way out to be started again.
    pub(super) fn restarting(&self) -> bool {
        lock(&self.state).restarting
    }

    /// The conversation the session holds, if it has one, and its mode, as
    /// last published: where one started in its place goes on from.
    pub(super) fn resume_point(&self) -> (Option<String>, Option<String>) {
        let state = lock(&self.state);
        let text = |v: &Value| v.as_str().map(str::to_string);
        (
            text(&state.snapshot.status["conversation_id"]),
            text(&state.snapshot.describe["mode"]),
        )
    }

    /// The session has let go, and was to restart: start it again
    /// ([`on_restart`](Self::on_restart)). Once, whoever gets here first —
    /// the session's own way out, or the exit that does not wait for it.
    pub(super) fn restarted(&self) {
        // Whoever comes second waits until the first has started it.
        let _one = lock(&self.relaunch);
        let hook = {
            let mut state = lock(&self.state);
            if !state.restarting {
                return;
            }
            state.on_restart.take()
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    /// What a restart now would interrupt, each as a few words: a turn, a
    /// command, what the session started and is still running, a request
    /// that waits for its answer. `within`: asked by the session's own
    /// loop, in the command that asks — which is not one it interrupts.
    fn would_interrupt(&self, within: bool) -> Vec<String> {
        let status = self.status();
        let count = |what: &str| status[what].as_u64().unwrap_or(0);
        let many = |n: u64, one: &str, more: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {more}")),
        };
        let state = lock(&self.state);
        let running = match state.running {
            Some(Running::Turn(turn)) => Some(format!("turn {turn}")),
            Some(Running::Busy) if within => None,
            Some(Running::Busy) => Some("a command".to_string()),
            None if state.turn => Some("a turn".to_string()),
            None => None,
        };
        let background = state.snapshot.status["background"].as_u64().unwrap_or(0);
        let asked = state.pending.len() as u64;
        [
            running,
            many(count("jobs"), "background job", "background jobs"),
            many(count("agents"), "subagent", "subagents"),
            many(count("workers"), "worker", "workers"),
            many(
                background,
                "background task of the backend",
                "background tasks of the backend",
            ),
            many(
                asked,
                "request waiting for an answer",
                "requests waiting for an answer",
            ),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// `by` asks for the session to be started again by the process that
    /// hosts it. Refused where nothing can do that, and — unless `force`
    /// — while something would be interrupted, with what
    /// (`data.running`). Otherwise `agreed` is called, and the session
    /// lets go as one that was asked to end: every front end is told it
    /// is restarting, and the host starts it again once it has. `within`:
    /// see [`would_interrupt`](Self::would_interrupt).
    pub(super) fn restart(
        self: &Arc<Self>,
        by: &str,
        force: bool,
        within: bool,
        agreed: impl FnOnce(),
    ) -> Result<(), Failure> {
        if lock(&self.state).on_restart.is_none() {
            return Err(Failure::new(
                rpc::code::METHOD_NOT_FOUND,
                "only a session that runs in the background restarts itself: this one is \
                 restarted where it runs, by quitting it and starting atelier again",
            ));
        }
        let running = self.would_interrupt(within);
        if !force && !running.is_empty() {
            return Err(Failure {
                code: code::TURN_RUNNING,
                message: format!(
                    "not restarted: it would interrupt {}. Ask again with force to restart \
                     all the same, or once that is over",
                    running.join(", ")
                ),
                data: Some(json!({ "running": running })),
            });
        }
        let hooks = {
            let mut state = lock(&self.state);
            if state.yielding.is_some() || state.closing {
                return Err(Failure::new(code::NO_REMOTE, "the session is ending"));
            }
            agreed();
            state.yielding = Some(by.to_string());
            state.stopped = true;
            state.restarting = true;
            state.on_yield.clone()
        };
        self.let_go(hooks, by, true);
        Ok(())
    }

    /// `text` stays true of the session from now on (the program it runs
    /// has been replaced on disk): every terminal on it is told now, and
    /// each that attaches later is told as it does.
    pub(super) fn standing(&self, text: &str) {
        let targets = {
            let mut state = lock(&self.state);
            state.standing = Some(text.to_string());
            state.targets(true)
        };
        let line = standing(text);
        for remote in targets {
            remote.send(&line);
        }
    }

    /// Tell the remotes the session is over for them, and let them go.
    fn close_remotes(&self, reason: &str, by: Option<&str>) {
        let remotes = std::mem::take(&mut lock(&self.state).remotes);
        let mut closed = json!({ "reason": reason });
        if let Some(by) = by {
            closed["by"] = Value::from(by);
        }
        let line = notification("session/closed", closed);
        for remote in remotes.values() {
            remote.send(&line);
            remote.close();
        }
    }

    pub(super) fn yielding(&self) -> Option<String> {
        lock(&self.state).yielding.clone()
    }

    /// Whether what [`yielding`](Self::yielding) reports is a request to
    /// end the session rather than to hand it over.
    pub(super) fn stopped(&self) -> bool {
        lock(&self.state).stopped
    }

    pub(super) fn on_yield(&self, hook: Hook) {
        lock(&self.state).on_yield.push(Arc::new(hook));
    }

    pub(super) fn on_forced_exit(&self, hook: Hook) {
        lock(&self.state).on_forced_exit.push(Arc::new(hook));
    }

    pub(super) fn set_turn(&self, running: bool) {
        lock(&self.state).turn = running;
    }

    pub(super) fn watch_agents(&self, count: Box<dyn Fn() -> usize + Send + Sync>) {
        lock(&self.state).agents = Some(count);
    }

    pub(super) fn note_client(&self, name: &str) {
        lock(&self.state).client = Some(name.to_string());
    }

    /// The process is on its way out: the remotes are told, the socket
    /// goes now, the claim when the process does.
    pub(super) fn close(&self) {
        self.close_remotes("ended", None);
        self.closed.store(true, Ordering::Release);
        if let Some(path) = &self.socket {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A kind of run, in the words of a refusal.
fn describe_kind(kind: super::Kind) -> &'static str {
    match kind {
        super::Kind::Terminal => "a terminal interface that is not up yet",
        super::Kind::Managed => "a background session that is starting or closing",
        super::Kind::Repl => "the line REPL",
        super::Kind::Print => "a --print run",
        super::Kind::Serve => "atelier serve",
        super::Kind::Acp => "atelier acp",
    }
}

/// The front's side: what the interface that owns the session does here.
impl Hub {
    /// The interface takes remotes from now on: it will look at the
    /// [inbox](Self::inbox) and report through [`event`](Self::event).
    pub(super) fn serve_remotes(&self) {
        lock(&self.state).sharing = Sharing::Full;
    }

    pub(super) fn enable_requests(&self) -> Result<()> {
        anyhow::ensure!(
            matches!(
                self.record.kind,
                super::Kind::Print | super::Kind::Serve | super::Kind::Acp
            ),
            "--manager-requests needs a print, serve or ACP session"
        );
        anyhow::ensure!(
            self.socket.is_some(),
            "--manager-requests needs the session socket"
        );
        let mut state = lock(&self.state);
        anyhow::ensure!(
            !state.closing && state.yielding.is_none() && state.sharing != Sharing::Full,
            "this session cannot enable --manager-requests"
        );
        state.sharing = Sharing::Requests;
        Ok(())
    }

    pub(super) fn closing(&self) -> bool {
        lock(&self.state).closing
    }

    /// How many remotes are attached.
    pub(super) fn remotes(&self) -> usize {
        lock(&self.state).remotes.len()
    }

    /// How many of them show the session as a terminal does: somebody is
    /// reading, where one that only sends a message and goes is not.
    pub(super) fn viewers(&self) -> usize {
        lock(&self.state).targets(true).len()
    }

    /// Whether the user of an attached remote has a line under way.
    pub(super) fn typing(&self) -> bool {
        let state = lock(&self.state);
        state.typing.iter().any(|r| state.remotes.contains_key(r))
    }

    /// Leave the session as it is now, for what is answered without it.
    /// When what it is has changed — the model, the mode, the tools, or
    /// the conversation it holds — the remotes are told
    /// (`session/updated`), whoever changed it.
    pub(super) fn publish(&self, snapshot: Snapshot) {
        let (line, targets) = {
            let mut state = lock(&self.state);
            // (The first look at the session replaces nothing.)
            let replaced = match state.snapshot.status.is_object() {
                true => state.snapshot.held().replaced_by(&snapshot.held()),
                false => None,
            };
            // A cleared conversation must lose its dashboard excerpts
            // and any in-memory CLI reply along with its transcript.
            if replaced.is_some()
                || (snapshot.history.is_empty()
                    && snapshot.codex_thread.is_none()
                    && snapshot.claude_session.is_none())
            {
                state.last_prompt.clear();
                state.last_reply.clear();
                state.last_error.clear();
            }
            let changed = replaced.is_some() || state.snapshot.describe != snapshot.describe;
            state.snapshot = snapshot;
            if !changed || state.remotes.is_empty() {
                return;
            }
            // What the remotes show of the conversation is no longer what
            // the session holds: said, for them to read it again.
            let mut params = state.snapshot.status.clone();
            if let Some(replaced) = replaced {
                params["conversation"] = Value::from(replaced.name());
            }
            (
                notification("session/updated", params),
                state.targets(false),
            )
        };
        for remote in targets {
            remote.send(&line);
        }
    }

    /// What remotes asked for since last looked.
    pub(super) fn inbox(&self) -> Vec<Inbound> {
        lock(&self.state).inbox.drain(..).collect()
    }

    /// The front end put a message a remote sent to the turn
    /// ([`Inbound::Steer`]) in its queue.
    pub(super) fn steer_placed(&self) {
        let mut state = lock(&self.state);
        state.unplaced = state.unplaced.saturating_sub(1);
    }

    /// Whether every message answered as queued for a turn is in the front
    /// end's queue. Between the answer and the front end's next look at
    /// [`inbox`](Self::inbox) it is not, and a turn that took its queue then
    /// would leave behind a message its sender was told it had.
    pub(super) fn steers_placed(&self) -> bool {
        lock(&self.state).unplaced == 0
    }

    fn remote(&self, id: u64) -> Option<Arc<Remote>> {
        lock(&self.state).remotes.get(&id).cloned()
    }

    pub(super) fn respond(&self, remote: u64, id: &Id, result: Value) {
        if let Some(remote) = self.remote(remote) {
            remote.respond(id, result);
        }
    }

    pub(super) fn fail(&self, remote: u64, id: &Id, failure: Failure) {
        if let Some(remote) = self.remote(remote) {
            remote.fail(id, failure);
        }
    }

    /// The refusal for a request that found the session busy after all.
    pub(super) fn fail_busy(&self, remote: u64, id: &Id) {
        let running = lock(&self.state).running.unwrap_or(Running::Busy);
        self.fail(remote, id, busy(running));
    }

    /// What a remote asked for is done, and it was not a turn: the session
    /// is free again.
    pub(super) fn release(&self) {
        let mut state = lock(&self.state);
        if matches!(state.running, Some(Running::Busy)) {
            state.running = None;
        }
        state.touch();
    }

    /// A turn starts, with the prompt `text` from `by`. Returns its id.
    /// `answer` is the remote's request that started it, when one did: it
    /// is answered — with the turn's id added — before anybody hears of
    /// the turn.
    pub(super) fn begin_turn(
        &self,
        text: &str,
        by: Option<u64>,
        answer: Option<(&Id, Value)>,
    ) -> u64 {
        let (turn, started, targets) = {
            let mut state = lock(&self.state);
            state.turns += 1;
            state.last_prompt = text.chars().take(240).collect();
            state.last_reply.clear();
            state.last_error.clear();
            let turn = state.turns;
            state.running = Some(Running::Turn(turn));
            state.queued = 0;
            state.touch();
            let started = json!({ "turn": turn, "text": text, "from": origin(by) });
            let started = notification("turn/started", started);
            state.replay = Replay {
                started: Some(started.clone()),
                ..Replay::default()
            };
            (turn, started, state.targets(false))
        };
        if let (Some(remote), Some((id, mut result))) = (by, answer) {
            result["turn"] = Value::from(turn);
            if let Some(remote) = targets.iter().find(|r| r.id() == remote) {
                remote.respond(id, result);
            }
        }
        for remote in targets {
            remote.send(&started);
        }
        turn
    }

    /// The turn is over: `ended` is `turn/ended`'s params, `snapshot` the
    /// session after it. One step, so that a remote attaching now gets the
    /// turn either as events or as history, never both.
    pub(super) fn end_turn(&self, ended: Value, snapshot: Snapshot) {
        let targets = {
            let mut state = lock(&self.state);
            if let Some(error) = ended["error"].as_str() {
                state.last_error = error.chars().take(240).collect();
            }
            state.running = None;
            state.queued = 0;
            state.replay = Replay::default();
            state.snapshot = snapshot;
            state.touch();
            state.targets(false)
        };
        let line = notification("turn/ended", ended);
        for remote in targets {
            remote.send(&line);
        }
    }

    /// Something the session reports, for every remote: `event/<kind>` of
    /// the running turn (kept for whoever attaches during it), of a
    /// remote's command, or — between the two — `event/idle`. `terminal`:
    /// only for remotes that show a command's terminal.
    pub(super) fn event(&self, kind: &str, mut params: Value, terminal: bool) {
        let (line, targets) = {
            let mut state = lock(&self.state);
            let line = match state.running {
                Some(Running::Turn(turn)) => {
                    if kind == "text"
                        && let Some(text) = params["text"].as_str()
                    {
                        let limit: usize =
                            if self.record.kind == super::Kind::Managed && !state.snapshot.stored {
                                64 * 1024
                            } else {
                                1024
                            };
                        let left = limit.saturating_sub(state.last_reply.len());
                        if left > 0 {
                            state
                                .last_reply
                                .push_str(&text[..text.floor_char_boundary(left)]);
                            if text.len() > left {
                                state.last_reply.push('…');
                            }
                        }
                    }
                    params["turn"] = Value::from(turn);
                    notification(&format!("event/{kind}"), params)
                }
                Some(Running::Busy) => notification(&format!("event/{kind}"), params),
                None => {
                    params["kind"] = Value::from(kind);
                    // Nobody reads it. Where the remotes are the session's
                    // only screens, a line for its user — a job that
                    // ended, a message from another instance — is kept
                    // for whoever looks next.
                    if self.record.kind == super::Kind::Managed
                        && matches!(kind, "info" | "notice")
                        && state.targets(true).is_empty()
                    {
                        if state.missed.len() >= MISSED {
                            state.missed.pop_front();
                        }
                        state.missed.push_back((Instant::now(), params.clone()));
                    }
                    if state.remotes.is_empty() {
                        return;
                    }
                    notification("event/idle", params)
                }
            };
            if matches!(state.running, Some(Running::Turn(_))) {
                // What a command printed on its terminal is for whoever
                // was looking: it may hold the echo of what was typed to
                // it, and is kept nowhere.
                if kind != "command_output" {
                    state.replay.push(&line, terminal);
                }
                if kind == "delivered" {
                    state.queued = state.queued.saturating_sub(1);
                }
                // What waited for the turn was dropped, at the owner's
                // terminal or for a remote (`turn/unsteer`).
                if kind == "dropped" {
                    state.queued = 0;
                }
            }
            (line, state.targets(terminal))
        };
        for remote in targets {
            remote.send(&line);
        }
    }

    /// Put `method` (`approval/request`, `question/request`) to every
    /// remote, now and as they attach, until it is [settled](Self::settle).
    pub(super) fn request(&self, method: &str, mut params: Value) -> Asked {
        let (tx, answers) = mpsc::channel();
        let (id, line, targets) = {
            let mut state = lock(&self.state);
            state.requests += 1;
            let id = state.requests;
            if let Some(Running::Turn(turn)) = state.running {
                params["turn"] = Value::from(turn);
            }
            let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            let line = line.to_string();
            let (kind, title) = if method == "question/request" {
                ("question", &params["question"])
            } else {
                ("approval", &params["tool"])
            };
            let title: String = title
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(240)
                .collect();
            let pending = Pending {
                summary: json!({"id": id, "kind": kind, "title": title}),
                asked: asked(id, kind, &params),
                line: line.clone(),
                answers: tx,
            };
            state.pending.insert(id, pending);
            (id, line, state.targets(false))
        };
        for remote in targets {
            remote.send(&line);
        }
        Asked { id, answers }
    }

    /// The request `id` has its answer, from `by`: nobody else is asked
    /// any more, and all are told (`request/cancelled`, with `how` it went).
    pub(super) fn settle(&self, id: u64, by: Option<u64>, how: Value) {
        let targets = {
            let mut state = lock(&self.state);
            if state.pending.remove(&id).is_none() {
                return;
            }
            state.targets(false)
        };
        let mut cancelled = json!({ "id": id, "reason": "answered", "by": origin(by) });
        if let (Some(fields), Some(more)) = (cancelled.as_object_mut(), how.as_object()) {
            fields.extend(more.clone());
        }
        let line = notification("request/cancelled", cancelled);
        for remote in targets {
            remote.send(&line);
        }
    }

    /// What the running command has to tell, for the remotes that show
    /// its terminal. Its start opens the queue `command/input` fills.
    pub(super) fn command_event(&self, event: &CommandEvent) {
        match event {
            CommandEvent::Started {
                command,
                interactive,
            } => {
                lock(&self.state).command = Some(Keys::default());
                let started = json!({ "command": command, "interactive": interactive });
                self.event("command_started", started, true);
            }
            CommandEvent::Output(bytes) => {
                // Whole characters only; the start of one waits for its end.
                let data: Vec<u8> = {
                    let mut state = lock(&self.state);
                    let Some(keys) = state.command.as_mut() else {
                        return;
                    };
                    keys.partial.extend_from_slice(bytes);
                    let whole = match std::str::from_utf8(&keys.partial) {
                        Err(e) if e.error_len().is_none() => e.valid_up_to(),
                        _ => keys.partial.len(),
                    };
                    keys.partial.drain(..whole).collect()
                };
                if !data.is_empty() {
                    let data = String::from_utf8_lossy(&data);
                    self.event("command_output", json!({ "data": data }), true);
                }
            }
            CommandEvent::InputWanted { prompt } => {
                self.event("input_wanted", json!({ "prompt": prompt }), true);
            }
            CommandEvent::Ended => {
                lock(&self.state).command = None;
                self.event("command_ended", json!({}), true);
            }
        }
    }

    /// What the command is to be given: `local`, the owner's own keys, and
    /// what the remotes typed. Several front ends may hold the keyboard at
    /// once; the command is told it is taken by the first and given back
    /// by the last.
    pub(super) fn command_input(&self, local: Vec<CommandInput>) -> Vec<CommandInput> {
        let mut state = lock(&self.state);
        let Some(keys) = state.command.as_mut() else {
            return local;
        };
        let remote = std::mem::take(&mut keys.queue);
        if local.is_empty() && remote.is_empty() {
            return local;
        }
        let all = local.into_iter().map(|i| (0, i)).chain(remote);
        let mut out = Vec::new();
        for (who, input) in all {
            match input {
                CommandInput::Attach => {
                    if keys.holders.insert(who) && keys.holders.len() == 1 {
                        out.push(CommandInput::Attach);
                    }
                }
                CommandInput::Detach => {
                    if keys.holders.remove(&who) && keys.holders.is_empty() {
                        out.push(CommandInput::Detach);
                    }
                }
                other => out.push(other),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn adds to the conversation a session holds, and a compaction
    /// shortens it; only what leaves the session with another one — or
    /// with none — replaces it.
    #[test]
    fn what_replaces_the_conversation_a_session_holds() {
        let held = |conversation: Option<&str>, empty: bool| Held {
            conversation: conversation.map(str::to_string),
            empty,
        };
        let fresh = held(None, true);
        let one = held(Some("one"), false);
        // The first turn (saved, or of a session that saves nothing), the
        // turns after it, and a look that finds nothing changed.
        assert_eq!(fresh.replaced_by(&one), Some(Replaced::Switched));
        assert_eq!(fresh.replaced_by(&held(None, false)), None);
        assert_eq!(one.replaced_by(&one), None);
        assert_eq!(fresh.replaced_by(&fresh), None);
        // `/new`, where conversations are saved and where they are not.
        assert_eq!(one.replaced_by(&fresh), Some(Replaced::New));
        assert_eq!(held(None, false).replaced_by(&fresh), Some(Replaced::New));
        // `/resume`, `/fork`; a rewind to before the first prompt.
        let two = held(Some("two"), false);
        assert_eq!(one.replaced_by(&two), Some(Replaced::Switched));
        assert_eq!(
            one.replaced_by(&held(Some("rewound"), true)),
            Some(Replaced::Switched)
        );
        assert_eq!(Replaced::New.name(), "new");
        assert_eq!(Replaced::Switched.name(), "switched");
    }

    fn hub() -> Arc<Hub> {
        let record = Record {
            pid: std::process::id(),
            started: String::new(),
            since: 0,
            kind: super::super::Kind::Terminal,
            tty: None,
            socket: None,
            version: String::new(),
        };
        Hub::start(record, None)
    }

    #[test]
    fn a_turns_events_are_kept_up_to_a_size_and_its_start_always() {
        let mut replay = Replay {
            started: Some("start".into()),
            ..Replay::default()
        };
        let line = "x".repeat(REPLAY_BYTES / 4);
        for _ in 0..3 {
            replay.push(&line, false);
        }
        assert_eq!((replay.lines.len(), replay.cut), (3, false));
        replay.push(&line, false);
        replay.push(&line, true);
        // The oldest went; what is kept fits, and its start is still there.
        assert!(replay.cut);
        assert_eq!(replay.lines.len(), 4);
        assert!(replay.bytes <= REPLAY_BYTES);
        assert_eq!(replay.started.as_deref(), Some("start"));
        assert!(replay.lines.back().unwrap().1);
    }

    #[test]
    fn events_outside_a_turn_are_kept_for_nobody() {
        let hub = hub();
        hub.event("info", json!({"text": "nobody hears this"}), false);
        assert!(lock(&hub.state).replay.lines.is_empty());
        let turn = hub.begin_turn("hello", None, None);
        assert_eq!(turn, 1);
        hub.event("text", json!({"text": "hi"}), false);
        hub.event("delivered", json!({"text": "more"}), false);
        {
            let state = lock(&hub.state);
            let started: Value =
                serde_json::from_str(state.replay.started.as_ref().unwrap()).unwrap();
            assert_eq!(
                started["params"],
                json!({"turn": 1, "text": "hello", "from": "terminal"})
            );
            let first: Value = serde_json::from_str(&state.replay.lines[0].0).unwrap();
            assert_eq!(first["method"], "event/text");
            assert_eq!(first["params"], json!({"turn": 1, "text": "hi"}));
            assert_eq!(state.replay.lines.len(), 2);
        }
        hub.end_turn(json!({"turn": 1}), Snapshot::default());
        let state = lock(&hub.state);
        assert!(state.replay.started.is_none() && state.replay.lines.is_empty());
        assert!(state.running.is_none());
    }

    /// Several front ends may hold a command's keyboard: the command is
    /// told it is taken by the first and given back by the last, and gets
    /// every key in between.
    #[test]
    fn the_keyboard_is_the_commands_while_anybody_holds_it() {
        let hub = hub();
        // Without a command there is nothing to merge with.
        assert!(hub.command_input(Vec::new()).is_empty());
        hub.command_event(&CommandEvent::Started {
            command: "read x",
            interactive: false,
        });
        let typed = |hub: &Hub, who: u64, input: CommandInput| {
            lock(&hub.state)
                .command
                .as_mut()
                .unwrap()
                .queue
                .push((who, input));
        };
        let names = |inputs: Vec<CommandInput>| -> Vec<String> {
            inputs
                .iter()
                .map(|i| match i {
                    CommandInput::Attach => "attach".to_string(),
                    CommandInput::Detach => "detach".to_string(),
                    CommandInput::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
                    CommandInput::Resize { .. } => "resize".to_string(),
                })
                .collect()
        };
        typed(&hub, 2, CommandInput::Attach);
        typed(&hub, 2, CommandInput::Bytes(b"a".to_vec()));
        // The owner's terminal takes it too: the command already knows.
        let out = hub.command_input(vec![CommandInput::Attach]);
        assert_eq!(names(out), ["attach", "a"]);
        typed(&hub, 2, CommandInput::Detach);
        assert!(names(hub.command_input(Vec::new())).is_empty());
        let out = hub.command_input(vec![
            CommandInput::Bytes(b"b".to_vec()),
            CommandInput::Detach,
        ]);
        assert_eq!(names(out), ["b", "detach"]);
        // Given back twice is given back once.
        assert!(names(hub.command_input(vec![CommandInput::Detach])).is_empty());
        hub.command_event(&CommandEvent::Ended);
        assert!(lock(&hub.state).command.is_none());
    }

    #[test]
    fn a_request_is_pending_until_it_is_settled() {
        let hub = hub();
        let asked = hub.request("approval/request", json!({"tool": "bash"}));
        assert_eq!(asked.id, 1);
        assert!(lock(&hub.state).pending.contains_key(&1));
        hub.settle(asked.id, Some(2), json!({"decision": "once"}));
        assert!(lock(&hub.state).pending.is_empty());
        // Settled once.
        hub.settle(asked.id, None, json!({"decision": "deny"}));
        assert_eq!(origin(Some(2)), "remote-2");
        assert_eq!(origin(None), "terminal");
    }

    /// What a session asks is in its status, whole where it is short and
    /// bounded where it is not: nobody has to attach to read it.
    #[test]
    fn a_status_lists_what_is_asked_without_anyone_attaching() {
        let hub = hub();
        assert_eq!(hub.status()["requests"], json!([]));
        let question = json!({
            "question": "Which branch?",
            "options": [{"label": "main"}, {"label": "next", "description": "the newer one"}],
            "multi_select": false,
            "allow_other": true,
        });
        let first = hub.request("question/request", question.clone());
        let long = "x".repeat(ASKED_CHARS + 50);
        let second = hub.request(
            "approval/request",
            json!({"tool": "write", "arguments": {"path": "a", "content": long}, "risk": []}),
        );
        let status = hub.status();
        assert_eq!(status["pending"]["id"], first.id);
        let listed = status["requests"].as_array().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(
            listed[0],
            json!({"id": first.id, "kind": "question", "params": question})
        );
        assert_eq!(listed[1]["id"], second.id);
        assert_eq!(listed[1]["kind"], "approval");
        assert_eq!(listed[1]["clipped"], true);
        assert_eq!(listed[1]["params"]["tool"], "write");
        let arguments = listed[1]["params"]["arguments"].as_str().unwrap();
        assert_eq!(arguments.chars().count(), ASKED_CHARS);
        assert!(arguments.starts_with(r#"{"content":"xxx"#), "{arguments}");
        hub.settle(first.id, None, json!({"declined": true}));
        let status = hub.status();
        assert_eq!(status["requests"].as_array().unwrap().len(), 1);
        assert_eq!(status["requests"][0]["id"], second.id);
    }

    #[test]
    fn requests_only_replays_pending_without_giving_the_remote_control() {
        fn read(client: &mut BufReader<UnixStream>) -> Value {
            let mut line = String::new();
            client.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }
        fn call(client: &mut BufReader<UnixStream>, method: &str) -> Value {
            let request = json!({"id":42,"method":method,"params":{"terminal":true}});
            writeln!(client.get_mut(), "{request}").unwrap();
            read(client)
        }

        let mut hub = hub();
        let owner = Arc::get_mut(&mut hub).unwrap();
        owner.record.kind = super::super::Kind::Serve;
        assert!(owner.enable_requests().is_err());
        // Feed each connection directly with a socket pair.
        owner.socket = Some(PathBuf::from("test-socket"));
        assert_eq!(owner.status()["remote"], false);
        owner.enable_requests().unwrap();
        owner.set_turn(true);
        owner.publish(Snapshot {
            history: vec![json!({"text":"start"})],
            stored: true,
            ..Default::default()
        });
        let status = owner.status();
        assert_eq!(status["remote"], true);
        assert_eq!(status["request_only"], true);
        let asked = owner.request("question/request", json!({"question":"which?"}));
        for number in 1..=2 {
            let (server, client) = UnixStream::pair().unwrap();
            client.set_read_timeout(Some(ANSWER)).unwrap();
            let mut client = BufReader::new(client);
            let owner = Arc::clone(&hub);
            let server = std::thread::spawn(move || owner.connection(server));
            // A status probe cannot answer a request before attaching.
            let answer = json!({"id":asked.id, "result":{"text":"chosen"}});
            writeln!(client.get_mut(), "{answer}").unwrap();
            let hello = call(&mut client, "initialize");
            assert_eq!(hello["result"]["shared"]["request_only"], true);
            let caps = &hello["result"]["capabilities"];
            assert_eq!(caps["queries"], json!([]));
            for key in [
                "steer",
                "interrupt",
                "images",
                "commands",
                "command_input",
                "workers",
                "unsteer",
                "loops",
                "typing",
                "stop",
            ] {
                assert_eq!(caps[key], false, "{key}");
            }
            let pending = read(&mut client);
            assert_eq!(pending["method"], "question/request");
            assert_eq!(pending["id"], asked.id);
            assert!(asked.answers.try_recv().is_err());
            for method in [
                "settings/get",
                "models/list",
                "command/input",
                "session/yield",
            ] {
                let reply = call(&mut client, method);
                assert_eq!(reply["error"]["code"], rpc::code::METHOD_NOT_FOUND);
            }
            let status = call(&mut client, "session/status");
            assert_eq!(status["result"]["busy"], true);
            let history = call(&mut client, "session/history");
            assert_eq!(history["result"]["items"][0]["text"], "start");
            if number == 2 {
                writeln!(client.get_mut(), "{answer}").unwrap();
                let (by, answer) = asked.answers.recv_timeout(ANSWER).unwrap();
                assert_eq!(by, number);
                assert!(matches!(answer, Answered::Result(v) if v["text"] == "chosen"));
            }
            assert_eq!(call(&mut client, "shutdown")["result"], json!({}));
            server.join().unwrap();
            assert_eq!(hub.remotes(), 0);
            assert!(hub.inbox().is_empty());
        }
    }

    /// What a session with no terminal said while nobody was looking is
    /// given to the terminal that attaches in the step that attaches it:
    /// it comes before whatever the session says next, however long the
    /// session's interface takes to notice the newcomer. A program that
    /// was attached meanwhile was sent the lines as they came, and takes
    /// them from nobody.
    #[test]
    fn what_nobody_heard_comes_before_what_is_said_next() {
        fn read(client: &mut BufReader<UnixStream>) -> Value {
            let mut line = String::new();
            client.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }
        fn attach(hub: &Arc<Hub>, terminal: bool) -> BufReader<UnixStream> {
            let (server, client) = UnixStream::pair().unwrap();
            client.set_read_timeout(Some(ANSWER)).unwrap();
            let mut client = BufReader::new(client);
            let owner = Arc::clone(hub);
            std::thread::spawn(move || owner.connection(server));
            let request = json!({"id":1,"method":"initialize","params":{"terminal":terminal}});
            writeln!(client.get_mut(), "{request}").unwrap();
            let hello = read(&mut client);
            assert_eq!(hello["result"]["shared"]["request_only"], false, "{hello}");
            client
        }
        let said = |text: &str| json!({ "text": text });

        let mut hub = hub();
        let owner = Arc::get_mut(&mut hub).unwrap();
        owner.record.kind = super::super::Kind::Managed;
        owner.socket = Some(PathBuf::from("test-socket"));
        owner.serve_remotes();
        hub.event("info", said("one"), false);
        let mut program = attach(&hub, false);
        hub.event("notice", said("two"), false);
        let heard = read(&mut program);
        assert_eq!(heard["params"], json!({"kind": "notice", "text": "two"}));
        assert_eq!(lock(&hub.state).missed.len(), 2);

        // The terminal is told at once — nobody has looked at the inbox,
        // where its arrival waits — and then what is said from here on.
        let mut terminal = attach(&hub, true);
        hub.event("info", said("three"), false);
        for (kind, text, kept) in [
            ("info", "one", true),
            ("notice", "two", true),
            ("info", "three", false),
        ] {
            let heard = read(&mut terminal);
            assert_eq!(heard["method"], "event/idle", "{heard}");
            assert_eq!(heard["params"]["kind"], kind, "{heard}");
            assert_eq!(heard["params"]["text"], text, "{heard}");
            assert_eq!(heard["params"]["ago_ms"].is_u64(), kept, "{heard}");
        }
        // Somebody is looking now: nothing more is kept, and the program
        // heard the third line too.
        assert!(lock(&hub.state).missed.is_empty());
        assert_eq!(read(&mut program)["params"]["text"], "three");
        assert_eq!(hub.inbox().len(), 2);
    }

    /// A message a remote sends to a turn is answered for at once, and is
    /// on its way until the front end says it has it in its queue — taking
    /// it out of the inbox is not that yet. A turn that takes its queue
    /// waits for that.
    #[test]
    fn a_steered_message_is_on_its_way_until_the_front_end_has_queued_it() {
        let mut hub = hub();
        let owner = Arc::get_mut(&mut hub).unwrap();
        owner.record.kind = super::super::Kind::Managed;
        owner.socket = Some(PathBuf::from("test-socket"));
        owner.serve_remotes();
        let (server, client) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(ANSWER)).unwrap();
        let mut client = BufReader::new(client);
        let served = Arc::clone(&hub);
        std::thread::spawn(move || served.connection(server));
        // The answer to a request, past what the session says meanwhile.
        let mut call = |id: u64, method: &str, params: Value| {
            let request = json!({"id": id, "method": method, "params": params});
            writeln!(client.get_mut(), "{request}").unwrap();
            loop {
                let mut line = String::new();
                client.read_line(&mut line).unwrap();
                let heard: Value = serde_json::from_str(&line).unwrap();
                if heard["id"] == id {
                    return heard;
                }
            }
        };
        call(1, "initialize", json!({"terminal": true}));
        assert!(hub.steers_placed());

        let turn = hub.begin_turn("hold", None, None);
        for (id, text) in [(2, "one"), (3, "two")] {
            let queued = call(id, "turn/steer", json!({ "text": text }));
            assert_eq!(queued["result"]["turn"], turn, "{queued}");
            assert!(!hub.steers_placed());
        }
        // Out of the inbox, and in nobody's queue yet.
        let steered = |inbound: &Inbound| matches!(inbound, Inbound::Steer { .. });
        assert_eq!(hub.inbox().into_iter().filter(steered).count(), 2);
        assert!(!hub.steers_placed());
        hub.steer_placed();
        assert!(!hub.steers_placed());
        hub.steer_placed();
        assert!(hub.steers_placed());
        // One more than was sent changes nothing.
        hub.steer_placed();
        assert!(hub.steers_placed());
    }
}
