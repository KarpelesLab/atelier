//! The terminal interface as a remote: a second front end of a session
//! another atelier owns (see [`crate::own`], and "A session shared with its
//! terminal" in `docs/protocol.md` for what is said on the wire).
//!
//! It is the interface of [`super`] — the same input line, status strip
//! and scrollback, drawn by the same [`Renderer`] — with the owner's socket
//! where the session would be. Nothing is opened here: no configuration is
//! read, no instance joins the coordinator, no hook runs. What is typed is
//! sent to the owner and served there, in the owner's process, as if typed
//! at its terminal; what the session reports comes back as events and is
//! drawn as a turn of this terminal's own would be.
//!
//! - **A line** is a prompt or a slash command, for the owner to tell
//!   (`command/run` with `start`), or — while a turn runs — a message for
//!   that turn (`turn/steer`). A command typed during a turn waits here
//!   for its end, with whatever is typed behind it, as at the owner's
//!   terminal: lines are served in the order they were typed.
//! - **Ctrl-C** on an empty line does one thing, the first there is to do:
//!   it drops what is waiting — here, and what this terminal sent to the
//!   turn that the turn has not taken (`turn/unsteer`) — or else stops the
//!   running turn (`turn/interrupt`), or else, between turns, ends the
//!   `/loop`s (`loops/stop`).
//! - **The screens** are this terminal's own, over what the owner answers:
//!   `/config` is [`config`]'s settings screen on `settings/get`, saved
//!   with `settings/set`; `/workers` is [`workers`](super::workers)'s
//!   review screen on `workers/list` and `workers/view`. The session goes
//!   on behind a screen, which says so in its title ([`Link::behind`]).
//! - **A line under way** — text on the input line, a screen open — is
//!   said to the owner (`session/typing`), which starts no turn of its own
//!   meanwhile: no `/loop` fires under this terminal's fingers either.
//! - **An approval or a question** is put to every front end; answered
//!   here it is answered for all, and answered elsewhere it is taken down
//!   here with a line saying where.
//! - **Ctrl-T** hands the keyboard to the running command, as it does at
//!   the owner's terminal (`command/input`).
//! - **Ctrl-D**, `/quit`, `/detach` or closing the terminal leave. The
//!   session is not this terminal's: it and everything in it go on.
//! - **`/stop`** ends the session for everybody (`session/stop`): what
//!   quitting at the owner's own terminal does, in the middle of a turn
//!   too.
//! - **When the owner ends**, this says how and exits. The saved session is
//!   there for `atelier --continue`.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::config::{self, Behind, Change};
use super::term::{self, Event, Key};
use super::workers::{Review, Step};
use super::{
    CommandNews, KEY_POLL, KeyAction, PROMPT, RawGuard, Renderer, SPINNER_TICK, TYPING_POLL,
    approval_key, complete, host, line, question_key, truncate_tail_head,
};
use crate::agent::Approval;
use crate::own::Live;
use crate::own::remote::Replaced;
use crate::serve::code::{NO_TURN, TURN_RUNNING};
use crate::tools::ask::{Answer, Question};
use crate::tools::terminal::CommandInput;

/// How long the owner has to answer the handshake.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// How much of the conversation so far is shown on attaching.
pub(super) const HISTORY: usize = 200;
/// How long a terminal waits for a session that restarts to be there
/// again: the old process is given its time to let go, and the new one
/// has its servers to connect.
const RESTART_WAIT: Duration = Duration::from_secs(60);
/// How often it looks for it.
const RESTART_POLL: Duration = Duration::from_millis(100);
/// How long the directory may be nobody's, once the old process is gone,
/// before the wait is given up: the process that takes its place claims
/// the session first thing, so none is coming.
const RESTART_NOBODY: Duration = Duration::from_secs(10);
/// How long a line the owner was too busy to take waits before it is sent
/// again.
const AGAIN: Duration = Duration::from_millis(200);
/// The least time between two looks at what the strip shows, when it is
/// what the session reports between turns that makes it stale.
const STRIP: Duration = Duration::from_millis(500);

/// Something asked of the owner that needs the session to itself: one at
/// a time, and between turns.
enum Ask {
    /// A line for it to serve as typed (`command/run`).
    Line(String),
    /// The settings, to put the settings screen up on (`settings/get`).
    Config,
    /// A row the settings screen changed (`settings/set`).
    Save { label: &'static str, params: Value },
    /// The jobs and the results, to put the review screen up on
    /// (`workers/list`) with this entry under the cursor.
    Workers { selected: Option<String> },
    /// A report for the review screen (`workers/view`).
    View { view: &'static str, id: String },
    /// `loops/stop`: Ctrl-C between turns.
    Loops,
}

impl Ask {
    /// Whether a screen of this terminal waits for the answer.
    fn screen(&self) -> bool {
        matches!(self, Ask::Config | Ask::Workers { .. } | Ask::View { .. })
    }
}

/// What a request sent to the owner was, for when its answer comes.
enum Sent {
    Ask(Ask),
    /// A message for the running turn (`turn/steer`).
    Steer(String),
    /// `turn/interrupt`.
    Interrupt,
    /// `turn/unsteer`, sent with this many lines dropped here.
    Unsteer {
        local: usize,
    },
    /// `session/status`, asked to redraw the strip.
    Status,
    /// `session/stop`: the owner's answer is the session closing.
    Stop,
    /// `session/restart`: the owner's answer is the session closing, to
    /// be there again.
    Restart,
    /// `owner/status`, for what the strip says of the owner's jobs.
    Owner,
    /// `commands/list`, for the names Tab completes.
    Commands,
    /// `session/history`, asked because the session holds another
    /// conversation than the one shown here.
    History,
}

/// What the owner says it answers, of what a terminal's keys and screens
/// ask for (`initialize`'s `capabilities`). The owner may be another
/// version of atelier than this one — a session outlives the binary it was
/// started from — and what it does not say it answers it is not asked:
/// each key then does what it did before the owner could be asked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Can {
    /// `workers/list` and `workers/view`: the review screen. Without
    /// them `/workers` prints the report, as any line does.
    workers: bool,
    /// `turn/unsteer`: Ctrl-C drops what this terminal sent to the turn.
    /// Without it the key stops the turn.
    unsteer: bool,
    /// `loops/stop`: Ctrl-C between turns ends the `/loop`s.
    loops: bool,
    /// `session/typing`: nothing starts while a line is under way here.
    typing: bool,
    /// `session/stop`: `/stop` ends the session from here.
    stop: bool,
    /// `session/restart`: `/restart` starts the session again, on the
    /// atelier that is installed now.
    restart: bool,
}

impl Can {
    fn of(capabilities: &Value) -> Self {
        let can = |name: &str| capabilities[name] == true;
        Self {
            workers: can("workers"),
            unsteer: can("unsteer"),
            loops: can("loops"),
            typing: can("typing"),
            stop: can("stop"),
            restart: can("restart"),
        }
    }
}

/// A screen to put up, on what the owner answered.
enum Open {
    /// The settings screen, on `settings/get`'s result.
    Config(Value),
    /// The review screen, on `workers/list`'s three sections.
    Workers {
        sections: [String; 3],
        selected: Option<String>,
    },
    /// The review screen again, with the report it asked for.
    Report(String),
}

/// The connection to the owner, and what this remote knows of the session.
struct Link {
    out: UnixStream,
    /// Messages from the owner; `None` once it closed the connection.
    incoming: Receiver<Option<Value>>,
    /// Read while waiting for an answer or behind a screen, not yet
    /// looked at.
    backlog: VecDeque<Option<Value>>,
    next_id: u64,
    waiting: BTreeMap<u64, Sent>,
    /// This remote, as events name it (`remote-2`).
    me: String,
    owner: String,
    /// The owner has a terminal of its own, where somebody may type.
    owner_tty: bool,
    /// A program controls the session. Only answer its pending requests.
    request_only: bool,
    /// A turn is running.
    busy: bool,
    /// Something was asked that needs the session ([`Ask`]) and the owner
    /// has not answered yet.
    sending: bool,
    /// What the owner was too busy to take, to ask again once it can, and
    /// since when it waits.
    again: Option<(Ask, Instant)>,
    /// What waits to be asked, ahead of the lines that wait.
    asks: VecDeque<Ask>,
    /// The owner's request that is up here, to answer by id.
    asked: Option<Value>,
    /// The session, for the strip: model, directory, mode, usage.
    session: Value,
    turn: u64,
    /// The branch checked out in the session's directory.
    branch: Option<String>,
    /// Azusa jobs running there, as the owner counts them.
    workers: u64,
    /// The strip may be out of date, and when it was last asked about.
    stale: bool,
    looked: Instant,
    /// The messages this terminal sent to the running turn that the turn
    /// has not taken yet.
    steered: Vec<String>,
    /// Those of them a turn ended without taking: each is the owner's next
    /// prompt, a turn of this terminal's that it has not shown as one yet.
    left: Vec<String>,
    /// The turn was asked to stop, and has not ended yet.
    stopping: bool,
    /// When the session last said something nobody was attached to hear,
    /// as the line above it here says: one line for all that was said then.
    missed: Option<String>,
    /// What the owner was last told of a line being under way here.
    typing: bool,
    /// The end of what was typed to a command that stops inside a
    /// character.
    partial: Vec<u8>,
    /// What the owner answers, of what the keys and screens ask for.
    can: Can,
    /// The session closed to be started again (`session/closed`, reason
    /// `restarting`), asked for by this front end: this terminal is to be
    /// on it again once it is there.
    restarting: Option<String>,
    /// A screen to put up, now that its answer is here.
    open: Option<Open>,
    /// The review screen, between two things it asked for.
    review: Option<Review>,
    /// What is known of the session behind a screen, from the messages
    /// that wait: it ended, a turn runs, a request waits for an answer.
    ended: bool,
    behind_turn: bool,
    behind_asked: Option<Value>,
}

// The reader has another descriptor for this socket. Wake it when we
// detach, even if the owner is idle and sends no more events.
impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.out.shutdown(std::net::Shutdown::Both);
    }
}

