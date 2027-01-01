//! `atelier acp`: the session as an agent of the Agent Client Protocol.
//!
//! ACP (<https://agentclientprotocol.com>) is how editors — Zed, the
//! JetBrains IDEs, Neovim plugins — drive coding agents: the editor launches
//! the agent as a subprocess and speaks JSON-RPC 2.0 with it over stdio.
//! This module is that agent, for **protocol version 1**: with it an editor
//! gets atelier without atelier growing a UI. `docs/acp.md` says what is
//! supported and how to set an editor up.
//!
//! It is a second front end next to [`crate::serve`], atelier's own
//! embedding protocol, not a translation of it: the same two threads over
//! the same wire ([`crate::rpc`]), with a [`Ui`] that speaks ACP's
//! vocabulary ([`present`]) instead of atelier's events.
//!
//! # Two threads
//!
//! - The **session thread** (the caller of [`run`]) owns the [`Session`]
//!   once there is one, and takes [`Job`]s off a channel one at a time:
//!   open the session, run a prompt, switch the mode, close it. What a
//!   prompt reports goes through [`AcpUi`] as `session/update`
//!   notifications; its answer — the stop reason — is the response to
//!   `session/prompt`, sent when the turn is over.
//! - The **reader thread** owns stdin. It answers `initialize` itself,
//!   checks and queues the rest, hands the client's answers to whoever
//!   waits for them, and carries out `session/cancel` at once — which is
//!   why the session never reads stdin: a turn blocked on a permission
//!   request is cancelled from here.
//!
//! What only reads or removes saved conversations (`session/list`,
//! `session/delete`) is neither's: each runs on a thread of its own, so
//! that a client's list of sessions does not wait for a turn to end.
//!
//! # One session per process, one per directory
//!
//! ACP lets a connection hold several sessions, each with its own working
//! directory. atelier's session is the process's: its tools, the status
//! helpers and the sandbox go by the process's current directory, and the
//! process owns that directory's session for as long as it lives (see
//! [`crate::own`]). So the first `session/new` changes to the directory the
//! client names and opens the session there, and one in another directory
//! is run by an `atelier acp` of its own that this process starts and
//! relays for ([`relay`]) — which claims its directory, as any start does.
//! A `session/new` in a directory that has a session on this connection is
//! refused ([`code::SESSION_LIMIT`]): a directory has one session.
//!
//! That is also why the session is opened here rather than by `main`:
//! which directory it belongs to is not known until the client says.
//!
//! # Saved conversations
//!
//! What the protocol calls a session that can be listed and loaded is one
//! of the directory's saved conversations ([`saved`], `docs/sessions.md`).
//! `session/load` and `session/resume` open the directory's session as
//! `session/new` does — claimed or refused the same way, in this process
//! or in one of its own — and then have it take the conversation up
//! ([`Session::select_saved`]); `session/load` also sends the conversation
//! so far, from what the session keeps of it ([`replay`]).
//!
//! # Closing
//!
//! `session/close` stops what the session is doing and ends it for the
//! client: its id is unknown from then on. A session in an atelier of its
//! own ends that atelier ([`relay`]), and its directory is free. This
//! process's own cannot give its directory up — the claim is the process's
//! — so its [`Session`] is kept, and the next `session/new`,
//! `session/load` or `session/resume` in that directory is served by it:
//! a new conversation, or a saved one, in the session the directory
//! already has (what `/new` and `/resume` do at the terminal).
//!
//! # Cancelling
//!
//! Prompts are queued, each with a sequence number, and `session/cancel`
//! marks every prompt accepted so far — the running one, which sees it at
//! its next streamed chunk or tool boundary (the same limit Ctrl-C has),
//! and any still waiting, which then end as `cancelled` without starting.
//! A prompt sent after the cancel is not affected by it.

mod present;
mod relay;
mod saved;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::agent::{self, Approval, Dispatch, PromptBlocked, Session, StepLimit, StopReason, Ui};
use crate::events;
use crate::mcp;
use crate::permissions::Mode;
use crate::rpc::{self, Failure, Id, Reply, Scope as Asked, Wire, lock};
use crate::settings::Permissions;
use crate::tools::ask::{Answer, Question};
use crate::tools::files::{self, FileAccess};

/// The protocol version this build speaks: ACP's major version, the only
/// one there is a stable specification of.
const PROTOCOL: u64 = 1;

/// How often the idle session looks for output of its own (see `idle`).
const IDLE_POLL: Duration = Duration::from_millis(200);

/// How long an interrupted turn has to let go once the client is gone,
/// before the process ends regardless.
const GRACE: Duration = Duration::from_secs(5);

/// How long the client has to read or write a file for a tool. A turn can
/// be cancelled out of a permission request, but not out of a write that
/// may be half done; a client that never answers must not hold it forever.
const FILE_TIMEOUT: Duration = Duration::from_secs(60);

/// Error codes beyond JSON-RPC's own ([`rpc::code`]).
mod code {
    /// ACP's "resource not found": a session id this connection never gave.
    pub const NOT_FOUND: i64 = -32002;
    /// atelier's own, outside the ranges JSON-RPC and ACP reserve: the
    /// directory of a `session/new` has a session on this connection
    /// already (`data.sessionId` names it once it is open).
    pub const SESSION_LIMIT: i64 = 1001;
}

/// `atelier acp`, as asked for on the command line (see `cli`).
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    /// `--max-turns`: the most model requests one prompt may make before it
    /// ends with the stop reason `max_turn_requests`. `None` is no limit.
    pub max_turns: Option<u32>,
}

/// Speak ACP with the program on the other end of stdin/stdout until it
/// goes away, and return the exit status: 0, since how each prompt went was
/// reported to the client as it happened. `open` sets up a session in the
/// current directory (see the module docs for why that is not done yet).
///
/// `program` and `args` start this agent again, for a session in another
/// directory (see [`relay`]).
///
/// `backend` is the backend the command line asks for, if it does: the one
/// `open` gives every session. It is asked for here as well because which
/// saved conversations can be loaded is said before any session is open
/// (see [`backend_in`]).
pub fn run(
    open: impl FnMut() -> anyhow::Result<Session>,
    backend: Option<&'static str>,
    opts: Options,
    program: PathBuf,
    args: Vec<String>,
) -> u8 {
    let shared = Arc::new(Shared {
        wire: Arc::new(Wire::new("acp")),
        state: Mutex::new(State::default()),
        next_call: AtomicU64::new(1),
        serving: Mutex::new(String::new()),
        relay: Arc::new(relay::Relay::new(program, args)),
        backend,
    });
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let reader = Arc::clone(&shared);
    std::thread::spawn(move || reader.read_requests(&jobs_tx));
    Agent {
        shared: Arc::clone(&shared),
        open,
        max_turns: opts.max_turns,
        current: None,
        kept: None,
    }
    .serve(&jobs_rx);
    // The other sessions' ateliers were told when stdin ended.
    shared.relay.wait(GRACE);
    0
}

/// Work for the session thread, in the order the client asked for it.
enum Job {
    /// `session/new`, or — with a conversation to take up — `session/load`
    /// or `session/resume`.
    Open {
        id: Id,
        cwd: PathBuf,
        servers: Vec<mcp::Server>,
        saved: Option<Saved>,
    },
    Prompt {
        id: Id,
        seq: u64,
        prompt: present::Prompt,
    },
    /// `session/set_mode`, or `session/set_config_option` for the mode
    /// (`option`): one change, answered as each of them is.
    SetMode { id: Id, mode: Mode, option: bool },
    /// `session/set_config_option` for the model: one of those offered.
    SetModel { id: Id, model: String },
    /// `session/close`: what the session was doing has been stopped.
    Close { id: Id },
    /// stdin ended: the client is gone.
    Eof,
}

/// The saved conversation a `session/load` or `session/resume` asks for.
struct Saved {
    /// The id the client named it by: the session's, from then on.
    session: String,
    /// atelier's id for the conversation (see [`saved`]).
    conversation: String,
    /// `session/load`: the conversation so far is sent before the answer.
    replay: bool,
}

/// What the client said it can do, in `initialize`. Everything it did not
/// say is something it cannot.
#[derive(Clone, Copy, Default)]
struct Client {
    /// `fs.readTextFile`: it serves `fs/read_text_file`.
    read_file: bool,
    /// `fs.writeTextFile`: it serves `fs/write_text_file`.
    write_file: bool,
    /// `elicitation.form`: it can put a form to the user.
    form: bool,
    /// `session.notices`: it shows `notice` updates.
    notices: bool,
}

/// Where the process's one session stands.
#[derive(Default, PartialEq, Eq)]
enum Opened {
    #[default]
    No,
    /// `session/new` was accepted and is being carried out.
    Opening,
    /// Open, under this id.
    Yes(String),
}

/// A prompt that was accepted and has not been answered yet.
struct Turn {
    seq: u64,
    /// The request's id, to recognize a `$/cancel_request` for it.
    id: Id,
    cancelled: bool,
}

