//! Minimal terminal interface.
//!
//! The prompt has an input line — as many rows as the draft on it takes —
//! and a status strip (model · cwd · git branch · token counters). The input
//! redraws in place;
//! **everything else — assistant text, reasoning, tool activity — prints to the
//! terminal scrollback and is never redrawn.** The settings, worker and
//! Manager screens use the alternate buffer. Streamed output interleaves above
//! the live input line. The terminal itself — raw mode, keys, pastes, size — is
//! [`term`], atelier's own small layer over it; the draft and its editing are
//! [`input`]; what the prompt adds to them — the history of what was entered
//! ([`history`]), completion ([`complete`]) — is [`line`]. `docs/keys.md` is
//! the user's side of all three.
//!
//! # Contract (stable — implementers must not change this signature)
//!
//! [`run`] takes ownership of a [`Session`](crate::agent::Session) and drives it
//! to completion, reading user input and rendering through a [`Ui`](crate::agent::Ui)
//! implementation of your own (a `TuiUi`). Handle `/quit`, `/models`, Ctrl-C
//! (cancel the in-flight turn) and Ctrl-D (exit).
//!
//! ## Design & invariant
//!
//! The bottom of the screen holds a *live region* — an optional in-progress
//! output line, the input line in its rows, under it what the input line
//! shows for the moment (the candidates of a completion, a search through
//! the history), and last a reverse-video status strip — which is the
//! **only** thing ever redrawn. Every complete line of model output, reasoning,
//! tool activity, and the user's own submitted prompts is *committed* to the
//! scrollback above the live region exactly once and never touched again.
//!
//! [`Renderer::refresh`] is the single primitive that upholds this: it walks
//! the cursor to the top of the previously-drawn live region, clears from there
//! down, prints any newly-committed lines (which scroll the terminal naturally),
//! then repaints the live region below them and parks the cursor in the input
//! line. Because committed lines are drained and printed once, they become
//! immutable scrollback; only the live region is ever rewritten. How far up
//! its top is depends on what the terminal did to it since: see [`Drawn`].
//!
//! ## Known limitations (see also `input.rs`)
//!
//! - **Ctrl-C stops a turn at the next opportunity, not instantly.** Each
//!   press does one thing: clear the input line if it has text, else drop
//!   queued messages if any, else stop the running turn ([`Ui::interrupted`]).
//!   The OpenAI loop notices at the next streamed chunk or between tool
//!   calls (a tool already running finishes; a request still waiting for its
//!   first byte isn't cut short). The Claude backend preempts claude's turn
//!   and **never stops its background agents** (see `src/claude`). Ctrl-D on
//!   an empty line exits between turns — twice, if claude has background
//!   work running.
//! - **A window of very few rows** shows less: the live region never has more
//!   rows than the window, so below three rows the output line in progress is
//!   not shown until it is complete, and in a window of one row there is no
//!   status strip — only the input line.
//! - **A window that changes size** is redrawn right whether the terminal
//!   wraps its lines again or cuts them off, without atelier being told which
//!   it is (see [`Drawn`]) — as long as the live region still fits the window
//!   once the terminal is done with it: rows of it that the terminal scrolled
//!   out of the window stay in the scrollback. A terminal that does not say
//!   where its cursor is, in the one case where that is needed (a draft of
//!   several rows, or an output line in progress, above the cursor), may be
//!   left with rows of the old region above the new one.
//! - Columns are counted as terminals count them ([`input::char_width`]: two
//!   for CJK and most emoji, none for combining marks), from tables of
//!   atelier's own: a character the terminal draws at another width than the
//!   table says mis-places the cursor on its row.
//!
//! ## Working state & queued input
//!
//! A turn runs on a scoped worker thread ([`run_turn`]) that owns the
//! [`Session`] for its duration and reports through a channel-backed [`Ui`]
//! ([`ChanUi`]). The main thread keeps reading the keyboard, so the input line
//! stays live: the status strip shows a spinner (`⠋ working 12s`) and Enter
//! *queues* the line instead of sending it. Queued messages are handed to the
//! agent loop between steps (see [`Ui::take_queued`]) so the model sees them
//! at its next request, and whatever is still queued when the turn ends is
//! served in order as if it had just been typed — commands run, prompts start
//! new turns. Approval prompts arrive over the same channel and are answered
//! from the main thread, so the keyboard is never read by two threads.
//!
//! ## Questions from the model
//!
//! The `ask` tool's question travels the same way ([`UiEvent::AskUser`]): the
//! question and its numbered options are committed to the scrollback like any
//! other lines, and the renderer remembers it as pending
//! ([`Renderer::question`]). While it is, the next line submitted on the
//! input line answers it instead of being queued ([`question_key`]); an
//! answer that can't be understood prints the hint again and keeps waiting,
//! and Ctrl-C on an empty line dismisses the question (the turn goes on, and
//! the model is told the user declined).
//!
//! ## Typing to a running command
//!
//! A `bash` command runs on a terminal of its own (see
//! [`crate::tools::terminal`]), and the keyboard can be handed to it:
//! **Ctrl-T** while a command runs, or by itself when the model said the
//! command is interactive and the input line is empty. A command seen
//! waiting for input says so in the scrollback and in the status strip, and
//! waits for Ctrl-T: keys are never redirected under the user's fingers.
//!
//! While the command has the keyboard ([`Renderer::attach`]) the live
//! region is gone: what the command prints is written to the terminal as
//! it comes, below the scrollback and as part of it, and every key goes to
//! the command as the terminal sent it — Ctrl-C included, which is then the
//! command's interrupt and not the turn's. **Ctrl-]** gives the keyboard
//! back ([`Renderer::detach`]), and so does the command's end; the live
//! region is drawn again under what was printed. Nothing is redrawn and no
//! screen is switched: the append-only invariant holds, with the command
//! doing the appending for a while.
//!
//! What is typed there goes to the command through a queue the worker
//! drains ([`Ui::command_input`]) and is kept nowhere.

mod client;
mod complete;
mod config;
mod history;
mod host;
mod input;
mod line;
pub(crate) mod manager;
mod screen;
mod term;
mod workers;

/// The interface as a remote of the session `live`, which another process
/// owns, for a terminal that was started for it: to its end, or until the
/// user leaves — and then the last line says that the session goes on, how
/// to come back to it and how to end it.
pub fn remote(live: &crate::own::Live) -> Result<u8> {
    if let Some(live) = client::attend(live)? {
        eprintln!("{}", left_line(&live));
    }
    Ok(0)
}

/// What a terminal that left a session is told of it.
fn left_line(live: &crate::own::Live) -> String {
    use crate::own::Kind;
    let record = &live.record;
    let pid = record.pid;
    match record.kind {
        Kind::Managed => format!(
            "atelier: left. The session keeps running in the background (pid {pid}): \
             `atelier` in this directory comes back to it, and `/stop` there ends it \
             (or x in `atelier manager`, once it is idle)."
        ),
        Kind::Terminal | Kind::Repl => {
            let at = match &record.tty {
                Some(tty) => format!("pid {pid} on {tty}"),
                None => format!("pid {pid}"),
            };
            format!(
                "atelier: left. The session goes on where it runs ({at}): `atelier --attach` \
                 in this directory comes back to it, and quitting there ends it."
            )
        }
        Kind::Print | Kind::Serve | Kind::Acp => format!(
            "atelier: left. The session goes on, run by its program (pid {pid}): \
             `atelier --attach` in this directory comes back to its questions."
        ),
    }
}
/// The terminal window's size, for `atelier doctor`.
pub use term::size as window_size;

use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::agent::{self, Session, Ui, idle};
use crate::events;
use crate::own::remote;
use crate::permissions::Mode;
use crate::tools::ask::{Answer, Question};
use crate::tools::terminal::{CommandEvent, CommandInput};

use input::LineEditor;
use term::{Event, Key};

/// The input prompt and its width in columns (`›` + space, both single-width).
const PROMPT: &str = "› ";
const PROMPT_COLS: usize = 2;

/// Messages typed while a turn was running, waiting to be delivered — shared
/// between the renderer (which enqueues on Enter and serves leftovers after the
/// turn) and the worker's [`ChanUi`] (which drains it between steps).
type Queue = Arc<Mutex<VecDeque<Queued>>>;

/// One line that waits for the turn, and where it came from. The two are
/// not the same thing: a line typed at this terminal is a line — a command
/// when it starts with a slash, which then waits for the turn's end — and
/// what a remote sent with `turn/steer` is a message for the model, whatever
/// it looks like. It is never run as a command: `/quit` steered into a turn
/// by a program is text, and ends nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Queued {
    text: String,
    /// The remote that steered it; `None` for a line typed here.
    steered: Option<u64>,
}

impl Queued {
    /// Whether it is a command, which the running turn does not take.
    fn command(&self) -> bool {
        self.steered.is_none() && self.text.trim_start().starts_with('/')
    }
}

/// What the user did to the running command — took the keyboard, typed,
/// gave it back — until the worker's [`ChanUi`] passes it on.
type Keys = Arc<Mutex<Vec<CommandInput>>>;

/// The key that gives the keyboard back to atelier while a command has it:
/// Ctrl-], as in telnet — one that programs do not ask for.
const DETACH: u8 = 0x1d;
/// The most of a command's unfinished last line that is remembered, to
/// show it again when the keyboard is handed over.
const PROMPT_BYTES: usize = 2048;

/// How often the status strip repaints while a turn runs (spinner + elapsed).
const SPINNER_TICK: Duration = Duration::from_millis(100);
/// How long one keyboard poll blocks while a turn runs; this is also the pump
/// loop's sleep, so it bounds output latency.
const KEY_POLL: Duration = Duration::from_millis(30);
/// The same while a command has the keyboard: shorter, since it is also how
/// long the command's echo of a key can wait to be shown.
const TYPING_POLL: Duration = Duration::from_millis(5);
/// How long the idle prompt waits for a key before checking for output that
/// arrived between turns (claude reporting on background work).
const IDLE_POLL: Duration = Duration::from_millis(200);
const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// The session host has one event pump. Only the local input and display
/// differ. A managed session has no local input or display.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Front {
    Terminal,
    Repl,
    Managed,
}

/// Drive a session with a terminal, or a plain line REPL on pipes.
pub fn run(session: Session) -> Result<()> {
    run_session(session, None)
}

/// How a session is run in a process that has no terminal and no input of
/// its own (see `manager::host`): its front ends are the remotes that
/// attach.
pub(crate) struct Hosted<'a> {
    /// Called once the session takes remotes, to tell whoever started the
    /// process; an error from it ends the session there.
    pub up: &'a mut dyn FnMut() -> Result<()>,
    /// What the start had to say that nobody was there to read — the
    /// starter shows no terminal — for the first front end that does:
    /// `None` when the starter reads this process's stderr, and is told
    /// there.
    pub notes: Option<Vec<String>>,
}

