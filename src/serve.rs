//! `atelier serve`: a session driven by another program, as JSON-RPC 2.0
//! over stdio.
//!
//! atelier's own interface is an input line, a status strip and scrollback,
//! on purpose. Anything richer — an editor integration, a web page, another
//! agent — lives outside this repository and talks to atelier through this
//! protocol, which is the whole reference for it together with
//! `docs/protocol.md`. It is `--print --output-format stream-json`
//! ([`crate::headless`]) grown the other half of a conversation: the same
//! events (their payloads are built once, in [`crate::events`]), plus what a
//! one-way stream cannot do — answer approval prompts, steer or interrupt a
//! running turn, run slash commands.
//!
//! One message per line, both ways; stdout carries protocol messages and
//! nothing else (logs go to stderr). One session per process.
//!
//! # Two threads
//!
//! The structure is the TUI's ([`crate::tui`]) with the pipe in place of the
//! keyboard: whoever owns the [`Session`] is busy for as long as a turn
//! runs, so someone else has to keep listening.
//!
//! - The **session thread** (the caller of [`run`]) owns the [`Session`]. It
//!   takes [`Job`]s off a channel one at a time — the handshake, a turn, a
//!   slash command, a query (see [`query`]), the shutdown — and, between
//!   jobs, polls for what the session produces on its own (messages from
//!   other instances, background jobs that ended), as the TUI's idle prompt
//!   does. Everything a job reports goes through [`ServeUi`], which writes
//!   one notification per [`Ui`] callback.
//! - The **reader thread** owns stdin. It answers at once whatever needs no
//!   session — a turn's id, `turn/steer` (a shared queue the turn drains
//!   between steps, like lines typed mid-turn), `turn/interrupt` (a flag the
//!   turn polls, like Ctrl-C), `session/status` (a snapshot the session
//!   thread publishes) — queues the rest as jobs, and hands the client's
//!   answers to whoever is waiting for them.
//!
//! That last part is why the session never reads stdin itself: an approval
//! prompt blocks the session thread inside [`Ui::ask_approval`] on a channel,
//! and the reader thread, still free, routes the client's answer to it — or
//! cancels it when the turn is interrupted. So a turn waiting on an answer
//! can still be steered, interrupted, or asked for its status.
//!
//! A `bash` command the client's user can type to works the same way: the
//! session thread runs it (inside [`Ui::command_input`]'s caller, see
//! [`crate::tools::terminal`]) and polls a queue the reader thread fills
//! from `command/input`. What is typed crosses atelier in that queue and
//! nowhere else: it is not logged, and no event repeats it.
//!
//! What only the session can answer waits for it: `session/history` (see
//! [`history`]) is a job, refused while a turn or a command runs.
//!
//! What is running ([`State::running`]) is decided by the reader thread
//! when it accepts a request and cleared by the session thread *before* it
//! reports the end (`turn/ended`, a command's result), so a client that has
//! seen the end can start the next thing without a race.
//!
//! # Leaving
//!
//! `shutdown` is a job, so it waits its turn and the session is dropped the
//! normal way. When the client is gone (EOF on stdin) or forces the
//! shutdown while a turn runs, the turn is interrupted first — and since a
//! turn only notices that at its next streamed chunk or tool boundary (the
//! same limit Ctrl-C has), a watchdog ends the process if it has not let go
//! after [`GRACE`].

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::agent::{self, Approval, Dispatch, Session, StepLimit, StopReason, Ui};
use crate::events;
use crate::permissions::{Decision, Policy, Runs};
use crate::rpc::{self, Failure, Id, Reply, Scope as Asked, Why, Wire, lock};
use crate::settings::Permissions;
use crate::tools::ask::{Answer, Question};
use crate::tools::change::FileChange;
use crate::tools::terminal::{self, CommandEvent, CommandInput};

pub(crate) mod history;

pub(crate) mod workers;

pub(crate) mod query;

/// The protocol version this build speaks (`initialize` reports it).
pub(crate) const PROTOCOL: u64 = 1;

/// How often the idle session looks for output of its own (see `idle`).
const IDLE_POLL: Duration = Duration::from_millis(200);

/// How long an interrupted turn has to let go once the client is gone or
/// has forced a shutdown, before the process ends regardless.
const GRACE: Duration = Duration::from_secs(5);

/// This protocol's own JSON-RPC error codes, in the range the standard
/// leaves to applications (the standard's are in [`rpc::code`]). They are
/// part of the contract (`docs/protocol.md`): never renumber.
pub(crate) mod code {
    /// A turn or a command is running, and this needs the session idle.
    pub const TURN_RUNNING: i64 = -32001;
    /// A request other than `initialize` came first.
    pub const NOT_INITIALIZED: i64 = -32002;
    /// `turn/steer` or `turn/interrupt` with no turn to act on.
    pub const NO_TURN: i64 = -32003;
    /// `shutdown` would stop background work; `force` goes ahead.
    pub const BACKGROUND_RUNNING: i64 = -32004;
    /// `initialize`, a second time.
    pub const ALREADY_INITIALIZED: i64 = -32005;
    /// `command/input` with no command running that can be typed to.
    pub const NO_COMMAND: i64 = -32006;
    /// Another atelier owns this directory's session (see [`super::in_use`]).
    pub const SESSION_IN_USE: i64 = -32010;
    /// The session's owner takes no remote (see [`crate::own`]).
    pub const NO_REMOTE: i64 = -32011;
}

/// `atelier serve`, as asked for on the command line (see `cli`).
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    /// `--approval-timeout`: how long an `approval/request` or a
    /// `question/request` waits for the client's answer before it counts as
    /// "deny" / "no one to ask". `None` waits for as long as it takes: the
    /// client is usually showing the prompt to a person.
    pub approval_timeout: Option<Duration>,
}