/// What both threads need to agree on, under one lock.
#[derive(Default)]
struct State {
    /// `initialize` was answered; nothing else is accepted before.
    client: Option<Client>,
    /// Its parameters, as sent: for the atelier of another session.
    initialize: Value,
    session: Opened,
    /// The directory of the process's session (its real path), from when
    /// a request to open it is accepted until it is closed.
    root: Option<PathBuf>,
    /// The directory the process's session was set up in, once it was: the
    /// process's from then on, whatever is closed (see the module docs).
    home: Option<PathBuf>,
    /// The saved conversation the open session holds, as of its last
    /// prompt: not one to delete.
    conversation: Option<String>,
    /// The directories this connection has named, in the order it did:
    /// where its sessions are looked for when it names none.
    dirs: Vec<PathBuf>,
    /// The prompts accepted and not yet answered, oldest first: the first
    /// is the one running, if any is.
    turns: Vec<Turn>,
    /// Prompts accepted so far; the last one's sequence number.
    accepted: u64,
}

impl State {
    /// The client named `dir`.
    fn name_dir(&mut self, dir: &Path) {
        if !self.dirs.iter().any(|known| known == dir) {
            self.dirs.push(dir.to_path_buf());
        }
    }
}

/// What the reader thread does about a request it accepted: answer now, or
/// queue a job that answers later (or neither: the answer is on its way).
#[derive(Default)]
struct Accepted {
    reply: Option<Value>,
    job: Option<Job>,
    /// A `session/new`, `session/load` or `session/resume` for an atelier
    /// of its own, in this directory (see [`relay`]).
    relay: Option<PathBuf>,
}

/// State shared by the two threads (and by the tools, through
/// [`ClientFiles`]).
struct Shared {
    /// stdout, and the requests made of the client that it has not answered.
    wire: Arc<Wire>,
    state: Mutex<State>,
    /// Numbers the tool calls of the session, for their ids.
    next_call: AtomicU64,
    /// The id of the session the session thread holds, for what its tools
    /// ask of the client (see [`ClientFiles`]).
    serving: Mutex<String>,
    /// The sessions in other directories, each an atelier of its own.
    relay: Arc<relay::Relay>,
    /// The backend the agent was started for (`--claude`, `--codex`,
    /// `--local`), if it was told one: what [`backend_in`] starts from.
    backend: Option<&'static str>,
}

impl Shared {
    /// A `session/update` notification.
    fn update(&self, session: &str, update: Value) {
        let params = json!({ "sessionId": session, "update": update });
        self.wire.notify("session/update", params);
    }

    /// Something for the user that is not part of the conversation — a
    /// server that failed to connect, a background job that ended: a
    /// `notice` when the client shows those, the log otherwise.
    fn note(&self, session: &str, client: Client, severity: &str, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if !client.notices {
            return self.wire.log(text);
        }
        // A notice is a title and an optional description: the first line,
        // and the rest.
        let (title, rest) = text.split_once('\n').unwrap_or((text, ""));
        let mut notice = json!({ "sessionUpdate": "notice", "severity": severity, "title": title });
        if !rest.trim().is_empty() {
            notice["description"] = Value::from(rest.trim());
        }
        self.update(session, notice);
    }

    /// Whether prompt `seq` was cancelled.
    fn cancelled(&self, seq: u64) -> bool {
        let state = lock(&self.state);
        state.turns.iter().any(|t| t.seq == seq && t.cancelled)
    }

    /// The reader thread: every line of stdin, until it ends.
    fn read_requests(&self, jobs: &Sender<Job>) {
        let on_request = |method: &str, id: &Id, params: &Value| {
            // Another session's, in an atelier of its own: passed on. Not a
            // request to open one: whose that is, is decided here.
            let opens = matches!(method, "session/load" | "session/resume");
            if !opens && self.relay.route(method, id, params) {
                return;
            }
            match self.accept(method, id, params) {
                Ok(accepted) => {
                    if let Some(reply) = accepted.reply {
                        self.wire.respond(id, reply);
                    }
                    if let Some(job) = accepted.job {
                        let _ = jobs.send(job);
                    }
                    if let Some(dir) = accepted.relay {
                        let initialize = lock(&self.state).initialize.clone();
                        self.relay
                            .open(&self.wire, &initialize, id, method, params, dir);
                    }
                }
                Err(failure) => self.wire.fail(id, failure),
            }
        };
        self.wire
            .read_with(on_request, |answer| self.relay.answer(answer));
        self.relay.close();
        // The client is gone: whatever is running is stopped, as far as it
        // can be, and the session thread is told to leave.
        for turn in &mut lock(&self.state).turns {
            turn.cancelled = true;
        }
        self.wire.close();
        let _ = jobs.send(Job::Eof);
        rpc::watchdog(GRACE);
    }

    /// Decide what to do about the request `method`, without doing anything
    /// slow: the state is checked and changed under its lock, the answer is
    /// written by the caller once the lock is released.
    fn accept(&self, method: &str, id: &Id, params: &Value) -> Result<Accepted, Failure> {
        if !(params.is_null() || params.is_object()) {
            return Err(Failure::params("\"params\" must be an object"));
        }
        if method == "initialize" {
            return self.initialize(params);
        }
        if lock(&self.state).client.is_none() {
            let why = "initialize first";
            return Err(Failure::new(rpc::code::INVALID_REQUEST, why));
        }
        match method {
            "session/new" | "session/load" | "session/resume" => self.opening(method, id, params),
            "session/list" => self.list(id, params),
            "session/delete" => self.delete(id, params),
            _ => self.of_session(method, id, params),
        }
    }

    fn initialize(&self, params: &Value) -> Result<Accepted, Failure> {
        let mut state = lock(&self.state);
        if state.client.is_some() {
            let why = "initialize was already called";
            return Err(Failure::new(rpc::code::INVALID_REQUEST, why));
        }
        if params["protocolVersion"].as_u64().is_none() {
            return Err(Failure::params("\"protocolVersion\" must be a number"));
        }
        let caps = &params["clientCapabilities"];
        state.initialize = params.clone();
        state.client = Some(Client {
            read_file: caps["fs"]["readTextFile"] == true,
            write_file: caps["fs"]["writeTextFile"] == true,
            // Each mode is advertised by an object of its own; an empty
            // `elicitation` advertises none.
            form: caps["elicitation"]["form"].is_object(),
            notices: caps["session"]["notices"].is_object(),
        });
        if let Some(name) = params["clientInfo"]["name"].as_str() {
            let version = params["clientInfo"]["version"].as_str().unwrap_or("?");
            self.wire.log(&format!("client {name} {version}"));
        }
        Ok(Accepted {
            reply: Some(hello()),
            ..Accepted::default()
        })
    }

    /// `session/new`, `session/load`, `session/resume`: a session in the
    /// directory the client names — a new conversation, or a saved one.
    /// Whose it is, is the same question for the three: this process's
    /// while it has none, an atelier's of its own otherwise, and nobody's
    /// where this connection has one in that directory already.
    fn opening(&self, method: &str, id: &Id, params: &Value) -> Result<Accepted, Failure> {
        let cwd = params["cwd"].as_str().map(PathBuf::from);
        let Some(cwd) = cwd.filter(|cwd| cwd.is_absolute()) else {
            return Err(Failure::params("\"cwd\" must be an absolute path"));
        };
        let servers = mcp_servers(&params["mcpServers"])?;
        // The directory by its real path, as the session and its claim
        // know it.
        let dir = std::fs::canonicalize(&cwd)
            .map_err(|e| Failure::params(format!("\"cwd\": {}: {e}", cwd.display())))?;
        // A conversation that is not there is not worth a session (nor,
        // for this process, the directory it would own from then on).
        let saved = match method {
            "session/new" => None,
            _ => {
                let Some(named) = params["sessionId"].as_str() else {
                    return Err(Failure::params("\"sessionId\" must be a string"));
                };
                let Some(conversation) = saved::find(&dir, named) else {
                    let why = format!("no saved session '{named}' in {}", dir.display());
                    return Err(not_found(named, why));
                };
                Some(Saved {
                    session: named.to_string(),
                    conversation,
                    replay: method == "session/load",
                })
            }
        };
        let mut state = lock(&self.state);
        state.name_dir(&dir);
        // A directory has one session: one that this connection has is not
        // opened again.
        if state.root.as_ref() == Some(&dir) {
            let open = match &state.session {
                Opened::Yes(id) => Some(id.as_str()),
                _ => None,
            };
            return Err(relay::already_open(&dir, open));
        }
        if let Some(open) = self.relay.session_in(&dir) {
            return Err(relay::already_open(&dir, open.as_deref()));
        }
        // The process's own session, while it has none — in the directory
        // it has had one in, if it has; else in the one it owns, if it
        // already claimed one (a request that failed after the claim).
        let ours = match &state.home {
            Some(home) => *home == dir,
            None => crate::own::claimed_dir().is_none_or(|owned| Path::new(&owned) == dir),
        };
        if state.session != Opened::No || !ours {
            return Ok(Accepted {
                relay: Some(dir),
                ..Accepted::default()
            });
        }
        state.session = Opened::Opening;
        state.root = Some(dir);
        let id = id.clone();
        let job = Job::Open {
            id,
            cwd,
            servers,
            saved,
        };
        Ok(Accepted {
            job: Some(job),
            ..Accepted::default()
        })
    }

    /// The directories to look for a session in when the client names
    /// none: those it has named so far, and before it named any, the one
    /// the agent was started in.
    fn known_dirs(&self) -> Vec<PathBuf> {
        let dirs = lock(&self.state).dirs.clone();
        match dirs.is_empty() {
            true => std::env::current_dir().into_iter().collect(),
            false => dirs,
        }
    }