impl Link {
    fn send(&mut self, message: &Value) {
        // A write that fails is the owner gone: the reader says so.
        let _ = self.out.write_all(format!("{message}\n").as_bytes());
    }

    fn request(&mut self, method: &str, params: Value, sent: Sent) {
        self.next_id += 1;
        self.waiting.insert(self.next_id, sent);
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    }

    /// Answer the owner's request that is up.
    fn answer(&mut self, result: Value) {
        if let Some(id) = self.asked.take() {
            self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        }
    }

    /// Send a request and wait for its answer, keeping what else arrives
    /// for later. For the handshake, before there is a loop.
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let deadline = Instant::now() + HANDSHAKE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = match self.incoming.recv_timeout(left) {
                Ok(Some(message)) => message,
                Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("the session's owner closed the connection")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    bail!("the session's owner did not answer {method}")
                }
            };
            if message["id"] == id && message.get("method").is_none() {
                if let Some(error) = message.get("error") {
                    bail!("{}", error["message"].as_str().unwrap_or("refused"));
                }
                return Ok(message["result"].clone());
            }
            self.backlog.push_back(Some(message));
        }
    }

    /// The next message, if one is there.
    fn next(&mut self) -> Option<Option<Value>> {
        if let Some(message) = self.backlog.pop_front() {
            return Some(message);
        }
        match self.incoming.try_recv() {
            Ok(message) => Some(message),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(None),
        }
    }

    /// Ask the owner for something that needs the session.
    fn ask(&mut self, ask: Ask) {
        let (method, params) = match &ask {
            Ask::Line(line) => ("command/run", json!({ "line": line, "start": true })),
            Ask::Config => ("settings/get", json!({})),
            Ask::Save { params, .. } => ("settings/set", params.clone()),
            Ask::Workers { .. } => ("workers/list", json!({})),
            Ask::View { view, id } => ("workers/view", json!({ "view": view, "id": id })),
            Ask::Loops => ("loops/stop", json!({})),
        };
        self.sending = true;
        self.request(method, params, Sent::Ask(ask));
    }

    /// Send a message to the running turn, and remember it until the turn
    /// has taken it.
    fn steer(&mut self, line: String) {
        self.steered.push(line.clone());
        self.request("turn/steer", json!({ "text": line }), Sent::Steer(line));
    }

    /// The turn took `text`, or will not.
    fn taken(&mut self, text: &str) {
        if let Some(at) = self.steered.iter().position(|line| line == text) {
            self.steered.remove(at);
        }
    }

    /// Ask what the strip shows of the session and of its owner.
    fn look(&mut self) {
        self.stale = false;
        self.looked = Instant::now();
        if self.request_only {
            return;
        }
        self.request("session/status", json!({}), Sent::Status);
        self.request("owner/status", json!({}), Sent::Owner);
    }

    /// What `session/status` or `session/updated` says the session is.
    fn learn(&mut self, status: &Value) {
        for key in ["model", "mode", "cwd", "backend", "usage"] {
            if let Some(value) = status.get(key) {
                self.session[key] = value.clone();
            }
        }
    }

    /// Whether a line entered here is still ahead of what is typed now:
    /// sent and not answered yet, or waiting to be sent.
    fn line_ahead(&self) -> bool {
        let line = |ask: &Ask| matches!(ask, Ask::Line(_));
        self.asks.iter().any(line)
            || self.again.as_ref().is_some_and(|(ask, _)| line(ask))
            || self
                .waiting
                .values()
                .any(|sent| matches!(sent, Sent::Ask(ask) if line(ask)))
    }

    /// Whether a screen of this terminal is up, or about to be: its
    /// answer is awaited, or here.
    fn at_screen(&self) -> bool {
        let screen = |ask: &Ask| ask.screen();
        self.open.is_some()
            || self.review.is_some()
            || self.asks.iter().any(screen)
            || self.again.as_ref().is_some_and(|(ask, _)| ask.screen())
            || self
                .waiting
                .values()
                .any(|sent| matches!(sent, Sent::Ask(ask) if ask.screen()))
    }

    /// Tell the owner whether a line is under way here, when that changed.
    fn tell_typing(&mut self, typing: bool) {
        if typing != self.typing && self.can.typing {
            self.typing = typing;
            let params = json!({ "typing": typing });
            self.send(&json!({ "jsonrpc": "2.0", "method": "session/typing", "params": params }));
        }
    }

    /// A screen goes up: what is behind it is what is known now.
    fn screen_up(&mut self) {
        self.behind_turn = self.busy;
        self.behind_asked = self.asked.clone();
    }

    /// What the session does behind the screen that is up. The messages
    /// that say so are kept for when the screen is down, in their order:
    /// they are only looked at here.
    fn behind(&mut self) -> Behind {
        while !self.ended {
            let message = match self.incoming.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => None,
            };
            self.glance(message.as_ref());
            self.backlog.push_back(message);
        }
        let note = if self.behind_asked.is_some() {
            Some("⚠ the session waits for your answer: leave this screen to give it")
        } else if self.behind_turn {
            Some("a turn is running")
        } else {
            None
        };
        Behind {
            gone: self.ended,
            note: note.map(str::to_string),
        }
    }

    /// What one message says of the session, without serving it.
    fn glance(&mut self, message: Option<&Value>) {
        let Some(message) = message else {
            self.ended = true;
            return;
        };
        let params = &message["params"];
        match (message["method"].as_str(), message.get("id")) {
            (Some("approval/request" | "question/request"), Some(id)) => {
                self.behind_asked = Some(id.clone());
            }
            (Some("request/cancelled"), None)
                if self.behind_asked.as_ref() == Some(&params["id"]) =>
            {
                self.behind_asked = None;
            }
            (Some("turn/started"), None) => self.behind_turn = true,
            (Some("turn/ended"), None) => {
                self.behind_turn = false;
                self.behind_asked = None;
            }
            (Some("session/closed"), None) => self.ended = true,
            _ => {}
        }
    }

    /// Another front end, as this one names it: by what events call it.
    /// `terminal` is the owner's own input — or, where the owner has no
    /// terminal, the session itself (a `/loop`, a wake-up, a line that
    /// waited in its queue).
    fn whose(&self, from: &str) -> String {
        match from.strip_prefix("remote-") {
            Some(n) => format!("remote {n}"),
            None if self.owner_tty => "the owner's terminal".to_string(),
            None => "the session itself".to_string(),
        }
    }

    /// The status strip: whose session this is, then what the owner's own
    /// strip says of it.
    fn status(&self) -> String {
        if self.request_only {
            return format!(" requests only · Ctrl-D to leave · {}", self.owner);
        }
        let s = &self.session;
        let cwd = s["cwd"].as_str().unwrap_or("?");
        let cwd = cwd.rsplit('/').next().unwrap_or(cwd);
        // A screen that was asked for comes up once the session can be
        // asked what it shows: said first, where clipping spares it.
        let waits = self.again.as_ref().is_some_and(|(ask, _)| ask.screen())
            || (self.busy && self.asks.iter().any(Ask::screen));
        let mut strip = match waits {
            true => " the screen opens once the session is free [Ctrl-C: never mind] ·".to_string(),
            false => String::new(),
        };
        // What this terminal sent to the turn and the turn has not taken:
        // queued, as the owner's strip counts it.
        if !self.steered.is_empty() {
            strip.push_str(&format!(" {} queued for the turn ·", self.steered.len()));
        }
        strip.push_str(&format!(
            " remote of {} · {} · {cwd}",
            self.owner,
            s["model"].as_str().unwrap_or("?")
        ));
        if let Some(branch) = &self.branch {
            strip.push_str(&format!(" · {branch}"));
        }
        strip.push_str(&format!(" · turn {}", self.turn));
        if self.workers != 0 {
            strip.push_str(&format!(" · {} running in Azusa", self.workers));
        }
        match s["mode"].as_str() {
            Some(mode) if mode != crate::permissions::Mode::default().name() => {
                strip.push_str(&format!(" · {mode}"));
            }
            _ => {}
        }
        let tokens = |key: &str| s["usage"][key].as_u64().unwrap_or(0);
        let (context, output) = (tokens("context_tokens"), tokens("output_tokens"));
        if context != 0 || output != 0 {
            strip.push_str(&format!(" · {context} ctx · {output} out"));
        }
        strip
    }
}