/// Serve `session` to the program on the other end of stdin/stdout until it
/// asks to stop or goes away, and return the exit status: 0, since how each
/// turn went was reported to the client as it happened.
pub fn run(session: Session, opts: Options) -> u8 {
    let shared = Arc::new(Shared {
        cwd: std::env::current_dir().unwrap_or_default(),
        approval_timeout: opts.approval_timeout,
        state: Mutex::new(State {
            phase: Phase::New,
            running: None,
            turns: 0,
            status: Value::Null,
            queue: VecDeque::new(),
            command: None,
        }),
        started: Condvar::new(),
        stop: AtomicBool::new(false),
        terminal: AtomicBool::new(false),
        wire: Wire::new("serve"),
    });
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let reader = Arc::clone(&shared);
    std::thread::spawn(move || reader.read_requests(&jobs_tx));
    // Another atelier taking the session over (see `own`) stops the turn
    // as a forced shutdown does; the session thread sees to the rest.
    let yielding = Arc::clone(&shared);
    crate::own::on_yield(move || {
        yielding.stop.store(true, Ordering::Relaxed);
        yielding.wire.cancel_turn();
    });
    Server {
        shared,
        session,
        ready: false,
    }
    .serve(&jobs_rx);
    0
}

/// `atelier serve` started in a directory whose session another atelier
/// owns (`live`), with no flag saying what to do about it. The client is
/// the one to ask, so it is told in the protocol: `initialize` — and
/// anything else — fails with `-32010` and `data` describing the owner and
/// the choices; `session/take_over` makes one (`act` carries it out), and
/// `shutdown` or the end of input is the other. Returns how the start goes
/// on: with the session, once it was taken over, or out.
pub fn in_use(
    live: &crate::own::Live,
    mut act: impl FnMut(crate::own::Choice) -> anyhow::Result<crate::own::Start>,
) -> crate::own::Start {
    use crate::own::{Choice, Start};
    use std::io::BufRead;

    let wire = Wire::new("serve");
    let mut live = live.clone();
    let refusal = |live: &crate::own::Live| Failure {
        code: code::SESSION_IN_USE,
        message: format!(
            "a session is already running in this directory (pid {}): {}take it over with \
             session/take_over, or leave with shutdown",
            live.record.pid,
            match crate::own::takes_remotes(live) {
                true => "join it with session/attach, ",
                false => "",
            }
        ),
        data: Some(json!({
            "owner": owner_data(live),
            "choices": match crate::own::takes_remotes(live) {
                true => json!(["attach", "take_over", "cancel"]),
                false => json!(["take_over", "cancel"]),
            },
        })),
    };
    wire.log(&crate::own::in_use_message(&live));
    let mut line = Vec::new();
    loop {
        line.clear();
        // Line by line, so that what follows the choice is left for the
        // session's own reader.
        match std::io::stdin().lock().read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return Start::Exit(crate::own::EXIT_IN_USE),
            Ok(_) => {}
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            if !line.iter().all(u8::is_ascii_whitespace) {
                let why = Failure::new(rpc::code::PARSE_ERROR, "parse error");
                wire.fail(&Some(Value::Null), why);
            }
            continue;
        };
        let id = message.get("id").cloned();
        match message["method"].as_str() {
            // From here the client speaks to the owner: its next line is
            // the `initialize` that makes it a remote.
            Some("session/attach") => match act(Choice::Attach) {
                Ok(Start::Attach(live)) => {
                    wire.respond(&id, json!({ "attached": true }));
                    return Start::Attach(live);
                }
                // The session went free meanwhile, and is this process's.
                Ok(Start::Go { took_over }) => {
                    wire.respond(&id, json!({ "attached": false }));
                    return Start::Go { took_over };
                }
                Ok(_) => {
                    let why = "the session's owner takes no remote";
                    wire.fail(&id, Failure::new(code::NO_REMOTE, why));
                }
                Err(e) => wire.fail(
                    &id,
                    Failure::new(rpc::code::INTERNAL_ERROR, format!("{e:#}")),
                ),
            },
            Some("session/take_over") => match act(Choice::TakeOver) {
                Ok(Start::Go { took_over }) => {
                    wire.respond(&id, json!({ "took_over": took_over }));
                    return Start::Go { took_over };
                }
                Ok(Start::Attach(_)) => {}
                // Not the session that was there any more: the choice is
                // put again, about the one that is.
                Ok(Start::InUse(now)) => {
                    live = now;
                    wire.fail(&id, refusal(&live));
                }
                Ok(Start::Exit(_)) => wire.fail(&id, refusal(&live)),
                Err(e) => wire.fail(
                    &id,
                    Failure::new(rpc::code::INTERNAL_ERROR, format!("{e:#}")),
                ),
            },
            Some("shutdown") => {
                wire.respond(&id, json!({}));
                return Start::Exit(crate::own::EXIT_CANCELLED);
            }
            Some(_) => wire.fail(&id, refusal(&live)),
            None => {}
        }
    }
}

/// The owner of a live session, as `-32010`'s `data.owner` describes it.
fn owner_data(live: &crate::own::Live) -> Value {
    let record = &live.record;
    let status = live.status.as_ref();
    let of = |key: &str| status.map_or(Value::Null, |s| s[key].clone());
    json!({
        "pid": record.pid,
        "kind": record.kind.name(),
        "since": record.since,
        "tty": record.tty,
        "version": record.version,
        "answers": status.is_some(),
        "busy": of("busy"),
        "jobs": of("jobs"),
        "agents": of("agents"),
        "client": of("client"),
        "remote": crate::own::takes_remotes(live),
    })
}