    /// `session/list`: the saved conversations of the directory asked
    /// about — of [`known_dirs`](Self::known_dirs) when none is — a page at
    /// a time, the one changed last first. Answered from a thread of its
    /// own (see the module docs).
    fn list(&self, id: &Id, params: &Value) -> Result<Accepted, Failure> {
        let cwd = match &params["cwd"] {
            Value::Null => None,
            Value::String(cwd) if Path::new(cwd).is_absolute() => Some(PathBuf::from(cwd)),
            _ => return Err(Failure::params("\"cwd\" must be an absolute path")),
        };
        // A cursor says where its page starts.
        let unknown = || Failure::params("\"cursor\" is not one this agent gave");
        let from: usize = match &params["cursor"] {
            Value::Null => 0,
            Value::String(cursor) => cursor.parse().map_err(|_| unknown())?,
            _ => return Err(Failure::params("\"cursor\" must be a string")),
        };
        let dirs = match cwd {
            Some(cwd) => {
                let dir = std::fs::canonicalize(&cwd).unwrap_or(cwd);
                lock(&self.state).name_dir(&dir);
                vec![dir]
            }
            None => self.known_dirs(),
        };
        let (wire, id, flag) = (Arc::clone(&self.wire), id.clone(), self.backend);
        std::thread::spawn(move || {
            let sessions = saved::list(&dirs, &|dir| backend_in(dir, flag));
            if from > sessions.len() {
                return wire.fail(&id, unknown());
            }
            let mut result = json!({});
            let next = from + saved::PAGE;
            if next < sessions.len() {
                result["nextCursor"] = Value::from(next.to_string());
            }
            let page: Vec<Value> = sessions.into_iter().skip(from).take(saved::PAGE).collect();
            result["sessions"] = Value::from(page);
            wire.respond(&id, result);
        });
        Ok(Accepted::default())
    }

    /// `session/delete`: forget a saved conversation, looked for in
    /// [`known_dirs`](Self::known_dirs) — the request names no directory.
    /// One that is not there is as gone as the client wants it; one that a
    /// session of this connection holds — this process's, or a child's
    /// asked for by atelier's id (by the session's own, the child is asked)
    /// — is not deleted (it would be saved again at its next prompt): it is
    /// closed first.
    fn delete(&self, id: &Id, params: &Value) -> Result<Accepted, Failure> {
        let Some(asked) = params["sessionId"].as_str() else {
            return Err(Failure::params("\"sessionId\" must be a string"));
        };
        let in_use = |asked: &str| {
            let why = format!(
                "session '{asked}' is open on this connection: close it before deleting it"
            );
            Failure::new(rpc::code::INVALID_REQUEST, why)
        };
        // What the sessions of this connection hold: by their ids, and for
        // this process's by the conversation's too (a session that was
        // never prompted has none, and is open all the same).
        let mut open = self.relay.sessions();
        {
            let state = lock(&self.state);
            if let Opened::Yes(session) = &state.session {
                if session == asked {
                    return Err(in_use(asked));
                }
                open.push(session.clone());
            }
            open.extend(state.conversation.clone());
        }
        let dirs = self.known_dirs();
        let (wire, id, asked) = (Arc::clone(&self.wire), id.clone(), asked.to_string());
        std::thread::spawn(move || {
            for dir in &dirs {
                match saved::delete(dir, &asked, &open) {
                    Ok(saved::Deleted::Unknown) => {}
                    Ok(saved::Deleted::Gone) => break,
                    Ok(saved::Deleted::Open) => return wire.fail(&id, in_use(&asked)),
                    Err(e) => {
                        let why = format!("could not delete session '{asked}': {e:#}");
                        return wire.fail(&id, Failure::new(rpc::code::INTERNAL_ERROR, why));
                    }
                }
            }
            wire.respond(&id, json!({}));
        });
        Ok(Accepted::default())
    }

    /// The requests about the process's open session.
    fn of_session(&self, method: &str, id: &Id, params: &Value) -> Result<Accepted, Failure> {
        let mut state = lock(&self.state);
        match method {
            "session/prompt" => {
                session_named(&state, params)?;
                let Some(blocks) = params["prompt"].as_array() else {
                    return Err(Failure::params("\"prompt\" must be an array of content"));
                };
                let prompt = present::prompt(blocks).map_err(Failure::params)?;
                state.accepted += 1;
                let seq = state.accepted;
                state.turns.push(Turn {
                    seq,
                    id: id.clone(),
                    cancelled: false,
                });
                let id = id.clone();
                Ok(Accepted {
                    job: Some(Job::Prompt { id, seq, prompt }),
                    ..Accepted::default()
                })
            }
            "session/cancel" => {
                session_named(&state, params)?;
                for turn in &mut state.turns {
                    turn.cancelled = true;
                }
                // A turn waiting on the user is stopped there: the client
                // owes those requests a "cancelled" answer, and is not
                // waited for.
                self.wire.cancel_turn();
                Ok(Accepted::default())
            }
            // The protocol's general way to give up on a request: for a
            // prompt it is `session/cancel` for that prompt alone. For
            // anything else there is nothing to stop — the answer is
            // already on its way.
            "$/cancel_request" => {
                let wanted = Some(params["requestId"].clone());
                if let Some(at) = state.turns.iter().position(|t| t.id == wanted) {
                    state.turns[at].cancelled = true;
                    if at == 0 {
                        self.wire.cancel_turn();
                    }
                }
                Ok(Accepted::default())
            }
            "session/set_mode" => {
                session_named(&state, params)?;
                let mode = mode_named(&params["modeId"], "modeId")?;
                let (id, option) = (id.clone(), false);
                Ok(Accepted {
                    job: Some(Job::SetMode { id, mode, option }),
                    ..Accepted::default()
                })
            }
            // The options there are: the mode and the model (see
            // `config_options`).
            "session/set_config_option" => {
                session_named(&state, params)?;
                let id = id.clone();
                let job = match params["configId"].as_str() {
                    Some("mode") => {
                        let mode = mode_named(&params["value"], "value")?;
                        let option = true;
                        Job::SetMode { id, mode, option }
                    }
                    // Which models there are is the session's to say: the
                    // value is checked where the change is made.
                    Some("model") => match params["value"].as_str() {
                        Some(model) => {
                            let model = model.to_string();
                            Job::SetModel { id, model }
                        }
                        None => return Err(Failure::params("\"value\" must be a string")),
                    },
                    Some(other) => {
                        let why = format!("no config option '{other}' (there are: mode, model)");
                        return Err(Failure::params(why));
                    }
                    None => return Err(Failure::params("\"configId\" must be a string")),
                };
                Ok(Accepted {
                    job: Some(job),
                    ..Accepted::default()
                })
            }
            "session/close" => {
                let Some(asked) = params["sessionId"].as_str() else {
                    return Err(Failure::params("\"sessionId\" must be a string"));
                };
                // One that is not open — closed already, never there — is
                // as closed as the client wants it.
                if !matches!(&state.session, Opened::Yes(open) if open == asked) {
                    return Ok(Accepted {
                        reply: Some(json!({})),
                        ..Accepted::default()
                    });
                }
                // As `session/cancel`, for the prompt that runs and those
                // that wait: each ends as cancelled before the session
                // thread gets to the closing.
                for turn in &mut state.turns {
                    turn.cancelled = true;
                }
                self.wire.cancel_turn();
                // Closed as far as the client can tell, from here on: its
                // id is unknown, and its directory free for the next one
                // (which the session thread opens after closing this).
                state.session = Opened::No;
                state.root = None;
                state.conversation = None;
                Ok(Accepted {
                    job: Some(Job::Close { id: id.clone() }),
                    ..Accepted::default()
                })
            }
            _ => Err(Failure::new(
                rpc::code::METHOD_NOT_FOUND,
                format!("unknown method '{method}'"),
            )),
        }
    }
}

/// The answer to `initialize`: the version, and what this agent really does.
///
/// The version is 1 whatever the client asked for: the same when it asked
/// for 1, and "the latest this agent supports" when it asked for another,
/// which is what the specification has an agent answer in both cases.
fn hello() -> Value {
    json!({
        "protocolVersion": PROTOCOL,
        "agentCapabilities": {
            // The directory's saved conversations (see `saved`).
            "loadSession": true,
            "sessionCapabilities": { "list": {}, "resume": {}, "close": {}, "delete": {} },
            "promptCapabilities": { "image": true, "audio": false, "embeddedContext": true },
            "mcpCapabilities": { "http": true, "sse": false },
        },
        "agentInfo": {
            "name": "atelier",
            "title": "atelier",
            "version": env!("CARGO_PKG_VERSION"),
        },
        // The model backends authenticate out of band (an API key in the
        // environment, `/login`, claude's own sign-in).
        "authMethods": [],
    })
}

/// Check that `params` names the open session: a request for any other is
/// answered "not found", with the id that was asked for.
fn session_named(state: &State, params: &Value) -> Result<(), Failure> {
    let Some(asked) = params["sessionId"].as_str() else {
        return Err(Failure::params("\"sessionId\" must be a string"));
    };
    match &state.session {
        Opened::Yes(id) if id == asked => Ok(()),
        _ => Err(not_found(
            asked,
            format!("no session '{asked}' on this connection"),
        )),
    }
}