/// How long ago something `secs` seconds old was, as people say it.
fn ago(secs: u64) -> String {
    match secs {
        s if s < 90 => format!("{s} s ago"),
        s if s < 90 * 60 => format!("{} min ago", s / 60),
        s if s < 48 * 3600 => format!("{} h ago", s / 3600),
        s => format!("{} days ago", s / 86400),
    }
}

/// The branch checked out in `cwd`, as the owner's strip shows it
/// (best-effort: `git branch --show-current`).
fn git_branch(cwd: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !branch.is_empty()).then_some(branch)
}

/// What was typed to a command, as whole characters: `bytes` behind what
/// `partial` held, less the start of a character whose end has not been
/// read yet, which waits there. (`command/input` takes text.)
fn whole_chars(partial: &mut Vec<u8>, bytes: &[u8]) -> String {
    partial.extend_from_slice(bytes);
    let whole = match std::str::from_utf8(partial) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => partial.len(),
    };
    String::from_utf8_lossy(&partial.drain(..whole).collect::<Vec<u8>>()).into_owned()
}

/// How the remote's loop goes on after something happened.
enum Next {
    Stay,
    /// Leave: the line to leave on the terminal, if there is one to say.
    Leave(Option<String>),
}

fn open(live: &Live, terminal: bool) -> Result<Link> {
    let stream = crate::own::connect(&live.record)?;
    let (tx, incoming) = mpsc::channel();
    let reader = stream.try_clone()?;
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
    let owner = match &live.record.tty {
        Some(tty) => format!("pid {} on {tty}", live.record.pid),
        None => format!("pid {}", live.record.pid),
    };
    let mut link = Link {
        out: stream,
        incoming,
        backlog: VecDeque::new(),
        next_id: 0,
        waiting: BTreeMap::new(),
        me: String::new(),
        owner,
        owner_tty: live.record.tty.is_some(),
        request_only: false,
        busy: false,
        sending: false,
        again: None,
        asks: VecDeque::new(),
        asked: None,
        session: Value::Null,
        turn: 0,
        branch: None,
        workers: 0,
        stale: false,
        looked: Instant::now(),
        steered: Vec::new(),
        left: Vec::new(),
        stopping: false,
        missed: None,
        typing: false,
        partial: Vec::new(),
        can: Can::default(),
        restarting: None,
        open: None,
        review: None,
        ended: false,
        behind_turn: false,
        behind_asked: None,
    };
    let status = link.call("owner/status", json!({}))?;
    anyhow::ensure!(live.record.matches(&status), "that session has ended");
    let hello = link
        .call(
            "initialize",
            json!({
                "client": { "name": "atelier", "version": env!("CARGO_PKG_VERSION") },
                "protocol": crate::serve::PROTOCOL,
                "terminal": terminal,
            }),
        )
        .context("attaching to the running session")?;
    link.me = format!("remote-{}", hello["shared"]["remote"]);
    link.request_only = hello["shared"]["request_only"] == true;
    link.session = hello["session"].clone();
    link.can = Can::of(&hello["capabilities"]);
    link.turn = hello["shared"]["turn"].as_u64().unwrap_or(0);
    Ok(link)
}

/// Submit a literal prompt without switching screens. Never redirect a
/// message composed for one turn to the next one.
pub(super) fn message(live: &Live, turn: Option<u64>, text: &str) -> Result<()> {
    let mut link = open(live, false)?;
    anyhow::ensure!(
        !link.request_only,
        "this session accepts replies to requests only"
    );
    match turn {
        Some(turn) => link.call("turn/steer", json!({"text": text, "turn": turn}))?,
        None => link.call("turn/start", json!({"text": text}))?,
    };
    Ok(())
}

/// Be a remote of the live session `live` on this terminal, until the user
/// leaves or the owner ends. The exit status: 0, the session's fate being
/// the owner's.
pub fn run(live: &Live) -> Result<u8> {
    attend(live).map(|_| 0)
}

/// [`run`], telling how it ended: the session the user left, when it goes
/// on — the one that was attached to, or the one a restart put in its
/// place (`None`: the session ended, or left this remote, and the last
/// line said how).
pub(super) fn attend(live: &Live) -> Result<Option<Live>> {
    let mut live = live.clone();
    let mut link = open(&live, true)?;
    let history = link.call("session/history", json!({ "limit": HISTORY }))?;
    link.look();

    let guard = RawGuard::enable()?;
    let mut r = Renderer::new();
    r.status = link.status();
    if link.request_only {
        r.push_line(format!("atelier — requests only · {}", link.owner), true);
        r.push_line(
            "Answer questions and approvals here · Ctrl-D to leave".into(),
            true,
        );
    } else {
        r.push_line(
            format!("atelier — remote control of the session of {}", link.owner),
            true,
        );
        r.push_line(
            "/help for commands · Ctrl-D leaves, and the session goes on · /stop ends it".into(),
            true,
        );
    }
    show_history(&mut r, &history);
    r.refresh()?;

    let left = loop {
        let left = pump(&mut r, &mut link)?;
        // The session is being started again: this terminal goes with it.
        let Some(by) = link.restarting.take() else {
            break left;
        };
        match reattach(&mut r, &live, &link, &by)? {
            Ok((next, new)) => {
                live = next;
                link = new;
                link.look();
                r.status = link.status();
                r.refresh()?;
            }
            Err(line) => break Some(line),
        }
    };
    // The terminal as it was found, then the last word.
    r.commit_pending_if_any();
    r.refresh()?;
    drop(guard);
    if let Some(line) = &left {
        eprintln!("{line}");
    }
    Ok(left.is_none().then_some(live))
}