/// [`run`] — or, with `hosted`, the session of a process without a
/// terminal ([`Hosted`]).
pub(crate) fn run_session(mut session: Session, hosted: Option<Hosted<'_>>) -> Result<()> {
    let managed = hosted.is_some();
    let front = if managed {
        Front::Managed
    } else if io::stdin().is_terminal() && io::stdout().is_terminal() {
        Front::Terminal
    } else {
        Front::Repl
    };
    let guard = if front == Front::Terminal {
        let guard = RawGuard::enable()?;
        // The process may be made to exit where it is, with no guard
        // dropped: the terminal is given back as the guard gives it back —
        // out of a full screen first, and with pasting unmarked again and
        // the modes it had (`term::restore`).
        crate::own::on_forced_exit(|| {
            let mut out = io::stdout();
            let _ = write!(out, "{}", screen::forced_exit());
            give_back(&mut out);
            term::restore();
        });
        Some(guard)
    } else {
        None
    };
    let mut r = Renderer::new();
    r.front = front;
    let mut turn: u32 = 0;
    r.status = build_status(&session, turn);
    // With no screen of its own, what the servers say as they connect is
    // for whoever started the process — which shows its stderr until the
    // session is up, so they connect first — or else for the first front
    // end.
    let mut hosted = hosted;
    if let Some(hosted) = &mut hosted {
        for line in session.connect_configured_mcp() {
            match &mut hosted.notes {
                Some(notes) => notes.push(line),
                None => eprintln!("{line}"),
            }
        }
    }
    // A session this process owns is shared with the remotes that attach
    // to it (see `host`), from before the first line is on the screen: what
    // one asks while the servers connect waits for the loop below.
    host::publish(&session);
    remote::serve();
    if let Some(hosted) = hosted {
        (hosted.up)()?;
        r.greeting = hosted.notes.unwrap_or_default();
    }
    if managed {
        // Nothing to draw, and the servers are connected.
    } else if front == Front::Repl {
        agent::start_repl(&mut session);
    } else {
        r.push_line("atelier — /help for commands, /quit to exit".into(), true);
        for line in session.connect_configured_mcp() {
            r.push_line(line, true);
        }
    }
    r.refresh()?;
    // (Again: the servers' tools are the session's now.)
    host::publish(&session);

    // Who took the session over, when that is why the loop ended.
    let mut taken = None;
    loop {
        if let Some(by) = crate::own::yielding() {
            taken = Some(by);
            break;
        }
        r.reserve_lines = false;
        // Whatever was queued during the last turn is served first, in order,
        // exactly as if it had just been typed (echoed, then dispatched).
        // A prompt the session starts by itself (see `agent::idle`) is
        // sent as it is rather than interpreted as a line the user typed;
        // a line a remote sent is served as one typed here, and its
        // request answered once it is known what it was.
        let (input, from) = match r.pop_next() {
            Some(Queued {
                text,
                steered: None,
            }) => {
                r.push_line(format!("{PROMPT}{text}"), false);
                (text, From::Typed)
            }
            // What a remote sent to a turn that ended before taking it: the
            // next prompt, as it is — never a command (see [`Queued`]).
            Some(Queued {
                text,
                steered: Some(remote),
            }) => {
                host::echo(&mut r, &text, remote);
                (text, From::Steered(remote))
            }
            None => match read_line(&mut r, &mut session, turn)? {
                Idle::Line(line) => (line, From::Typed),
                Idle::Start(prompt) => (prompt, From::Session),
                Idle::Remote(line, asked) => {
                    host::echo(&mut r, &line, asked.remote);
                    (line, From::Remote(asked))
                }
                // Seen at the top of the loop.
                Idle::Yield | Idle::Queued => continue,
                // Ctrl-D: exits, unless that would stop claude's background
                // work and this is the first attempt.
                Idle::Exit if front == Front::Repl => {
                    // A pipe reaching EOF cannot confirm another quit.
                    session.wait_background(&mut TuiUi { r: &mut r })?;
                    break;
                }
                Idle::Exit => {
                    if session.confirm_quit(&mut TuiUi { r: &mut r }) {
                        break;
                    }
                    r.refresh()?;
                    continue;
                }
            },
        };
        r.refresh()?;

        // A script feeding the owner cannot know that a remote submitted
        // work. Its next prompt must never double as approval for that work.
        r.reserve_lines =
            front == Front::Repl && matches!(from, From::Remote(_) | From::Steered(_));
        let trimmed = input.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }

        // A command line is shown to the other front ends as it was typed
        // (a prompt is, by the turn it starts).
        if trimmed.starts_with('/') && !matches!(from, From::Session | From::Steered(_)) {
            let by = match &from {
                From::Remote(asked) => Some(asked.remote),
                From::Typed | From::Session | From::Steered(_) => None,
            };
            remote::event(
                "input",
                || serde_json::json!({ "text": trimmed, "from": remote::origin(by) }),
            );
        }
        // A remote's `turn/start` is a prompt whatever it looks like, and
        // may come with images.
        let mut as_is = matches!(from, From::Session | From::Steered(_));
        if let From::Remote(asked) = &from
            && let host::How::Prompt(images) = &asked.how
        {
            if let Err(e) = session.stage_images(images) {
                host::refuse(asked, format!("{e:#}"));
                r.push_line(format!("error: {e:#}"), false);
                r.refresh()?;
                continue;
            }
            as_is = trimmed.starts_with('/');
        }
        // What the session holds, for whether a command replaces it
        // (`/new`, `/resume`, `/fork`, `/rewind`).
        let held = (!as_is && trimmed.starts_with('/')).then(|| host::held(&session));
        // Commands and prompts share one dispatcher. Scope the TuiUi borrow so
        // `r` is free again in the match arms.
        let outcome = if as_is {
            agent::Dispatch::Expanded(trimmed.clone().into())
        } else if front == Front::Terminal
            && matches!(from, From::Typed)
            && trimmed == "/workers"
            && r.editor.is_empty()
        {
            // The alternate screen belongs to this terminal. Attached
            // clients get the same information in the command transcript.
            if let Err(e) = screen::workers(&mut r, &mut session) {
                TuiUi { r: &mut r }.info(&format!("{e:#}").replace(char::is_control, " "));
            }
            agent::Dispatch::Handled
        } else if front == Front::Managed
            && let Some(asked) = host::restart_asked(&trimmed)
        {
            // The process that hosts the session starts it again (a
            // terminal attached to it asks its owner directly, turn or no
            // turn: this is for whatever else sends the line). Agreed to,
            // the session is on its way out: seen at the top of the loop.
            let by = match &from {
                From::Remote(asked) => Some(asked.remote),
                From::Typed | From::Session | From::Steered(_) => None,
            };
            if let Err(why) = asked.and_then(|force| host::restart(&session, by, force)) {
                TuiUi { r: &mut r }.info(&why);
            }
            agent::Dispatch::Handled
        } else {
            let mut ui = TuiUi { r: &mut r };
            agent::dispatch(&mut session, &trimmed, &mut ui)
        };
        // A message a remote steered starts a turn of that remote's, with
        // no request of its to answer.
        let steered = match &from {
            From::Steered(remote) => Some(*remote),
            _ => None,
        };
        let asked = match from {
            From::Remote(asked) => Some(asked),
            From::Typed | From::Session | From::Steered(_) => None,
        };
        // What a remote's line was, when it was not a turn: the session is
        // free again, and then its answer — in that order, so that whoever
        // reads the answer can ask for the next thing at once.
        let answer = |asked: &host::FromRemote, handled: bool, kind: &str| {
            remote::release();
            asked.respond(serde_json::json!({ "handled": handled, "kind": kind }));
        };
        match outcome {
            // Leaving is a remote's own business; the session stays.
            agent::Dispatch::Quit => match &asked {
                Some(asked) => answer(asked, false, "quit"),
                None => break,
            },
            agent::Dispatch::Handled => {
                // `/mode` and `/model` change what the strip shows, and
                // what remotes are told the session is.
                r.status = build_status(&session, turn);
                host::publish(&session);
                // The conversation was replaced: this terminal shows what
                // the session holds now, as every remote does on being
                // told (`session/updated`, sent by the hub just above).
                let replaced = held.and_then(|held| held.replaced_by(&host::held(&session)));
                if let Some(replaced) = replaced
                    && front == Front::Terminal
                {
                    client::show_replaced(&mut r, &host::last_items(&session), replaced);
                }
                if let Some(asked) = &asked {
                    answer(asked, true, "handled");
                }
                r.refresh()?;
            }
            // The settings screen is this terminal's; a remote has its own
            // (see `client`), and where there is no terminal — a pipe, or
            // a session that only remotes look at — there is none to draw.
            agent::Dispatch::Config => match &asked {
                Some(asked) => answer(asked, false, "config"),
                None if front != Front::Terminal => {
                    let mut ui = TuiUi { r: &mut r };
                    for line in agent::config_summary(&session) {
                        ui.info(&line);
                    }
                    ui.info(
                        "(edit atelier.toml or use /model, /review; the TUI has a full editor)",
                    );
                }
                // It goes up and the loop goes on behind it (see
                // `screen`): what it changes is saved when it is left.
                None => screen::config(&mut r, &session)?,
            },
            outcome @ (agent::Dispatch::Prompt | agent::Dispatch::Expanded(_)) => {
                // A command that stands for a prompt sends what it expanded
                // into — on its own model, if it names one, for this turn:
                // the strip shows that model while the turn runs, and the
                // session's again once it is put back.
                let (prompt, model) = match &outcome {
                    agent::Dispatch::Expanded(e) => (e.prompt.as_str(), e.model.as_deref()),
                    _ => (trimmed.as_str(), None),
                };
                let kind = match &outcome {
                    agent::Dispatch::Expanded(_) => "expanded",
                    _ => "prompt",
                };
                // A remote that asked what the line is, rather than for it
                // to be sent, is handed it back, as `serve` hands it.
                if let Some(asked) = &asked
                    && matches!(asked.how, host::How::Line { start: false })
                {
                    remote::release();
                    asked.respond(serde_json::json!({
                        "handled": false, "kind": kind, "text": prompt, "model": model,
                    }));
                    continue;
                }
                let entered = session.enter_turn_model(model, &mut TuiUi { r: &mut r });
                turn += 1;
                r.status = build_status(&session, turn);
                let started = asked.map(|asked| {
                    let answer = match asked.how {
                        host::How::Prompt(_) => serde_json::json!({}),
                        host::How::Line { .. } => {
                            serde_json::json!({ "handled": true, "kind": kind })
                        }
                    };
                    (asked.remote, asked.id, answer)
                });
                let started =
                    started.or_else(|| steered.map(|remote| (remote, None, serde_json::json!({}))));
                let result = run_turn(&mut session, &mut r, prompt, started);
                session.leave_turn_model(entered);
                result?;
                if front == Front::Repl
                    && let Some(summary) = session.usage_summary()
                {
                    eprintln!("{}[{summary}]{}", term::DIM, term::RESET);
                }
                // Usage counters moved; recompute the strip now that we can
                // borrow the session again.
                r.status = build_status(&session, turn);
                r.refresh()?;
            }
        }
    }
    // The terminal as it was found, then the last word.
    screen::shut(&mut r, &mut session);
    r.refresh()?;
    drop(guard);
    if let Some(by) = taken {
        eprintln!("{}", crate::own::taken_over_line(&by));
    }
    Ok(())
}

/// Put a question to the user before any session runs: `intro` and the
/// question's numbered lines in the scrollback, the answer on the input
/// line — as the `ask` tool's are. `gone` is asked now and then whether
/// there is still anything to ask about. For the question a start asks
/// about a session it found live (see [`crate::own`]).
pub fn choose(
    intro: &[String],
    question: &Question,
    gone: &mut dyn FnMut() -> bool,
) -> Result<crate::own::Picked> {
    use crate::own::Picked;
    let _guard = RawGuard::enable()?;
    let mut r = Renderer::new();
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "?".into());
    r.status = format!(" atelier · {cwd} · a session is already running here");
    for line in intro {
        r.push_line(line.clone(), false);
    }
    r.ask(question.clone());
    let picked = loop {
        r.refresh()?;
        match term::poll(IDLE_POLL)? {
            None if gone() => break Picked::Gone,
            None | Some(Event::Resize) => {}
            Some(Event::Paste(text)) => r.editor.paste(&text),
            Some(Event::Key(Key::Ctrl('d'))) if r.editor.is_empty() => break Picked::Dismissed,
            Some(Event::Key(k)) => match question_key(&mut r, k) {
                Some(Answer::Labels(labels)) => {
                    let label = labels.first();
                    let at = question
                        .options
                        .iter()
                        .position(|o| Some(&o.label) == label);
                    break at.map_or(Picked::Dismissed, Picked::Option);
                }
                Some(_) => break Picked::Dismissed,
                None => {}
            },
        }
    };
    // The live region goes: what follows — the interface proper, or the
    // shell — starts under the answer.
    let mut out = io::stdout().lock();
    r.leave_live(&mut out)?;
    Ok(picked)
}

/// Where a line to serve comes from.
enum From {
    /// The keyboard (or the queue it filled during a turn).
    Typed,
    /// The session itself: a prompt it starts on its own.
    Session,
    /// A remote attached to the session (see [`host`]).
    Remote(host::FromRemote),
    /// A message this remote sent to a turn (`turn/steer`), which the turn
    /// did not take: a prompt whatever it looks like (see [`Queued`]).
    Steered(u64),
}

/// How a wait at the idle prompt ended.
enum Idle {
    /// The user submitted a line.
    Line(String),
    /// Ctrl-D on an empty input.
    Exit,
    /// The session has a turn of its own to start, with this prompt.
    Start(String),
    /// Another atelier asked for the session (see [`crate::own`]).
    Yield,
    /// A remote sent this line, to serve as one typed here.
    Remote(String, host::FromRemote),
    /// A remote's message is in the queue, for the main loop to serve.
    Queued,
}