/// Work for the session thread, in the order the client asked for it.
enum Job {
    Initialize {
        id: Id,
        client: Value,
    },
    Turn {
        turn: u64,
        text: String,
        images: Vec<String>,
        max_turns: Option<u32>,
    },
    Command {
        id: Id,
        line: String,
    },
    /// `session/history`: a page of the conversation so far.
    History {
        id: Id,
        page: history::Page,
    },
    Query {
        id: Id,
        query: query::Query,
    },
    Shutdown {
        id: Id,
        force: bool,
    },
    /// `settings/get`, or `settings/set` (see [`crate::settings_api`]).
    Settings {
        id: Id,
        set: bool,
        params: Value,
    },
    /// `workers/list`, or `workers/view` of this view of this id (see
    /// [`workers`]).
    Workers {
        id: Id,
        view: Option<(String, String)>,
    },
    /// stdin ended: the client is gone.
    Eof,
}

/// Where the handshake stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing but `initialize` is accepted.
    New,
    /// `initialize` is being carried out (servers are connecting). The
    /// reader thread waits this out, so requests a client wrote right behind
    /// its `initialize` are served in order rather than refused.
    Starting,
    Ready,
}

/// What the session thread is busy with.
#[derive(Clone, Copy)]
enum Running {
    Turn(u64),
    Command,
}

/// What both threads need to agree on, under one lock.
struct State {
    phase: Phase,
    running: Option<Running>,
    /// Turns started so far; the last one's id.
    turns: u64,
    /// The session as of the last time its thread was free to look (see
    /// [`Server::publish`]): what `session/status` answers with while the
    /// session itself is busy running a turn.
    status: Value,
    /// Messages for the running turn (`turn/steer`), until it takes them.
    queue: VecDeque<String>,
    /// While a `bash` command runs on a terminal the client's user can
    /// type to: what they did (`command/input`), until the command takes
    /// it. `None` when no such command is running.
    command: Option<Vec<CommandInput>>,
}

/// The session is not idle: the refusal for what needs it to be.
fn busy(running: Running) -> Failure {
    match running {
        Running::Turn(turn) => Failure {
            code: code::TURN_RUNNING,
            message: format!(
                "turn {turn} is running: steer it with turn/steer, or stop it with turn/interrupt"
            ),
            data: Some(json!({ "turn": turn })),
        },
        Running::Command => Failure::new(code::TURN_RUNNING, "a command is running"),
    }
}

/// What the reader thread does about a request it accepted: answer now,
/// queue a job (which answers later, unless the answer is already here), or
/// both — in that order, so a turn's id reaches the client before the
/// turn's first event.
#[derive(Default)]
struct Accepted {
    reply: Option<Value>,
    job: Option<Job>,
    /// A forced shutdown: the process ends even if the session thread
    /// never gets to the job.
    watchdog: bool,
}

/// State shared by the two threads.
struct Shared {
    /// The project root, for the session's description and for matching
    /// permission rules.
    cwd: PathBuf,
    approval_timeout: Option<Duration>,
    state: Mutex<State>,
    /// Signalled when the handshake is done (see [`Phase::Starting`]).
    started: Condvar,
    /// Set by `turn/interrupt`, read by the running turn through
    /// [`Ui::interrupted`], cleared when a turn is accepted.
    stop: AtomicBool,
    /// The client said, in `initialize`, that it shows a running command's
    /// terminal to somebody who can type to it (`"terminal": true`).
    terminal: AtomicBool,
    /// stdout, and the requests made of the client that it has not answered.
    wire: Wire,
}