/// The session of `was` closed to be started again, asked for at `by`: wait
/// for the one that takes its place in the same directory, and attach to
/// it. What this terminal shows stays; the turn that was running, the
/// question that was up and what waited for the session went with the old
/// process. The error is the last word when there is nothing to come back
/// to: the user left meanwhile, or no session came.
fn reattach(
    r: &mut Renderer,
    was: &Live,
    link: &Link,
    by: &str,
) -> Result<std::result::Result<(Live, Link), String>> {
    let root = std::path::PathBuf::from(link.session["cwd"].as_str().unwrap_or_default());
    let at = match by == link.me {
        true => String::new(),
        false => format!(" (asked at {})", link.whose(by)),
    };
    // Nothing of the old session is still going on, or asked.
    r.commit_pending_if_any();
    r.working = None;
    r.progress = None;
    r.approval_pending = false;
    r.question = None;
    r.command_ended();
    r.push_line(
        format!(
            "! the session is restarting{at}: this terminal comes back to it by itself · \
             Ctrl-C leaves instead"
        ),
        true,
    );
    r.status = " the session is restarting…".to_string();
    r.refresh()?;
    let deadline = Instant::now() + RESTART_WAIT;
    // Since when the directory is nobody's, with the old process gone.
    let mut nobody: Option<Instant> = None;
    loop {
        match term::poll(RESTART_POLL)? {
            Some(Event::Key(Key::Ctrl('c' | 'd'))) => {
                return Ok(Err(
                    "left while the session was restarting: `atelier` in this directory comes \
                     back to it."
                        .to_string(),
                ));
            }
            Some(Event::Resize) => r.refresh()?,
            // (Nothing is there to take what is typed meanwhile.)
            Some(_) | None => {}
        }
        // The one that takes its place: another process, which takes
        // remotes once its session is up.
        match crate::own::find(&root) {
            Ok(Some(next)) => {
                nobody = None;
                if next.record.pid != was.record.pid
                    && crate::own::takes_remotes(&next)
                    && let Ok(new) = open(&next, true)
                {
                    r.push_line(
                        format!(
                            "── the session is back: atelier {}, {} ──",
                            next.record.version, new.owner
                        ),
                        true,
                    );
                    return Ok(Ok((next, new)));
                }
            }
            Ok(None) if !crate::own::alive(was.record.pid) => {
                nobody.get_or_insert_with(Instant::now);
            }
            Ok(None) | Err(_) => {}
        }
        let gone = nobody.is_some_and(|since| since.elapsed() >= RESTART_NOBODY);
        if gone || Instant::now() >= deadline {
            // What the process that was to host it had to say.
            let why = match crate::manager::restart_said(was.record.pid) {
                Some(said) => format!(":\n{said}\n"),
                None => ". ".to_string(),
            };
            return Ok(Err(format!(
                "the session did not come back{why}`atelier --continue` starts it here, in the \
                 conversation it held."
            )));
        }
    }
}

/// The conversation so far, as the transcript would have it.
fn show_history(r: &mut Renderer, history: &Value) {
    let items = history["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        if let Some(reply) = history["recent"]["reply"].as_str() {
            let prompt = history["recent"]["prompt"].as_str().unwrap_or_default();
            r.push_line("── latest managed reply ──".into(), true);
            r.emit_block(&format!("{PROMPT}{prompt}"), false);
            r.emit_block(reply, false);
            r.push_line("── now ──".into(), true);
        }
        return;
    }
    show_items(r, history, "the conversation so far");
}

/// The session holds another conversation than the one this terminal
/// shows above: say so, and show what it holds now — `history`, the end of
/// it as `session/history` answers with it — as a terminal that attaches
/// is shown it. At the owner's terminal and at every remote.
pub(super) fn show_replaced(r: &mut Renderer, history: &Value, replaced: Replaced) {
    r.commit_pending_if_any();
    let nothing = history["items"].as_array().is_none_or(Vec::is_empty);
    let line = match replaced {
        Replaced::New => "── a new conversation ──",
        // A CLI backend keeps its own transcript.
        Replaced::Switched if history["stored"] == false => {
            "── the session holds another conversation now (its transcript is the backend's own, \
             and is not shown here) ──"
        }
        Replaced::Switched if nothing => {
            "── the session holds another conversation now: nothing has been said in it yet ──"
        }
        Replaced::Switched => {
            return show_items(r, history, "the conversation the session holds now");
        }
    };
    r.push_line(line.into(), true);
}

/// The items of `history`, between a line that says what they are and one
/// that says where they end.
fn show_items(r: &mut Renderer, history: &Value, what: &str) {
    let items = history["items"].as_array().cloned().unwrap_or_default();
    let total = history["total"].as_u64().unwrap_or(0);
    let shown = items.len() as u64;
    r.push_line(
        match history["more"] == true {
            true => format!("── {what} (the last {shown} of {total} items) ──"),
            false => format!("── {what} ──"),
        },
        true,
    );
    for item in &items {
        let text = item["text"].as_str().unwrap_or_default();
        match item["type"].as_str() {
            Some("summary") => {
                r.emit_block("(earlier turns, as they were summarized)", true);
                r.emit_block(text, true);
            }
            Some("user") => r.emit_block(&format!("{PROMPT}{text}"), false),
            Some("assistant") => {
                if !text.is_empty() {
                    r.emit_block(text, false);
                }
            }
            Some("tool") => {
                let args = truncate_tail_head(&item["arguments"].to_string(), 200);
                let name = item["name"].as_str().unwrap_or("?");
                r.emit_block(&format!("⚙ {name} {args}"), true);
                if let Some(output) = item["output"].as_str() {
                    let mark = if item["ok"] == false { "✗" } else { "✓" };
                    let preview: String = output.chars().take(200).collect();
                    r.emit_block(&format!("{mark} {preview}"), true);
                }
            }
            _ => {}
        }
    }
    r.push_line("── now ──".to_string(), true);
}

/// The remote's loop: the keyboard and the owner's messages, until one of
/// them ends it. Returns the line to leave on.
fn pump(r: &mut Renderer, link: &mut Link) -> Result<Option<String>> {
    let mut last_paint = Instant::now();
    loop {
        // The keyboard: a command's while it has it, the input line's
        // otherwise.
        let mut dirty = false;
        if r.attached() {
            match term::poll_raw(TYPING_POLL)? {
                Some(term::Raw::Bytes(bytes)) => r.typed(bytes)?,
                Some(term::Raw::Resize) => r.send_size(),
                None => {}
            }
        } else {
            match term::poll(KEY_POLL)? {
                Some(Event::Resize) => dirty = true,
                Some(Event::Paste(text)) => {
                    dirty = true;
                    pasted(r, link, &text);
                }
                Some(Event::Key(k)) => {
                    dirty = true;
                    if let Next::Leave(line) = key(r, link, k)? {
                        return Ok(line);
                    }
                }
                None => {}
            }
        }
        // What was typed to the command goes to the owner, which has it.
        let keys: Vec<CommandInput> =
            std::mem::take(&mut *r.keys.lock().unwrap_or_else(|p| p.into_inner()));
        for input in keys {
            let params = match input {
                CommandInput::Attach => json!({ "attached": true }),
                CommandInput::Detach => {
                    link.partial.clear();
                    json!({ "attached": false })
                }
                CommandInput::Resize { cols, rows } => json!({ "cols": cols, "rows": rows }),
                CommandInput::Bytes(bytes) => {
                    let data = whole_chars(&mut link.partial, &bytes);
                    if data.is_empty() {
                        continue;
                    }
                    json!({ "data": data })
                }
            };
            link.send(&json!({ "jsonrpc": "2.0", "method": "command/input", "params": params }));
        }
        // Then what the owner sent meanwhile.
        while let Some(message) = link.next() {
            dirty = true;
            let Some(message) = message else {
                return Ok(Some(format!(
                    "the atelier that owned the session ({}) is gone without a word: killed, or \
                     crashed. `atelier --continue` picks the saved session up here.",
                    link.owner
                )));
            };
            if let Next::Leave(line) = incoming(r, link, &message) {
                return Ok(line);
            }
        }
        // A screen whose answer that brought goes up, until it is left or
        // needs the next thing from the owner.
        if let Some(open) = link.open.take() {
            screen(r, link, open)?;
            dirty = true;
        }
        dirty |= serve(r, link);
        if !link.request_only {
            let typing = !r.editor.is_empty() || link.at_screen();
            link.tell_typing(typing);
            if link.stale && link.looked.elapsed() >= STRIP {
                link.look();
            }
        }
        r.status = link.status();
        if dirty || (link.busy && last_paint.elapsed() >= SPINNER_TICK) {
            r.refresh()?;
            last_paint = Instant::now();
        }
    }
}