/// Block at the idle prompt until the user submits a line or asks to exit
/// with Ctrl-D on an empty input, or the session starts a turn by itself.
/// The submitted line is echoed into the scrollback record. Meanwhile,
/// output the session produces on its own (claude reporting on background
/// work) is rendered above the prompt.
fn read_line(r: &mut Renderer, session: &mut Session, turn: u32) -> Result<Idle> {
    if r.front == Front::Repl {
        print!("{PROMPT}");
        io::stdout().flush()?;
    }
    if r.front == Front::Terminal {
        // The history is the project's (kept with its state), and so are
        // the commands whose names complete: listed now for the keys of
        // the turn that may follow, when the session is the turn's.
        r.aids.project(&std::env::current_dir().unwrap_or_default());
        if r.aids.commands.is_empty() {
            r.aids.commands = complete::commands(&session.commands_data());
        }
    }
    loop {
        if r.front == Front::Managed && remote::closing() {
            return Ok(Idle::Exit);
        }
        if crate::own::yielding().is_some() {
            return Ok(Idle::Yield);
        }
        // What a full screen of this terminal's left for the session.
        screen::settle(r, session, turn)?;
        // What remotes asked for (see `host`); with one attached the
        // keyboard is waited on for less, since this is also how long
        // what it types waits.
        if let Some((line, asked)) = host::at_idle(r, session, turn) {
            return Ok(Idle::Remote(line, asked));
        }
        if r.queued_len() > 0 {
            return Ok(Idle::Queued);
        }
        // Left alone for as long as `[session] idle_exit` allows: the
        // session ends, as one that was asked to.
        if r.front == Front::Managed && host::unattended(r, session) {
            return Ok(Idle::Yield);
        }
        let wait = match remote::attached() {
            0 => IDLE_POLL,
            _ => KEY_POLL,
        };
        // On a pipe complete lines may always be waiting. Service peers and
        // background jobs before reading another one so they cannot starve.
        let event = if r.front == Front::Repl {
            None
        } else {
            r.poll(wait)?
        };
        let Some(event) = event else {
            // Who came or went during the wait, before what was said
            // with them there.
            host::note_remotes(r);
            if session.poll_background(&mut TuiUi { r: &mut *r }) {
                if r.front != Front::Terminal {
                    host::publish(session);
                }
                r.status = build_status(session, turn);
                r.refresh()?;
            }
            // Messages from other atelier instances (see `coord`).
            if session.poll_peers(&mut TuiUi { r: &mut *r }) {
                // Includes completion notices from background Azusa jobs.
                r.status = build_status(session, turn);
                r.refresh()?;
            }
            // (With no screen of its own a notice waits for a front end
            // to be told to, and so does what the start had to say.)
            let heard = r.front != Front::Managed || remote::viewers() > 0;
            if heard && !r.greeting.is_empty() {
                for line in std::mem::take(&mut r.greeting) {
                    remote::event("info", || events::text(&line));
                }
            }
            // The atelier on disk is no longer the one this session runs.
            host::outlived(r)?;
            if heard
                && let Some(notice) = crate::update::take_notice().or_else(crate::own::take_notice)
            {
                // For the remotes too, whatever screen the owner has.
                remote::event("notice", || events::text(&notice));
                if r.front == Front::Repl {
                    eprintln!("{notice}");
                } else {
                    r.push_line(format!("! {notice}"), true);
                    r.refresh()?;
                }
            }
            // Never under the user's fingers: not while a line is being
            // typed, here or at a remote, nor behind a screen of this
            // terminal's (a remote at one of its own says it is typing).
            let typing = !r.editor.is_empty() || r.screen.is_some() || remote::typing();
            // A session that agreed to close while this loop waited starts
            // nothing more of its own: it ends at the next look.
            if r.front == Front::Managed && remote::closing() {
                continue;
            }
            if let Some(prompt) = session.idle_tick(typing, &mut TuiUi { r: &mut *r }) {
                return Ok(Idle::Start(prompt));
            }
            if r.front == Front::Repl {
                match idle::wait_line(wait) {
                    idle::Line::Typed(line) => return Ok(Idle::Line(line)),
                    idle::Line::Closed => return Ok(Idle::Exit),
                    idle::Line::Pending => {}
                }
            }
            continue;
        };
        match event {
            // A resize just needs a repaint; `refresh` re-reads the width.
            Event::Resize => r.refresh()?,
            // What is pasted is text for the draft, whatever is in it.
            Event::Paste(text) => {
                line::paste(r, &text);
                r.refresh()?;
            }
            // Ctrl-C with nothing typed: there is no line to cancel, so it
            // is the standing work that is cancelled — the `/loop`s.
            Event::Key(Key::Ctrl('c')) if r.at_rest() => {
                if session.stop_loops(&mut TuiUi { r: &mut *r }) {
                    r.refresh()?;
                }
            }
            Event::Key(k) => {
                // The names Tab completes are the session's as it is now.
                if k == Key::Tab && !r.aids.busy() {
                    r.aids.commands = complete::commands(&session.commands_data());
                }
                match line::key(r, k) {
                    KeyAction::Exit => return Ok(Idle::Exit),
                    KeyAction::Submit(line) => {
                        r.aids.commands = complete::commands(&session.commands_data());
                        r.push_line(format!("{PROMPT}{line}"), false);
                        return Ok(Idle::Line(line));
                    }
                    KeyAction::Edited => r.refresh()?,
                }
            }
        }
    }
}

/// What a keystroke on the input line amounted to.
enum KeyAction {
    /// The editor changed (or the key was ignored); repaint.
    Edited,
    /// Enter: the line was taken out of the editor.
    Submit(String),
    /// Ctrl-D on an empty line.
    Exit,
}

/// Apply one key to the draft on the input line: the editing of its text,
/// which is the same wherever a line is typed — at the prompt, where
/// [`line::key`] adds the history and completion to it, and in an answer
/// to a question.
///
/// | Key | |
/// |-----|---|
/// | Enter | Enter the line — after a backslash, start a new line in its place |
/// | Ctrl-J, Alt-Enter | Start a new line (Shift-Enter too, where the terminal tells it from Enter) |
/// | Up, Down | One row, in a draft of several |
/// | Ctrl-D | On an empty line: leave |
/// | Ctrl-C | Clear the draft (Ctrl-Y puts it back) |
/// | Ctrl-L | A clean screen: what is on it scrolls away, and stays in the scrollback |
/// | Ctrl-Z | Nothing but a note that says so: atelier is not suspended from its keyboard |
///
/// And the keys that edit a line anywhere ([`LineEditor::key`]): by
/// character, by word, to the ends of the line, cutting and putting back.
fn edit_key(r: &mut Renderer, k: Key) -> KeyAction {
    let editor = &mut r.editor;
    match k {
        Key::Ctrl('d') if editor.is_empty() => return KeyAction::Exit,
        // Ctrl-C cancels the current (unsent) input, which Ctrl-Y brings
        // back.
        Key::Ctrl('c') => editor.kill_all(),
        Key::Ctrl('j') | Key::AltEnter => editor.insert('\n'),
        // A backslash at the end of a line continues it, as in a shell.
        Key::Enter if editor.follows('\\') => {
            editor.backspace();
            editor.insert('\n');
        }
        Key::Enter => return KeyAction::Submit(editor.take()),
        Key::Up => {
            editor.up(line::cols());
        }
        Key::Down => {
            editor.down(line::cols());
        }
        Key::Ctrl('l') => r.clean = true,
        // The terminal is in raw mode, where Ctrl-Z is a key like any
        // other, and atelier does not stop itself on it (see
        // `docs/keys.md`): said, rather than nothing happening.
        Key::Ctrl('z') => r.aids.say(NO_SUSPEND),
        k => {
            editor.key(k);
        }
    }
    KeyAction::Edited
}

/// Progress reported by the worker thread to the main thread, one variant per
/// [`Ui`] callback plus the terminal `Finished`.
enum UiEvent {
    Reasoning(String),
    Content(String),
    ToolStart {
        name: String,
        arguments: String,
    },
    ToolEnd {
        result: String,
        ok: bool,
    },
    TurnEnd,
    Info(String),
    /// A subagent's progress line.
    Activity(String),
    /// What the model's server is doing before the answer starts (see
    /// [`agent::Ui::progress`]): shown in the status strip until the next
    /// event.
    Progress(String),
    Notice(String),
    /// A note from the parallel reviewer ("subconscious").
    Subconscious(String),
    /// A queued message was appended to the conversation.
    Delivered(String),
    /// The worker is blocked waiting for an approval answer.
    AskApproval {
        tool: String,
        arguments: String,
    },
    /// The worker is blocked waiting for the user to answer a question.
    AskUser(Question),
    /// News of the `bash` command the worker is running.
    Command(CommandNews),
    /// What the worker was waiting to be told, a remote told it: the
    /// prompt is down, and this line says who answered what.
    Answered(String),
    /// The turn is over; `Err` carries the rendered error, if any. Always the
    /// last event a worker sends.
    Finished(Result<(), String>),
}

/// A [`CommandEvent`], owned, to cross to the main thread.
enum CommandNews {
    Started { interactive: bool },
    Output(Vec<u8>),
    InputWanted(String),
    Ended,
}

/// Run one model turn on a scoped worker thread while the main thread keeps
/// the keyboard and the screen. Returns once the turn is over (or the worker
/// vanished); the renderer is left idle.
///
/// `started`: the remote's request that asked for the turn, when one did —
/// the remote, the request's id, and the answer to give it once the turn
/// has an id.
fn run_turn(
    session: &mut Session,
    r: &mut Renderer,
    input: &str,
    started: Option<(u64, crate::rpc::Id, serde_json::Value)>,
) -> Result<()> {
    // The turn as the remotes are told of it (see `host`).
    let by = started.as_ref().map(|(remote, ..)| *remote);
    let answer = started.as_ref().map(|(_, id, answer)| (id, answer.clone()));
    let shared_turn = remote::begin_turn(input, by, answer);
    let began = Instant::now();
    let output_before = session.usage().1;
    let cwd = std::env::current_dir().unwrap_or_default();
    r.turn_error = None;

    let (ev_tx, ev_rx) = mpsc::channel::<UiEvent>();
    let (ans_tx, ans_rx) = mpsc::channel::<agent::Approval>();
    let (reply_tx, reply_rx) = mpsc::channel::<Answer>();
    let queue = Arc::clone(&r.queue);
    let keys = Arc::clone(&r.keys);
    let stop = Arc::clone(&r.stop);
    stop.store(false, Ordering::Relaxed);

    r.working = Some(Instant::now());
    r.approval_pending = false;
    r.question = None;
    r.refresh()?;

    // Lent to the worker for the length of the turn.
    let console = r.front != Front::Repl;
    let lent = &mut *session;
    let result = std::thread::scope(|s| {
        s.spawn(move || {
            let mut ui = ChanUi {
                tx: ev_tx.clone(),
                answers: ans_rx,
                replies: reply_rx,
                queue,
                keys,
                stop,
                console,
                cwd,
                unplaced: false,
            };
            let outcome = lent.send(input, &mut ui).map_err(|e| format!("{e:#}"));
            // The receiver only disappears if the pump failed; nothing to do.
            let _ = ev_tx.send(UiEvent::Finished(outcome));
        });
        // If the pump errors out, the senders drop with it, which unblocks a
        // worker waiting on an approval (it sees `Deny`) or on an answer (no
        // one to ask) so the scope can join.
        pump(r, &ev_rx, ans_tx, reply_tx)
    });

    r.working = None;
    r.progress = None;
    r.approval_pending = false;
    r.question = None;
    // A worker that died mid-command leaves the keyboard here.
    r.command_ended();
    r.commit_pending_if_any();
    remote::end_turn(|| {
        let error = r.turn_error.take();
        let status = match &error {
            Some(_) => "error",
            None if r.stop.load(Ordering::Relaxed) => "interrupted",
            None => "completed",
        };
        let (context_tokens, output_after) = session.usage();
        let mut ended = serde_json::json!({
            "turn": shared_turn,
            "status": status,
            "steps": session.steps(),
            "duration_ms": u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX),
            "usage": {
                "context_tokens": context_tokens,
                "output_tokens": output_after.saturating_sub(output_before),
            },
        });
        if let Some(error) = error {
            ended["error"] = error.into();
        }
        (ended, host::snapshot(session))
    });
    result
}