impl Shared {
    /// The reader thread: every line of stdin, until it ends.
    fn read_requests(&self, jobs: &Sender<Job>) {
        self.wire
            .read(|method, id, params| match self.accept(method, id, params) {
                Ok(accepted) => {
                    if let Some(reply) = accepted.reply {
                        self.wire.respond(id, reply);
                    }
                    if let Some(job) = accepted.job {
                        let _ = jobs.send(job);
                    }
                    if accepted.watchdog {
                        rpc::watchdog(GRACE);
                    }
                }
                Err(failure) => self.wire.fail(id, failure),
            });
        // The client is gone: a shutdown it can no longer be asked to
        // confirm. Whatever is running is stopped, as far as it can be.
        self.wire.close();
        self.stop.store(true, Ordering::Relaxed);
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
        let mut state = lock(&self.state);
        while state.phase == Phase::Starting {
            state = self.started.wait(state).unwrap_or_else(|p| p.into_inner());
        }
        if method == "initialize" {
            if state.phase != Phase::New {
                let why = "initialize was already called";
                return Err(Failure::new(code::ALREADY_INITIALIZED, why));
            }
            if !(params["protocol"].is_null() || params["protocol"].as_u64().is_some()) {
                return Err(Failure::params("\"protocol\" must be a version number"));
            }
            match &params["terminal"] {
                Value::Null => {}
                Value::Bool(terminal) => self.terminal.store(*terminal, Ordering::Relaxed),
                _ => return Err(Failure::params("\"terminal\" must be true or false")),
            }
            state.phase = Phase::Starting;
            let client = params["client"].clone();
            return Ok(Accepted {
                job: Some(Job::Initialize {
                    id: id.clone(),
                    client,
                }),
                ..Accepted::default()
            });
        }
        if state.phase != Phase::Ready {
            let why = "initialize first";
            return Err(Failure::new(code::NOT_INITIALIZED, why));
        }
        match method {
            "turn/start" => {
                let text = string_param(params, "text")?;
                let images = match &params["images"] {
                    Value::Null => Vec::new(),
                    Value::Array(list) => list
                        .iter()
                        .map(|v| v.as_str().map(str::to_string))
                        .collect::<Option<Vec<String>>>()
                        .ok_or_else(|| Failure::params("\"images\" must be strings"))?,
                    _ => return Err(Failure::params("\"images\" must be an array")),
                };
                let max_turns = match &params["max_turns"] {
                    Value::Null => None,
                    v => Some(
                        v.as_u64()
                            .and_then(|n| u32::try_from(n).ok())
                            .filter(|&n| n > 0)
                            .ok_or_else(|| {
                                Failure::params("\"max_turns\" must be a positive number")
                            })?,
                    ),
                };
                if let Some(running) = state.running {
                    return Err(busy(running));
                }
                state.turns += 1;
                let turn = state.turns;
                state.running = Some(Running::Turn(turn));
                // Here rather than on the session thread: an interrupt that
                // arrives before the turn has begun must still stop it.
                self.stop.store(false, Ordering::Relaxed);
                Ok(Accepted {
                    reply: Some(json!({ "turn": turn })),
                    job: Some(Job::Turn {
                        turn,
                        text,
                        images,
                        max_turns,
                    }),
                    ..Accepted::default()
                })
            }
            "turn/steer" => {
                let text = string_param(params, "text")?;
                let Some(Running::Turn(turn)) = state.running else {
                    let why = "no turn is running: start one with turn/start";
                    return Err(Failure::new(code::NO_TURN, why));
                };
                // Under the state lock, which the turn's end also takes: a
                // message accepted here is delivered or handed back in
                // `turn/ended`, never lost between the two.
                state.queue.push_back(text);
                Ok(Accepted {
                    reply: Some(json!({ "turn": turn, "queued": state.queue.len() })),
                    ..Accepted::default()
                })
            }
            // What waits for the running turn is dropped: the messages
            // it has not taken are not handed back at its end either.
            "turn/unsteer" => {
                let Some(Running::Turn(turn)) = state.running else {
                    return Err(Failure::new(code::NO_TURN, "no turn is running"));
                };
                let dropped = state.queue.len();
                state.queue.clear();
                Ok(Accepted {
                    reply: Some(json!({ "turn": turn, "dropped": dropped })),
                    ..Accepted::default()
                })
            }
            "turn/interrupt" => {
                let Some(Running::Turn(turn)) = state.running else {
                    return Err(Failure::new(code::NO_TURN, "no turn is running"));
                };
                self.stop.store(true, Ordering::Relaxed);
                // A turn waiting on an answer is stopped there: the answer
                // is "deny".
                self.wire.cancel_turn();
                Ok(Accepted {
                    reply: Some(json!({ "turn": turn })),
                    ..Accepted::default()
                })
            }
            "command/input" => {
                let input = command_input(params)?;
                let Some(queue) = state.command.as_mut() else {
                    let why = "no command is running that can be typed to";
                    return Err(Failure::new(code::NO_COMMAND, why));
                };
                queue.extend(input);
                Ok(Accepted {
                    reply: Some(json!({})),
                    ..Accepted::default()
                })
            }
            "command/run" => {
                let line = string_param(params, "line")?;
                if let Some(running) = state.running {
                    return Err(busy(running));
                }
                state.running = Some(Running::Command);
                Ok(Accepted {
                    job: Some(Job::Command {
                        id: id.clone(),
                        line,
                    }),
                    ..Accepted::default()
                })
            }
            // The settings are the session's to read and to change: both
            // wait for it to be idle, like a command.
            "settings/get" | "settings/set" => {
                if let Some(running) = state.running {
                    return Err(busy(running));
                }
                state.running = Some(Running::Command);
                Ok(Accepted {
                    job: Some(Job::Settings {
                        id: id.clone(),
                        set: method == "settings/set",
                        params: params.clone(),
                    }),
                    ..Accepted::default()
                })
            }
            // Read with the session's worker tools, hooks and approval
            // rules included: a job for the session, like a command.
            "workers/list" | "workers/view" => {
                let view = workers::view(method, params)?;
                if let Some(running) = state.running {
                    return Err(busy(running));
                }
                state.running = Some(Running::Command);
                Ok(Accepted {
                    job: Some(Job::Workers {
                        id: id.clone(),
                        view,
                    }),
                    ..Accepted::default()
                })
            }
            "session/status" => {
                let mut status = state.status.clone();
                status["turn"] = match state.running {
                    Some(Running::Turn(turn)) => Value::from(turn),
                    _ => Value::Null,
                };
                status["busy"] = Value::Bool(state.running.is_some());
                status["queued"] = Value::from(state.queue.len());
                Ok(Accepted {
                    reply: Some(status),
                    ..Accepted::default()
                })
            }
            "session/history" => {
                let page = history::Page::parse(params)?;
                // The session is the other thread's while it works, and a
                // turn half done is not a history (see `history`). Queued
                // without marking the session busy: it is answered before
                // whatever the client starts next.
                if let Some(running) = state.running {
                    return Err(busy(running));
                }
                Ok(Accepted {
                    job: Some(Job::History {
                        id: id.clone(),
                        page,
                    }),
                    ..Accepted::default()
                })
            }
            "shutdown" => {
                let force = match &params["force"] {
                    Value::Null => false,
                    Value::Bool(force) => *force,
                    _ => return Err(Failure::params("\"force\" must be true or false")),
                };
                if let Some(running) = state.running {
                    if !force {
                        return Err(busy(running));
                    }
                    self.stop.store(true, Ordering::Relaxed);
                    self.wire.cancel_turn();
                }
                Ok(Accepted {
                    job: Some(Job::Shutdown {
                        id: id.clone(),
                        force,
                    }),
                    watchdog: force,
                    ..Accepted::default()
                })
            }
            _ => {
                let Some(query) = query::Query::parse(method, params)? else {
                    return Err(Failure::new(
                        rpc::code::METHOD_NOT_FOUND,
                        format!("unknown method '{method}'"),
                    ));
                };
                // Like a command: it needs the session, which a turn has.
                if let Some(running) = state.running {
                    return Err(busy(running));
                }
                state.running = Some(Running::Command);
                Ok(Accepted {
                    job: Some(Job::Query {
                        id: id.clone(),
                        query,
                    }),
                    ..Accepted::default()
                })
            }
        }
    }
}