/// What waits for the session, as far as the session can take it now: one
/// thing at a time between turns, and during a turn the messages that are
/// the turn's. Returns whether the screen changed.
fn serve(r: &mut Renderer, link: &mut Link) -> bool {
    if link.request_only || link.sending {
        return false;
    }
    if link.busy {
        // A key is for the moment it was pressed in: a turn started
        // before the loops could be ended, and Ctrl-C now means the turn.
        link.asks.retain(|ask| !matches!(ask, Ask::Loops));
        // Lines typed before the owner said that a turn had started are
        // that turn's, as they are when typed during it; a command, and
        // what is behind it, waits for the turn's end.
        let mut sent = false;
        if !link.line_ahead() {
            while let Some(line) = pop_message(r) {
                link.steer(line);
                sent = true;
            }
        }
        return sent;
    }
    if let Some((ask, since)) = link.again.take() {
        match since.elapsed() >= AGAIN {
            true => link.ask(ask),
            false => link.again = Some((ask, since)),
        }
        return false;
    }
    if let Some(ask) = link.asks.pop_front() {
        link.ask(ask);
        return false;
    }
    let Some(line) = r.pop_queued() else {
        return false;
    };
    r.push_line(format!("{PROMPT}{line}"), false);
    let ask = typed(r, link, line);
    link.ask(ask);
    true
}

/// The first of the lines that wait here, if it is a message rather than
/// a command.
fn pop_message(r: &mut Renderer) -> Option<String> {
    let mut queue = super::lock(&r.queue);
    match queue.front() {
        Some(line) if !line.command() => queue.pop_front().map(|line| line.text),
        _ => None,
    }
}

/// What to ask of the owner for a line entered here.
fn typed(r: &Renderer, link: &Link, line: String) -> Ask {
    // The review screen is this terminal's own, as it is the owner
    // terminal's: with a line under way it is the report that prints.
    if line == "/workers" && link.can.workers && r.editor.is_empty() {
        return Ask::Workers { selected: None };
    }
    let here = std::env::current_dir().ok();
    let there = link.session["cwd"].as_str();
    Ask::Line(seen_from(&line, here.as_deref(), there).unwrap_or(line))
}

/// `/image` names a file as seen from where it is typed, and the owner
/// reads it from where the session is: the line with the path made whole,
/// when the two places differ and that changes it.
fn seen_from(line: &str, here: Option<&Path>, there: Option<&str>) -> Option<String> {
    let mut words = line.split_whitespace();
    let (command, path) = (words.next()?, words.next()?);
    let here = here?;
    if command != "/image"
        || path.starts_with("data:")
        || Path::new(path).is_absolute()
        || there.is_some_and(|there| Path::new(there) == here)
    {
        return None;
    }
    let whole = here.join(path);
    // The command takes one word.
    let whole = whole
        .to_str()
        .filter(|p| !p.contains(char::is_whitespace))?;
    Some(format!("/image {whole}"))
}

/// Put a screen up on what the owner answered, until the user leaves it or
/// it needs the next thing from the owner. The session goes on behind it:
/// what the owner says meanwhile waits, in order, for the screen to be
/// down ([`Link::behind`]).
fn screen(r: &mut Renderer, link: &mut Link, open: Open) -> Result<()> {
    link.screen_up();
    match open {
        Open::Config(settings) => {
            let session = link.session.clone();
            let changes = config::remote(&settings, &session, &mut || link.behind())?;
            // Saved as the owner's screen saves on leaving: there, by it.
            for change in changes {
                link.asks.push_back(match change {
                    Change::Set { label, params } => Ask::Save { label, params },
                    Change::Line(line) => {
                        r.push_line(format!("{PROMPT}{line}"), false);
                        Ask::Line(line)
                    }
                });
            }
            return Ok(());
        }
        Open::Workers { sections, selected } => {
            link.review = Some(Review::open(sections, selected.as_deref()));
        }
        Open::Report(text) => {
            if let Some(review) = &mut link.review {
                review.report(&text);
            }
        }
    }
    let Some(mut review) = link.review.take() else {
        return Ok(());
    };
    match review.step(&mut || link.behind())? {
        Step::Close => {}
        // Read on the normal screen, where what the reading asks about
        // can be answered.
        Step::Refresh(selected) => link.asks.push_front(Ask::Workers { selected }),
        Step::Open { view, id } => {
            link.review = Some(review);
            link.asks.push_front(Ask::View { view, id });
        }
        // The action was chosen on the screen: it is the line now.
        Step::Fill(command) => {
            r.editor.clear();
            for ch in command.chars() {
                r.editor.insert(ch);
            }
        }
    }
    Ok(())
}

/// A key, with the keyboard this terminal's own.
fn key(r: &mut Renderer, link: &mut Link, k: Key) -> Result<Next> {
    if !link.request_only && k == Key::Ctrl('t') && r.command.is_some() {
        r.attach()?;
        return Ok(Next::Stay);
    }
    // Leaving is always possible, a turn or a prompt notwithstanding: what
    // is asked is everybody's to answer, and the session goes on.
    if k == Key::Ctrl('d') && (link.request_only || r.editor.is_empty()) {
        return Ok(Next::Leave(None));
    }
    if r.approval_pending {
        if let Some(approval) = approval_key(k) {
            r.approval_pending = false;
            let decision = match approval {
                Approval::Once => "once",
                Approval::Always => "always",
                Approval::Deny => "deny",
            };
            link.answer(json!({ "decision": decision }));
        }
        return Ok(Next::Stay);
    }
    if r.question.is_some() {
        if let Some(answer) = question_key(r, k) {
            link.answer(match answer {
                Answer::Labels(labels) => json!({ "labels": labels }),
                Answer::Text(text) => json!({ "text": text }),
                Answer::Declined => json!({ "declined": true }),
            });
        }
        return Ok(Next::Stay);
    }
    if link.request_only {
        return Ok(Next::Stay);
    }
    if k == Key::Ctrl('c') && r.at_rest() {
        ctrl_c(r, link);
        return Ok(Next::Stay);
    }
    // The history is the session's project's, and a path in a prompt is
    // completed from where the session is, as far as that is here too.
    if let Some(there) = link.session["cwd"].as_str() {
        r.aids.project(Path::new(there));
    }
    if k == Key::Tab && !tab(r, link) {
        return Ok(Next::Stay);
    }
    match line::key(r, k) {
        KeyAction::Exit => Ok(Next::Leave(None)),
        KeyAction::Submit(line) => Ok(submit(r, link, line.trim())),
        KeyAction::Edited => Ok(Next::Stay),
    }
}

/// Tab is about to complete something. A command's name is completed
/// from the names the owner lists (`commands/list`): asked for now, and
/// again at each such Tab, for what the session has by then. Returns
/// whether the key can go on to the input line — not yet, when it is the
/// answer that will have the names: Tab is pressed again by its arrival
/// ([`listed`]), unless another key came first.
fn tab(r: &mut Renderer, link: &mut Link) -> bool {
    if r.aids.busy() || !line::at_command_name(r) {
        return true;
    }
    let known = !r.aids.commands.is_empty();
    let asked = link
        .waiting
        .values()
        .any(|sent| matches!(sent, Sent::Commands));
    // The session answers between turns; during one, the names are those
    // it gave before.
    if !link.busy && !asked {
        link.request("commands/list", json!({}), Sent::Commands);
    }
    match (known, link.busy) {
        (true, _) => {}
        (false, false) => r.aids.tab_waits = true,
        (false, true) => r
            .aids
            .say("the commands can be listed once this turn is over"),
    }
    known
}