/// The working-state event loop: interleave keyboard input (edit/queue lines,
/// answer approvals and questions) with the worker's output until it reports
/// `Finished`. It owns the answer senders, so they are gone when it returns.
fn pump(
    r: &mut Renderer,
    events: &Receiver<UiEvent>,
    answers: Sender<agent::Approval>,
    replies: Sender<Answer>,
) -> Result<()> {
    let mut last_paint = Instant::now();
    loop {
        // Keyboard first; the poll timeout doubles as the loop's sleep.
        // While a command has it, the bytes are the command's, unparsed.
        if r.attached() {
            match term::poll_raw(TYPING_POLL)? {
                Some(term::Raw::Bytes(bytes)) => r.typed(bytes)?,
                Some(term::Raw::Resize) => r.send_size(),
                None => {}
            }
        }
        let event = match r.attached() {
            true => None,
            false => r.poll(KEY_POLL)?,
        };
        match event {
            Some(Event::Resize) => r.refresh()?,
            // What is pasted is text: for the answer or the message being
            // written, and never an answer to an approval by itself.
            Some(Event::Paste(text)) => {
                if r.approval_pending {
                } else if r.question.is_some() {
                    r.editor.paste(&text);
                } else {
                    line::paste(r, &text);
                }
                r.refresh()?;
            }
            Some(Event::Key(k)) => {
                if k == Key::Ctrl('t') && r.command.is_some() {
                    r.attach()?;
                } else if r.approval_pending {
                    if let Some(a) = approval_key(k) {
                        r.approval_pending = false;
                        let _ = answers.send(a);
                    }
                } else if r.question.is_some() {
                    if let Some(answer) = question_key(r, k) {
                        let _ = replies.send(answer);
                    }
                } else {
                    working_key(r, k);
                }
                r.refresh()?;
            }
            None => {}
        }
        // The session is being taken over, or was asked to end (see
        // `own`): the turn stops as on Ctrl-C, and the loop that started it
        // leaves once it has.
        if crate::own::yielding().is_some() {
            if !r.stop.swap(true, Ordering::Relaxed) {
                r.commit_pending_if_any();
                let why = match crate::own::stopped() {
                    true => "! stopping: the session was asked to end (/stop)",
                    false => "! stopping: another atelier is taking this session over",
                };
                r.push_line(why.into(), true);
            }
            // Nobody is left to answer what the turn waits on.
            if std::mem::take(&mut r.approval_pending) {
                let _ = answers.send(agent::Approval::Deny);
            }
            if r.question.take().is_some() {
                let _ = replies.send(Answer::Declined);
            }
        }

        // What remotes asked of the turn (see `host`), then everything
        // the worker produced meanwhile, painted once.
        let mut dirty = host::in_turn(r, &answers, &replies);
        loop {
            match events.try_recv() {
                Ok(UiEvent::Finished(outcome)) => {
                    if let Err(e) = outcome {
                        if r.front == Front::Repl {
                            eprintln!("error: {e}");
                        } else {
                            r.push_line(format!("error: {e}"), false);
                        }
                        r.turn_error = Some(e);
                    }
                    return Ok(());
                }
                Ok(ev) => {
                    apply_event(r, ev);
                    dirty = true;
                }
                Err(TryRecvError::Empty) => break,
                // The worker died without saying goodbye (a panic — which the
                // scope re-raises once we return).
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if dirty || last_paint.elapsed() >= SPINNER_TICK {
            r.refresh()?;
            last_paint = Instant::now();
        }
    }
}

/// A keystroke while a turn is running: edit the line as usual, but Enter
/// queues it rather than sending. Ctrl-C on an empty line drops the queue,
/// or, with nothing queued, stops the turn.
fn working_key(r: &mut Renderer, k: Key) {
    if k == Key::Ctrl('c') && r.at_rest() {
        let dropped = r.clear_queue();
        if dropped > 0 {
            r.push_line(format!("! dropped {dropped} queued message(s)"), true);
            // A remote may have queued some of it.
            host::dropped_event(dropped, None);
        } else if !r.stop.swap(true, Ordering::Relaxed) {
            r.commit_pending_if_any();
            r.push_line("! stopping…".into(), true);
        }
        return;
    }
    match line::key(r, k) {
        KeyAction::Submit(line) => {
            if !line.trim().is_empty() {
                r.enqueue(line);
            }
        }
        // Ctrl-D never exits mid-turn: the worker must finish first.
        KeyAction::Exit | KeyAction::Edited => {}
    }
}

/// A keystroke while a question from the model is pending: the input line
/// edits as usual, and Enter answers the question with it instead of queuing
/// it. `Some` once there is an answer to hand back. Ctrl-C keeps doing one
/// thing per press: it clears typed text first, then dismisses the question.
fn question_key(r: &mut Renderer, k: Key) -> Option<Answer> {
    if k == Key::Ctrl('c') && r.editor.is_empty() {
        r.question = None;
        r.push_line("! question dismissed".into(), true);
        return Some(Answer::Declined);
    }
    match edit_key(r, k) {
        KeyAction::Submit(line) => r.answer(&line),
        // Ctrl-D never exits while the worker waits on us.
        KeyAction::Exit | KeyAction::Edited => None,
    }
}

/// Map a key to an approval answer; `None` for keys that don't answer.
fn approval_key(k: Key) -> Option<agent::Approval> {
    match k {
        Key::Char('y' | 'Y') => Some(agent::Approval::Once),
        Key::Char('a' | 'A') => Some(agent::Approval::Always),
        Key::Char('n' | 'N') | Key::Esc | Key::Ctrl('c') => Some(agent::Approval::Deny),
        _ => None,
    }
}

/// Render one worker event into the scrollback / live region. Reasoning is
/// dimmed, the answer is normal, tool activity is annotated — mirroring
/// [`crate::agent::StdoutUi`].
fn apply_event(r: &mut Renderer, ev: UiEvent) {
    // Progress stands until anything else happens.
    if !matches!(ev, UiEvent::Progress(_)) {
        r.progress = None;
    }
    match ev {
        UiEvent::Progress(t) => r.progress = Some(t),
        UiEvent::Reasoning(t) => r.emit(&t, true),
        UiEvent::Content(t) => r.emit(&t, false),
        UiEvent::ToolStart { name, arguments } => {
            let args = truncate_tail_head(&arguments, 200);
            r.emit_block(&format!("⚙ {name} {args}"), true);
        }
        UiEvent::ToolEnd { result, ok } => {
            let mark = if ok { "✓" } else { "✗" };
            let preview: String = result.chars().take(200).collect();
            r.emit_block(&format!("{mark} {preview}"), true);
        }
        UiEvent::TurnEnd => {
            r.commit_pending_if_any();
            // A blank line separates turns in the scrollback.
            r.push_line(String::new(), false);
        }
        UiEvent::Info(t) => r.emit_block(&t, false),
        UiEvent::Activity(t) => r.emit_block(&t, true),
        UiEvent::Notice(t) if r.front == Front::Repl => eprintln!("{t}"),
        UiEvent::Notice(t) => r.emit_block(&format!("! {t}"), false),
        UiEvent::Subconscious(t) => r.emit_block(&format!("💭 {t}"), true),
        UiEvent::Delivered(t) => {
            // Record the message where the model actually received it.
            r.commit_pending_if_any();
            r.push_line(format!("{PROMPT}{t}"), false);
        }
        UiEvent::AskApproval { tool, arguments } => {
            r.show_approval(&tool, &arguments);
            r.approval_pending = true;
        }
        UiEvent::AskUser(question) => r.ask(question),
        UiEvent::Command(news) => r.command_news(news),
        UiEvent::Answered(what) => {
            r.approval_pending = false;
            r.question = None;
            r.push_line(format!("  ↳ {what}"), true);
        }
        UiEvent::Finished(_) => {} // consumed by the pump
    }
}

/// The worker-side [`Ui`]: forwards every callback to the main thread and
/// blocks only for approval answers and answers to questions. Queued input is read straight from the
/// shared queue.
struct ChanUi {
    tx: Sender<UiEvent>,
    answers: Receiver<agent::Approval>,
    replies: Receiver<Answer>,
    queue: Queue,
    keys: Keys,
    stop: Arc<AtomicBool>,
    console: bool,
    /// The project root, for the paths of the file changes remotes are
    /// told of.
    cwd: std::path::PathBuf,
    /// Messages remotes sent to the turn were waited for once and did not
    /// reach the queue in time: they are not waited for again.
    unplaced: bool,
}

/// How often a worker waiting on its user looks at what the remotes said.
const ANSWER_POLL: Duration = Duration::from_millis(20);
/// How long a turn that takes its queue waits for the messages remotes
/// sent to it, and how often it looks. The loop that puts them in the
/// queue looks every [`KEY_POLL`], so the wait ends within that; the limit
/// is for a loop that is not looking.
const STEER_WAIT: Duration = Duration::from_secs(1);
const STEER_POLL: Duration = Duration::from_millis(2);

impl ChanUi {
    fn send(&self, ev: UiEvent) {
        let _ = self.tx.send(ev);
    }

    /// Wait for the messages remotes sent to the turn to be in the queue.
    /// A remote is told that its message is queued as soon as the session
    /// has it, and the interface's loop puts it in the queue a moment
    /// later; a turn that took its queue in between would go on without a
    /// message its sender was told it had. If the loop does not look in
    /// time the turn goes on: the message is delivered at the next step, or
    /// starts the next turn, as one that came later would.
    fn await_steers(&mut self) {
        if remote::steers_placed() {
            self.unplaced = false;
            return;
        }
        if self.unplaced {
            return;
        }
        let since = Instant::now();
        while since.elapsed() < STEER_WAIT {
            std::thread::sleep(STEER_POLL);
            if remote::steers_placed() {
                return;
            }
        }
        self.unplaced = true;
    }
}

/// Each callback is drawn here (an event for the main thread) and reported
/// to the remotes (`remote::event`, in `serve`'s vocabulary).
impl Ui for ChanUi {
    fn reasoning(&mut self, text: &str) {
        remote::event("reasoning", || events::text(text));
        self.send(UiEvent::Reasoning(text.to_string()));
    }
    fn content(&mut self, text: &str) {
        remote::event("text", || events::text(text));
        self.send(UiEvent::Content(text.to_string()));
    }
    fn tool_start(&mut self, name: &str, arguments: &str) {
        remote::event("tool_start", || events::tool_start(name, arguments));
        self.send(UiEvent::ToolStart {
            name: name.to_string(),
            arguments: arguments.to_string(),
        });
    }
    fn tool_end(&mut self, name: &str, result: &str, ok: bool) {
        remote::event("tool_end", || events::tool_end(name, result, ok));
        self.send(UiEvent::ToolEnd {
            result: result.to_string(),
            ok,
        });
    }
    /// Not drawn here (the call itself is): for the remotes, which may
    /// show a diff.
    fn file_change(&mut self, tool: &str, change: &crate::tools::change::FileChange) {
        remote::event("file_change", || {
            events::file_change(tool, change, &self.cwd)
        });
    }
    fn turn_end(&mut self) {
        self.send(UiEvent::TurnEnd);
    }
    fn info(&mut self, text: &str) {
        remote::event("info", || events::text(text));
        self.send(UiEvent::Info(text.to_string()));
    }
    fn activity(&mut self, text: &str) {
        remote::event("activity", || events::text(text));
        self.send(UiEvent::Activity(text.to_string()));
    }
    /// In the status strip, every one of them; the remotes get them all
    /// too, as data.
    fn progress(&mut self, progress: &crate::oxinfer::progress::Progress, _milestone: bool) {
        remote::event("progress", || progress.to_json());
        self.send(UiEvent::Progress(progress.text()));
    }
    /// Put to this terminal and to every remote; whoever answers first has
    /// answered, and the others are told.
    fn ask_approval(&mut self, tool: &str, arguments: &str) -> agent::Approval {
        let asked = remote::request("approval/request", || {
            host::approval_params(tool, arguments)
        });
        self.send(UiEvent::AskApproval {
            tool: tool.to_string(),
            arguments: arguments.to_string(),
        });
        let Some(asked) = asked else {
            // A vanished main thread means no one can approve: deny.
            return self.answers.recv().unwrap_or(agent::Approval::Deny);
        };
        let decided = |approval: &agent::Approval| serde_json::json!({ "decision": host::decision(approval) });
        loop {
            match self.answers.recv_timeout(ANSWER_POLL) {
                Ok(approval) => {
                    remote::settle(asked.id, None, decided(&approval));
                    return approval;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    remote::settle(asked.id, None, decided(&agent::Approval::Deny));
                    return agent::Approval::Deny;
                }
            }
            if let Some((who, approval)) = host::approval_from(&asked) {
                remote::settle(asked.id, Some(who), decided(&approval));
                let what = format!("{} at remote {who}", host::verdict(&approval));
                self.send(UiEvent::Answered(what));
                return approval;
            }
        }
    }
    fn ask_user(&mut self, question: &Question) -> Option<Answer> {
        let asked = remote::request("question/request", || events::question(question));
        self.send(UiEvent::AskUser(question.clone()));
        let Some(asked) = asked else {
            // A vanished main thread means there is no one to ask.
            return self.replies.recv().ok();
        };
        let given = |answer: &Answer| serde_json::json!({ "answer": host::answer_given(answer).0 });
        loop {
            match self.replies.recv_timeout(ANSWER_POLL) {
                Ok(answer) => {
                    remote::settle(asked.id, None, given(&answer));
                    return Some(answer);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    remote::settle(asked.id, None, given(&Answer::Declined));
                    return None;
                }
            }
            if let Some((who, answer)) = host::answer_from(&asked, question) {
                remote::settle(asked.id, Some(who), given(&answer));
                let what = format!(
                    "answered at remote {who}: {}",
                    host::answer_given(&answer).1
                );
                self.send(UiEvent::Answered(what));
                return Some(answer);
            }
        }
    }
    fn notice(&mut self, text: &str) {
        remote::event("notice", || events::text(text));
        self.send(UiEvent::Notice(text.to_string()));
    }
    fn subconscious(&mut self, text: &str) {
        remote::event("review", || events::text(text));
        self.send(UiEvent::Subconscious(text.to_string()));
    }
    fn take_queued(&mut self) -> Vec<String> {
        self.await_steers();
        take_leading_prompts(&mut lock(&self.queue))
    }
    fn queued_delivered(&mut self, text: &str) {
        remote::event("delivered", || events::text(text));
        self.send(UiEvent::Delivered(text.to_string()));
    }
    fn interrupted(&mut self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    /// Somebody is at the keyboard, and it can be handed over.
    fn command_console(&mut self) -> bool {
        self.console
    }
    fn command_event(&mut self, event: CommandEvent) {
        // The remotes that show a command's terminal are its screen too.
        remote::command_event(&event);
        self.send(UiEvent::Command(match event {
            CommandEvent::Started { interactive, .. } => CommandNews::Started { interactive },
            CommandEvent::Output(bytes) => CommandNews::Output(bytes.to_vec()),
            CommandEvent::InputWanted { prompt } => CommandNews::InputWanted(prompt.to_string()),
            CommandEvent::Ended => CommandNews::Ended,
        }));
    }
    /// The keys typed here, and those typed at a remote: to the command,
    /// and nowhere else.
    fn command_input(&mut self) -> Vec<CommandInput> {
        let local = std::mem::take(&mut *self.keys.lock().unwrap_or_else(|p| p.into_inner()));
        remote::command_input(local)
    }
}

/// Pop queued lines from the front up to (not including) the first slash
/// command typed here. Prompts are delivered to the running turn; commands,
/// and anything queued behind them, wait for the turn to end so they run in
/// order. What a remote steered is a message whatever it looks like (see
/// [`Queued`]).
fn take_leading_prompts(q: &mut VecDeque<Queued>) -> Vec<String> {
    let mut out = Vec::new();
    while q.front().is_some_and(|l| !l.command()) {
        out.extend(q.pop_front().map(|l| l.text));
    }
    out
}

/// Lock the queue, tolerating a poisoned mutex (the data is plain strings).
fn lock(q: &Queue) -> std::sync::MutexGuard<'_, VecDeque<Queued>> {
    q.lock().unwrap_or_else(|p| p.into_inner())
}

/// The `bash` command the worker is running, as the renderer knows it.
#[derive(Default)]
struct Running {
    /// The keyboard is the command's: its output goes straight to the
    /// terminal and the live region is not drawn.
    attached: bool,
    /// It was seen waiting for input and nobody has typed to it since.
    wants_input: bool,
    /// Its unfinished last line (a prompt, usually), raw: shown again
    /// when the keyboard is handed over, since it was printed out of sight.
    last_line: Vec<u8>,
}

impl Running {
    /// Keep the unfinished end of what the command printed.
    fn remember(&mut self, bytes: &[u8]) {
        match bytes.iter().rposition(|&b| b == b'\n') {
            Some(at) => self.last_line = bytes[at + 1..].to_vec(),
            None => self.last_line.extend_from_slice(bytes),
        }
        let over = self.last_line.len().saturating_sub(PROMPT_BYTES);
        self.last_line.drain(..over);
    }
}

/// One committed line of scrollback, remembered until the next [`Renderer::refresh`]
/// prints (and thereby immortalises) it.
struct ScrollLine {
    text: String,
    dim: bool,
}

/// Owns the live region and the append-only commit queue.
struct Renderer {
    front: Front,
    /// The REPL's next local line belongs to a later prompt.
    reserve_lines: bool,
    editor: LineEditor,
    /// The status strip contents (recomputed per turn).
    status: String,
    /// Lines awaiting their one-and-only print into scrollback.
    scroll: Vec<ScrollLine>,
    /// The in-progress (not yet newline-terminated) output line.
    pending: String,
    /// Whether `pending` is styled as reasoning (dimmed).
    pending_dim: bool,
    /// The live region as last drawn, so the next refresh knows how far up
    /// to walk before clearing: `None` when it is not on the screen.
    drawn: Option<Drawn>,
    /// What the input line has beyond its text: history, completion.
    aids: line::Aids,
    /// Ctrl-L was pressed: the next refresh starts on a clean screen.
    clean: bool,
    /// When the running turn started; `None` while idle. Drives the spinner
    /// and elapsed counter in the status strip.
    working: Option<Instant>,
    /// What the model's server said it is doing, until the answer starts
    /// (see [`UiEvent::Progress`]): in the status strip in place of
    /// "working".
    progress: Option<String>,
    /// The worker is blocked on an approval prompt: keys answer it instead of
    /// editing the line.
    approval_pending: bool,
    /// A question from the model (the `ask` tool) the user hasn't answered
    /// yet: the next submitted line answers it.
    question: Option<Question>,
    /// Lines submitted while working, awaiting delivery.
    queue: Queue,
    /// Set by Ctrl-C to stop the running turn; read by the worker through
    /// [`Ui::interrupted`], cleared when a turn starts.
    stop: Arc<AtomicBool>,
    /// The `bash` command the worker is running, if it is running one.
    command: Option<Running>,
    /// What the user did to it, for the worker to pass on.
    keys: Keys,
    /// What remotes asked for that has not been looked at yet (see
    /// [`host`]).
    inbox: VecDeque<remote::Inbound>,
    /// How the turn that just ended failed, if it did: for what the
    /// remotes are told of its end.
    turn_error: Option<String>,
    /// What a session without a terminal had to say as it started, kept
    /// for the first front end that shows it (see [`Hosted`]).
    greeting: Vec<String>,
    /// For a session without a terminal: when it last looked at whether it
    /// has been left alone for long enough to end by itself, and what it
    /// said of a `[session] idle_exit` that is no time (see
    /// [`host::unattended`]).
    unattended: (Option<Instant>, Option<String>),
    /// When the session last looked at whether the atelier on disk is
    /// still the one it runs (see [`host::outlived`]).
    outlived: Option<Instant>,
    /// The full screen of this terminal's that is up: the keys are its
    /// own, and nothing is drawn under it (see [`screen`]).
    screen: Option<screen::Up>,
    /// The settings screen that was left, for the idle loop to save.
    settings: Option<config::Editing>,
}

impl Renderer {
    fn new() -> Self {
        Self {
            front: Front::Terminal,
            reserve_lines: false,
            editor: LineEditor::new(),
            status: String::new(),
            scroll: Vec::new(),
            pending: String::new(),
            pending_dim: false,
            drawn: None,
            aids: line::Aids::new(),
            clean: false,
            working: None,
            progress: None,
            approval_pending: false,
            question: None,
            queue: Arc::new(Mutex::new(VecDeque::new())),
            stop: Arc::new(AtomicBool::new(false)),
            command: None,
            keys: Arc::new(Mutex::new(Vec::new())),
            inbox: VecDeque::new(),
            turn_error: None,
            greeting: Vec::new(),
            unattended: (None, None),
            outlived: None,
            screen: None,
            settings: None,
        }
    }

    fn poll(&mut self, wait: Duration) -> io::Result<Option<Event>> {
        match self.front {
            // A full screen that is up has the keyboard (see `screen`).
            Front::Terminal if self.screen.is_some() => {
                screen::poll(self, wait)?;
                return Ok(None);
            }
            Front::Terminal => {
                return Ok(match term::poll(wait)? {
                    // A question asked between turns is answered on the
                    // input line by whoever asked it (see `host`), who
                    // looks at keys only: what is pasted meanwhile is part
                    // of the answer, and goes into it here.
                    Some(Event::Paste(text))
                        if self.question.is_some() && self.working.is_none() =>
                    {
                        self.editor.paste(&text);
                        None
                    }
                    event => event,
                });
            }
            Front::Managed => {}
            Front::Repl if self.reserve_lines => {}
            // Consume a piped line during a turn only when asked for input.
            // Otherwise the next prompt must wait until this turn ends.
            Front::Repl
                if self.working.is_none() || self.approval_pending || self.question.is_some() =>
            {
                let key = match idle::wait_line(wait) {
                    idle::Line::Pending => return Ok(None),
                    idle::Line::Closed => Key::Ctrl('c'),
                    idle::Line::Typed(line) if self.question.is_some() => {
                        for c in line.chars() {
                            self.editor.insert(c);
                        }
                        Key::Enter
                    }
                    idle::Line::Typed(line) => match line.trim().chars().next() {
                        Some(c @ ('y' | 'Y' | 'a' | 'A')) => Key::Char(c),
                        _ => Key::Char('n'),
                    },
                };
                return Ok(Some(Event::Key(key)));
            }
            Front::Repl => {}
        }
        std::thread::sleep(wait);
        Ok(None)
    }

    /// Whether the running command has the keyboard.
    fn attached(&self) -> bool {
        self.command.as_ref().is_some_and(|c| c.attached)
    }

    /// Something for the worker to pass on to the command.
    fn send_command(&self, input: CommandInput) {
        let mut keys = self.keys.lock().unwrap_or_else(|p| p.into_inner());
        keys.push(input);
    }

    /// Tell the command the size of the window it is now seen in.
    fn send_size(&self) {
        if let Some((cols, rows)) = term::size() {
            self.send_command(CommandInput::Resize { cols, rows });
        }
    }

    /// Hand the keyboard to the running command: take the live region
    /// down, say how to come back, and show the line the command stopped
    /// on. From here until [`detach`](Self::detach) its output is written
    /// as it comes and nothing is redrawn.
    fn attach(&mut self) -> io::Result<()> {
        if self.command.is_none() || self.attached() {
            return Ok(());
        }
        self.commit_pending_if_any();
        self.push_line(
            "⌨ your keys now go to the command — Ctrl-] gives them back to atelier".into(),
            true,
        );
        let mut out = io::stdout().lock();
        self.leave_live(&mut out)?;
        let command = self.command.as_mut().expect("checked above");
        out.write_all(&command.last_line)?;
        out.flush()?;
        drop(out);
        // The command gets what is typed as a terminal sends it to a
        // program that asked it for nothing: a paste is marked, and a key
        // told apart from another, only if the command itself asks its
        // terminal for that.
        term::keyboard(false);
        command.attached = true;
        command.wants_input = false;
        self.send_command(CommandInput::Attach);
        self.send_size();
        Ok(())
    }

    /// Take the keyboard back: end the line the command was on, and let
    /// the next refresh draw the live region under what it printed.
    fn detach(&mut self) -> io::Result<()> {
        let Some(command) = self.command.as_mut().filter(|c| c.attached) else {
            return Ok(());
        };
        command.attached = false;
        if !command.last_line.is_empty() {
            let mut out = io::stdout().lock();
            out.write_all(b"\r\n")?;
            out.flush()?;
        }
        // The keys are atelier's again, and so is what is pasted.
        term::keyboard(true);
        self.send_command(CommandInput::Detach);
        Ok(())
    }

    /// Keys typed while the command has the keyboard: its own, up to the
    /// one that gives the keyboard back.
    fn typed(&mut self, mut bytes: Vec<u8>) -> io::Result<()> {
        let back = bytes.iter().position(|&b| b == DETACH);
        // What was typed after the detach key is nobody's.
        bytes.truncate(back.unwrap_or(bytes.len()));
        if !bytes.is_empty() {
            self.send_command(CommandInput::Bytes(bytes));
        }
        if back.is_some() {
            self.detach()?;
            self.push_line(
                "⌨ back to atelier — the command is still running (Ctrl-T to type to it again)"
                    .into(),
                true,
            );
            self.refresh()?;
        }
        Ok(())
    }

    /// The running command has something to tell (see [`CommandEvent`]).
    fn command_news(&mut self, news: CommandNews) {
        match news {
            CommandNews::Started { interactive } => {
                self.command = Some(Running::default());
                // The model said the user will have to type. The keyboard
                // is handed over at once only if nothing is being typed:
                // a half-written message must not end up in a program.
                if interactive
                    && self.front == Front::Terminal
                    && self.editor.is_empty()
                    && self.screen.is_none()
                {
                    let _ = self.attach();
                } else if interactive {
                    self.push_line(
                        "⌨ this command will need you to type — Ctrl-T to type to it".into(),
                        false,
                    );
                }
            }
            CommandNews::Output(bytes) => {
                let Some(command) = self.command.as_mut() else {
                    return;
                };
                command.remember(&bytes);
                if command.attached {
                    let mut out = io::stdout().lock();
                    let _ = out.write_all(&bytes);
                    let _ = out.flush();
                } else {
                    command.wants_input = false;
                }
            }
            CommandNews::InputWanted(prompt) => {
                let Some(command) = self.command.as_mut().filter(|c| !c.attached) else {
                    return;
                };
                command.wants_input = true;
                self.commit_pending_if_any();
                let what = match prompt.is_empty() {
                    true => "⌨ the command is waiting for input".to_string(),
                    false => format!("⌨ the command is waiting for input: {prompt}"),
                };
                // With a bell: the user may be looking elsewhere.
                self.push_line(format!("{what}\x07"), false);
                self.push_line(
                    "   Ctrl-T to type to it (Ctrl-] gives the keyboard back)".into(),
                    false,
                );
            }
            CommandNews::Ended => self.command_ended(),
        }
    }

    /// The command is over: the keyboard is atelier's again, and nothing
    /// typed for it is left waiting.
    fn command_ended(&mut self) {
        let _ = self.detach();
        self.command = None;
        self.keys.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    /// Queue a line typed while a turn runs, echoing it (dimmed, marked) so
    /// the user sees it was accepted. It is echoed again, undimmed, when it is
    /// actually delivered.
    fn enqueue(&mut self, line: String) {
        self.push_line(format!("{PROMPT}{line}  (queued)"), true);
        lock(&self.queue).push_back(Queued {
            text: line,
            steered: None,
        });
    }

    /// [`enqueue`](Self::enqueue), for a message a remote sent to the turn
    /// (`turn/steer`): text for the model, never a command.
    fn enqueue_from(&mut self, line: String, remote: u64) {
        self.push_line(format!("{PROMPT}{line}  (queued · remote {remote})"), true);
        lock(&self.queue).push_back(Queued {
            text: line,
            steered: Some(remote),
        });
        remote::steer_placed();
    }

    /// Preserve the line REPL's single-line prompt for pipe clients.
    fn show_approval(&mut self, tool: &str, arguments: &str) {
        if self.front == Front::Repl {
            let args: String = arguments.chars().take(200).collect();
            if self.reserve_lines {
                println!(
                    "allow tool '{tool}' {args}? Reply from Atelier Manager or an attached terminal."
                );
            } else {
                print!("allow tool '{tool}' {args}? [y]once / [a]lways / [n]o: ");
            }
        } else {
            let args = truncate_tail_head(arguments, 200);
            self.emit_block(&format!("⚠ allow tool '{tool}'?  {args}"), false);
            self.emit_block("   [y] once   [a] always   [n] deny", false);
        }
    }

    /// Print a question from the model — itself, its numbered options and
    /// how to answer, as ordinary scrollback lines — and wait for the answer
    /// on the input line.
    fn ask(&mut self, question: Question) {
        self.commit_pending_if_any();
        for line in question.lines() {
            self.push_line(line, false);
        }
        if self.reserve_lines {
            self.push_line(
                "   Reply from Atelier Manager or an attached terminal.".into(),
                false,
            );
        }
        self.question = Some(question);
    }

    /// Take a submitted line as the answer to the pending question. The line
    /// is echoed like any input; if it can't be understood, the reason and
    /// the hint are printed and the question stays pending (`None`).
    fn answer(&mut self, line: &str) -> Option<Answer> {
        let question = self.question.take()?;
        if self.front != Front::Repl {
            self.push_line(format!("{PROMPT}{line}"), false);
        }
        match question.parse(line) {
            Ok(answer) => Some(answer),
            Err(why) => {
                self.push_line(format!("  {why}"), true);
                self.push_line(question.hint(), false);
                self.question = Some(question);
                None
            }
        }
    }

    /// The next queued line, if any, in submission order.
    fn pop_queued(&mut self) -> Option<String> {
        self.pop_next().map(|line| line.text)
    }

    /// The same, with where it came from.
    fn pop_next(&mut self) -> Option<Queued> {
        lock(&self.queue).pop_front()
    }

    fn queued_len(&self) -> usize {
        lock(&self.queue).len()
    }

    /// Drop everything queued; returns how many lines were discarded.
    fn clear_queue(&mut self) -> usize {
        let mut q = lock(&self.queue);
        let n = q.len();
        q.clear();
        n
    }

    /// The status strip as shown: the working indicator (spinner, elapsed,
    /// pending approval or question) and queue depth lead, so they survive clipping on a
    /// narrow terminal; then the per-turn `status` (model · cwd · …).
    fn status_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.command.as_ref().is_some_and(|c| c.wants_input) {
            parts.push("⌨ command waiting for input [Ctrl-T]".into());
        } else if self.approval_pending {
            parts.push("⚠ approval needed [y/a/n]".into());
        } else if self.question.is_some() {
            parts.push("? waiting for your answer".into());
        } else if let Some(t0) = self.working {
            let elapsed = t0.elapsed();
            parts.push(format!(
                "{} {} {}s",
                spinner_frame(elapsed),
                self.progress.as_deref().unwrap_or("working"),
                elapsed.as_secs()
            ));
        }
        let queued = self.queued_len();
        if queued > 0 {
            parts.push(format!("{queued} queued"));
        }
        if parts.is_empty() {
            self.status.clone()
        } else {
            // `status` carries its own leading space.
            format!(" {} ·{}", parts.join(" · "), self.status)
        }
    }

    /// Queue a whole line for the scrollback. A line that echoes what was
    /// entered (it starts with the prompt) may be a draft of many lines:
    /// see [`echoed`].
    fn push_line(&mut self, text: String, dim: bool) {
        if self.front == Front::Repl {
            if dim {
                println!("{}{text}{}", term::DIM, term::RESET);
            } else {
                println!("{text}");
            }
            return;
        }
        if text.starts_with(PROMPT) && (text.contains('\n') || text.len() > ECHO_COLS) {
            for text in echoed(&text) {
                self.scroll.push(ScrollLine { text, dim });
            }
            return;
        }
        self.scroll.push(ScrollLine { text, dim });
    }

    /// Commit the current partial line (even if empty — preserves blank lines).
    fn flush_line(&mut self) {
        let text = std::mem::take(&mut self.pending);
        let dim = self.pending_dim;
        self.push_line(text, dim);
    }

    /// Commit the current partial line only if it holds anything.
    fn commit_pending_if_any(&mut self) {
        if !self.pending.is_empty() {
            self.flush_line();
        }
    }

    /// Feed streamed text, splitting on newlines. Complete lines are committed
    /// to scrollback; the trailing fragment stays `pending` and is shown live.
    fn emit(&mut self, text: &str, dim: bool) {
        if self.front == Front::Repl {
            if dim {
                print!("{}{text}{}", term::DIM, term::RESET);
            } else {
                print!("{text}");
            }
            return;
        }
        // A style change mid-stream forces the current fragment to commit so a
        // single scrollback line never mixes reasoning and answer styling.
        if dim != self.pending_dim && !self.pending.is_empty() {
            self.commit_pending_if_any();
        }
        self.pending_dim = dim;
        for ch in text.chars() {
            match ch {
                '\n' => self.flush_line(),
                '\r' => {} // ignore bare carriage returns from the stream
                _ => self.pending.push(ch),
            }
        }
    }

    /// Emit text that should be committed in full immediately (tool activity,
    /// notices) rather than left dangling as a live fragment.
    fn emit_block(&mut self, text: &str, dim: bool) {
        if self.front == Front::Repl {
            self.push_line(text.to_owned(), dim);
            return;
        }
        self.emit(text, dim);
        self.commit_pending_if_any();
    }

    /// Whether the input line is at rest: nothing typed, and no search or
    /// list of candidates for the next key to go to.
    fn at_rest(&self) -> bool {
        self.editor.is_empty() && !self.aids.busy()
    }

    /// Repaint the live region, first flushing any committed lines into the
    /// scrollback above it. This is the sole routine that upholds the
    /// append-only invariant; see the module docs.
    ///
    /// The region, top to bottom: the output line in progress, if there is
    /// one; the draft, in as many rows as it takes up to half of what the
    /// window has left ([`INPUT_ROWS`] at most), the rows around the cursor
    /// when it is taller; under it what the input line has to show for the
    /// moment — the candidates of a completion, a search through the
    /// history ([`line::panel`]); and last the status strip. The cursor is
    /// left where typing goes: in the draft, or in the search.
    ///
    /// Never more rows than the window has: in a window too short for all
    /// of it the output line in progress goes first (below three rows),
    /// then the strip (below two). And never a row wider than the window.
    fn refresh(&mut self) -> io::Result<()> {
        if self.front == Front::Repl {
            return io::stdout().flush();
        }
        if self.front == Front::Managed {
            self.scroll.clear();
            self.pending.clear();
            return Ok(());
        }
        // While a command has the keyboard the terminal is its to write
        // on: there is no live region, and committed lines wait. So they
        // do under a full screen of this terminal's.
        if self.attached() || self.screen.is_some() {
            return Ok(());
        }
        let (width, height) = term::size().unwrap_or((80, 24));
        let (width, height) = (width.max(1), height.max(1));
        let (cols, room) = (usize::from(width), usize::from(height));
        // The keys this terminal can tell apart are told apart from here
        // on: asked on the screen the live region is on.
        term::extend_keys();
        let mut out = io::stdout().lock();
        write!(out, "{}", term::HIDE_CURSOR)?;
        self.leave_live(&mut out)?;
        // Ctrl-L: what is on the screen scrolls off its top — into the
        // terminal's scrollback, where it stays — and the live region is
        // drawn at the top of a clean screen.
        if std::mem::take(&mut self.clean) {
            let down = "\n".repeat(room);
            write!(out, "{down}{}", term::move_to(0, 0))?;
        }

        // --- What the window has room for ---
        let strip = room >= 2;
        let fragment = !self.pending.is_empty() && room >= 3;
        let room = room - usize::from(strip) - usize::from(fragment);
        let layout = self
            .editor
            .layout(line::text_cols(cols), (room / 2).clamp(1, INPUT_ROWS));
        let panel = line::panel(self, cols, room.saturating_sub(layout.rows.len()));

        // --- The rows, top to bottom: each as it is written, and as the
        // plain text it shows (for the next refresh to find its way back
        // up, whatever became of the window: see `Drawn`). ---
        let mut rows: Vec<(String, String)> = Vec::new();

        // 1. The in-progress output fragment, if any (dim when reasoning).
        if fragment {
            let shown = truncate_tail(&self.pending, cols.saturating_sub(1).max(1));
            let shown = input::clip(&shown, cols).to_string();
            let style = if self.pending_dim { term::DIM } else { "" };
            rows.push((format!("{style}{shown}{}", term::RESET), shown));
        }

        // 2. The draft, wrapped.
        let top = rows.len();
        let last = layout.rows.len() - 1;
        for (n, row) in layout.rows.iter().enumerate() {
            // The prompt where the draft starts; an arrow where more of
            // it is out of sight.
            let more = (n == 0 && layout.above > 0, n == last && layout.below > 0);
            let gutter = match more {
                _ if row.first => PROMPT,
                (true, true) => "↕ ",
                (true, false) => "↑ ",
                (false, true) => "↓ ",
                (false, false) => "  ",
            };
            let text = format!("{gutter}{}", row.text);
            let text = input::clip(&text, cols).to_string();
            rows.push((text.clone(), text));
        }

        // 3. What the input line shows under it.
        for row in &panel.rows {
            let (mut written, mut plain) = (String::new(), String::new());
            for (text, tone) in row {
                let style = match tone {
                    complete::Tone::Plain => "",
                    complete::Tone::Dim => term::DIM,
                    complete::Tone::Chosen => term::REVERSE,
                };
                let text = input::clip(text, cols - input::text_width(&plain));
                written.push_str(&format!("{style}{text}{}", term::RESET));
                plain.push_str(text);
            }
            rows.push((written, plain));
        }

        // Where typing goes.
        let (row, col) = match panel.cursor {
            Some((row, col)) => (top + layout.rows.len() + row, col),
            None => (top + layout.cursor.0, PROMPT_COLS + layout.cursor.1),
        };
        let col = col.min(cols - 1);

        // 4. The status strip: a reverse-video bar padded to full width.
        if strip {
            let bar = pad_to(&self.status_line(), cols);
            rows.push((format!("{}{bar}{}", term::REVERSE, term::RESET), bar));
        }

        // --- Draw them. The rows above the cursor's fill the window's
        // width and run on into the next, so that to the terminal all
        // there is from the region's first column to the cursor is one
        // line (see `Drawn`); the others end where their text does. ---
        let mut line = String::new();
        for (n, (written, plain)) in rows.iter().enumerate() {
            write!(out, "{written}")?;
            if n < row {
                let fill = " ".repeat(cols - input::text_width(plain));
                write!(out, "{fill}")?;
                line.push_str(plain);
                line.push_str(&fill);
            } else if n + 1 < rows.len() {
                write!(out, "\r\n")?;
            }
            if n == row {
                line.push_str(plain);
            }
        }

        // Park the cursor where typing goes.
        write!(
            out,
            "{}{}{}",
            term::move_up((rows.len() - 1 - row) as u16),
            term::move_to_column(col as u16),
            term::SHOW_CURSOR
        )?;
        self.drawn = Some(Drawn {
            width,
            line,
            cursor: (row as u16, col as u16),
        });
        out.flush()
    }
}

/// The most rows the draft takes on the screen; a longer one scrolls.
const INPUT_ROWS: usize = 12;

/// What Ctrl-Z is answered with.
const NO_SUSPEND: &str = "Ctrl-Z does not suspend atelier · Ctrl-D on an empty line leaves it";

/// What a terminal does with the lines on its screen when its window
/// changes width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reflow {
    /// Wraps them again at the new width, the cursor staying with its
    /// character: most terminals.
    Wraps,
    /// Leaves each row where it is, cut off at the new edge: xterm, the
    /// Linux console.
    Cuts,
}

/// Which of the two this terminal was last seen to do ([`Drawn::above`]).
static REFLOW: Mutex<Option<Reflow>> = Mutex::new(None);

/// The live region as it was last drawn: what the next refresh needs to
/// find its top again, whatever the window became in between.
///
/// The top is so many rows above the cursor, and the cursor is the one
/// thing whose place is known after the window changed size. How many
/// rows depends on the terminal. One that *cuts* its rows leaves them
/// where they were: as many as were drawn. One that *wraps* its lines
/// again moved the cursor with its character, and the rows above the
/// cursor became more rows, or fewer. Atelier does not guess which kind
/// the terminal is: it draws so that the two agree wherever they can, and
/// where they cannot, the terminal itself tells.
///
/// - With the cursor on the region's first row — a draft of one row, and
///   no output line in progress — nothing is above it, in either kind.
/// - The rows above the cursor's are drawn as wide as the window, each
///   running on into the next: to the terminal, all there is from the
///   region's first column to the cursor is *one line*. A terminal that
///   wraps again wraps that line as a whole, so where it put the cursor is
///   plain arithmetic ([`Drawn::wrapped`]) — and, unlike in one that cuts,
///   it is in another *column* than before. The terminal is asked where
///   its cursor is ([`term::cursor`]), and the column says which kind it
///   is.
/// - Where the column cannot tell (both kinds leave the cursor in the
///   same one), what the terminal was last seen to do is what it is taken
///   to do; and with nothing seen yet — or on a terminal that does not
///   answer — the top is taken to be at the nearer of the two places.
///   That never reaches above the region, into the scrollback; at worst
///   the rows of the old region above it stay there.
struct Drawn {
    /// How wide the window was.
    width: u16,
    /// What the terminal has as one line: the text from the region's
    /// first column to the end of the cursor's row, the rows above that
    /// one filled to the window's width.
    line: String,
    /// Where the cursor was left: the row of the region, and the column.
    cursor: (u16, u16),
}

impl Drawn {
    /// Where a terminal that wraps its lines again has the cursor now that
    /// the window is `width` columns wide: how many rows under the
    /// region's first, and the column. Where terminals differ — a cursor
    /// past the last column of a full row — it is the place that is the
    /// fewer rows down.
    fn wrapped(&self, width: u16) -> (u16, u16) {
        let width = usize::from(width.max(1));
        // The cursor's place in the line, in columns.
        let at = usize::from(self.cursor.0) * usize::from(self.width) + usize::from(self.cursor.1);
        let (mut row, mut col, mut done) = (0usize, 0usize, 0usize);
        let mut cells = self.line.chars().map(input::char_width).filter(|w| *w > 0);
        loop {
            // The next character's columns; past the line's end, a blank's.
            let next = cells.next();
            let cell = next.unwrap_or(1);
            let fits = col + cell <= width;
            if done >= at {
                let (row, col) = match (fits, next) {
                    (true, _) => (row, col),
                    // The character at the cursor went to the next row.
                    (false, Some(_)) => (row + 1, 0),
                    // Past the end of a full row is still that row.
                    (false, None) => (row, width - 1),
                };
                return (row as u16, col as u16);
            }
            // A character that does not fit goes to the next row whole.
            if !fits {
                (row, col) = (row + 1, 0);
            }
            col += cell;
            done += cell;
        }
    }

    /// How many rows above the cursor the region starts, now that the
    /// window is `width` columns wide. `seen` asks the terminal where its
    /// cursor is, and `known` is what it was last seen to do with a window
    /// that changes width.
    fn above(
        &self,
        width: u16,
        known: &mut Option<Reflow>,
        seen: impl FnOnce() -> Option<(u16, u16)>,
    ) -> u16 {
        let (cut, cut_col) = (self.cursor.0, self.cursor.1.min(width.max(1) - 1));
        if width == self.width {
            return cut;
        }
        let (wrapped, wrapped_col) = self.wrapped(width);
        if wrapped == cut {
            return cut;
        }
        if wrapped_col != cut_col {
            match seen() {
                Some((_, col)) if col == wrapped_col => *known = Some(Reflow::Wraps),
                Some((_, col)) if col == cut_col => *known = Some(Reflow::Cuts),
                // In neither place: a terminal that does something else.
                Some(_) => return wrapped.min(cut),
                None => {}
            }
        }
        match known {
            Some(Reflow::Wraps) => wrapped,
            Some(Reflow::Cuts) => cut,
            None => wrapped.min(cut),
        }
    }
}

impl Renderer {
    /// Take the live region down and print the lines committed since it
    /// was drawn, leaving the cursor at the start of the line below them:
    /// where the live region is drawn next, or where a command that was
    /// handed the keyboard goes on printing.
    fn leave_live(&mut self, out: &mut impl Write) -> io::Result<()> {
        // Walk to the top-left of the previously drawn live region and wipe
        // it (nothing above it is ever touched).
        let up = match self.drawn.take() {
            Some(drawn) => {
                let width = term::size().map_or(drawn.width, |(w, _)| w);
                let mut known = REFLOW.lock().unwrap_or_else(|p| p.into_inner());
                drawn.above(width, &mut known, || term::cursor(term::ANSWER_WAIT))
            }
            None => 0,
        };
        // Cleared from the second column of its first row, and then that
        // row: never from the first cell of the window, where the region
        // starts at times. A terminal may take that for a clearing of the
        // whole screen, and keep what was on it — GNU screen puts all of
        // it in its scrollback, a copy of the live region at every key.
        write!(
            out,
            "{}{}{}\r{}",
            term::move_up(up),
            term::move_to_column(1),
            term::CLEAR_DOWN,
            term::CLEAR_TO_END
        )?;

        // Flush committed lines — printed once here, then immutable scrollback.
        for line in std::mem::take(&mut self.scroll) {
            let style = if line.dim { term::DIM } else { "" };
            // (Output is written as is: a line feed alone would not go
            // back to the first column.)
            let text = match line.text.contains('\n') {
                true => line.text.replace('\n', "\r\n"),
                false => line.text,
            };
            write!(out, "{style}{text}{}\r\n", term::RESET)?;
        }
        out.flush()
    }
}

/// The most lines of an entered draft that its echo in the scrollback
/// shows, and how many of them are its last.
const ECHO_LINES: usize = 20;
const ECHO_TAIL: usize = 3;
/// The most of one line of it, and how much of that is the line's end.
const ECHO_COLS: usize = 2000;
const ECHO_END: usize = 80;

/// The scrollback lines for the echo `text` of what was entered — the
/// prompt, the draft, and whatever the echo says after it. The lines after
/// the first are indented under it; of a draft of more than [`ECHO_LINES`]
/// lines (a paste, usually) the middle is left out, and so is the middle
/// of a line of more than [`ECHO_COLS`] characters — each with a count of
/// what is not shown. The model gets all of it either way.
fn echoed(text: &str) -> Vec<String> {
    let cut = |line: &str| -> String {
        let count = match line.len() > ECHO_COLS {
            true => line.chars().count(),
            false => 0,
        };
        if count <= ECHO_COLS {
            return line.to_string();
        }
        let head: String = line.chars().take(ECHO_COLS - ECHO_END).collect();
        let end: String = line.chars().skip(count - ECHO_END).collect();
        format!("{head} … {} more characters … {end}", count - ECHO_COLS)
    };
    let mut lines: Vec<&str> = text.split('\n').collect();
    while lines.len() > 1 && lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let skipped = match lines.len() > ECHO_LINES {
        true => ECHO_LINES - ECHO_TAIL..lines.len() - ECHO_TAIL,
        false => 0..0,
    };
    let mut out = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        if n == skipped.start && !skipped.is_empty() {
            out.push(format!("  … {} more lines …", skipped.len()));
        }
        match n {
            _ if skipped.contains(&n) => {}
            0 => out.push(cut(line)),
            _ => out.push(format!("  {}", cut(line))),
        }
    }
    out
}