/// What `session` is: where, which model through which backend, in which
/// permission mode.
pub(crate) fn describe(session: &Session, cwd: &Path) -> Value {
    // The label names the model actually asked (`chatgpt:<model>` when
    // signed in with ChatGPT), which the configured one may not be.
    let model = session.backend_label();
    let backend = session.backend_name();
    json!({
        "cwd": cwd.display().to_string(),
        "model": model,
        "backend": backend,
        "mode": session.mode().name(),
    })
}

/// `session` as `session/status` reports it, less what is live (`busy`,
/// `turn`, `queued`).
pub(crate) fn status(session: &Session, cwd: &Path) -> Value {
    let (context_tokens, output_tokens) = session.usage();
    let mut status = describe(session, cwd);
    status["conversation_id"] = session.conversation_id().into();
    status["usage"] = json!({
        "context_tokens": context_tokens,
        "output_tokens": output_tokens,
    });
    status["context_limit"] = Value::from(session.context_limit());
    status["background"] = Value::from(session.background_tasks());
    status
}

/// What a `command/input` asks for, in the order it is applied: the
/// keyboard taken, the window's size, the keys, the keyboard given back.
pub(crate) fn command_input(params: &Value) -> Result<Vec<CommandInput>, Failure> {
    let mut input = Vec::new();
    let attached = match &params["attached"] {
        Value::Null => None,
        Value::Bool(attached) => Some(*attached),
        _ => return Err(Failure::params("\"attached\" must be true or false")),
    };
    if attached == Some(true) {
        input.push(CommandInput::Attach);
    }
    let size = |name: &str| match &params[name] {
        Value::Null => Ok(None),
        v => match v.as_u64().and_then(|n| u16::try_from(n).ok()) {
            Some(n) if n > 0 => Ok(Some(n)),
            _ => Err(Failure::params(format!(
                "\"{name}\" must be a positive number"
            ))),
        },
    };
    match (size("cols")?, size("rows")?) {
        (Some(cols), Some(rows)) => input.push(CommandInput::Resize { cols, rows }),
        (None, None) => {}
        _ => return Err(Failure::params("\"cols\" and \"rows\" go together")),
    }
    match &params["data"] {
        Value::Null => {}
        Value::String(data) if data.is_empty() => {}
        Value::String(data) => input.push(CommandInput::Bytes(data.as_bytes().to_vec())),
        _ => return Err(Failure::params("\"data\" must be a string")),
    }
    if attached == Some(false) {
        input.push(CommandInput::Detach);
    }
    if input.is_empty() {
        return Err(Failure::params(
            "nothing to do: give \"data\", \"attached\", or \"cols\" and \"rows\"",
        ));
    }
    Ok(input)
}

/// A required, non-empty string parameter.
pub(crate) fn string_param(params: &Value, name: &str) -> Result<String, Failure> {
    match params[name].as_str() {
        Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
        _ => Err(Failure::params(format!(
            "\"{name}\" must be a non-empty string"
        ))),
    }
}

/// The session thread's side: the session and what it serves it to.
struct Server {
    shared: Arc<Shared>,
    session: Session,
    /// The handshake is done: the client may be sent events.
    ready: bool,
}

impl Server {
    /// Carry out jobs until one of them ends the session.
    fn serve(mut self, jobs: &Receiver<Job>) {
        loop {
            // The session was taken over: the client is told, and the
            // process ends the way a shutdown ends it.
            if let Some(by) = crate::own::yielding() {
                let closed = json!({ "reason": "taken_over", "by": by });
                self.shared.wire.notify("session/closed", closed);
                self.shared.wire.log(&crate::own::taken_over_line(&by));
                return;
            }
            match jobs.recv_timeout(IDLE_POLL) {
                Ok(Job::Initialize { id, client }) => self.initialize(&id, &client),
                Ok(Job::Turn {
                    turn,
                    text,
                    images,
                    max_turns,
                }) => self.turn(turn, &text, &images, max_turns),
                Ok(Job::Command { id, line }) => self.command(&id, &line),
                Ok(Job::History { id, page }) => {
                    self.shared.wire.respond(&id, page.of(&self.session));
                }
                Ok(Job::Settings { id, set, params }) => self.settings(&id, set, &params),
                Ok(Job::Workers { id, view }) => {
                    let mut ui = ServeUi::new(&self.shared, &self.session, Scope::Command);
                    let result = workers::read(&mut self.session, view.as_ref(), &mut ui);
                    self.release();
                    match result {
                        Ok(result) => self.shared.wire.respond(&id, result),
                        Err(failure) => self.shared.wire.fail(&id, failure),
                    }
                }
                Ok(Job::Query { id, query }) => {
                    let result = query.answer(&self.session);
                    self.release();
                    self.shared.wire.respond(&id, result);
                }
                Ok(Job::Shutdown { id, force }) => {
                    if self.shutdown(&id, force) {
                        return;
                    }
                }
                Ok(Job::Eof) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => self.idle(),
            }
        }
    }

    /// Publish the session as `session/status` reports it, for the reader
    /// thread to answer with while this one is busy.
    fn publish(&self) {
        let status = self.status();
        lock(&self.shared.state).status = status;
    }

    fn status(&self) -> Value {
        status(&self.session, &self.shared.cwd)
    }

    fn describe(&self) -> Value {
        describe(&self.session, &self.shared.cwd)
    }