/// The owner listed the commands.
fn listed(r: &mut Renderer, result: &Value) {
    r.aids.commands = complete::commands(result);
    // (Not if the line has become an answer's meanwhile.)
    let prompt = !r.approval_pending && r.question.is_none();
    if std::mem::take(&mut r.aids.tab_waits) && prompt && line::at_command_name(r) {
        line::key(r, Key::Tab);
    }
}

/// Text was pasted, with the keyboard this terminal's own: into the line
/// being written — the answer to a question, or the draft. It answers no
/// approval, whatever letters it holds.
fn pasted(r: &mut Renderer, link: &mut Link, text: &str) {
    if r.approval_pending {
        return;
    }
    if r.question.is_some() {
        r.editor.paste(text);
    } else if !link.request_only {
        line::paste(r, text);
    }
}

/// Ctrl-C on an empty line does the first thing there is to do, as at the
/// owner's terminal: drop what waits, or else stop the turn that runs,
/// whoever started it, or else — between turns — end the `/loop`s.
fn ctrl_c(r: &mut Renderer, link: &mut Link) {
    let dropped = r.clear_queue();
    // A screen that has not come up is not waited for any longer.
    let screens = link.asks.iter().filter(|ask| ask.screen()).count()
        + usize::from(link.again.as_ref().is_some_and(|(ask, _)| ask.screen()))
        + usize::from(link.review.is_some());
    link.asks.retain(|ask| !ask.screen());
    link.again.take_if(|(ask, _)| ask.screen());
    link.review = None;
    // What this terminal sent to the turn waits at the owner: dropped
    // there, and said once it is known how much that was.
    if link.busy && !link.steered.is_empty() && link.can.unsteer {
        link.request("turn/unsteer", json!({}), Sent::Unsteer { local: dropped });
    } else if dropped > 0 {
        r.push_line(format!("! dropped {dropped} queued message(s)"), true);
    } else if screens > 0 {
        r.push_line("! no longer waiting to open the screen".into(), true);
    } else if link.busy {
        stop(r, link);
    } else if link.can.loops && !link.asks.iter().any(|ask| matches!(ask, Ask::Loops)) {
        // Asked next, behind what the owner is being asked now.
        link.asks.push_back(Ask::Loops);
    }
}

/// Stop the turn that is running: asked once, however often the key is
/// pressed.
fn stop(r: &mut Renderer, link: &mut Link) {
    if std::mem::replace(&mut link.stopping, true) {
        return;
    }
    link.request("turn/interrupt", json!({}), Sent::Interrupt);
    r.commit_pending_if_any();
    r.push_line("! stopping…".into(), true);
}

/// `/stop`: ask the owner to end the session, where it can be asked.
fn end_session(r: &mut Renderer, link: &mut Link) {
    if !link.can.stop {
        r.push_line(
            "! this session cannot be stopped from here: the atelier that owns it is from \
             before it could be asked to. It goes on."
                .into(),
            false,
        );
        return;
    }
    r.push_line("! stopping the session…".into(), true);
    link.request("session/stop", json!({}), Sent::Stop);
}

/// `/restart [--force]`: ask the owner to start the session again on the
/// atelier that is installed now, where it can be asked. This terminal
/// comes back to the session by itself (see [`reattach`]).
fn restart_session(r: &mut Renderer, link: &mut Link, line: &str) {
    let force = match host::restart_asked(line) {
        Some(Ok(force)) => force,
        Some(Err(usage)) => return r.push_line(format!("! {usage}"), false),
        None => return,
    };
    if !link.can.restart {
        r.push_line(
            "! this session is not restarted from here: it runs in a terminal of its own (quit \
             it there and start `atelier --continue`), or the atelier that owns it is from \
             before it could be asked to. It goes on."
                .into(),
            false,
        );
        return;
    }
    r.push_line("! restarting the session…".into(), true);
    link.request("session/restart", json!({ "force": force }), Sent::Restart);
}

/// A line was entered.
fn submit(r: &mut Renderer, link: &mut Link, line: &str) -> Next {
    if line.is_empty() {
        return Next::Stay;
    }
    let command = line
        .split_whitespace()
        .next()
        .filter(|w| w.starts_with('/'));
    // Leaving is this terminal's own business.
    if matches!(command, Some("/quit" | "/exit" | "/detach")) {
        r.push_line(format!("{PROMPT}{line}"), false);
        return Next::Leave(None);
    }
    // Ending the session is asked of its owner, at once: a turn that is
    // running is stopped with it. The owner's answer is the session
    // closing on every front end (`session/closed`), this one included.
    if command == Some("/stop") {
        r.push_line(format!("{PROMPT}{line}"), false);
        end_session(r, link);
        return Next::Stay;
    }
    // So is starting it again, which says what it would interrupt.
    if command == Some("/restart") {
        r.push_line(format!("{PROMPT}{line}"), false);
        restart_session(r, link, line);
        return Next::Stay;
    }
    // A command needs the session, which is the turn's: it waits for the
    // turn's end, and so does what is typed behind it. So does anything
    // typed before the owner has said what the last line was.
    let ahead = match link.busy {
        // (What a screen left to ask does not keep a message from the
        // turn that runs.)
        true => link.line_ahead() || command.is_some(),
        false => link.sending || link.again.is_some() || !link.asks.is_empty(),
    };
    if ahead || r.queued_len() > 0 {
        r.enqueue(line.to_string());
        return Next::Stay;
    }
    if link.busy {
        r.push_line(format!("{PROMPT}{line}  (queued)"), true);
        link.steer(line.to_string());
        return Next::Stay;
    }
    r.push_line(format!("{PROMPT}{line}"), false);
    let ask = typed(r, link, line.to_string());
    link.ask(ask);
    Next::Stay
}

/// One message from the owner.
fn incoming(r: &mut Renderer, link: &mut Link, message: &Value) -> Next {
    let params = &message["params"];
    match (message["method"].as_str(), message.get("id")) {
        // The owner asks: put up here as at its own terminal.
        (Some("approval/request"), Some(id)) => {
            let args = truncate_tail_head(&params["arguments"].to_string(), 200);
            let tool = params["tool"].as_str().unwrap_or("?");
            r.emit_block(&format!("⚠ allow tool '{tool}'?  {args}"), false);
            r.emit_block("   [y] once   [a] always   [n] deny", false);
            r.approval_pending = true;
            link.asked = Some(id.clone());
        }
        (Some("question/request"), Some(id)) => match Question::from_args(params) {
            Ok(question) => {
                r.ask(question);
                link.asked = Some(id.clone());
            }
            // Not a question this build can put: somebody else's to answer.
            Err(e) => r.emit_block(&format!("! a question could not be shown here: {e}"), true),
        },
        (Some(_), Some(_)) => {}
        (Some(method), None) => return notified(r, link, method, params),
        (None, Some(id)) => answered(r, link, id, message),
        (None, None) => {}
    }
    Next::Stay
}