/// The protocol's "resource not found" for the session id `asked`.
fn not_found(asked: &str, message: String) -> Failure {
    Failure {
        code: code::NOT_FOUND,
        message,
        data: Some(json!({ "sessionId": asked })),
    }
}

/// What a session opened in `dir` would save its conversations as —
/// `claude`, `codex`, `local`, or `openai` (which stands for a ChatGPT
/// sign-in too: the two read each other's) — found the way opening one
/// finds its backend: the command line's (`flag`), else the environment's,
/// the project's settings if the project is trusted, the user's, and
/// failing those the CLI that is installed. `None` when that cannot be
/// told (settings that name no backend there is).
///
/// This is how `session/list` knows, with no session open, which saved
/// conversations `session/load` would take: it reads files and asks
/// nobody. A session that changed its backend as it ran (`/local`) is not
/// what this describes.
fn backend_in(dir: &Path, flag: Option<&'static str>) -> Option<&'static str> {
    let settings = crate::settings::Settings::load(dir).unwrap_or_default();
    let trust = crate::trust::Trust::load(dir, &settings, crate::trust::Store::from_env());
    let user = crate::plugins::runtime_user();
    let project = trust.active().then_some(&settings);
    let (cfg, _) = crate::config::Config::startup(flag, project, &user, false).ok()?;
    Some(match &cfg.backend {
        crate::config::Backend::Claude { .. } => "claude",
        crate::config::Backend::Codex { .. } => "codex",
        crate::config::Backend::OpenAi if cfg.start_local => "local",
        crate::config::Backend::OpenAi => "openai",
    })
}

/// The mode a client names in the parameter `name`.
fn mode_named(value: &Value, name: &str) -> Result<Mode, Failure> {
    match value.as_str().map(Mode::parse) {
        Some(Ok(mode)) => Ok(mode),
        _ => {
            let modes: Vec<&str> = Mode::ALL.iter().map(|m| m.name()).collect();
            let why = format!("\"{name}\" must be one of {}", modes.join(", "));
            Err(Failure::params(why))
        }
    }
}

/// The `mcpServers` of a request that opens a session, as servers
/// atelier's MCP layer connects: stdio ones (no `type`) and `http` ones.
/// `sse` was not advertised and is refused.
fn mcp_servers(list: &Value) -> Result<Vec<mcp::Server>, Failure> {
    let entries = match list {
        Value::Null => return Ok(Vec::new()),
        Value::Array(entries) => entries,
        _ => return Err(Failure::params("\"mcpServers\" must be an array")),
    };
    let mut servers = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let bad = |what: &str| Failure::params(format!("mcpServers[{i}]: {what}"));
        let text = |name: &str| {
            let value = entry[name].as_str().filter(|v| !v.is_empty());
            value.ok_or_else(|| bad(&format!("\"{name}\" must be a non-empty string")))
        };
        // `env` and `headers`: lists of `{name, value}`.
        let pairs = |name: &str| {
            let pair = |p: &Value| Some((p["name"].as_str()?.into(), p["value"].as_str()?.into()));
            let list = entry[name].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let pairs: Option<Vec<(String, String)>> = list.iter().map(pair).collect();
            pairs.ok_or_else(|| bad(&format!("\"{name}\" must be a list of name and value")))
        };
        // The name becomes part of tool names (`mcp__<server>__<tool>`),
        // which model APIs hold to letters, digits, `_` and `-`.
        let name: String = text("name")?
            .chars()
            .map(|c| match c {
                c if c.is_ascii_alphanumeric() || c == '-' || c == '_' => c,
                _ => '_',
            })
            .collect();
        let options = mcp::ServerOptions::default();
        servers.push(match entry["type"].as_str() {
            None => {
                let strings = |v: &Value| v.as_str().map(str::to_string);
                let args = entry["args"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                let args: Option<Vec<String>> = args.iter().map(strings).collect();
                mcp::Server::Stdio(mcp::StdioServer {
                    name,
                    command: text("command")?.to_string(),
                    args: args.ok_or_else(|| bad("\"args\" must be strings"))?,
                    env: pairs("env")?,
                    options,
                })
            }
            Some("http") => mcp::Server::Http(mcp::HttpServer {
                name,
                url: text("url")?.to_string(),
                headers: pairs("headers")?,
                options,
                client_id: None,
                // What the client sends in `headers` is the sign-in; none of
                // atelier's own stored tokens go to a server it named.
                tokens: None,
            }),
            Some(other) => {
                return Err(bad(&format!(
                    "the \"{other}\" transport is not supported (stdio and http are)"
                )));
            }
        });
    }
    Ok(servers)
}

/// The built-in slash commands worth offering in an editor: those whose
/// whole effect is on the session or is text to show. Left out are the ones
/// that are the terminal's (`/config`, `/clear`, `/quit`, `/image`: the
/// editor has its own) or need a browser on this machine at a moment the
/// editor does not expect (`/login`). Any of them still runs if typed.
const COMMANDS: &[(&str, &str, Option<&str>)] = &[
    (
        "compact",
        "Shrink the conversation: prune old tool output, summarize older turns",
        Some("instructions for the summary (optional)"),
    ),
    (
        "context",
        "Show where the context window goes, in tokens",
        None,
    ),
    (
        "usage",
        "Show this session's model requests, tokens and cost",
        None,
    ),
    (
        "model",
        "Show or switch the active model",
        Some("provider/model#variant (optional)"),
    ),
    (
        "mode",
        "Show or switch how much runs without asking",
        Some("plan | delegate | ask-edits | auto-edit | yolo (optional)"),
    ),
    (
        "goal",
        "Keep the agent working until a condition holds",
        Some("the condition, or clear (optional)"),
    ),
    (
        "init",
        "Have the agent write or improve this repository's AGENTS.md",
        Some("guidance (optional)"),
    ),
    (
        "memory",
        "List what the agent remembers, or forget one memory",
        Some("forget <name> (optional)"),
    ),
    (
        "brain",
        "Show or sync your Brainmaxxing vault, or start a workflow",
        Some("sync, reflect, meditate, ruminate, plan or review (optional)"),
    ),
    ("skills", "List the skills the agent can load", None),
    (
        "agents",
        "List the subagents and the ones running in the background",
        Some("stop <id> | clean [id] (optional)"),
    ),
    ("tools", "List the available tools", None),
    (
        "mcp",
        "List, add or remove MCP servers",
        Some("add <name> <command…> | remove <name> (optional)"),
    ),
    ("permissions", "List the permission rules in force", None),
    (
        "trust",
        "Accept what this project's atelier.toml runs and grants",
        Some("show | revoke (optional)"),
    ),
    ("new", "Start a fresh conversation in this session", None),
    ("help", "List every command", None),
];

/// What a client calls a mode.
fn mode_title(mode: Mode) -> &'static str {
    match mode {
        Mode::Plan => "Plan",
        Mode::Delegate => "Delegate edits to nixvm",
        Mode::AskEdits => "Ask before edits",
        Mode::AutoEdit => "Auto-edit",
        Mode::Yolo => "Yolo",
    }
}

/// The modes of [`Mode`] as ACP session modes, with the current one.
fn modes(current: Mode) -> Value {
    let available: Vec<Value> = Mode::ALL
        .iter()
        .map(|&m| json!({ "id": m.name(), "name": mode_title(m), "description": m.summary() }))
        .collect();
    json!({ "currentModeId": current.name(), "availableModes": available })
}

/// The session's configuration options: the mode, then the model if the
/// session has one to offer ([`model_option`]).
///
/// The mode as an option is the protocol's newer way to offer the same
/// modes: a choice among them. Both are given, and each is told when the
/// other changes the mode.
fn config_options(current: &Current) -> Value {
    let mode = current.session.mode();
    let options: Vec<Value> = Mode::ALL
        .iter()
        .map(|&m| json!({ "value": m.name(), "name": mode_title(m), "description": m.summary() }))
        .collect();
    let mut all = vec![json!({
        "id": "mode",
        "name": "Mode",
        "description": "How much runs without asking",
        "category": "mode",
        "type": "select",
        "currentValue": mode.name(),
        "options": options,
    })];
    all.extend(model_option(&current.session, &current.started_with));
    Value::from(all)
}