/// A synchronous [`Ui`] over the renderer, used on the main thread for slash
/// commands (`/help`, `/mcp`, …) whose output is printed in place. Model turns
/// go through [`ChanUi`] instead, so the styling here mirrors [`apply_event`].
struct TuiUi<'a> {
    r: &'a mut Renderer,
}

impl Ui for TuiUi<'_> {
    fn reasoning(&mut self, text: &str) {
        remote::event("reasoning", || events::text(text));
        self.r.emit(text, true);
        let _ = self.r.refresh();
    }
    fn content(&mut self, text: &str) {
        remote::event("text", || events::text(text));
        self.r.emit(text, false);
        let _ = self.r.refresh();
    }
    fn tool_start(&mut self, name: &str, arguments: &str) {
        remote::event("tool_start", || events::tool_start(name, arguments));
        let args = truncate_tail_head(arguments, 200);
        self.r.emit_block(&format!("⚙ {name} {args}"), true);
        let _ = self.r.refresh();
    }
    fn tool_end(&mut self, name: &str, result: &str, ok: bool) {
        remote::event("tool_end", || events::tool_end(name, result, ok));
        let mark = if ok { "✓" } else { "✗" };
        let preview: String = result.chars().take(200).collect();
        self.r.emit_block(&format!("{mark} {preview}"), true);
        let _ = self.r.refresh();
    }
    /// Outside a turn of the session's: a backend's own turn ended —
    /// claude is done reporting on work it had left running. The remotes
    /// are told where it ends (no `turn/ended` does that for them), so the
    /// line it stopped on is whole there too, and the next thing said
    /// does not go on from it.
    fn turn_end(&mut self) {
        remote::event("end", || serde_json::json!({}));
        self.r.commit_pending_if_any();
        // A blank line separates turns in the scrollback.
        self.r.push_line(String::new(), false);
        let _ = self.r.refresh();
    }
    fn info(&mut self, text: &str) {
        remote::event("info", || events::text(text));
        self.r.emit_block(text, false);
        let _ = self.r.refresh();
    }
    fn activity(&mut self, text: &str) {
        remote::event("activity", || events::text(text));
        self.r.emit_block(text, true);
        let _ = self.r.refresh();
    }
    /// Between turns there is no pump, so the keyboard is read here until
    /// the answer is in — from it, or from a remote (see [`host`]).
    fn ask_approval(&mut self, tool: &str, arguments: &str) -> agent::Approval {
        self.r.show_approval(tool, arguments);
        let _ = self.r.refresh();
        host::ask_approval(self, tool, arguments)
    }
    /// Reached when claude's background work asks between turns.
    fn ask_user(&mut self, question: &Question) -> Option<Answer> {
        host::ask_user(self, question)
    }
    fn notice(&mut self, text: &str) {
        remote::event("notice", || events::text(text));
        if self.r.front == Front::Repl {
            eprintln!("{text}");
        } else {
            self.r.emit_block(&format!("! {text}"), false);
        }
        let _ = self.r.refresh();
    }
    fn subconscious(&mut self, text: &str) {
        remote::event("review", || events::text(text));
        self.r.emit_block(&format!("💭 {text}"), true);
        let _ = self.r.refresh();
    }
}