/// A notification.
fn notified(r: &mut Renderer, link: &mut Link, method: &str, params: &Value) -> Next {
    let text = params["text"].as_str().unwrap_or_default();
    // A command line typed at another front end: what follows is its
    // output.
    let kind = match method {
        "event/idle" => params["kind"].as_str(),
        method => method.strip_prefix("event/"),
    };
    if kind == Some("input") {
        let from = params["from"].as_str().unwrap_or("terminal");
        if from != link.me {
            r.commit_pending_if_any();
            r.push_line(format!("{PROMPT}{text}  ← {}", link.whose(from)), false);
        }
        return Next::Stay;
    }
    match method {
        "turn/started" => {
            link.busy = true;
            link.turn = params["turn"].as_u64().unwrap_or(link.turn);
            link.steered.clear();
            link.stopping = false;
            r.working = Some(Instant::now());
            r.commit_pending_if_any();
            // What this terminal sent is on its screen already — but for
            // a message the last turn did not take, shown as queued so far:
            // it is this turn's prompt.
            let from = params["from"].as_str().unwrap_or("terminal");
            if from != link.me {
                r.push_line(format!("{PROMPT}{text}  ← {}", link.whose(from)), false);
            } else if let Some(at) = link.left.iter().position(|line| line == text) {
                link.left.remove(at);
                r.push_line(format!("{PROMPT}{text}"), false);
            }
        }
        "turn/ended" => {
            link.busy = false;
            // What the turn did not take is the owner's to serve now: the
            // next prompts, in their order.
            link.left.append(&mut link.steered);
            link.stopping = false;
            r.working = None;
            r.progress = None;
            r.approval_pending = false;
            r.question = None;
            link.asked = None;
            r.command_ended();
            r.commit_pending_if_any();
            if let Some(error) = params["error"].as_str() {
                r.push_line(format!("error: {error}"), false);
            }
            // A blank line separates turns in the scrollback.
            r.push_line(String::new(), false);
            // The strip may have changed with the turn.
            link.look();
        }
        "request/cancelled" => {
            let ours = link.asked.as_ref() == Some(&params["id"]);
            if ours {
                link.asked = None;
                r.approval_pending = false;
                r.question = None;
                if link.request_only {
                    r.editor.clear();
                }
            }
            let by = params["by"].as_str().unwrap_or_default();
            if by != link.me && params["reason"] == "answered" {
                let who = link.whose(by);
                let what = match (params["decision"].as_str(), &params["answer"]) {
                    (Some("once"), _) => "allowed once".to_string(),
                    (Some("always"), _) => "allowed, and from now on".to_string(),
                    (Some(_), _) => "denied".to_string(),
                    (None, answer) if answer["declined"] == true => "declined".to_string(),
                    (None, answer) => match answer["labels"].as_array() {
                        Some(labels) => {
                            let labels: Vec<&str> =
                                labels.iter().filter_map(Value::as_str).collect();
                            format!("answered: {}", labels.join(", "))
                        }
                        None => format!("answered: {}", answer["text"].as_str().unwrap_or("")),
                    },
                };
                r.commit_pending_if_any();
                r.push_line(format!("  ↳ {what} at {who}"), true);
            }
        }
        // The model or the mode was changed, here or elsewhere — or the
        // conversation the session holds was replaced (`/new`, `/resume`,
        // `/fork`, `/rewind`, at any front end): what this terminal shows
        // above is no longer it, and what it is now is shown.
        "session/updated" => {
            link.learn(params);
            match params["conversation"].as_str() {
                Some("new") => show_replaced(r, &Value::Null, Replaced::New),
                Some("switched") => {
                    let limit = json!({ "limit": HISTORY });
                    link.request("session/history", limit, Sent::History);
                }
                _ => {}
            }
        }
        // It is being started again: this terminal waits for it (see
        // `attend`).
        "session/closed" if params["reason"] == "restarting" && !link.request_only => {
            link.restarting = Some(params["by"].as_str().unwrap_or("terminal").to_string());
            return Next::Leave(None);
        }
        "session/closed" => {
            let line = match params["reason"].as_str() {
                Some("taken_over") => format!(
                    "another atelier ({}) took the session over: this remote has ended.",
                    params["by"].as_str().unwrap_or("?")
                ),
                // `/stop`, here or at another front end.
                Some("stopped") => {
                    let by = params["by"].as_str().unwrap_or_default();
                    let at = match by == link.me {
                        true => String::new(),
                        false => format!(" at {}", link.whose(by)),
                    };
                    format!(
                        "the session was stopped{at}: it has ended, with what it was running. \
                         `atelier --continue` picks the saved session up here."
                    )
                }
                _ if link.request_only => format!("The session of {} ended.", link.owner),
                _ => format!(
                    "the atelier that owned the session ({}) has quit: this remote has ended. \
                     `atelier --continue` picks the saved session up here.",
                    link.owner
                ),
            };
            return Next::Leave(Some(line));
        }
        // Between turns: a job that ended, a message from another
        // instance, a wake-up. What the strip counts may have moved.
        "event/idle" => {
            link.stale = true;
            // Said while nobody was attached, and kept for whoever looks
            // next: with when that was.
            if let Some(ms) = params["ago_ms"].as_u64() {
                let when = ago(ms / 1000);
                if link.missed.as_deref() != Some(&when) {
                    r.commit_pending_if_any();
                    r.push_line(format!("── {when}, with no terminal attached ──"), true);
                    link.missed = Some(when);
                }
            }
            event(r, link, params["kind"].as_str().unwrap_or(""), params, text);
        }
        _ => {
            if let Some(kind) = method.strip_prefix("event/") {
                event(r, link, kind, params, text);
            }
        }
    }
    Next::Stay
}

/// An event of the session, drawn as the owner's terminal draws it.
fn event(r: &mut Renderer, link: &mut Link, kind: &str, params: &Value, text: &str) {
    // What the model's server is doing stands in the strip until anything
    // else happens.
    r.progress = None;
    match kind {
        "progress" => r.progress = Some(text.to_string()).filter(|text| !text.is_empty()),
        "text" => r.emit(text, false),
        "reasoning" => r.emit(text, true),
        "tool_start" => {
            let args = truncate_tail_head(&params["arguments"].to_string(), 200);
            let name = params["name"].as_str().unwrap_or("?");
            r.emit_block(&format!("⚙ {name} {args}"), true);
        }
        "tool_end" => {
            let mark = if params["ok"] == false { "✗" } else { "✓" };
            let output = params["output"].as_str().unwrap_or_default();
            let preview: String = output.chars().take(200).collect();
            r.emit_block(&format!("{mark} {preview}"), true);
        }
        "info" => r.emit_block(text, false),
        "activity" => r.emit_block(text, true),
        "notice" => r.emit_block(&format!("! {text}"), false),
        "review" => r.emit_block(&format!("💭 {text}"), true),
        // What the session was saying by itself is complete (a backend
        // done reporting on its background work): the line it stopped on
        // is whole, and a blank one follows, as after a turn.
        "end" => {
            r.commit_pending_if_any();
            r.push_line(String::new(), false);
        }
        "delivered" => {
            link.taken(text);
            r.commit_pending_if_any();
            r.push_line(format!("{PROMPT}{text}"), false);
        }
        // What waited for the turn was dropped, this terminal's messages
        // with it. Asked for here, it is said with the answer.
        "dropped" => {
            link.steered.clear();
            link.left.clear();
            let by = params["by"].as_str().unwrap_or("terminal");
            if by != link.me {
                let count = params["count"].as_u64().unwrap_or(0);
                let who = link.whose(by);
                r.commit_pending_if_any();
                r.push_line(
                    format!("! dropped {count} queued message(s) at {who}"),
                    true,
                );
            }
        }
        "command_started" => r.command_news(CommandNews::Started {
            interactive: params["interactive"] == true,
        }),
        "command_output" => {
            let data = params["data"].as_str().unwrap_or_default();
            r.command_news(CommandNews::Output(data.as_bytes().to_vec()));
        }
        "input_wanted" => {
            let prompt = params["prompt"].as_str().unwrap_or_default();
            r.command_news(CommandNews::InputWanted(prompt.to_string()));
        }
        "command_ended" => r.command_news(CommandNews::Ended),
        // A file change is the tool call the transcript already shows.
        _ => {}
    }
}