/// The model as a configuration option: the one in use, among those that
/// can be named without asking anybody — opening a session does not wait
/// for the network, nor for a CLI to start.
///
/// - With an OpenAI-compatible endpoint: the model the session `started`
///   with, the models `[models]` gives the other roles, the one in use,
///   and that one with each known variant and with none.
/// - Signed in with ChatGPT: the one in use and its variants. The models
///   of the configuration are on its providers, which is elsewhere.
/// - With the Claude backend: what claude listed if `/models` has asked
///   it, else the aliases it always takes, and the one in use.
/// - With the Codex backend there is no such option: which models it has
///   is known by asking it only (`/models`).
///
/// `/model` takes any model, listed here or not: one that is not is added
/// to the list for as long as it is the one in use.
fn model_option(session: &Session, started: &(String, String)) -> Option<Value> {
    let data = session.models_data(false);
    let backend = data["backend"].as_str().unwrap_or_default();
    let mut choices: Vec<(String, String)> = Vec::new();
    let mut add = |value: &str, about: String| {
        if !choices.iter().any(|(listed, _)| listed == value) {
            choices.push((value.to_string(), about));
        }
    };
    let current = match backend {
        "codex" => return None,
        "claude" => {
            for (value, about) in session.claude_models_known() {
                add(&value, about);
            }
            let chosen = match &session.config().backend {
                crate::config::Backend::Claude { model, .. } => model.clone(),
                _ => None,
            };
            chosen.unwrap_or_else(|| "default".to_string())
        }
        _ => {
            let current = data["current"]["model"].as_str().unwrap_or_default();
            if backend == "openai" {
                if started.0 == backend {
                    add(
                        &started.1,
                        "The model this session started with".to_string(),
                    );
                }
                // Each model a role has of its own, with the roles it serves.
                let roles = data["roles"].as_array().map_or(&[][..], Vec::as_slice);
                let own = roles
                    .iter()
                    .filter(|r| r["own"] == true && r["role"] != "main");
                let mut served: Vec<(&str, Vec<&str>)> = Vec::new();
                for role in own {
                    let (Some(model), Some(name)) = (role["model"].as_str(), role["role"].as_str())
                    else {
                        continue;
                    };
                    match served.iter_mut().find(|(listed, _)| *listed == model) {
                        Some((_, names)) => names.push(name),
                        None => served.push((model, vec![name])),
                    }
                }
                for (model, names) in served {
                    add(model, format!("Configured for: {}", names.join(", ")));
                }
            }
            // The one in use as each variant addresses it, which is how it
            // is addressed now unless `/model` gave it a suffix of its own.
            let cfg = session.config();
            add(
                &cfg.with_variant(current, None),
                "Without a variant".to_string(),
            );
            let mut variants = cfg.variant_names();
            let rank = |name: &str| ["low", "medium", "high"].iter().position(|v| *v == name);
            variants.sort_by_key(|name| (rank(name).unwrap_or(usize::MAX), *name));
            for variant in variants {
                let about = format!("With the variant '{variant}'");
                add(&cfg.with_variant(current, Some(variant)), about);
            }
            current.to_string()
        }
    };
    add(&current, String::new());
    let options: Vec<Value> = choices
        .into_iter()
        .map(|(value, about)| {
            let mut option = json!({ "value": value, "name": value });
            if !about.is_empty() {
                option["description"] = Value::from(about);
            }
            option
        })
        .collect();
    Some(json!({
        "id": "model",
        "name": "Model",
        "description": "The model that answers",
        "category": "model",
        "type": "select",
        "currentValue": current,
        "options": options,
    }))
}

/// The backend and the main model of a session, as [`model_option`] wants
/// them of the session's start.
fn model_of(session: &Session) -> (String, String) {
    let data = session.models_data(false);
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    (text(&data["backend"]), text(&data["current"]["model"]))
}

/// Tell the client the configuration options when they are not the ones it
/// has: after a command that changed the mode or the model (`/mode`,
/// `/model`, `/effort`, `/login`), or one that made more models known
/// (`/models` with the Claude backend).
fn tell_options(shared: &Shared, current: &mut Current) {
    let options = config_options(current);
    if options != current.options {
        current.options = options.clone();
        let update = json!({ "sessionUpdate": "config_option_update", "configOptions": options });
        shared.update(&current.id, update);
    }
}

/// The process's session, once a request opened it.
struct Current {
    session: Session,
    /// The id the client knows it by.
    id: String,
    /// The directory it was opened in.
    root: PathBuf,
    /// The command list as last advertised, to say so when it changes.
    commands: Value,
    /// The mode the directory's session started in: the one a later
    /// session in it starts in too (see [`Agent::seat`]).
    started_in: Mode,
    /// The backend and the main model it started with (see [`model_of`]):
    /// a model to go back to after `/model` named another.
    started_with: (String, String),
    /// The configuration options as last told (see [`tell_options`]).
    options: Value,
    /// The MCP servers clients have named for the sessions here, by name:
    /// connected once.
    servers: Vec<String>,
    /// The saved conversation it holds and that one's title, as last told
    /// (see [`record`]).
    conversation: Option<String>,
    title: Option<String>,
}

/// The session thread's side.
struct Agent<F> {
    shared: Arc<Shared>,
    /// Sets up a session in the current directory.
    open: F,
    max_turns: Option<u32>,
    current: Option<Current>,
    /// The session of the process's directory after its `session/close`:
    /// kept for the next one there (see the module docs).
    kept: Option<Current>,
}

impl<F: FnMut() -> anyhow::Result<Session>> Agent<F> {
    /// Carry out jobs until the client is gone.
    fn serve(mut self, jobs: &Receiver<Job>) {
        loop {
            match jobs.recv_timeout(IDLE_POLL) {
                Ok(Job::Open {
                    id,
                    cwd,
                    servers,
                    saved,
                }) => self.open_session(&id, &cwd, servers, saved),
                Ok(Job::Prompt { id, seq, prompt }) => self.prompt(&id, seq, &prompt),
                Ok(Job::SetMode { id, mode, option }) => self.set_mode(&id, mode, option),
                Ok(Job::SetModel { id, model }) => self.set_model(&id, &model),
                Ok(Job::Close { id }) => {
                    // What it was doing was stopped when the request was
                    // accepted; the prompts it had were answered before
                    // this job was reached.
                    if let Some(closed) = self.current.take() {
                        self.kept = Some(closed);
                    }
                    self.shared.wire.respond(&id, json!({}));
                }
                Ok(Job::Eof) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => self.idle(),
            }
        }
    }

    fn client(&self) -> Client {
        lock(&self.shared.state).client.unwrap_or_default()
    }

    /// `session/set_mode` and `session/set_config_option`: switch the mode
    /// and answer as the request has it — nothing, or every option. A
    /// client may show the mode either way, so the one that was not used is
    /// told.
    fn set_mode(&mut self, id: &Id, mode: Mode, option: bool) {
        // Accepted only with a session open (`session_named`).
        let Some(current) = &mut self.current else {
            return;
        };
        current.session.set_mode(mode);
        let options = config_options(current);
        current.options = options.clone();
        let update = match option {
            true => {
                let result = json!({ "configOptions": options });
                self.shared.wire.respond(id, result);
                json!({ "sessionUpdate": "current_mode_update", "currentModeId": mode.name() })
            }
            false => {
                self.shared.wire.respond(id, json!({}));
                json!({ "sessionUpdate": "config_option_update", "configOptions": options })
            }
        };
        self.shared.update(&current.id, update);
    }

    /// `session/set_config_option` for the model: switch to one of the
    /// models offered, as `/model` does, and answer with every option. A
    /// model that is not among them is refused — `/model` takes any.
    fn set_model(&mut self, id: &Id, model: &str) {
        // Accepted only with a session open (`session_named`).
        let Some(current) = &mut self.current else {
            return;
        };
        let offered = model_option(&current.session, &current.started_with);
        let listed = |option: &Value| {
            let values = option["options"].as_array().map_or(&[][..], Vec::as_slice);
            values.iter().any(|o| o["value"] == model)
        };
        let Some(option) = offered.filter(listed) else {
            let why = format!(
                "\"value\": '{model}' is not one of the models offered \
                 (the prompt `/model {model}` switches to any model)"
            );
            self.shared.wire.fail(id, Failure::params(why));
            return;
        };
        if option["currentValue"] != model {
            current.session.set_model(model);
        }
        let options = config_options(current);
        current.options = options.clone();
        self.shared
            .wire
            .respond(id, json!({ "configOptions": options }));
    }

    /// `session/new`, `session/load`, `session/resume`: open the session in
    /// `cwd`, have it take up the saved conversation if one was asked for,
    /// connect the client's MCP servers, and answer — a new session with
    /// its id, a loaded one after the conversation so far. The commands
    /// follow.
    fn open_session(
        &mut self,
        id: &Id,
        cwd: &Path,
        servers: Vec<mcp::Server>,
        saved: Option<Saved>,
    ) {
        let (mut current, mut notes) = match self.seat(cwd, saved.is_none()) {
            Ok(seat) => seat,
            Err(failure) => return self.not_opened(id, failure),
        };
        match &saved {
            Some(saved) => {
                if let Err(e) = current.session.select_saved(&saved.conversation, false) {
                    // The directory's session is there for the next try.
                    self.kept = Some(current);
                    let why = format!("cannot open session '{}': {e:#}", saved.session);
                    return self.not_opened(id, Failure::new(rpc::code::INTERNAL_ERROR, why));
                }
                current.id = saved.session.clone();
            }
            None => {
                let nanos = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos());
                current.id = format!("sess_{nanos:x}{:x}", std::process::id());
            }
        }
        // The client's servers, next to the configured ones. One it named
        // for an earlier session here is still connected.
        let known = |server: &mcp::Server| current.servers.iter().any(|n| n == server.name());
        let servers: Vec<mcp::Server> = servers.into_iter().filter(|s| !known(s)).collect();
        let names: Vec<String> = servers.iter().map(|s| s.name().to_string()).collect();
        current.servers.extend(names);
        notes.extend(current.session.attach_mcp(servers));