/// Build the status strip: `model · cwd · branch · turn N`, then the
/// permission mode when it is not the default one.
fn build_status(session: &Session, turn: u32) -> String {
    let model = &session.config().model;
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "?".into());
    let mut s = format!(" {model} · {cwd}");
    if let Some(branch) = git_branch() {
        s.push_str(" · ");
        s.push_str(&branch);
    }
    s.push_str(&format!(" · turn {turn}"));
    let workers = session.active_workers();
    if workers != 0 {
        s.push_str(&format!(" · {workers} running in Azusa"));
    }
    let mode = session.mode();
    if mode != Mode::default() {
        s.push_str(&format!(" · {mode}"));
    }
    if let Some(u) = session.usage_summary() {
        s.push_str(" · ");
        s.push_str(&u);
    }
    s
}

/// Best-effort current git branch (`git branch --show-current`).
fn git_branch() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if branch.is_empty() {
        None
    } else {
        Some(branch)
    }
}

/// The spinner glyph for a given time since the turn started.
fn spinner_frame(elapsed: Duration) -> char {
    let idx = (elapsed.as_millis() / SPINNER_TICK.as_millis()) as usize % SPINNER.len();
    SPINNER[idx]
}

/// Truncate `s` to `width` columns — as a terminal counts them, two for a
/// wide character — keeping the tail (with a leading `…` when clipped). Used
/// for the live output fragment so the freshest text is visible.
fn truncate_tail(s: &str, width: usize) -> String {
    if input::text_width(s) <= width {
        return s.to_string();
    }
    // The end of it, in the columns the `…` leaves (all of them, where
    // there is no room for one).
    let room = if width <= 1 { width } else { width - 1 };
    let (mut start, mut taken) = (s.len(), 0);
    for (at, c) in s.char_indices().rev() {
        taken += input::char_width(c);
        if taken > room {
            break;
        }
        start = at;
    }
    let mark = if width <= 1 { "" } else { "…" };
    format!("{mark}{}", &s[start..])
}