    /// `initialize`: connect the configured MCP servers (so the tools the
    /// answer lists are the ones the model will be offered), describe the
    /// session, and open the gate for everything else.
    fn initialize(&mut self, id: &Id, client: &Value) {
        if let Some(name) = client["name"].as_str() {
            let version = client["version"].as_str().unwrap_or("?");
            eprintln!("atelier serve: client {name} {version}");
            crate::own::note_client(&format!("{name} {version}"));
        }
        let connected = self.session.connect_configured_mcp();
        let mut session = self.describe();
        session["tools"] = Value::from(self.session.tool_names());
        let result = json!({
            "protocol": PROTOCOL,
            "atelier": { "version": env!("CARGO_PKG_VERSION") },
            "session": session,
            "capabilities": {
                "steer": true,
                "interrupt": true,
                "approvals": true,
                "questions": true,
                "images": true,
                "commands": true,
                "history": true,
                "file_changes": true,
                "command_input": terminal::supported(),
                "queries": query::METHODS,
                "approval_timeout": self.shared.approval_timeout.map(|t| t.as_secs()),
                // The methods a terminal's keys and screens use (see
                // `own::hub`, which serves all of them): here the two a
                // program's own session has a use for. It starts no turn
                // by itself — no loop to end, nobody's typing to wait
                // for — and ending it is `shutdown`.
                "workers": true,
                "unsteer": true,
                "loops": false,
                "typing": false,
                "stop": false,
            },
        });
        {
            let mut state = lock(&self.shared.state);
            state.phase = Phase::Ready;
            state.status = self.status();
            // Answered before the reader thread is let go (it needs this
            // lock), so the handshake's result precedes the answer to
            // anything sent behind it.
            self.shared.wire.respond(id, result);
        }
        self.ready = true;
        self.shared.started.notify_all();
        // What connecting had to say, now that the client may be told.
        let mut ui = ServeUi::new(&self.shared, &self.session, Scope::Idle);
        for line in connected {
            ui.info(&line);
        }
    }

    /// Between jobs: output the session produces on its own — messages from
    /// other atelier instances, background jobs that ended, claude reporting
    /// on background work — goes out as `event/idle`.
    fn idle(&mut self) {
        if !self.ready {
            return;
        }
        let mut ui = ServeUi::new(&self.shared, &self.session, Scope::Idle);
        self.session.poll_background(&mut ui);
        self.session.poll_peers(&mut ui);
        if let Some(notice) = crate::update::take_notice().or_else(crate::own::take_notice) {
            ui.notice(&notice);
        }
        self.publish();
    }

    /// The job is over: the session is free again. Returns the steering
    /// messages the turn never took. Called *before* the end is reported, so
    /// a client that reads the report can start the next thing at once.
    fn release(&self) -> Vec<String> {
        let status = self.status();
        let mut state = lock(&self.shared.state);
        state.running = None;
        state.status = status;
        state.queue.drain(..).collect()
    }

    /// `turn/start`: one prompt to its end, reported as `turn/ended`.
    fn turn(&mut self, turn: u64, text: &str, images: &[String], max_turns: Option<u32>) {
        let started = Instant::now();
        let output_before = self.session.usage().1;
        self.session.set_max_steps(max_turns);
        let mut ui = ServeUi::new(&self.shared, &self.session, Scope::Turn(turn));
        // An image that can't be read ends the turn before the model is
        // asked anything: sending the prompt without it would answer a
        // different question.
        let (result, steps, stop) = match self.session.stage_images(images) {
            Ok(_) => {
                let result = self.session.send(text, &mut ui);
                (result, self.session.steps(), self.session.stop_reason())
            }
            Err(e) => (Err(e), 0, None),
        };
        let (status, error) = match &result {
            Ok(()) if ui.stopped => ("interrupted", None),
            Ok(()) => ("completed", None),
            Err(e) if e.is::<StepLimit>() => ("max_turns", Some(e.to_string())),
            Err(e) => ("error", Some(format!("{e:#}"))),
        };
        let (context_tokens, output_after) = self.session.usage();
        let mut ended = json!({
            "turn": turn,
            "status": status,
            "steps": steps,
            "duration_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "usage": {
                "context_tokens": context_tokens,
                "output_tokens": output_after.saturating_sub(output_before),
            },
        });
        if let Some(error) = error {
            ended["error"] = Value::from(error);
        }
        // Why the turn ended, where the session knows. A turn the client
        // interrupted was cancelled, whatever its last answer ended with.
        let stop = match status {
            "interrupted" => Some(StopReason::Cancelled),
            _ => stop,
        };
        if let Some(stop) = stop {
            ended["stop_reason"] = Value::from(stop.name());
        }
        let undelivered = self.release();
        if !undelivered.is_empty() {
            ended["undelivered"] = Value::from(undelivered);
        }
        self.shared.wire.notify("turn/ended", ended);
    }

    /// `command/run`: a slash command, with its output as `event/info`. What
    /// an interface would do next is left to the client: a line that is a
    /// prompt (or expands into one) is handed back rather than sent.
    fn command(&mut self, id: &Id, line: &str) {
        let mut ui = ServeUi::new(&self.shared, &self.session, Scope::Command);
        let result = match agent::dispatch(&mut self.session, line, &mut ui) {
            Dispatch::Handled => json!({ "handled": true, "kind": "handled" }),
            // Leaving is the client's call: `shutdown`.
            Dispatch::Quit => json!({ "handled": false, "kind": "quit" }),
            Dispatch::Prompt => json!({ "handled": false, "kind": "prompt", "text": line.trim() }),
            Dispatch::Expanded(text) => {
                // The expansion's `model:` is passed along; the client decides
                // whether to start a turn with it.
                json!({
                    "handled": false,
                    "kind": "expanded",
                    "text": text.prompt,
                    "model": text.model,
                })
            }
            // The settings screen is the terminal interface's.
            Dispatch::Config => json!({ "handled": false, "kind": "config" }),
        };
        self.release();
        self.shared.wire.respond(id, result);
    }

    /// `settings/get` and `settings/set`.
    fn settings(&mut self, id: &Id, set: bool, params: &Value) {
        let root = &self.shared.cwd;
        let result = if set {
            crate::settings_api::set(&mut self.session, root, params)
        } else {
            Ok(crate::settings_api::get(&self.session, root))
        };
        self.release();
        match result {
            Ok(result) => self.shared.wire.respond(id, result),
            Err(failure) => self.shared.wire.fail(id, failure),
        }
    }

    /// `shutdown`: whether to leave. Exiting ends claude and the background
    /// work in it, so with work running it takes `force` — the rule the
    /// interactive exit has, with the confirmation in the client's hands.
    fn shutdown(&mut self, id: &Id, force: bool) -> bool {
        let background = self.session.background_tasks();
        if background > 0 && !force {
            let failure = Failure {
                code: code::BACKGROUND_RUNNING,
                message: format!(
                    "{background} background task(s) are running and would be stopped; \
                     pass \"force\": true to shut down anyway"
                ),
                data: Some(json!({ "background": background })),
            };
            self.shared.wire.fail(id, failure);
            return false;
        }
        // What the background agents still have to show — how they ended,
        // the approval reviewer's verdicts on their calls — goes out ahead
        // of the answer: after it the client has stopped listening.
        let mut ui = ServeUi::new(&self.shared, &self.session, Scope::Idle);
        self.session.close_background(&mut ui);
        self.shared.wire.respond(id, json!({}));
        true
    }
}