        let client = self.client();
        *lock(&self.shared.serving) = current.id.clone();
        if client.read_file || client.write_file {
            // Once for the process: a later session's is the same.
            files::install(Box::new(ClientFiles {
                shared: Arc::clone(&self.shared),
                client,
            }));
        }
        let replayed = saved.as_ref().is_some_and(|saved| saved.replay);
        if replayed {
            replay(&self.shared, &current, client);
        }
        // What it holds, and by which id the client knows that.
        current.conversation = current.session.conversation_id().map(str::to_string);
        if let Some(conversation) = &current.conversation {
            saved::remember(&current.root, &current.id, conversation);
            let info = saved::info(&current.root, conversation);
            current.title = info.map(|(title, _)| title);
        }
        let mode = current.session.mode();
        current.options = config_options(&current);
        let mut result = json!({ "modes": modes(mode), "configOptions": current.options });
        if saved.is_none() {
            result["sessionId"] = Value::from(current.id.clone());
        }
        // Open before it is answered, so the client can use the id at once.
        {
            let mut state = lock(&self.shared.state);
            state.session = Opened::Yes(current.id.clone());
            state.conversation.clone_from(&current.conversation);
        }
        self.shared.wire.respond(id, result);
        advertise(&self.shared, &mut current);
        for note in notes {
            self.shared.note(&current.id, client, "info", &note);
        }
        self.current = Some(current);
    }

    /// Nothing was opened: the client may try again.
    fn not_opened(&mut self, id: &Id, failure: Failure) {
        let mut state = lock(&self.shared.state);
        state.session = Opened::No;
        state.root = None;
        drop(state);
        self.shared.wire.fail(id, failure);
    }

    /// The session of the directory `cwd`, and what it has to say as it
    /// starts: the one kept from a session closed here — as one that has
    /// just started, for a `fresh` conversation — or one set up now.
    fn seat(&mut self, cwd: &Path, fresh: bool) -> Result<(Current, Vec<String>), Failure> {
        if let Some(mut kept) = self.kept.take() {
            if fresh {
                kept.session.new_conversation();
            }
            kept.session.set_mode(kept.started_in);
            kept.commands = Value::Null;
            kept.conversation = None;
            kept.title = None;
            return Ok((kept, Vec::new()));
        }
        let (mut session, root) = self.open_in(cwd)?;
        session.set_max_steps(self.max_turns);
        // What a terminal session prints as it starts: the project settings
        // waiting to be trusted, hooks that have a problem, each server.
        let mut notes = session.start_hooks(false);
        notes.extend(session.connect_configured_mcp());
        // The process's directory from here on, as the reader knows it.
        let mut state = lock(&self.shared.state);
        state.home = state.root.clone();
        drop(state);
        let current = Current {
            started_in: session.mode(),
            started_with: model_of(&session),
            options: Value::Null,
            session,
            id: String::new(),
            root,
            commands: Value::Null,
            servers: Vec::new(),
            conversation: None,
            title: None,
        };
        Ok((current, notes))
    }

    /// Change to `cwd` and set a session up there.
    fn open_in(&mut self, cwd: &Path) -> Result<(Session, PathBuf), Failure> {
        std::env::set_current_dir(cwd)
            .map_err(|e| Failure::params(format!("\"cwd\": {}: {e}", cwd.display())))?;
        let internal = |e: String| Failure::new(rpc::code::INTERNAL_ERROR, e);
        // As the session will see it (symlinks resolved, as `main` has it).
        let root = std::env::current_dir().map_err(|e| internal(e.to_string()))?;
        let session = (self.open)().map_err(|e| internal(format!("{e:#}")))?;
        Ok((session, root))
    }

    /// Between jobs: output the session produces on its own — messages from
    /// other atelier instances, background jobs that ended.
    fn idle(&mut self) {
        let client = self.client();
        let Some(current) = &mut self.current else {
            return;
        };
        let mut ui = AcpUi::new(&self.shared, current, client, Scope::Idle, 0);
        current.session.poll_background(&mut ui);
        let news = current.session.poll_peers(&mut ui);
        if let Some(notice) = crate::update::take_notice().or_else(crate::own::take_notice) {
            ui.notice(&notice);
        }
        if news {
            // An MCP server may have changed its prompts, which are
            // commands here.
            advertise(&self.shared, current);
        }
    }

    /// `session/prompt`: a slash command, or a turn of the conversation, to
    /// its end — the stop reason is the answer.
    fn prompt(&mut self, id: &Id, seq: u64, prompt: &present::Prompt) {
        let client = self.client();
        let shared = Arc::clone(&self.shared);
        // Accepted only with a session open (`session_named`).
        let Some(current) = &mut self.current else {
            return;
        };
        let mode = current.session.mode();
        let outcome = match shared.cancelled(seq) {
            // Cancelled while it waited its turn: it never starts.
            true => Ok("cancelled"),
            false => run_prompt(&shared, current, client, seq, prompt),
        };
        // What a command may have changed, that the client shows.
        let now = current.session.mode();
        if now != mode {
            let update =
                json!({ "sessionUpdate": "current_mode_update", "currentModeId": now.name() });
            shared.update(&current.id, update);
        }
        tell_options(&shared, current);
        advertise(&shared, current);
        record(&shared, current);
        let (used, _) = current.session.usage();
        if used > 0 {
            let update = json!({
                "sessionUpdate": "usage_update",
                "used": used,
                "size": current.session.context_limit(),
            });
            shared.update(&current.id, update);
        }
        // The prompt is over before its answer says so: a client that has
        // the answer can cancel only what comes next.
        lock(&shared.state).turns.retain(|t| t.seq != seq);
        match outcome {
            Ok(stop) => shared.wire.respond(id, json!({ "stopReason": stop })),
            Err(why) => {
                let failure = Failure::new(rpc::code::INTERNAL_ERROR, why);
                shared.wire.fail(id, failure);
            }
        }
    }
}

/// After a prompt: which saved conversation the session holds now — its
/// first prompt made one, a `/new` or a `/resume` changed it — written
/// down under the id the client has for the session (see [`saved`]), and
/// the client told the conversation's title when that is news.
fn record(shared: &Shared, current: &mut Current) {
    let conversation = current.session.conversation_id().map(str::to_string);
    if conversation != current.conversation {
        if let Some(conversation) = &conversation {
            saved::remember(&current.root, &current.id, conversation);
        }
        current.conversation.clone_from(&conversation);
        // Unless it was closed meanwhile: then it holds nothing here.
        let mut state = lock(&shared.state);
        if matches!(&state.session, Opened::Yes(open) if *open == current.id) {
            state.conversation.clone_from(&conversation);
        }
    }
    let info = conversation.and_then(|conversation| saved::info(&current.root, &conversation));
    if let Some((title, updated)) = info
        && current.title.as_deref() != Some(title.as_str())
    {
        let update = json!({
            "sessionUpdate": "session_info_update",
            "title": title,
            "updatedAt": updated,
        });
        shared.update(&current.id, update);
        current.title = Some(title);
    }
}

/// `session/load`: the conversation so far, as the updates that would have
/// told it — what the user sent, what the agent answered, each tool call
/// with what it produced — oldest first, before the request is answered.
///
/// It is read from what the session keeps (see `agent::transcript`), which
/// is what the model is sent: turns that compaction summarized come back
/// as the summary, reasoning (never kept) does not come back, and a user
/// message is the text that was sent, with what the harness added to it.
/// A CLI backend keeps its transcript itself, so there is nothing to send:
/// the conversation is taken up all the same, and the user is told.
fn replay(shared: &Shared, current: &Current, client: Client) {
    let items = current.session.transcript();
    if items.is_empty() && current.session.is_cli() {
        let why = "This conversation is kept by the backend's own CLI: atelier has no copy of \
                   its earlier messages to show here. It continues from where it stopped.";
        if client.notices {
            return shared.note(&current.id, client, "info", why);
        }
        let chunk =
            json!({ "sessionUpdate": "agent_message_chunk", "content": present::text(why) });
        return shared.update(&current.id, chunk);
    }
    for (n, item) in items.iter().enumerate() {
        let text = item["text"].as_str().unwrap_or_default();
        // Each message is one of its own: two of the same kind in a row
        // are not one long message.
        let message = |kind: &str, text: &str| {
            json!({
                "sessionUpdate": kind,
                "messageId": format!("replayed_{n}"),
                "content": present::text(text),
            })
        };
        let update = match item["type"].as_str() {
            Some("user") => message("user_message_chunk", text),
            Some("assistant") => message("agent_message_chunk", text),
            Some("summary") => {
                let said = format!(
                    "*The conversation before this point was compacted. Its summary:*\n\n{text}"
                );
                message("agent_message_chunk", &said)
            }
            Some("tool") => {
                let name = item["name"].as_str().unwrap_or("tool");
                let args = &item["arguments"];
                // Whether it worked is read back from its result; one that
                // has none did not get to produce any.
                let status = match item["ok"].as_bool() {
                    Some(true) => "completed",
                    _ => "failed",
                };
                let call = shared.next_call.fetch_add(1, Ordering::Relaxed);
                let mut call = json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("call_{call}"),
                    "title": present::title(name, args),
                    "name": name,
                    "kind": present::kind(name),
                    "status": status,
                    "rawInput": args,
                });
                let locations = present::locations(name, args, &current.root);
                if !locations.is_empty() {
                    call["locations"] = Value::from(locations);
                }
                if let Some(output) = item["output"].as_str() {
                    call["content"] = json!([present::output(output)]);
                }
                call
            }
            // The images a tool returned: a count, with nothing to show.
            _ => continue,
        };
        shared.update(&current.id, update);
    }
}