/// Truncate `s` to at most `max` chars, keeping the head (with a trailing `…`).
fn truncate_tail_head(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{head}…")
}

/// Clip `s` to `width` columns, right-padding with spaces to exactly fill it.
fn pad_to(s: &str, width: usize) -> String {
    let mut out = input::clip(s, width).to_string();
    let len = input::text_width(&out);
    if len < width {
        out.push_str(&" ".repeat(width - len));
    }
    out
}

/// Enables raw mode and restores the terminal on drop — on the normal path, on a
/// `?` early return, and while unwinding from a panic.
struct RawGuard {
    _raw: term::RawMode,
}

impl RawGuard {
    fn enable() -> Result<Self> {
        Ok(RawGuard {
            _raw: term::RawMode::enable()?,
        })
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        // Still raw here (the modes come back when `_raw` drops, after
        // this).
        give_back(&mut io::stdout());
    }
}

/// Leave the terminal to the shell, while it is still raw: the shell
/// prompt on a fresh line below the cursor's row, with nothing under it of
/// what was drawn there — the rest of a draft of several rows, or what was
/// listed under it. On the way out, however the interface leaves: its
/// guard dropped, or the process made to exit where it is.
fn give_back(out: &mut impl Write) {
    let _ = write!(
        out,
        "{}{}\r\n{}",
        term::RESET,
        term::SHOW_CURSOR,
        term::CLEAR_DOWN
    );
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pad_to_fills_and_clips() {
        assert_eq!(pad_to("ab", 5), "ab   ");
        assert_eq!(pad_to("abcdef", 3), "abc");
        assert_eq!(pad_to("", 2), "  ");
        assert_eq!(pad_to("x", 0), "");
    }

    #[test]
    fn truncate_tail_keeps_end() {
        assert_eq!(truncate_tail("abc", 10), "abc");
        assert_eq!(truncate_tail("abcdef", 4), "…def");
        // Degenerate widths must not panic.
        assert_eq!(truncate_tail("abc", 1), "c");
        assert_eq!(truncate_tail("abc", 0), "");
    }

    #[test]
    fn truncate_head_keeps_start() {
        assert_eq!(truncate_tail_head("abc", 10), "abc");
        assert_eq!(truncate_tail_head("abcdef", 4), "abc…");
    }

    #[test]
    fn emit_commits_lines_and_keeps_partial() {
        let mut r = Renderer::new();
        r.emit("hello\nwor", false);
        // "hello" committed; "wor" still pending.
        assert_eq!(r.scroll.len(), 1);
        assert_eq!(r.scroll[0].text, "hello");
        assert_eq!(r.pending, "wor");
        r.emit("ld\n", false);
        assert_eq!(r.scroll.len(), 2);
        assert_eq!(r.scroll[1].text, "world");
        assert!(r.pending.is_empty());
    }

    #[test]
    fn emit_preserves_blank_lines() {
        let mut r = Renderer::new();
        r.emit("a\n\nb\n", false);
        let texts: Vec<&str> = r.scroll.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["a", "", "b"]);
    }

    #[test]
    fn style_switch_commits_pending_fragment() {
        let mut r = Renderer::new();
        r.emit("thinking", true); // reasoning, no newline -> pending
        assert!(r.scroll.is_empty());
        r.emit("answer", false); // switching to content commits the fragment
        assert_eq!(r.scroll.len(), 1);
        assert_eq!(r.scroll[0].text, "thinking");
        assert!(r.scroll[0].dim);
        assert_eq!(r.pending, "answer");
        assert!(!r.pending_dim);
    }

    fn typed_line(text: &str) -> Queued {
        Queued {
            text: text.to_string(),
            steered: None,
        }
    }

    #[test]
    fn take_leading_prompts_stops_at_commands() {
        let mut q: VecDeque<Queued> = ["a", "b", "/help", "c"]
            .iter()
            .map(|s| typed_line(s))
            .collect();
        assert_eq!(take_leading_prompts(&mut q), vec!["a", "b"]);
        // The command and everything behind it wait for the turn to end.
        assert_eq!(q, [typed_line("/help"), typed_line("c")]);
        assert!(take_leading_prompts(&mut q).is_empty());
        assert_eq!(q.len(), 2);
    }

    /// What a remote steered into the turn is a message for the model,
    /// whatever it looks like: the turn takes `/quit` as text, where the
    /// same line typed here is a command that waits for the turn's end.
    #[test]
    fn a_steered_message_is_text_even_when_it_looks_like_a_command() {
        let mut r = Renderer::new();
        r.enqueue_from("/quit".into(), 2);
        r.enqueue_from("  /stop".into(), 2);
        r.enqueue("then this".into());
        r.enqueue("/mode plan".into());
        r.enqueue_from("/new".into(), 3);
        assert_eq!(
            take_leading_prompts(&mut lock(&r.queue)),
            vec!["/quit", "  /stop", "then this"]
        );
        // Behind a command typed here, it waits with it — and is still
        // the remote's message when its turn comes.
        assert_eq!(r.queued_len(), 2);
        assert_eq!(r.pop_next(), Some(typed_line("/mode plan")));
        let left = r.pop_next().unwrap();
        assert_eq!((left.text.as_str(), left.steered), ("/new", Some(3)));
        assert!(!left.command());
        assert!(typed_line(" /new").command() && !typed_line("new /x").command());
    }

    #[test]
    fn enqueue_echoes_and_status_counts() {
        let mut r = Renderer::new();
        r.status = " m · d".into();
        assert_eq!(r.status_line(), " m · d");
        r.enqueue("later".into());
        assert_eq!(r.scroll.len(), 1);
        assert!(r.scroll[0].dim);
        assert!(r.scroll[0].text.ends_with("(queued)"));
        r.working = Some(Instant::now());
        let line = r.status_line();
        assert!(line.contains("working"), "{line}");
        assert!(line.contains("1 queued"), "{line}");
        assert!(line.ends_with(" m · d"), "{line}");
        // The server's progress stands in for "working" until the answer.
        apply_event(&mut r, UiEvent::Progress("loading qwen".into()));
        assert!(
            r.status_line().contains(" loading qwen 0s"),
            "{}",
            r.status_line()
        );
        apply_event(&mut r, UiEvent::Content("Hi".into()));
        assert!(r.status_line().contains("working"), "{}", r.status_line());
        assert_eq!(r.pop_queued().as_deref(), Some("later"));
        assert_eq!(r.pop_queued(), None);
        assert_eq!(r.clear_queue(), 0);
    }

    fn typed(r: &mut Renderer, text: &str) -> Option<Answer> {
        for c in text.chars() {
            assert_eq!(question_key(r, Key::Char(c)), None);
        }
        question_key(r, Key::Enter)
    }

    fn sample_question(allow_other: bool) -> Question {
        Question::from_args(&serde_json::json!({
            "question": "Which database?",
            "options": [
                {"label": "Postgres", "description": "needs a server"},
                {"label": "SQLite"},
                {"label": "Plain files"},
            ],
            "allow_other": allow_other,
        }))
        .unwrap()
    }

    fn texts(r: &Renderer) -> Vec<&str> {
        r.scroll.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn a_question_is_printed_and_answered_on_the_input_line() {
        let mut r = Renderer::new();
        r.working = Some(Instant::now());
        r.emit("partial", false);
        apply_event(&mut r, UiEvent::AskUser(sample_question(true)));
        // Ordinary scrollback lines, after whatever was mid-line.
        assert_eq!(
            texts(&r),
            vec![
                "partial",
                "? Which database?",
                "  1. Postgres — needs a server",
                "  2. SQLite",
                "  3. Plain files",
                "  (answer with a number, or type your own answer)",
            ]
        );
        let status = r.status_line();
        assert!(status.contains("? waiting for your answer"), "{status}");
        assert!(!status.contains("working"), "{status}");

        // The submitted line answers the question: echoed, not queued.
        r.scroll.clear();
        assert_eq!(
            typed(&mut r, "2"),
            Some(Answer::Labels(vec!["SQLite".into()]))
        );
        assert_eq!(texts(&r), vec!["› 2"]);
        assert_eq!(r.queued_len(), 0);
        assert!(r.question.is_none());
        assert!(r.editor.is_empty());
        assert!(r.status_line().contains("working"));
    }

    #[test]
    fn an_answer_that_cannot_be_understood_reprints_the_hint_and_waits() {
        let mut r = Renderer::new();
        r.ask(sample_question(false));
        r.scroll.clear();
        assert_eq!(typed(&mut r, "9"), None);
        assert_eq!(
            texts(&r),
            vec![
                "› 9",
                "  \"9\" is not one of the 3 options",
                "  (answer with a number)",
            ]
        );
        assert!(r.question.is_some());
        assert!(r.status_line().contains("waiting for your answer"));
        // An empty line is no answer either.
        assert_eq!(typed(&mut r, ""), None);
        assert!(r.question.is_some());
        // Then a good one goes through.
        assert_eq!(
            typed(&mut r, "plain"),
            Some(Answer::Labels(vec!["Plain files".into()]))
        );
        assert!(r.question.is_none());
    }

    #[test]
    fn a_typed_answer_of_the_users_own_is_passed_on_where_allowed() {
        let mut r = Renderer::new();
        r.ask(sample_question(true));
        assert_eq!(typed(&mut r, "MySQL"), Some(Answer::Text("MySQL".into())));
    }

    #[test]
    fn ctrl_c_clears_the_line_then_dismisses_the_question() {
        let mut r = Renderer::new();
        r.ask(sample_question(true));
        assert_eq!(question_key(&mut r, Key::Char('2')), None);
        // First press: only the typed text goes.
        assert_eq!(question_key(&mut r, Key::Ctrl('c')), None);
        assert!(r.editor.is_empty());
        assert!(r.question.is_some());
        // Second: the question; the turn itself is not stopped.
        assert_eq!(question_key(&mut r, Key::Ctrl('c')), Some(Answer::Declined));
        assert!(r.question.is_none());
        assert!(!r.stop.load(Ordering::Relaxed));
        assert_eq!(r.scroll.last().unwrap().text, "! question dismissed");
        // Ctrl-D doesn't exit or answer while a question waits.
        r.ask(sample_question(true));
        assert_eq!(question_key(&mut r, Key::Ctrl('d')), None);
        assert!(r.question.is_some());
    }

    #[test]
    fn spinner_cycles() {
        assert_eq!(spinner_frame(Duration::ZERO), SPINNER[0]);
        assert_eq!(spinner_frame(SPINNER_TICK), SPINNER[1]);
        let full = SPINNER_TICK * SPINNER.len() as u32;
        assert_eq!(spinner_frame(full), SPINNER[0]);
    }

    #[test]
    fn emit_block_commits_fully() {
        let mut r = Renderer::new();
        r.emit_block("⚙ read {}", true);
        assert_eq!(r.scroll.len(), 1);
        assert!(r.pending.is_empty());
    }
}