/// What a [`ServeUi`] is reporting on, which decides the envelope.
#[derive(Clone, Copy)]
enum Scope {
    /// A turn: `event/<kind>` with the turn's id.
    Turn(u64),
    /// A slash command: `event/<kind>`, no turn.
    Command,
    /// Nothing the client asked for: `event/idle`, the kind inside.
    Idle,
}

/// The [`Ui`] of a served session: each callback is a notification, and the
/// two that need an answer are requests the session thread waits on.
struct ServeUi<'a> {
    shared: &'a Shared,
    scope: Scope,
    /// The project's permission rules as the job began, to name the rule
    /// behind an approval prompt.
    permissions: Permissions,
    /// The loop was told to stop (it asked, and the answer was yes).
    stopped: bool,
    /// The last `approval/request` got no answer from the client — an
    /// error, or `--approval-timeout` ran out — rather than a decision.
    unanswered: bool,
    /// The end of a command's output that stops in the middle of a
    /// character, until the rest of it comes.
    partial: Vec<u8>,
}

impl<'a> ServeUi<'a> {
    /// The interface for one job. It borrows only what the two threads
    /// share, so the session stays free to be driven through it.
    fn new(shared: &'a Shared, session: &Session, scope: Scope) -> Self {
        ServeUi {
            shared,
            scope,
            permissions: session.settings().permissions.clone(),
            stopped: false,
            unanswered: false,
            partial: Vec::new(),
        }
    }

    fn emit(&self, kind: &str, mut params: Value) {
        match self.scope {
            Scope::Turn(turn) => {
                params["turn"] = Value::from(turn);
                self.shared.wire.notify(&format!("event/{kind}"), params);
            }
            Scope::Command => self.shared.wire.notify(&format!("event/{kind}"), params),
            Scope::Idle => {
                params["kind"] = Value::from(kind);
                self.shared.wire.notify("event/idle", params);
            }
        }
    }

    /// Ask the client something and wait for its answer — for as long as
    /// `--approval-timeout` allows, or until the turn is interrupted. When
    /// the request is given up on after it was sent, the client is told
    /// (`request/cancelled`) so it can take its prompt down.
    fn request(&mut self, method: &str, mut params: Value) -> Reply {
        let shared = self.shared;
        if let Scope::Turn(turn) = self.scope {
            params["turn"] = Value::from(turn);
        }
        let timeout = shared.approval_timeout;
        let (id, reply) = shared
            .wire
            .call(method, params, Asked::Turn, timeout, || self.interrupted());
        if let (Some(id), Reply::Cancelled(why)) = (id, &reply) {
            shared.wire.notify(
                "request/cancelled",
                json!({ "id": id, "reason": why.name() }),
            );
        }
        reply
    }
}

/// The `ask` rule that makes this call prompt, if it is a rule that does
/// (rather than the tool's own default, or the mode). An interface tells
/// the user which, and knows not to offer "always": an allow rule saved
/// from the prompt would lose to the rule that asks.
pub(crate) fn asking_rule(
    permissions: &Permissions,
    cwd: &Path,
    tool: &str,
    arguments: &str,
) -> Option<String> {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    // A prompt is for a call of the session's own that the rules did not
    // refuse: a search a deny rule reaches into runs without the paths the
    // rule names, and is asked about by the ask rule that matches it — not
    // refused whole, as one that somebody else runs would be.
    let verdict = Policy::load(permissions).decide_as(tool, &args, cwd, Runs::Here);
    match verdict.decision {
        Decision::Ask => verdict.by.map(|by| by.rule),
        _ => None,
    }
}