/// Run one prompt and return its stop reason, or why it failed.
fn run_prompt(
    shared: &Shared,
    current: &mut Current,
    client: Client,
    seq: u64,
    prompt: &present::Prompt,
) -> Result<&'static str, String> {
    let mut ui = AcpUi::new(shared, current, client, Scope::Command, seq);
    let session = &mut current.session;
    // A line that starts with a slash is a command, as at the terminal.
    let expanded = if prompt.text.trim_start().starts_with('/') {
        match agent::dispatch(session, &prompt.text, &mut ui) {
            Dispatch::Expanded(expansion) => Some(expansion),
            // `dispatch` only says so of a line with no slash.
            Dispatch::Prompt => Some(prompt.text.clone().into()),
            Dispatch::Handled => None,
            Dispatch::Quit => {
                ui.info("leaving is the editor's: close the thread to end this session");
                None
            }
            Dispatch::Config => {
                ui.info("the settings screen is the terminal interface's: edit atelier.toml");
                None
            }
        }
    } else {
        Some(prompt.text.clone().into())
    };
    ui.flush_command();
    let result = match &expanded {
        None => Ok(()),
        Some(expansion) => {
            ui.scope = Scope::Turn;
            // An image that can't be taken ends the turn before the model
            // is asked anything: without it the prompt is another question.
            let staged = session.stage_images(&prompt.images);
            staged.and_then(|_| session.send_expansion(expansion, &mut ui))
        }
    };
    ui.settle();
    match result {
        // Cancelled, however the turn then ended: the client must be able
        // to tell a cancellation it asked for from a failure.
        _ if ui.stopped || ui.interrupted() => Ok("cancelled"),
        // A turn: why it ended is the session's to say — the provider's
        // finish reason, carried as data to the end of the turn.
        Ok(()) if expanded.is_some() => {
            let reason = session.stop_reason().unwrap_or(StopReason::EndTurn);
            Ok(reason.name())
        }
        // A command that was no prompt.
        Ok(()) => Ok("end_turn"),
        Err(e) if e.is::<StepLimit>() => Ok("max_turn_requests"),
        // A hook refused the prompt: it is not part of the conversation,
        // which is what `refusal` tells the client. Why is for the user.
        Err(e) if e.is::<PromptBlocked>() => {
            ui.notice(&format!("{e:#}"));
            Ok("refusal")
        }
        Err(e) => Err(format!("{e:#}")),
    }
}

/// Tell the client which slash commands there are, when the list is not
/// the one it has: at the start, and after a command that changed it (an
/// MCP server added, a project trusted).
fn advertise(shared: &Shared, current: &mut Current) {
    let builtin = COMMANDS.iter().map(|&(name, description, hint)| {
        (
            name.to_string(),
            description.to_string(),
            hint.map(str::to_string),
        )
    });
    let extra = current.session.extra_commands().into_iter();
    let extra = extra.map(|c| (c.name, c.description, c.hint));
    let commands: Vec<Value> = builtin
        .chain(extra)
        .map(|(name, description, hint)| {
            let mut command = json!({ "name": name, "description": description });
            if let Some(hint) = hint {
                command["input"] = json!({ "hint": hint });
            }
            command
        })
        .collect();
    let commands = Value::from(commands);
    if commands != current.commands {
        let update = json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": commands,
        });
        shared.update(&current.id, update);
        current.commands = commands;
    }
}

/// What an [`AcpUi`] is reporting on, which decides where plain lines go.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// A slash command: its lines are its output, shown as the answer.
    Command,
    /// A turn: the model's text is the answer, and lines from atelier are
    /// notices beside it.
    Turn,
    /// Nothing the client asked for.
    Idle,
}

/// How far a tool call the client was told about has got.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The user was asked, and said this (`true`: go ahead).
    Asked(bool),
    Running,
}

/// A tool call that has been announced and has not ended.
struct Call {
    id: String,
    tool: String,
    stage: Stage,
    /// The change it makes, shown from the start (see [`present::diffs`]).
    diffs: Vec<Value>,
    /// Lines of progress so far (a subagent's steps).
    progress: String,
}

/// The [`Ui`] of an ACP session: each callback is a `session/update`, and
/// the two that need an answer are requests the session thread waits on.
struct AcpUi<'a> {
    shared: &'a Shared,
    client: Client,
    /// The session's id and directory.
    session: String,
    root: PathBuf,
    /// The project's permission rules as the job began, to know when
    /// "always" cannot be offered.
    permissions: Permissions,
    scope: Scope,
    /// The prompt this reports on, to ask whether it was cancelled.
    seq: u64,
    /// The tool calls announced and not ended, oldest first.
    calls: Vec<Call>,
    /// A command's output so far (see [`flush_command`](Self::flush_command)).
    lines: Vec<String>,
    /// The loop was told to stop (it asked, and the answer was yes).
    stopped: bool,
}

impl<'a> AcpUi<'a> {
    /// The interface for one job. It copies what it needs of the session,
    /// which stays free to be driven through it.
    fn new(shared: &'a Shared, current: &Current, client: Client, scope: Scope, seq: u64) -> Self {
        AcpUi {
            shared,
            client,
            session: current.id.clone(),
            root: current.root.clone(),
            permissions: current.session.settings().permissions.clone(),
            scope,
            seq,
            calls: Vec::new(),
            lines: Vec::new(),
            stopped: false,
        }
    }

    fn update(&self, update: Value) {
        self.shared.update(&self.session, update);
    }

    /// A piece of the answer (or of the reasoning behind it).
    fn chunk(&self, kind: &str, text: &str) {
        self.update(json!({ "sessionUpdate": kind, "content": present::text(text) }));
    }

    /// A command's output is lines of plain text, often in columns
    /// (`/context`, `/usage`), and a client renders the answer as Markdown,
    /// which would run them together. So they are collected and sent as one
    /// message: a single line as it is, several as a code block.
    fn flush_command(&mut self) {
        let lines = std::mem::take(&mut self.lines);
        match lines.as_slice() {
            [] => {}
            [line] => self.chunk("agent_message_chunk", &format!("{line}\n\n")),
            lines => {
                let block = format!("```\n{}\n```\n\n", lines.join("\n"));
                self.chunk("agent_message_chunk", &block);
            }
        }
    }

    /// How a tool call is described to the client: the fields `tool_call`
    /// and the `toolCall` of a permission request share.
    fn describe(&self, id: &str, tool: &str, args: &Value, status: &str) -> (Value, Vec<Value>) {
        let mut call = json!({
            "toolCallId": id,
            "title": present::title(tool, args),
            "name": tool,
            "kind": present::kind(tool),
            "status": status,
            "rawInput": args,
        });
        let locations = present::locations(tool, args, &self.root);
        if !locations.is_empty() {
            call["locations"] = Value::from(locations);
        }
        let diffs = present::diffs(tool, args, &self.root);
        if !diffs.is_empty() {
            call["content"] = Value::from(diffs.clone());
        }
        (call, diffs)
    }

    /// Announce a tool call (`tool_call`) and keep track of it.
    fn announce(&mut self, tool: &str, mut call: Value, diffs: Vec<Value>, stage: Stage) {
        let id = call["toolCallId"].as_str().unwrap_or_default().to_string();
        call["sessionUpdate"] = Value::from("tool_call");
        self.update(call);
        self.calls.push(Call {
            id,
            tool: tool.to_string(),
            stage,
            diffs,
            progress: String::new(),
        });
    }

    fn next_call_id(&self) -> String {
        let n = self.shared.next_call.fetch_add(1, Ordering::Relaxed);
        format!("call_{n}")
    }

    /// The end of the job: no call may be left looking as if it still ran.
    /// One is left open when what was approved was not a tool call of the
    /// loop — a command file's shell line (see `agent::dispatch_custom`).
    fn settle(&mut self) {
        for call in std::mem::take(&mut self.calls) {
            let status = match call.stage {
                Stage::Asked(false) => "failed",
                Stage::Asked(true) | Stage::Running => "completed",
            };
            self.update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call.id,
                "status": status,
            }));
        }
    }

    /// Ask the client something on behalf of the running job and wait for
    /// the answer, or for the job to be cancelled.
    fn request(&mut self, method: &str, params: Value) -> Reply {
        let shared = self.shared;
        let stopped = || self.interrupted();
        shared
            .wire
            .call(method, params, Asked::Turn, None, stopped)
            .1
    }
}