/// The owner's answer to something this remote asked.
fn answered(r: &mut Renderer, link: &mut Link, id: &Value, message: &Value) {
    let Some(sent) = id.as_u64().and_then(|id| link.waiting.remove(&id)) else {
        return;
    };
    let error = message.get("error");
    let code = error.map(|e| e["code"].as_i64().unwrap_or(0));
    let why = error.map(|e| e["message"].as_str().unwrap_or("refused").to_string());
    let result = &message["result"];
    match (sent, code) {
        (Sent::Ask(ask), code) => {
            link.sending = false;
            asked(r, link, ask, code, why, message);
        }
        (Sent::Status, None) => {
            link.learn(result);
            link.branch = link.session["cwd"].as_str().and_then(git_branch);
        }
        (Sent::Owner, None) => link.workers = result["workers"].as_u64().unwrap_or(0),
        (Sent::Commands, None) => listed(r, result),
        // A turn started first, or the owner is from before it could be
        // asked: the names stay as they were, and Tab is not waited for.
        (Sent::Commands, Some(_)) => r.aids.tab_waits = false,
        (Sent::History, None) => show_replaced(r, result, Replaced::Switched),
        // The turn ended first: the message is a prompt of its own.
        (Sent::Steer(line), Some(NO_TURN)) => {
            link.busy = false;
            link.taken(&line);
            link.asks.push_back(Ask::Line(line));
        }
        (Sent::Stop, Some(_)) => r.push_line(
            format!(
                "! the session could not be stopped from here ({}): it goes on",
                why.unwrap_or_default()
            ),
            false,
        ),
        // Its answer is the session closing.
        (Sent::Stop, None) => {}
        // Refused: something would be interrupted (and what), or nothing
        // there can start it again.
        (Sent::Restart, Some(_)) => {
            let running: Vec<&str> = error
                .and_then(|e| e["data"]["running"].as_array())
                .map(|running| running.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            r.push_line(
                match running.is_empty() {
                    true => format!("! not restarted: {}", why.unwrap_or_default()),
                    false => format!(
                        "! not restarted: it would interrupt {}. `/restart --force` restarts \
                         all the same; otherwise ask again once that is over",
                        running.join(", ")
                    ),
                },
                false,
            );
        }
        // Its answer is the session closing, to be there again.
        (Sent::Restart, None) => {}
        (Sent::Steer(line), Some(_)) => {
            link.taken(&line);
            r.push_line(format!("! {}", why.unwrap_or_default()), false);
        }
        // What waited at the owner is dropped with what waited here. With
        // nothing to drop — the turn took it meanwhile — the key stops the
        // turn, as it does there.
        (Sent::Unsteer { local }, code) => {
            link.steered.clear();
            let dropped = local + result["dropped"].as_u64().unwrap_or(0) as usize;
            if dropped > 0 {
                r.push_line(format!("! dropped {dropped} queued message(s)"), true);
            } else if code.is_none() && link.busy {
                stop(r, link);
            }
        }
        // A turn that ended before it could be stopped needs no stopping.
        (Sent::Interrupt, Some(NO_TURN)) => {}
        (Sent::Steer(_) | Sent::Interrupt, None) => {}
        (Sent::Interrupt | Sent::Status | Sent::Owner | Sent::History, Some(_)) => {
            r.push_line(format!("! {}", why.unwrap_or_default()), false);
        }
    }
}

/// The owner's answer to something that needed the session: `code` and
/// `why` are its refusal, if it refused.
fn asked(
    r: &mut Renderer,
    link: &mut Link,
    ask: Ask,
    code: Option<i64>,
    why: Option<String>,
    message: &Value,
) {
    let result = &message["result"];
    match (ask, code) {
        // A key is for the moment it was pressed in.
        (Ask::Loops, _) => {}
        // The session was busy when the request arrived. With a turn that
        // started meanwhile, a prompt joins it, as one typed during it
        // would have; anything else is asked again once the session is
        // free (the end of that turn, or of the command another front end
        // is running).
        (ask, Some(TURN_RUNNING)) => {
            let in_turn = message["error"]["data"]["turn"].is_u64();
            match ask {
                Ask::Line(line) if in_turn && !line.starts_with('/') => link.steer(line),
                ask => link.again = Some((ask, Instant::now())),
            }
        }
        (Ask::Line(_), None) => match result["kind"].as_str() {
            // The settings screen is each terminal's own: here it is put
            // up on what the owner says the settings are.
            Some("config") => link.asks.push_front(Ask::Config),
            // A command ran: what it changed may show in the strip.
            Some("handled") => link.stale = true,
            _ => {}
        },
        (Ask::Config, None) => link.open = Some(Open::Config(result.clone())),
        (Ask::Save { label, .. }, None) => {
            link.stale = true;
            // Said only where it is not simply in effect.
            let by = &result["by"];
            let by = by["name"].as_str().or(by["source"].as_str());
            match (result["applies"].as_str(), result["note"].as_str()) {
                (_, Some(note)) => r.push_line(format!("! {label}: {note}"), true),
                (Some("overridden"), None) => {
                    let by = by.unwrap_or("another setting");
                    r.push_line(format!("! {label} is saved, but {by} overrides it"), true);
                }
                _ => {}
            }
        }
        (Ask::Save { label, .. }, Some(_)) => {
            let why = why.unwrap_or_default();
            r.push_line(format!("! failed to save {label}: {why}"), false);
        }
        (Ask::Workers { selected }, None) => {
            let section = |name: &str| result[name].as_str().unwrap_or_default().to_string();
            link.open = Some(Open::Workers {
                sections: [section("status"), section("jobs"), section("results")],
                selected,
            });
        }
        (Ask::View { .. }, None) => {
            let text = result["text"].as_str().unwrap_or_default();
            link.open = Some(Open::Report(text.to_string()));
        }
        // What could not be read closes the screen, as it does at the
        // owner's terminal.
        (_, Some(_)) => {
            link.review = None;
            r.push_line(format!("! {}", why.unwrap_or_default()), false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the owner does not say it answers is not asked of it: one
    /// from before these methods says nothing of them, and one whose
    /// session a program runs says no.
    #[test]
    fn only_what_the_owner_says_it_answers_is_asked() {
        let now = json!({
            "steer": true, "workers": true, "unsteer": true, "loops": true,
            "typing": true, "stop": true, "restart": true,
        });
        let all = Can {
            workers: true,
            unsteer: true,
            loops: true,
            typing: true,
            stop: true,
            restart: true,
        };
        assert_eq!(Can::of(&now), all);
        let before = json!({ "steer": true, "interrupt": true, "shared": true });
        assert_eq!(Can::of(&before), Can::default());
        assert_eq!(Can::of(&Value::Null), Can::default());
        let some = json!({ "workers": true, "unsteer": true, "loops": false, "stop": "yes" });
        let can = Can::of(&some);
        assert!(can.workers && can.unsteer && !can.loops && !can.typing && !can.stop);
        // A session that runs in a terminal of its own answers that it
        // cannot be started again from a front end.
        assert!(!can.restart && !Can::of(&json!({ "restart": false })).restart);
    }

    #[test]
    fn what_is_typed_to_a_command_is_sent_in_whole_characters() {
        let mut partial = Vec::new();
        assert_eq!(whole_chars(&mut partial, b"ab"), "ab");
        // "é" read in two halves, then "日" one byte at a time.
        assert_eq!(whole_chars(&mut partial, b"x\xc3"), "x");
        assert_eq!(whole_chars(&mut partial, b"\xa9y"), "éy");
        assert_eq!(whole_chars(&mut partial, b"\xe6"), "");
        assert_eq!(whole_chars(&mut partial, b"\x97"), "");
        assert_eq!(whole_chars(&mut partial, b"\xa5!"), "日!");
        assert!(partial.is_empty());
        // What is no character at all is not waited on.
        assert_eq!(whole_chars(&mut partial, b"\xffz"), "\u{fffd}z");
        assert!(partial.is_empty());
    }

    #[test]
    fn an_image_is_named_from_where_the_line_is_typed() {
        let here = Some(Path::new("/work/project/sub"));
        let there = Some("/work/project");
        let seen = |line| seen_from(line, here, there);
        assert_eq!(
            seen("/image shot.png").as_deref(),
            Some("/image /work/project/sub/shot.png")
        );
        // Already whole, not a file, another command, or nothing to say.
        assert_eq!(seen("/image /tmp/shot.png"), None);
        assert_eq!(seen("/image data:image/png;base64,AAAA"), None);
        assert_eq!(seen("/model shot.png"), None);
        assert_eq!(seen("/image"), None);
        assert_eq!(seen("look at shot.png"), None);
        // The same place: the owner reads the path as typed.
        assert_eq!(
            seen_from("/image shot.png", here, Some("/work/project/sub")),
            None
        );
        // A path the one-word command could not carry is left alone.
        let spaced = Some(Path::new("/work/my project"));
        assert_eq!(seen_from("/image shot.png", spaced, there), None);
    }
}