impl Ui for ServeUi<'_> {
    fn reasoning(&mut self, text: &str) {
        self.emit("reasoning", events::text(text));
    }

    fn content(&mut self, text: &str) {
        self.emit("text", events::text(text));
    }

    fn tool_start(&mut self, name: &str, arguments: &str) {
        self.emit("tool_start", events::tool_start(name, arguments));
    }

    fn tool_end(&mut self, name: &str, result: &str, ok: bool) {
        self.emit("tool_end", events::tool_end(name, result, ok));
    }

    fn file_change(&mut self, tool: &str, change: &FileChange) {
        let event = events::file_change(tool, change, &self.shared.cwd);
        self.emit("file_change", event);
    }

    /// A turn of the session's ends with `turn/ended`. Between two of
    /// them, a backend's own turn ended — claude is done reporting on
    /// work it had left running — and the client is told where: what was
    /// said up to here is whole.
    fn turn_end(&mut self) {
        if matches!(self.scope, Scope::Idle) {
            self.emit("end", json!({}));
        }
    }

    fn info(&mut self, text: &str) {
        self.emit("info", events::text(text));
    }

    fn activity(&mut self, text: &str) {
        self.emit("activity", events::text(text));
    }

    /// Every one, as data: the client decides what to show.
    fn progress(&mut self, progress: &crate::oxinfer::progress::Progress, _milestone: bool) {
        self.emit("progress", progress.to_json());
    }

    fn notice(&mut self, text: &str) {
        self.emit("notice", events::text(text));
    }

    fn subconscious(&mut self, text: &str) {
        self.emit("review", events::text(text));
    }

    /// `approval/request`. Anything but a clear yes is a no: an answer that
    /// can't be read, an error, a timeout, an interrupt.
    fn ask_approval(&mut self, tool: &str, arguments: &str) -> Approval {
        #[cfg(unixlike)]
        if crate::manager::requests::enabled() {
            return crate::manager::requests::approval(tool, arguments, || {
                self.shared.wire.closed() || self.interrupted()
            });
        }
        let mut params = json!({
            "tool": tool,
            "arguments": events::arguments(arguments),
            "risk": crate::risk::signals(tool, arguments),
        });
        if let Some(rule) = asking_rule(&self.permissions, &self.shared.cwd, tool, arguments) {
            params["rule"] = Value::from(rule);
        }
        let reply = self.request("approval/request", params);
        // An interrupt is the user's own doing; an error or a timeout is
        // nobody's answer.
        self.unanswered = matches!(reply, Reply::Error(_) | Reply::Cancelled(Why::Timeout));
        match reply {
            Reply::Result(answer) => match answer["decision"].as_str() {
                Some("once") => Approval::Once,
                Some("always") => Approval::Always,
                Some("deny") => Approval::Deny,
                _ => {
                    self.notice(
                        "approval/request: the answer needs \"decision\": \"once\", \
                         \"always\" or \"deny\"; taken as deny",
                    );
                    Approval::Deny
                }
            },
            Reply::Error(_) | Reply::Cancelled(_) => Approval::Deny,
        }
    }

    /// A client is there to be asked — until it turns out not to answer:
    /// then the approval reviewer, if configured, gets the call the
    /// client left open.
    fn unattended(&mut self) -> bool {
        std::mem::take(&mut self.unanswered)
    }

    /// `event/approval`: the approval reviewer's verdict on a call.
    fn approval_reviewed(&mut self, review: &crate::permissions::reviewer::Record) {
        self.emit("approval", review.event());
    }

    /// `question/request`. A client that answers with an error, or not in
    /// time, leaves no one to ask, and the model is told to decide for
    /// itself; an interrupt or an answer that doesn't fit the question
    /// counts as the user declining to answer.
    fn ask_user(&mut self, question: &Question) -> Option<Answer> {
        #[cfg(unixlike)]
        if crate::manager::requests::enabled() {
            return Some(crate::manager::requests::question(question, || {
                self.shared.wire.closed() || self.interrupted()
            }));
        }
        match self.request("question/request", events::question(question)) {
            Reply::Result(answer) if answer["declined"] == true => Some(Answer::Declined),
            Reply::Result(answer) => match events::answer(&answer, question) {
                Ok(answer) => Some(answer),
                Err(why) => {
                    self.notice(&format!("question/request: {why}; taken as declined"));
                    Some(Answer::Declined)
                }
            },
            Reply::Cancelled(Why::Interrupted) => Some(Answer::Declined),
            Reply::Error(_) | Reply::Cancelled(Why::Timeout) => None,
        }
    }

    fn take_queued(&mut self) -> Vec<String> {
        match self.scope {
            Scope::Turn(_) => lock(&self.shared.state).queue.drain(..).collect(),
            Scope::Command | Scope::Idle => Vec::new(),
        }
    }

    fn queued_delivered(&mut self, text: &str) {
        self.emit("delivered", events::text(text));
    }

    fn interrupted(&mut self) -> bool {
        // The flag is a turn's: a command that follows an interrupted turn
        // is not itself interrupted.
        let stop = matches!(self.scope, Scope::Turn(_)) && self.shared.stop.load(Ordering::Relaxed);
        self.stopped |= stop;
        stop
    }

    /// Only for a client that said it has a terminal to show and somebody
    /// to type (`initialize`'s `"terminal": true`), and in a turn: nobody
    /// can be reached with `command/input` outside one.
    fn command_console(&mut self) -> bool {
        matches!(self.scope, Scope::Turn(_)) && self.shared.terminal.load(Ordering::Relaxed)
    }

    /// `event/command_started`, `event/command_output`,
    /// `event/input_wanted`, `event/command_ended`. The start opens the
    /// queue `command/input` fills, the end closes it.
    fn command_event(&mut self, event: CommandEvent) {
        match event {
            CommandEvent::Started {
                command,
                interactive,
            } => {
                lock(&self.shared.state).command = Some(Vec::new());
                self.partial.clear();
                let started = json!({ "command": command, "interactive": interactive });
                self.emit("command_started", started);
            }
            CommandEvent::Output(bytes) => {
                self.partial.extend_from_slice(bytes);
                // Whole characters only; the start of one waits for its end.
                let whole = match std::str::from_utf8(&self.partial) {
                    Err(e) if e.error_len().is_none() => e.valid_up_to(),
                    _ => self.partial.len(),
                };
                let data: Vec<u8> = self.partial.drain(..whole).collect();
                if !data.is_empty() {
                    let data = String::from_utf8_lossy(&data);
                    self.emit("command_output", json!({ "data": data }));
                }
            }
            CommandEvent::InputWanted { prompt } => {
                self.emit("input_wanted", json!({ "prompt": prompt }));
            }
            CommandEvent::Ended => {
                // Closed before the client is told, so that an input sent
                // after the event is refused rather than dropped.
                lock(&self.shared.state).command = None;
                self.emit("command_ended", json!({}));
            }
        }
    }

    fn command_input(&mut self) -> Vec<CommandInput> {
        let mut state = lock(&self.shared.state);
        state
            .command
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }
}