impl Ui for AcpUi<'_> {
    fn reasoning(&mut self, text: &str) {
        self.chunk("agent_thought_chunk", text);
    }

    fn content(&mut self, text: &str) {
        self.chunk("agent_message_chunk", text);
    }

    /// The call starts running: `in_progress`, on the call the user was
    /// asked about if there was one, on a new one otherwise.
    fn tool_start(&mut self, name: &str, arguments: &str) {
        let asked = |c: &&mut Call| c.tool == name && c.stage == Stage::Asked(true);
        if let Some(call) = self.calls.iter_mut().find(asked) {
            call.stage = Stage::Running;
            let id = call.id.clone();
            return self.update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": "in_progress",
            }));
        }
        let args = events::arguments(arguments);
        let (call, diffs) = self.describe(&self.next_call_id(), name, &args, "in_progress");
        self.announce(name, call, diffs, Stage::Running);
    }

    /// The call ended: `completed` or `failed`, with what it produced. A
    /// call that was refused before it started (a deny rule, plan mode, a
    /// hook) ends without having been announced, and is announced ended.
    fn tool_end(&mut self, name: &str, result: &str, ok: bool) {
        let status = if ok { "completed" } else { "failed" };
        // Calls that ran together end in the order they started.
        let Some(at) = self.calls.iter().position(|c| c.tool == name) else {
            return self.update(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": self.next_call_id(),
                "title": present::title(name, &Value::Null),
                "name": name,
                "kind": present::kind(name),
                "status": status,
                "content": [present::output(result)],
            }));
        };
        let call = self.calls.remove(at);
        // `content` replaces what the call had: the diff stays with a
        // change that was made, and goes with one that was not.
        let mut content = if ok { call.diffs } else { Vec::new() };
        content.push(present::output(result));
        self.update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call.id,
            "status": status,
            "content": content,
        }));
        // The todo list is the agent's plan: say what it is now.
        if name == "todo"
            && ok
            && let Some(plan) = present::plan(&self.root)
        {
            self.update(plan);
        }
    }

    fn info(&mut self, text: &str) {
        match self.scope {
            Scope::Command => self.lines.push(text.to_string()),
            Scope::Turn | Scope::Idle => {
                self.shared.note(&self.session, self.client, "info", text);
            }
        }
    }

    /// A subagent's progress belongs to the `task` call that started it:
    /// the lines so far are that call's content while it runs.
    fn activity(&mut self, text: &str) {
        let running = |c: &&mut Call| c.stage == Stage::Running;
        let Some(call) = self.calls.iter_mut().rev().find(running) else {
            return self.shared.wire.log(text);
        };
        call.progress.push_str(text.trim_end());
        call.progress.push('\n');
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call.id,
            "content": [present::text_content(&call.progress)],
        });
        self.update(update);
    }

    /// Something went wrong beside the answer. A client that shows notices
    /// gets one; for one that doesn't, the specification's fallback: the
    /// conversation, where the user is looking.
    /// The prompt's stop reason (`max_tokens`, `refusal`) says it, and the
    /// client shows that its own way: a paragraph of ours would say it
    /// twice.
    fn stopped_short(&mut self, _why: &str) {}

    fn notice(&mut self, text: &str) {
        if self.client.notices || self.scope == Scope::Idle {
            return self
                .shared
                .note(&self.session, self.client, "warning", text);
        }
        self.flush_command();
        self.chunk("agent_message_chunk", &format!("\n\n{}\n\n", text.trim()));
    }

    /// The parallel reviewer's note is commentary on the work, not the
    /// answer: a thought.
    fn subconscious(&mut self, text: &str) {
        self.chunk(
            "agent_thought_chunk",
            &format!("\n\n[review] {}\n\n", text.trim()),
        );
    }

    /// `session/request_permission`, for the call announced with it as
    /// `pending`. Anything but a clear yes is a no: an option that was not
    /// offered, an error, a cancelled turn.
    fn ask_approval(&mut self, tool: &str, arguments: &str) -> Approval {
        #[cfg(unixlike)]
        if crate::manager::requests::enabled() {
            return crate::manager::requests::approval(tool, arguments, || {
                self.shared.wire.closed() || self.interrupted()
            });
        }
        // What a command printed so far is what the user needs to have
        // read before being asked.
        self.flush_command();
        let args = events::arguments(arguments);
        let (mut call, diffs) = self.describe(&self.next_call_id(), tool, &args, "pending");
        let mut content = diffs.clone();
        for signal in crate::risk::signals(tool, arguments) {
            content.push(present::text_content(&format!("⚠ {signal}")));
        }
        let mut options = vec![json!({
            "optionId": "allow-once", "name": "Allow once", "kind": "allow_once",
        })];
        // "Always" saves the narrowest permission rule that lets this call
        // through. Where a rule asks every time, no saved rule would
        // change that, so it is not offered — and the rule is named.
        match crate::serve::asking_rule(&self.permissions, &self.root, tool, arguments) {
            Some(rule) => {
                let why = format!("the rule `{rule}` asks before this runs");
                content.push(present::text_content(&why));
            }
            None => options.push(json!({
                "optionId": "allow-always",
                "name": "Always allow calls like this one (saves a rule to atelier.toml)",
                "kind": "allow_always",
            })),
        }
        options.push(json!({
            "optionId": "reject-once", "name": "Reject", "kind": "reject_once",
        }));
        if !content.is_empty() {
            call["content"] = Value::from(content);
        }
        self.announce(tool, call.clone(), diffs, Stage::Asked(false));
        let params = json!({ "sessionId": self.session, "toolCall": call, "options": options });
        let approval = match self.request("session/request_permission", params) {
            Reply::Result(answer) => {
                let outcome = &answer["outcome"];
                let chosen = outcome["optionId"]
                    .as_str()
                    .filter(|_| outcome["outcome"] == "selected");
                match chosen {
                    Some("allow-once") => Approval::Once,
                    Some("allow-always") => Approval::Always,
                    _ => Approval::Deny,
                }
            }
            Reply::Error(_) | Reply::Cancelled(_) => Approval::Deny,
        };
        if let Some(call) = self.calls.last_mut() {
            call.stage = Stage::Asked(!matches!(approval, Approval::Deny));
        }
        approval
    }

    /// The `ask` tool's question, as a form elicitation — the protocol's
    /// way to ask the user for structured input — where the client offers
    /// that. Where it doesn't there is no one to ask, and the model is told
    /// to decide for itself, as in a headless run.
    fn ask_user(&mut self, question: &Question) -> Option<Answer> {
        #[cfg(unixlike)]
        if crate::manager::requests::enabled() {
            return Some(crate::manager::requests::question(question, || {
                self.shared.wire.closed() || self.interrupted()
            }));
        }
        if !self.client.form {
            return None;
        }
        let mut params = json!({
            "sessionId": self.session,
            "mode": "form",
            "message": question.question,
            "requestedSchema": present::question_form(question),
        });
        if let Some(call) = self.calls.iter().rev().find(|c| c.tool == "ask") {
            params["toolCallId"] = Value::from(call.id.clone());
        }
        match self.request("elicitation/create", params) {
            Reply::Result(answer) if answer["action"] == "accept" => {
                let given = present::question_answer(&answer["content"]);
                match events::answer(&given, question) {
                    Ok(answer) => Some(answer),
                    Err(why) => {
                        self.notice(&format!("elicitation/create: {why}; taken as declined"));
                        Some(Answer::Declined)
                    }
                }
            }
            // Declined, dismissed, or the turn was cancelled.
            Reply::Result(_) | Reply::Cancelled(_) => Some(Answer::Declined),
            Reply::Error(_) => None,
        }
    }

    fn interrupted(&mut self) -> bool {
        // A prompt can be cancelled; what the session does on its own
        // between prompts cannot.
        let stop = self.scope != Scope::Idle && self.shared.cancelled(self.seq);
        self.stopped |= stop;
        stop
    }
}

/// The editor as the place files are read from and written to (see
/// [`crate::tools::files`]): `fs/read_text_file` and `fs/write_text_file`,
/// each used only if the client said it serves it. This is how the agent
/// sees a buffer that is not saved yet, and how its edits show up in the
/// editor as they are made.
struct ClientFiles {
    shared: Arc<Shared>,
    client: Client,
}

impl ClientFiles {
    fn call(&self, method: &str, mut params: Value) -> Reply {
        // The session whose tool asks: the one the session thread holds.
        params["sessionId"] = Value::from(lock(&self.shared.serving).clone());
        let timeout = Some(FILE_TIMEOUT);
        let wire = &self.shared.wire;
        wire.call(method, params, Asked::Work, timeout, || false).1
    }
}

impl FileAccess for ClientFiles {
    /// The client's text for the file, or the disk's when it has none to
    /// give: a path outside its workspace, a file that is not text, one
    /// that does not exist (the disk then says so in the usual words).
    fn read(&self, path: &Path) -> Option<io::Result<String>> {
        if !self.client.read_file {
            return None;
        }
        let params = json!({ "path": path.display().to_string() });
        match self.call("fs/read_text_file", params) {
            Reply::Result(result) => result["content"].as_str().map(|text| Ok(text.to_string())),
            Reply::Error(_) | Reply::Cancelled(_) => None,
        }
    }

    /// Through the client or not at all: a write it refuses is not made
    /// behind its back on the disk.
    fn write(&self, path: &Path, text: &str) -> Option<io::Result<()>> {
        if !self.client.write_file {
            return None;
        }
        let params = json!({ "path": path.display().to_string(), "content": text });
        Some(match self.call("fs/write_text_file", params) {
            Reply::Result(_) => Ok(()),
            Reply::Error(error) => {
                let why = error["message"].as_str().unwrap_or("no reason given");
                Err(io::Error::other(format!(
                    "the editor refused the write: {why}"
                )))
            }
            Reply::Cancelled(_) => Err(io::Error::other("the editor did not answer the write")),
        })
    }
}
