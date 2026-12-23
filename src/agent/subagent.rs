//! Subagents: running `task` calls.
//!
//! A subagent is a second [`Session`] — a fresh conversation on the same
//! loop — built from its parent for one prompt and dropped when it has
//! answered. What it gets, and from where:
//!
//! - **its own**: history (it sees nothing of the parent's conversation),
//!   [`FileState`](crate::tools::FileState), step count, and a system prompt
//!   that is the agent's (see [`crate::agents`]) instead of atelier's;
//! - **a subset of the parent's tools**: the same tool objects, filtered to
//!   what the agent's definition allows — never `task`, so the depth is one;
//! - **copies** of the parent's configuration (endpoint, model unless the
//!   agent names one, a ChatGPT sign-in) and project root — or, isolated,
//!   a root of its own (see "In a worktree" below);
//! - **standing context only**: the project's instruction files, not the
//!   per-turn snapshot (git status, diagnostics) the parent's prompt carries;
//! - **nothing persisted**: it is never saved as the project's session, and
//!   the reviewer does not watch it.
//!
//! # Approvals stay with the parent
//!
//! A child must not be able to do what its parent could not. Rather than
//! give it a copy of the permission rules (which "always" answers would then
//! update in the copy), a child decides nothing: every call it wants to make
//! is sent to the parent's thread ([`Link::approve`]), which applies the
//! parent's rules and settings and, when they say to ask, prompts the user
//! through the one real [`Ui`] — after a line naming the agent that asks.
//!
//! An agent may bring rules of its own (the `allow`, `ask` and `deny` of
//! its file): they are added to the parent's for that child's calls, by the
//! parent, which also says whether the file is one whose `allow` counts.
//! See the `rules` module.
//!
//! # Threads
//!
//! The `task` calls that follow one another in a model step run at the same
//! time, each child on its own scoped thread. The parent's thread — the only
//! one that touches the `Ui` — waits on a channel for what the children have
//! to say ([`Event`]): activity to print, a call to approve, a result. That
//! serializes the prompts of concurrent children without a lock, and keeps
//! their output to whole lines. Stopping the turn (Ctrl-C) is passed down
//! through a flag the children poll as their own `interrupted`.
//!
//! # What is shown
//!
//! One line when a child starts (`⤷ explore: <description>`), its tool calls
//! as dim one-liners while it runs, one line when it ends. Never its text or
//! reasoning: its answer is the tool result, for the parent model to relay.
//!
//! # In the background
//!
//! A `task` call with `background: true` does not wait: the child gets a
//! thread that outlives the turn, an id, and a place in the session's
//! [`Roster`]; the call's result is the id. Everything a child's thread
//! holds is its own — a [`Session`] built from clones, a [`Link`] — so the
//! only thing that changes is who is at the other end of the link: not the
//! parent's thread waiting on a channel, but the roster, with the permission
//! rules deciding its calls where a foreground child's are put to the user.
//! See the `background` module for that and for how its report comes back.
//!
//! # In a worktree
//!
//! An agent defined with `isolation: worktree`, or a call that asks for
//! it, runs with its project root set to a fresh git worktree of the
//! repository instead of the parent's directory — in the foreground or in
//! the background alike. Nothing else about the child changes: its root is
//! what confines its file tools and where its `bash` runs, so a different
//! root is the whole of the isolation. When it ends, the worktree is
//! removed if untouched, and otherwise described at the end of the child's
//! report for the parent to take the changes from. See the `worktree`
//! module.
//!
//! # As a process
//!
//! An agent defined with `process: true`, or a call that asks for it, runs
//! in an atelier process of its own, which joins the coordinator as an
//! instance. The child's thread is still started here and still holds the
//! [`Link`]; it waits on the process where it would have run the
//! conversation, and passes on what the process says. See the `process`
//! module.
//!
//! # Hooks
//!
//! The `task` call fires no `pre_tool` or `post_tool`: what a hook has to
//! say about a subagent it says on the two events of its own, which are the
//! parent's to fire — its hooks, whatever the child's kind.
//! `subagent_start` is fired on the parent's thread once the call is
//! approved and well-formed and before anything is made for the child: a
//! hook can refuse the start, or add context to the task. `subagent_stop`
//! is fired when the child has ended and its worktree is settled, by the
//! thread that ran it (so a background agent's end is told when it
//! happens, not when the session next looks), with a copy of that event's
//! hooks the job took along ([`Watch`]); what the hooks say is appended to
//! the report. A child in a process of its own is watched from here like
//! any other: its process fires neither. A child that was announced and
//! then cannot be started (no worktree, no thread) gets its stop all the
//! same, as a failure: every start has one.

mod background;
pub(super) mod process;
mod rules;
mod worktree;

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::{Approval, Session, Ui, approvals, jobs};
use crate::agents::{self, Agent, Isolation, TASK_TOOL};
use crate::context;
use crate::hooks::{self, Hooks};
use crate::permissions::screen::Screen;
use crate::permissions::{DENIED, reviewer};
use crate::provider::ToolCall;
use crate::tools::change::FileChange;
use crate::tools::task::TaskCall;
use crate::trust::Trust;

pub(super) use background::{AgentInfo, Background, NOTICE_OPEN, Reviewed, Roster};
use background::{Rules, Seat};
pub(super) use process::Handed;
use process::{Process, Remote};
use rules::{Own, Place};
use worktree::Worktree;

/// Added to every agent's system prompt: what being a subagent means.
const SUBAGENT_NOTE: &str = "\
You are running as a subagent of atelier, an AI coding assistant, inside the \
project directory. Another agent gave you the task below and sees nothing of \
your work except your final message — so when you are done, stop calling \
tools and answer with a complete, self-contained report.";

/// How often the parent looks for a stop request while children run.
const POLL: Duration = Duration::from_millis(100);

/// Longest tool-call summary shown for a child's activity.
const MAX_ACTIVITY_CHARS: usize = 100;

/// What makes a [`Session`] a subagent's.
pub(super) struct Child {
    /// The system prompt, in place of atelier's own.
    pub(super) system: String,
    pub(super) link: Link,
}

/// A child's line to the session that started it.
#[derive(Clone)]
pub(super) struct Link {
    /// Set when the child is to stop: the user stopped the parent's turn,
    /// or — in the background — this agent.
    stop: Arc<AtomicBool>,
    to: Parent,
    /// What the calls the parent let through are to leave out, each until
    /// the child runs it (see [`Link::screen`]).
    screens: Screens,
}

/// The screens of a child's approved searches that it has not run yet: the
/// tool, its arguments as JSON, and what the parent said the call leaves
/// out.
type Screens = Arc<Mutex<Vec<(String, String, Arc<Screen>)>>>;

/// How many screens a link keeps for calls that were approved and then
/// never run. A call is run as soon as it is approved, so more than a
/// batch's worth of them is not waited for.
const MAX_SCREENS: usize = 64;

/// The arguments of a call as a key: the same for the text the model sent
/// and for what it parses to.
fn call_key(arguments: &str) -> String {
    match serde_json::from_str::<Value>(arguments) {
        Ok(args) => args.to_string(),
        Err(_) => Value::Null.to_string(),
    }
}

/// Who is at the other end of a [`Link`].
#[derive(Clone)]
enum Parent {
    /// The parent's thread, waiting in [`Session::run_tasks`] for what this
    /// child has to say.
    Waiting {
        /// Which of the calls running together this child is.
        index: usize,
        events: Sender<Event>,
    },
    /// Nobody is waiting: the child runs in the background. What it does
    /// and how it ends go to its seat in the roster; its calls are decided
    /// by the rules alone.
    Detached { seat: Arc<Seat>, rules: Arc<Rules> },
    /// The parent is another process: this child is an instance of its own,
    /// and what it says travels through the coordinator (see `process`).
    Remote(Arc<Remote>),
}

impl Link {
    /// The line of a child that stops when `stop` is set, to whoever is at
    /// the other end.
    fn new(stop: Arc<AtomicBool>, to: Parent) -> Self {
        Self {
            stop,
            to,
            screens: Screens::default(),
        }
    }

    /// Whether this child may make a call. In the foreground the parent
    /// decides — by its rules, asking its user; in the background the rules
    /// decide alone (see `background`). `Err` is the tool result for a
    /// refused call.
    ///
    /// A search is not refused for the paths below its start that a rule
    /// names: the parent's yes says what it is to leave out, which is kept
    /// here until the child runs the call ([`screen`](Self::screen)).
    pub(super) fn approve(&self, tool: &str, arguments: &str) -> Result<(), String> {
        let screen = self.decide(tool, arguments)?;
        let key = call_key(arguments);
        let mut screens = self.screens.lock().unwrap_or_else(|e| e.into_inner());
        // The answer for this call is this one, whatever was said before.
        screens.retain(|(of, args, _)| !(of == tool && *args == key));
        if let Some(screen) = screen {
            if screens.len() >= MAX_SCREENS {
                screens.remove(0);
            }
            screens.push((tool.to_string(), key, screen));
        }
        Ok(())
    }

    /// What the call of `tool` with `args` that the parent just let
    /// through is to leave out: the paths its rules keep from a search
    /// (see `rules`). The parent's rules, as it read them when it decided
    /// — never the copy this child holds.
    pub(super) fn screen(&self, tool: &str, args: &Value) -> Option<Arc<Screen>> {
        let key = args.to_string();
        let mut screens = self.screens.lock().unwrap_or_else(|e| e.into_inner());
        let at = (screens.iter()).position(|(of, args, _)| of == tool && *args == key)?;
        Some(screens.remove(at).2)
    }

    /// The parent's decision about a call, and with a yes what the call is
    /// to leave out — for whoever runs it: this child, or, where this is
    /// the parent's end of a child in a process of its own, that process.
    fn decide(&self, tool: &str, arguments: &str) -> Result<Option<Arc<Screen>>, String> {
        let (index, events) = match &self.to {
            Parent::Waiting { index, events } => (*index, events),
            Parent::Detached { rules, seat } => {
                return rules.decide(tool, arguments, &mut |shown| seat.shown(shown));
            }
            Parent::Remote(remote) => return remote.approve(tool, arguments, &self.stop),
        };
        let (reply, verdict) = mpsc::channel();
        let asked = events.send(Event::Approve {
            index,
            tool: tool.to_string(),
            arguments: arguments.to_string(),
            reply,
        });
        // A parent that is gone cannot approve anything.
        match (asked, verdict.recv()) {
            (Ok(()), Ok(verdict)) => verdict,
            _ => Err(DENIED.to_string()),
        }
    }

    /// Have `hook` run the moment this child is told to stop, where that
    /// moment is somebody's act (`/agents stop`, the session ending: a
    /// background agent's seat). Elsewhere the flag is all there is, and
    /// whoever needs it looks at it.
    pub(super) fn on_stop(&self, hook: impl FnOnce() + Send + 'static) {
        if let Parent::Detached { seat, .. } = &self.to {
            seat.on_stop(Box::new(hook));
        }
    }

    /// A line of the child's progress.
    fn activity(&self, text: String) {
        match &self.to {
            Parent::Waiting { index, events } => {
                let _ = events.send(Event::Activity {
                    index: *index,
                    text,
                });
            }
            Parent::Detached { seat, .. } => seat.activity(text),
            Parent::Remote(remote) => remote.activity(text),
        }
    }

    /// A file the child's tool call wrote. A background agent's go
    /// unreported: nobody is listening when they happen.
    fn file_change(&self, tool: &str, change: &FileChange) {
        match &self.to {
            Parent::Waiting { events, .. } => {
                let _ = events.send(Event::Change {
                    tool: tool.to_string(),
                    change: change.clone(),
                });
            }
            Parent::Detached { .. } => {}
            Parent::Remote(remote) => remote.file_change(tool, change),
        }
    }

    /// The child is finished. Always the last thing it says.
    fn done(&self, outcome: Outcome) {
        match &self.to {
            Parent::Waiting { index, events } => {
                let _ = events.send(Event::Done {
                    index: *index,
                    outcome,
                });
            }
            Parent::Detached { seat, .. } => seat.finish(outcome),
            Parent::Remote(remote) => remote.done(outcome),
        }
    }

    /// Whether the child was told to stop and runs in the background —
    /// where that is an end of its own, with a report saying so. (A
    /// foreground child stopped with its parent's turn just ends: the turn
    /// it would report to is over.)
    fn stopped_in_background(&self) -> bool {
        let background = match &self.to {
            Parent::Waiting { .. } => false,
            Parent::Detached { .. } => true,
            Parent::Remote(remote) => remote.background(),
        };
        background && self.stop.load(Ordering::Relaxed)
    }
}

/// What a child tells its parent's thread.
enum Event {
    /// A line of progress to show.
    Activity { index: usize, text: String },
    /// A file one of its tool calls wrote.
    Change { tool: String, change: FileChange },
    /// A call the child wants to make; the answer goes back through `reply`.
    Approve {
        index: usize,
        tool: String,
        arguments: String,
        reply: Sender<Result<Option<Arc<Screen>>, String>>,
    },
    /// The child is finished. Always the last event it sends.
    Done { index: usize, outcome: Outcome },
}

/// How a child ended.
struct Outcome {
    status: Status,
    /// Model requests it made.
    steps: u32,
    /// Its report: the tool result for the parent model, or — from the
    /// background — the body of its notice.
    text: String,
    /// The line shown to the user.
    line: String,
    /// Output tokens the child generated, for the session's count.
    tokens_out: u64,
}

impl Outcome {
    /// The end of a child whose thread died without a word: what is left to
    /// say when even [`Job::run_as`] did not get to say how it ended.
    fn crashed(label: &str) -> Self {
        Self {
            status: Status::Failed,
            steps: 0,
            text: CRASHED.to_string(),
            line: format!("⤶ {label}: crashed"),
            tokens_out: 0,
        }
    }
}

/// What opens the report of a child that panicked.
const CRASHED: &str = "error: the subagent crashed";

/// The ways a child ends.
#[derive(Clone, Copy, PartialEq)]
enum Status {
    /// It answered.
    Done,
    /// It used up its steps, and its answer is the wrap-up it was asked for.
    WrappedUp,
    /// Its conversation failed (the endpoint errored), or its thread died.
    Failed,
    /// It was stopped, in the background, before it answered.
    Stopped,
}

impl Status {
    /// As a background agent's notice states it.
    fn word(self) -> &'static str {
        match self {
            Status::Done => "done",
            Status::WrappedUp => "wrapped-up",
            Status::Failed => "failed",
            Status::Stopped => "stopped",
        }
    }
}

/// Where one call of a batch stands.
enum Slot {
    /// Has its result already, and its `tool_end` was shown: never started
    /// (refused by a rule or the user, malformed, over a limit), or started
    /// in the background, where the result is the agent's id. Holds the
    /// result.
    Settled(String),
    Running,
    /// The child's tool result, and whether it succeeded.
    Done(String, bool),
}

/// One child ready to run.
struct Job {
    /// How it is named on screen: the agent's name — numbered when several
    /// run together, followed by its id in the background.
    label: String,
    agent: Agent,
    prompt: String,
    session: Session,
    link: Link,
    /// Where it works, when isolated: settled when it ends.
    worktree: Option<Worktree>,
    /// Set when it is to run in a process of its own (see `process`).
    process: Option<Process>,
    /// Set when `subagent_stop` hooks wait for its end.
    watch: Option<Watch>,
}

/// What a job takes along to fire `subagent_stop` when its child ends: the
/// hooks of that event, and the child as its `task` call described it.
#[derive(Clone)]
struct Watch {
    hooks: Hooks,
    /// Where the project stands when the child ends, which may not be where
    /// it stood when it started: whether the project's hooks run.
    trust: Trust,
    description: String,
    /// The task as the model wrote it, without what `subagent_start` hooks
    /// added.
    prompt: String,
    /// A background agent's id.
    id: Option<String>,
    background: bool,
    worktree: bool,
    process: bool,
}

impl Watch {
    /// Fire `subagent_stop` for the child of `agent` that ended with
    /// `outcome`, leaving `worktree` behind if it left one. What the hooks
    /// have to say about it, for its report.
    fn stopped(
        self,
        agent: &str,
        outcome: &Outcome,
        worktree: Option<&Path>,
        link: &Link,
    ) -> Option<String> {
        let end = hooks::SubagentEnd {
            status: outcome.status.word(),
            steps: outcome.steps,
            report: &outcome.text,
            worktree,
        };
        // Like the notices of the child's own hooks: a line of its activity.
        let mut notify = |notice: &str| link.activity(clip(&format!("! {notice}")));
        self.fire(agent, &end, &mut notify)
    }

    /// The child of `agent` was announced to the `subagent_start` hooks and
    /// then could not be started — no worktree to be had, no thread —
    /// which `error`, the call's result, says. Every start the hooks let
    /// through has its stop: this one failed before its first step. What
    /// the hooks say is added to `error` like to any report.
    fn never_started(self, agent: &str, error: &mut String, ui: &mut dyn Ui) {
        let end = hooks::SubagentEnd {
            status: Status::Failed.word(),
            steps: 0,
            report: error,
            worktree: None,
        };
        if let Some(said) = self.fire(agent, &end, &mut |notice| ui.notice(notice)) {
            error.push_str("\n\n");
            error.push_str(&hooks::context_block(&said));
        }
    }

    fn fire(
        mut self,
        agent: &str,
        end: &hooks::SubagentEnd,
        notify: &mut dyn FnMut(&str),
    ) -> Option<String> {
        self.hooks.set_trust(self.trust.hooks_state());
        let subagent = hooks::Subagent {
            agent,
            description: &self.description,
            prompt: &self.prompt,
            background: self.background,
            id: self.id.as_deref(),
            worktree: self.worktree,
            process: self.process,
        };
        self.hooks.subagent_stop(&subagent, end, notify)
    }
}

impl Job {
    /// Run the child to its answer and report it. On the child's thread.
    fn run(self) {
        self.run_as(Self::work)
    }

    /// [`run`](Self::run), with `work` for what the child does. Whatever
    /// happens in there, the child ends like any other: a panic is caught
    /// here and is a failure — with what it left in its worktree, its
    /// `subagent_stop` and a report for whoever started it — and not a
    /// thread that is gone without a word.
    fn run_as(mut self, work: impl FnOnce(&mut Self) -> Outcome) {
        let mut outcome = match catch_unwind(AssertUnwindSafe(|| work(&mut self))) {
            Ok(outcome) => outcome,
            Err(panic) => self.crashed(panic.as_ref()),
        };
        // However it ended: what it left in a worktree of its own is part
        // of what it reports.
        let mut left = None;
        if let Some(worktree) = self.worktree.take() {
            let dir = worktree.dir().to_path_buf();
            let settled = worktree.settle();
            outcome.text.push_str(&settled.report);
            outcome.line.push_str(&settled.note);
            // No note, no worktree: it was removed.
            left = (!settled.note.is_empty()).then_some(dir);
        }
        // Hooks: `subagent_stop` may append to what the parent is given.
        if let Some(watch) = self.watch.take()
            && let Some(said) =
                watch.stopped(&self.agent.name, &outcome, left.as_deref(), &self.link)
        {
            outcome.text.push_str("\n\n");
            outcome.text.push_str(&hooks::context_block(&said));
        }
        self.link.done(outcome);
    }

    /// What the child does: its conversation, in a process of its own when
    /// it is to have one and here otherwise.
    fn work(&mut self) -> Outcome {
        let remote = match self.process.take() {
            None => None,
            Some(process) => match process.run(self) {
                Ok(outcome) => Some(outcome),
                // No process ran it, and nothing was done: here, then.
                Err(why) => {
                    self.link.activity(clip(&format!(
                        "! not in a process of its own, but in this one: {why}"
                    )));
                    None
                }
            },
        };
        match remote {
            Some(outcome) => outcome,
            None => self.converse(),
        }
    }

    /// The end of a child whose work panicked — `panic` is what it panicked
    /// with: a failure that says so, and how far the child had come. Its
    /// session is not used again.
    fn crashed(&self, panic: &(dyn Any + Send)) -> Outcome {
        let said = panic
            .downcast_ref::<&str>()
            .map(|said| said.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned());
        let said = match said.as_deref().map(str::trim) {
            None | Some("") => String::new(),
            Some(said) => format!(": {said}"),
        };
        let count = self.session.steps();
        let steps = match count {
            1 => "1 step".to_string(),
            n => format!("{n} steps"),
        };
        let (_, tokens_out) = self.session.usage();
        let label = &self.label;
        Outcome {
            status: Status::Failed,
            steps: count,
            text: format!(
                "{CRASHED}{said}\n\n(A fault in atelier, not in the task. The agent stopped \
                 where it was and left no report; whatever it had changed by then stays \
                 changed.)\n\n[{label}: {steps}]"
            ),
            line: clip(&format!("⤶ {label}: crashed after {steps}{said}")),
            tokens_out,
        }
    }

    /// The child's conversation, from its prompt to how it ended.
    fn converse(&mut self) -> Outcome {
        let mut ui = ChildUi {
            link: self.link.clone(),
        };
        let result = self.session.send(&self.prompt, &mut ui);
        let count = self.session.steps();
        let steps = match count {
            1 => "1 step".to_string(),
            n => format!("{n} steps"),
        };
        let (_, tokens_out) = self.session.usage();
        // One request past the cap is the wrap-up (see `Session::run_turn`).
        let capped = count > self.agent.max_steps;
        let label = &self.label;
        let mut footer = format!("[{label}: {steps}");
        if tokens_out > 0 {
            footer.push_str(&format!(" · {tokens_out} output tokens"));
        }
        if capped {
            footer.push_str(&format!(
                " · stopped at its cap of {} steps; this is its wrap-up report",
                self.agent.max_steps
            ));
        }
        footer.push(']');
        let last = self.session.last_answer();
        match result {
            // Told to stop, it ended without the report it was asked for.
            Ok(()) if self.link.stopped_in_background() => {
                let said = match last.trim() {
                    "" => "It had said nothing yet.".to_string(),
                    text => format!("The last thing it said:\n\n{text}"),
                };
                Outcome {
                    status: Status::Stopped,
                    steps: count,
                    text: format!(
                        "(The agent was stopped before it finished; this is not a report.) \
                         {said}\n\n{footer}"
                    ),
                    line: format!("⤶ {label}: stopped ({steps})"),
                    tokens_out,
                }
            }
            Ok(()) => {
                let answer = match last.trim() {
                    "" => "(the subagent ended without a final message)",
                    text => text,
                };
                Outcome {
                    status: if capped {
                        Status::WrappedUp
                    } else {
                        Status::Done
                    },
                    steps: count,
                    text: format!("{answer}\n\n{footer}"),
                    line: if capped {
                        format!("⤶ {label}: done ({steps} — wrapped up at its step cap)")
                    } else {
                        format!("⤶ {label}: done ({steps})")
                    },
                    tokens_out,
                }
            }
            Err(e) => Outcome {
                status: Status::Failed,
                steps: count,
                text: format!("error: the subagent failed: {e:#}\n\n{footer}"),
                line: format!("⤶ {label}: failed after {steps} — {e:#}"),
                tokens_out,
            },
        }
    }
}

impl Session {
    /// Whether `call` is a `task` call this session runs. A subagent's
    /// session has no `task` tool, so a child asking for one anyway gets
    /// "unknown tool" like any other name — it cannot start a grandchild.
    pub(super) fn runs_task(&self, call: &ToolCall) -> bool {
        call.name == TASK_TOOL && self.tools.get(TASK_TOOL).is_some()
    }

    /// Run the `task` calls that open `calls` — all of them up to the first
    /// call of another tool — at the same time, and return their tool
    /// results in call order.
    pub(super) fn run_tasks(&mut self, calls: &[ToolCall], ui: &mut dyn Ui) -> VecDeque<String> {
        let batch = calls.iter().take_while(|c| self.runs_task(c)).count();
        let found = self.agents();
        let (events, inbox) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));

        // In call order: approve each (a permission rule may refuse `task`
        // or ask first) and build its child. A refused or malformed call
        // gets its result here and never starts.
        let mut slots: Vec<Slot> = Vec::with_capacity(batch);
        // The rules each child brings along, by its call's place, and the
        // worktree it works in.
        let mut owns: Vec<Option<Own>> = (0..batch).map(|_| None).collect();
        let mut worktrees: Vec<Option<PathBuf>> = vec![None; batch];
        let mut jobs = Vec::new();
        for (index, call) in calls[..batch].iter().enumerate() {
            let checked = self
                .runner()
                .approve(&call.name, &call.arguments, ui)
                .and_then(|()| TaskCall::parse(&call.arguments, &found));
            match checked {
                // Started and left: the call's result is the agent's id.
                Ok(task) if task.background => {
                    ui.tool_start(&call.name, &call.arguments);
                    let started = self.start_background(task, ui);
                    let ok = started.is_ok();
                    let text = started.unwrap_or_else(|refusal| refusal);
                    ui.tool_end(&call.name, &text, ok);
                    slots.push(Slot::Settled(text));
                }
                Ok(mut task) => {
                    ui.tool_start(&call.name, &call.arguments);
                    let watch = match self.announce_start(&mut task, None, ui) {
                        Ok(watch) => watch,
                        // A hook said no: the call fails, and nothing was
                        // made for it.
                        Err(msg) => {
                            ui.tool_end(&call.name, &msg, false);
                            slots.push(Slot::Settled(msg));
                            continue;
                        }
                    };
                    let id = || self.background.roster().next_id(self.ids_taken());
                    let worktree = match self.isolate(task.isolation, id) {
                        Ok(worktree) => worktree,
                        // Asked for and not to be had: the call fails.
                        Err(mut msg) => {
                            if let Some(watch) = watch {
                                watch.never_started(&task.agent.name, &mut msg, ui);
                            }
                            ui.tool_end(&call.name, &msg, false);
                            slots.push(Slot::Settled(msg));
                            continue;
                        }
                    };
                    let to = Parent::Waiting {
                        index,
                        events: events.clone(),
                    };
                    let link = Link::new(Arc::clone(&stop), to);
                    let root = worktree.as_ref().map(Worktree::root);
                    let session = self.child(&task.agent, link.clone(), root);
                    let process = task.process.then(|| self.process(false));
                    owns[index] = Own::of(&task.agent, &self.trust, &self.root);
                    worktrees[index] = root.map(Path::to_path_buf);
                    jobs.push((index, session, task, link, worktree, process, watch));
                    slots.push(Slot::Running);
                }
                Err(msg) => {
                    ui.tool_end(&call.name, &msg, false);
                    slots.push(Slot::Settled(msg));
                }
            }
        }
        // The children hold the only senders, so the channel closes when
        // the last of them is done.
        drop(events);

        let several = jobs.len() > 1;
        let mut labels = vec![String::new(); batch];
        let jobs: Vec<Job> = jobs
            .into_iter()
            .enumerate()
            .map(
                |(n, (index, session, task, link, worktree, process, watch))| {
                    let label = if several {
                        format!("{}#{}", task.agent.name, n + 1)
                    } else {
                        task.agent.name.clone()
                    };
                    ui.info(&format!("⤷ {label}: {}", task.description));
                    if let Some(why) = owns[index].as_ref().and_then(Own::withheld) {
                        ui.info(&match several {
                            true => format!("  ⤷ {label} · ! {why}"),
                            false => format!("  ⤷ ! {why}"),
                        });
                    }
                    labels[index] = label.clone();
                    Job {
                        label,
                        agent: task.agent,
                        prompt: task.prompt,
                        session,
                        link,
                        worktree,
                        process,
                        watch,
                    }
                },
            )
            .collect();

        std::thread::scope(|scope| {
            let threads: Vec<_> = jobs
                .into_iter()
                .map(|job| scope.spawn(move || job.run()))
                .collect();
            loop {
                match inbox.recv_timeout(POLL) {
                    Ok(Event::Activity { index, text }) => {
                        // Alone, a child needs no name on every line.
                        if several {
                            ui.activity(&format!("  ⤷ {} · {text}", labels[index]));
                        } else {
                            ui.activity(&format!("  ⤷ {text}"));
                        }
                    }
                    Ok(Event::Change { tool, change }) => ui.file_change(&tool, &change),
                    Ok(Event::Approve {
                        index,
                        tool,
                        arguments,
                        reply,
                    }) => {
                        let mut asking = AskingFor {
                            inner: &mut *ui,
                            label: &labels[index],
                        };
                        let (own, worktree) = (owns[index].as_ref(), worktrees[index].as_deref());
                        let verdict = self.runner().approve_for(
                            own,
                            worktree,
                            &tool,
                            &arguments,
                            &mut asking,
                        );
                        let _ = reply.send(verdict);
                    }
                    Ok(Event::Done { index, outcome }) => {
                        ui.info(&outcome.line);
                        self.usage_out += outcome.tokens_out;
                        let ok = outcome.status != Status::Failed;
                        slots[index] = Slot::Done(outcome.text, ok);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if ui.interrupted() {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            // Joined by hand so a child that panicked costs its own result
            // (below), not the whole turn.
            for thread in threads {
                let _ = thread.join();
            }
        });

        slots
            .into_iter()
            .zip(&calls[..batch])
            .map(|(slot, call)| {
                let (text, ok) = match slot {
                    // Its `tool_end` was shown when it got its result.
                    Slot::Settled(text) => return text,
                    Slot::Done(text, ok) => (text, ok),
                    // Its thread ended without a word: it panicked.
                    Slot::Running => (CRASHED.to_string(), false),
                };
                ui.tool_end(&call.name, &text, ok);
                text
            })
            .collect()
    }

    /// Start `task` in the background: a child on a thread of its own, which
    /// this turn does not wait for. `Ok` is the call's result — the agent's
    /// id and what to expect — and `Err` the reason it was not started.
    fn start_background(&mut self, mut task: TaskCall, ui: &mut dyn Ui) -> Result<String, String> {
        let max = self.layered().agents.max_background;
        let roster = self.background.roster();
        let seat = roster.start(
            max.unwrap_or(background::DEFAULT_MAX),
            &task.agent.name,
            &task.description,
            self.ids_taken(),
        )?;
        let seat = Arc::new(seat);
        let (id, name) = (seat.id(), task.agent.name.clone());
        // What the model asked for, before a hook adds to it: what the
        // approval reviewer is told the agent was started for.
        let asked = task.prompt.clone();
        let watch = match self.announce_start(&mut task, Some(&id), ui) {
            Ok(watch) => watch,
            Err(msg) => {
                seat.withdraw();
                return Err(msg);
            }
        };
        let worktree = match self.isolate(task.isolation, || id.clone()) {
            Ok(worktree) => worktree,
            Err(mut msg) => {
                seat.withdraw();
                if let Some(watch) = watch {
                    watch.never_started(&name, &mut msg, ui);
                }
                return Err(msg);
            }
        };
        if let Some(worktree) = &worktree {
            seat.set_worktree(worktree.dir().to_path_buf());
        }
        let root = worktree.as_ref().map(Worktree::root);
        let own = Own::of(&task.agent, &self.trust, &self.root);
        let withheld = own.as_ref().and_then(Own::withheld).map(str::to_string);
        // Only the rules in effect: an untrusted project's own allow rules
        // don't count (see `trust`), least of all for an agent that runs
        // with nobody to ask — and the agent's own are added to them.
        let session = self.trust.permissions(&self.settings.permissions);
        // Nobody will be there to ask: its calls are decided by the rules
        // and the mode as they are now (see `background`).
        let rules = Rules {
            permissions: match &own {
                Some(own) => own.over(&session),
                None => session,
            },
            own,
            mode: self.mode,
            reads: self.trust.plan_reads(&self.settings.plan.reads),
            place: Place::new(&self.root, root),
            tools: self.tools.filtered(|tool| task.agent.allows(tool)),
            reviewer: std::sync::Mutex::new(approvals::Detached {
                cfg: self.cfg.clone(),
                chatgpt: self.chatgpt.clone(),
                // What the user asked for, and — in place of the
                // assistant's last text — the task it handed over.
                context: reviewer::Context {
                    reply: format!("(starting a background subagent with the task:) {asked}"),
                    ..approvals::context(&self.history, &self.cli_prompt)
                },
            }),
        };
        let to = Parent::Detached {
            seat: Arc::clone(&seat),
            rules: Arc::new(rules),
        };
        let link = Link::new(seat.stop_flag(), to);
        let job = Job {
            label: format!("{name} {id}"),
            session: self.child(&task.agent, link.clone(), root),
            process: task.process.then(|| self.process(true)),
            agent: task.agent,
            prompt: task.prompt,
            link,
            worktree,
            // The job goes to its thread, or — if there is none to be
            // had — nowhere: a copy stays to say so.
            watch: watch.clone(),
        };
        let thread = std::thread::Builder::new().name(id.clone());
        if let Err(e) = thread.spawn(move || job.run()) {
            seat.withdraw();
            // The worktree made for it went with the job; nobody is in it.
            worktree::clean(&self.root, &[], Some(&id));
            let mut msg = format!("error: could not start the agent's thread: {e}");
            if let Some(watch) = watch {
                watch.never_started(&name, &mut msg, ui);
            }
            return Err(msg);
        }
        ui.info(&format!(
            "⤷ {name} {id}: {} (in the background)",
            task.description
        ));
        if let Some(why) = withheld {
            ui.info(&format!("  ⤷ ! {why}"));
        }
        Ok(format!(
            "started background agent {id} ({name}). It works on its own from here: you will \
             be notified when it ends, and its report arrives then as a <subagent> block. Do \
             not wait for it and do not poll — go on with other work, or end your turn if \
             there is nothing else to do."
        ))
    }

    /// Hooks: `subagent_start`, for a `task` that is about to start — in
    /// the background when it has an `id`. A hook may refuse it (`Err` is
    /// then the call's result) or add context, which the child gets at the
    /// end of its task. `Ok` is what its job takes along for
    /// `subagent_stop`, when a hook waits for that.
    fn announce_start(
        &self,
        task: &mut TaskCall,
        id: Option<&str>,
        ui: &mut dyn Ui,
    ) -> Result<Option<Watch>, String> {
        let subagent = hooks::Subagent {
            agent: &task.agent.name,
            description: &task.description,
            prompt: &task.prompt,
            background: id.is_some(),
            id,
            worktree: task.isolation == Isolation::Worktree,
            process: task.process,
        };
        let added = self
            .hooks
            .subagent_start(&subagent, &mut |m| ui.notice(m))
            .map_err(|reason| format!("error: blocked by a subagent_start hook: {reason}"))?;
        let stop = self.hooks.only(hooks::Event::SubagentStop);
        let watch = stop.map(|hooks| Watch {
            hooks,
            trust: self.trust.clone(),
            description: task.description.clone(),
            prompt: task.prompt.clone(),
            id: id.map(str::to_string),
            background: subagent.background,
            worktree: subagent.worktree,
            process: subagent.process,
        });
        if let Some(context) = added {
            task.prompt.push_str("\n\n");
            task.prompt.push_str(&hooks::context_block(&context));
        }
        Ok(watch)
    }

    /// The worktree `isolation` asks for, if it asks for one: a fresh one,
    /// named by `id`. `Err` is the tool result of the call that cannot have
    /// it.
    fn isolate(
        &self,
        isolation: Isolation,
        id: impl FnOnce() -> String,
    ) -> Result<Option<Worktree>, String> {
        match isolation {
            Isolation::Shared => Ok(None),
            Isolation::Worktree => Worktree::create(&self.root, &id()).map(Some),
        }
    }

    /// Which agent ids are in use beyond this session's count: those a
    /// worktree is left under, from this session or an earlier one.
    fn ids_taken(&self) -> impl Fn(&str) -> bool + use<> {
        let project = self.root.clone();
        move |id| worktree::dir_of(&project, id).is_some_and(|dir| dir.exists())
    }

    /// `/agents`: the agents that can be run and the ones running in the
    /// background; `/agents stop <id>` stops one of those, `/agents clean`
    /// removes worktrees agents left.
    pub(super) fn agents_command(&mut self, args: &[&str], ui: &mut dyn Ui) {
        let roster = self.background.roster();
        match args {
            [] => {
                if self.is_cli() {
                    ui.info(
                        "The CLI runs its own subagents. The following agents are unavailable on this backend.",
                    );
                }
                // Whether an agent's allow rules count is the session's to
                // say (see `rules`).
                let note = |agent: &Agent| {
                    let own = Own::of(agent, &self.trust, &self.root)?;
                    own.withheld().map(str::to_string)
                };
                for line in agents::command(&self.agents(), &self.root, &note) {
                    ui.info(&line);
                }
                let running = roster.listing();
                if !running.is_empty() {
                    ui.info("in the background (/agents stop <id> stops one):");
                }
                for line in running {
                    ui.info(&line);
                }
            }
            ["stop", id] => ui.info(&roster.stop(id)),
            ["clean", only @ ..] if only.len() <= 1 => {
                let only = only.first().copied();
                for line in worktree::clean(&self.root, &roster.worktrees(), only) {
                    ui.info(&line);
                }
            }
            _ => ui.info("usage: /agents [stop <id> | clean [<id>]]"),
        }
    }

    /// The agents this session can run: the ones defined, less those whose
    /// `effort` names no variant of its configuration.
    fn agents(&self) -> agents::Found {
        let mut found = agents::discover(&self.root, agents::global_dir().as_deref());
        found.check_efforts(&self.cfg.variant_names());
        found
    }

    /// How many background agents are running.
    pub(super) fn background_agents(&self) -> usize {
        self.background.roster().running()
    }

    /// The session's background agents, for a turn (or an idle look) that
    /// is about to collect their reports. Whoever asks is the session
    /// looking, so the output tokens of the agents that ended join its
    /// count here.
    pub(super) fn roster(&mut self) -> Roster {
        let roster = self.background.roster();
        self.usage_out += roster.take_tokens_out();
        roster
    }

    /// The session is ending, and nobody will look in on it again — a
    /// headless run past its last prompt, a served session whose client is
    /// leaving. Stop its background agents, as dropping the session would,
    /// give them as long to wind down, and show `ui` what there is left to
    /// show: how each ended, and what the approval reviewer decided about
    /// their calls since the last look — verdicts that would otherwise be
    /// in the audit log and nowhere else.
    pub fn close_background(&mut self, ui: &mut dyn Ui) {
        self.background.close();
        jobs::announce(&self.roster(), &self.root, ui);
    }

    /// A session for one run of `agent`, reporting through `link`, working
    /// in `root` — a worktree of its own — or else in this session's
    /// directory. See the module docs for what it shares with this one.
    fn child(&self, agent: &Agent, link: Link, root: Option<&Path>) -> Session {
        let tools = self.tools.filtered(|name| agent.allows(name));
        let mut child = Session::with_user(
            self.cfg.clone(),
            root.unwrap_or(&self.root).to_path_buf(),
            tools,
            context::standing_providers(context::InstructionFiles::with_user(&self.settings)),
            self.settings.clone(),
            self.user.clone(),
            // The same decision as its parent's, not another reading of it.
            self.trust.clone(),
        );
        child.chatgpt = self.chatgpt.clone();
        // The agent's own `model:` wins; else `[models] subagent`, if set;
        // else the parent's model, which the cloned config already names.
        let role = self.cfg.own_model(crate::config::Role::Subagent);
        let model = agent.model.as_deref().or(role);
        match &agent.effort {
            None => {
                if let Some(model) = model {
                    child.set_model(model);
                }
            }
            // The agent's own `effort:` is the variant that model is
            // addressed with, in place of the one its address carries
            // (`/effort` for the parent's, a `#variant` in a role's).
            Some(effort) => {
                let model = model.unwrap_or(self.main_model());
                child.set_model(&self.cfg.with_variant(model, effort.variant()));
            }
        }
        child.review_enabled = false;
        // The parent's mode as it is now (`/mode`, `--mode`), not the
        // configured default: the parent judges the child's calls by it, and
        // a child in plan mode should be told so rather than find out.
        child.mode = self.mode;
        child.max_steps = Some(agent.max_steps);
        child.child = Some(Child {
            system: format!("{}\n\n{SUBAGENT_NOTE}", agent.prompt),
            link,
        });
        child
    }
}

/// The [`Ui`] a child's loop reports to: its tool calls become activity
/// lines on the parent's thread; its text and reasoning go nowhere.
struct ChildUi {
    link: Link,
}

impl ChildUi {
    fn report(&self, text: String) {
        self.link.activity(text);
    }
}

impl Ui for ChildUi {
    fn reasoning(&mut self, _text: &str) {}
    fn content(&mut self, _text: &str) {}
    fn tool_start(&mut self, name: &str, arguments: &str) {
        self.report(summarize(name, arguments));
    }
    fn tool_end(&mut self, name: &str, result: &str, ok: bool) {
        // A call's result is the child's business; that one was refused or
        // failed is worth a line.
        if !ok {
            let first = result.lines().next().unwrap_or("");
            self.report(clip(&format!("✗ {name}: {first}")));
        }
    }
    fn file_change(&mut self, tool: &str, change: &FileChange) {
        self.link.file_change(tool, change);
    }
    fn info(&mut self, text: &str) {
        self.report(text.to_string());
    }
    fn ask_approval(&mut self, _tool: &str, _arguments: &str) -> Approval {
        // Not reached: a child's calls are decided through its link
        // (`Link::approve`) — on the parent's thread, which is where the
        // user is asked, or by the rules alone. Should a prompt ever come
        // this way, nobody is here to answer it.
        Approval::Deny
    }
    fn notice(&mut self, text: &str) {
        self.report(format!("! {text}"));
    }
    fn interrupted(&mut self) -> bool {
        self.link.stop.load(Ordering::Relaxed)
    }
}

/// The parent's [`Ui`] while it decides a child's call: the same prompt,
/// after a line saying which agent wants to run the tool.
struct AskingFor<'a> {
    inner: &'a mut dyn Ui,
    label: &'a str,
}

impl Ui for AskingFor<'_> {
    fn reasoning(&mut self, text: &str) {
        self.inner.reasoning(text);
    }
    fn content(&mut self, text: &str) {
        self.inner.content(text);
    }
    fn tool_start(&mut self, name: &str, arguments: &str) {
        self.inner.tool_start(name, arguments);
    }
    fn tool_end(&mut self, name: &str, result: &str, ok: bool) {
        self.inner.tool_end(name, result, ok);
    }
    fn info(&mut self, text: &str) {
        self.inner.info(text);
    }
    fn ask_approval(&mut self, tool: &str, arguments: &str) -> Approval {
        self.inner
            .info(&format!("⤷ the subagent {} asks to run:", self.label));
        self.inner.ask_approval(tool, arguments)
    }
    fn unattended(&mut self) -> bool {
        self.inner.unattended()
    }
    fn approval_reviewed(&mut self, review: &crate::permissions::reviewer::Record) {
        // No prompt follows to say whose call it was.
        self.inner
            .info(&format!("⤷ the subagent {} asked to run:", self.label));
        self.inner.approval_reviewed(review);
    }
    fn notice(&mut self, text: &str) {
        self.inner.notice(text);
    }
}

/// A tool call as one short line: the tool and the argument that says most
/// about it (`read src/x.rs`).
pub(crate) fn summarize(name: &str, arguments: &str) -> String {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let subject = [
        "command",
        "pattern",
        "query",
        "url",
        "path",
        "file_path",
        "name",
    ]
    .iter()
    .find_map(|k| args.get(*k).and_then(Value::as_str));
    match subject {
        Some(subject) => clip(&format!("{name} {subject}")),
        None => name.to_string(),
    }
}

/// `text` as a single line of at most [`MAX_ACTIVITY_CHARS`].
pub(crate) fn clip(text: &str) -> String {
    let line = text.lines().next().unwrap_or("");
    if line.chars().count() > MAX_ACTIVITY_CHARS || line.len() < text.trim_end().len() {
        let cut: String = line.chars().take(MAX_ACTIVITY_CHARS).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::agent::{Dispatch, dispatch};
    use crate::config::Config;
    use crate::settings::Settings;
    use crate::tools::{FileState, ToolCtx, builtin_registry};

    /// A [`Ui`] that keeps the lines it is shown.
    #[derive(Default)]
    struct Lines(Vec<String>);

    impl Ui for Lines {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, _: &str) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, text: &str) {
            self.0.push(text.to_string());
        }
        fn ask_approval(&mut self, _: &str, _: &str) -> Approval {
            Approval::Deny
        }
        fn notice(&mut self, _: &str) {}
    }

    fn scratch(name: &str) -> PathBuf {
        let root =
            crate::testdir::root().join(format!("atl-subagent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// A directory of a test's own, removed when the test ends — passed or
    /// not. Declared before whatever works in it, so that it goes last.
    pub(super) struct Cleared(pub(super) PathBuf);

    impl Drop for Cleared {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// [`scratch`], and the guard that removes it.
    fn cleared(name: &str) -> (PathBuf, Cleared) {
        let root = scratch(name);
        (root.clone(), Cleared(root))
    }

    fn session(root: &std::path::Path) -> Session {
        Session::new(
            Config::from_env(false),
            root.to_path_buf(),
            builtin_registry(),
            Vec::new(),
            Settings::default(),
            crate::trust::testing::open(root),
        )
    }

    fn done(text: &str) -> Outcome {
        Outcome {
            status: Status::Done,
            steps: 3,
            text: text.to_string(),
            line: "⤶ explore agent-1: done (3 steps)".to_string(),
            tokens_out: 40,
        }
    }

    /// The session's side of a background agent, from its start to its
    /// report: listed and stoppable while it runs, a reason to confirm
    /// quitting, then one line for the user at the idle look and the block
    /// in front of the next prompt — and its tokens in the session's count.
    #[test]
    fn a_session_lists_stops_and_collects_its_background_agents() {
        let root = scratch("lifecycle");
        let mut session = session(&root);
        let mut ui = Lines::default();
        assert_eq!(session.background_agents(), 0);
        assert!(session.confirm_quit(&mut ui));

        let roster = session.background.roster();
        let seat = roster
            .start(4, "explore", "find the parser", |_| false)
            .unwrap();
        assert_eq!(session.background_agents(), 1);

        // Quitting: a warning first, then it goes ahead.
        assert!(!session.confirm_quit(&mut ui));
        assert_eq!(
            ui.0,
            [
                "1 background agent(s) are running; quitting would stop them.",
                "quit again to quit anyway"
            ]
        );
        assert!(session.confirm_quit(&mut ui));

        // `/agents` lists it after the agents that can be run.
        ui.0.clear();
        assert!(matches!(
            dispatch(&mut session, "/agents", &mut ui),
            Dispatch::Handled
        ));
        let at = ui.0.iter().position(|l| l.starts_with("in the background"));
        let at = at.expect("a section for the running agents");
        assert!(
            ui.0[at + 1].starts_with("  agent-1  explore — find the parser · running "),
            "{:?}",
            ui.0
        );

        // `/agents stop` reaches that agent's flag; anything else is usage.
        ui.0.clear();
        dispatch(&mut session, "/agents stop agent-1", &mut ui);
        dispatch(&mut session, "/agents halt", &mut ui);
        assert!(
            ui.0[0].starts_with("stopping agent-1 (explore)"),
            "{:?}",
            ui.0
        );
        assert_eq!(ui.0[1], "usage: /agents [stop <id> | clean [<id>]]");
        assert!(seat.stop_flag().load(Ordering::Relaxed));

        // It ends while the session is idle: the user is shown its line at
        // the next look, once, and nothing is left to confirm at a quit.
        seat.finish(done("REPORT"));
        ui.0.clear();
        let (_, before) = session.usage();
        assert!(session.poll_peers(&mut ui));
        assert_eq!(ui.0, ["⤶ explore agent-1: done (3 steps)"]);
        assert_eq!(session.usage().1, before + 40);
        assert!(!session.poll_peers(&mut ui));
        assert!(session.confirm_quit(&mut ui));

        // The model has not had the block: it leads the next prompt.
        ui.0.clear();
        let agents = session.roster();
        let prompt = crate::agent::jobs::lead(&agents, &root, "what now?", &mut ui);
        assert!(
            prompt.starts_with("<subagent id=\"agent-1\" agent=\"explore\" status=\"done\""),
            "{prompt}"
        );
        assert!(prompt.ends_with("\n\nwhat now?"), "{prompt}");
        // The user saw the line already; and the block goes out once.
        assert!(ui.0.is_empty(), "{:?}", ui.0);
        assert_eq!(
            crate::agent::jobs::lead(&agents, &root, "again", &mut ui),
            "again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `session` under the Claude backend, as far as the turns it starts by
    /// itself go: no `claude` is launched.
    fn on_a_cli(mut session: Session) -> Session {
        session.cfg.backend = crate::config::Backend::Claude {
            bin: "claude".into(),
            model: None,
            keep_builtins: false,
        };
        session
    }

    /// A background agent of `session`'s ends while it is idle, and the
    /// user is shown at the next look.
    fn ends_while_idle(session: &mut Session, ui: &mut Lines) {
        let roster = session.background.roster();
        let seat = roster
            .start(4, "explore", "find the parser", |_| false)
            .unwrap();
        seat.finish(done("REPORT"));
        assert!(session.poll_peers(ui));
        assert!(
            ui.0.iter().any(|l| l.starts_with("⤶ explore")),
            "{:?}",
            ui.0
        );
    }

    /// Under a CLI backend, work that ends while the session is idle starts
    /// a turn — never under the user's fingers — whose prompt the notice
    /// leads, as it leads a typed one. Under atelier's own loop it waits
    /// for the user's prompt.
    #[test]
    fn under_a_cli_backend_work_that_ends_while_idle_starts_a_turn() {
        let (root, _cleared) = cleared("idle-ended");
        let mut ui = Lines::default();
        let mut own = session(&root);
        own.cfg.backend = crate::config::Backend::OpenAi;
        ends_while_idle(&mut own, &mut ui);
        assert!(own.idle_tick(false, &mut ui).is_none());
        assert!(!ui.0.iter().any(|l| l.starts_with('⏰')), "{:?}", ui.0);
        drop(own);

        let mut session = on_a_cli(session(&root));
        ends_while_idle(&mut session, &mut ui);
        for _ in 0..3 {
            assert!(session.idle_tick(true, &mut ui).is_none());
        }
        assert!(!ui.0.iter().any(|l| l.starts_with('⏰')), "{:?}", ui.0);
        // The input line is empty: now it starts, and says so.
        let prompt = session.idle_tick(false, &mut ui).expect("a turn");
        assert!(prompt.starts_with("[background work ended]"), "{prompt}");
        assert_eq!(
            ui.0.last().unwrap(),
            "⏰ a turn for what ended in the background (1 of 5 without you)"
        );
        // What `send` makes of it.
        let agents = session.roster();
        let sent = jobs::lead(&agents, &root, &prompt, &mut ui);
        assert!(
            sent.starts_with("<subagent id=\"agent-1\" agent=\"explore\" status=\"done\""),
            "{sent}"
        );
        assert!(sent.ends_with(&format!("\n\n{prompt}")), "{sent}");
        // One turn for it, and none once it is over.
        assert!(session.idle_tick(false, &mut ui).is_none());
        session.turn_ended(true, &mut ui);
        assert!(session.idle_tick(false, &mut ui).is_none());
    }

    /// A turn that starts first carries the notice, and no turn is owed
    /// after it: the prompt the user was typing, or a loop that was due.
    #[test]
    fn a_turn_that_starts_first_settles_what_ended() {
        let (root, _cleared) = cleared("idle-settled");
        let mut ui = Lines::default();
        let mut session = on_a_cli(session(&root));
        ends_while_idle(&mut session, &mut ui);
        assert!(session.idle_tick(true, &mut ui).is_none());
        // The user sends the line they were typing; its turn runs and ends.
        session.user_typed();
        session.turn_ended(true, &mut ui);
        assert!(session.idle_tick(false, &mut ui).is_none());

        // A loop is due at the tick that would start the turn: the loop's
        // turn it is, and that is all.
        session.loop_command("30s look at the build", &mut ui);
        ends_while_idle(&mut session, &mut ui);
        let prompt = session.idle_tick(false, &mut ui);
        assert_eq!(prompt.as_deref(), Some("look at the build"));
        session.turn_ended(true, &mut ui);
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert!(
            !ui.0.iter().any(|l| l.starts_with("⏰ a turn for")),
            "{:?}",
            ui.0
        );
    }

    /// A turn started for work that ended may start work whose end starts
    /// the next: the cap on turns nobody asked for holds here as it does
    /// for wakes, until the user types.
    #[test]
    fn turns_for_what_ended_stop_at_the_cap_until_the_user_types() {
        let (root, _cleared) = cleared("idle-cap");
        let mut ui = Lines::default();
        let mut session = on_a_cli(session(&root));
        let ends = |session: &mut Session, ui: &mut Lines| {
            ends_while_idle(session, ui);
            let started = session.idle_tick(false, ui).is_some();
            // Told with the turn, or left for the next prompt.
            let agents = session.roster();
            let told = jobs::lead(&agents, &root, "", ui).contains("<subagent ");
            if started {
                session.turn_ended(true, ui);
            }
            (started, told)
        };
        for _ in 0..5 {
            assert_eq!(ends(&mut session, &mut ui), (true, true));
        }
        assert_eq!(
            ui.0.iter().rfind(|l| l.starts_with('⏰')).unwrap(),
            "⏰ a turn for what ended in the background (5 of 5 without you)"
        );
        // The sixth waits for the user's prompt, and that is said once.
        ends_while_idle(&mut session, &mut ui);
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert_eq!(
            ui.0.last().unwrap(),
            "⏰ 5 turns started without you: what ended is told with your next prompt"
        );
        let said = ui.0.len();
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert_eq!(ui.0.len(), said);
        let agents = session.roster();
        let typed = jobs::lead(&agents, &root, "go on", &mut ui);
        assert!(typed.starts_with("<subagent "), "{typed}");
        session.user_typed();
        session.turn_ended(true, &mut ui);
        assert_eq!(ends(&mut session, &mut ui), (true, true));
        assert_eq!(
            ui.0.iter().rfind(|l| l.starts_with('⏰')).unwrap(),
            "⏰ a turn for what ended in the background (1 of 5 without you)"
        );
    }

    /// Dropping the session stops the agents it started.
    #[test]
    fn a_dropped_session_stops_its_background_agents() {
        let root = scratch("drop");
        let session = session(&root);
        let seat = session
            .background
            .roster()
            .start(4, "general", "long work", |_| false)
            .unwrap();
        let stop = seat.stop_flag();
        // An agent that ends as soon as it is told to.
        let agent = std::thread::spawn(move || {
            while !seat.stop_flag().load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            seat.finish(done("partial"));
        });
        drop(session);
        assert!(stop.load(Ordering::Relaxed));
        agent.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A child has its own read tracking, so two conversations editing one
    /// file collide where the docs say they do: the parent's edit of a file
    /// a child changed after the parent read it is rejected as stale, not
    /// applied over the child's change.
    #[test]
    fn a_parents_edit_of_a_file_a_child_changed_since_is_rejected_as_stale() {
        let root = scratch("stale");
        std::fs::write(root.join("f.txt"), "one\n").unwrap();
        let tools = builtin_registry();
        let (mut parent, mut child) = (FileState::new(), FileState::new());
        let call = |fstate: &mut FileState, tool: &str, args: Value| {
            let mut ctx = ToolCtx {
                project_root: &root,
                fstate,
                approved: true,
            };
            tools.get(tool).unwrap().call(&mut ctx, args)
        };
        let read = serde_json::json!({"path": "f.txt"});
        let edit = |old: &str, new: &str| serde_json::json!({"path": "f.txt", "old_string": old, "new_string": new});

        call(&mut parent, "read", read.clone()).unwrap();
        // The child must read before it edits, whatever the parent read.
        let unread = call(&mut child, "edit", edit("one", "two")).unwrap_err();
        assert!(unread.to_string().contains("has not been read"), "{unread}");
        call(&mut child, "read", read.clone()).unwrap();
        call(&mut child, "edit", edit("one", "two")).unwrap();

        let stale = call(&mut parent, "edit", edit("one", "three")).unwrap_err();
        assert!(
            stale
                .to_string()
                .contains("has changed on disk since it was last read; re-read it before editing"),
            "{stale}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "two\n"
        );

        // Re-read, the parent edits what is there now.
        call(&mut parent, "read", read).unwrap();
        call(&mut parent, "edit", edit("two", "three")).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "three\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An agent file as `agents::discover` reads it, for the project at
    /// `root`.
    fn agent_file(root: &std::path::Path, name: &str, front: &str) -> Agent {
        let dir = root.join(".atelier/agents");
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!("---\ndescription: d\n{front}\n---\nPROMPT of {name}");
        std::fs::write(dir.join(format!("{name}.md")), text).unwrap();
        let found = agents::discover(root, None);
        found.get(name).cloned().expect("the agent file is valid")
    }

    /// A link to nobody: what a child built for a test is given.
    fn loose_link() -> Link {
        let (events, _) = mpsc::channel();
        Link::new(
            Arc::new(AtomicBool::new(false)),
            Parent::Waiting { index: 0, events },
        )
    }

    /// What a job takes along for a `subagent_stop` hook of the project at
    /// `root` that keeps what it is told in `stop.json` and answers with a
    /// note.
    fn watching(root: &std::path::Path, id: Option<&str>) -> Watch {
        let stop = crate::settings::HookConfig {
            event: "subagent_stop".to_string(),
            matcher: None,
            command: "cat > stop.json; echo STOP-NOTE".to_string(),
            timeout_secs: None,
        };
        let trust = crate::trust::testing::open(root);
        Watch {
            hooks: Hooks::load(root, &[stop], None, trust.hooks_state()),
            trust,
            description: "look around".to_string(),
            prompt: "TASK".to_string(),
            id: id.map(str::to_string),
            background: id.is_some(),
            worktree: false,
            process: false,
        }
    }

    /// What the hook of [`watching`] was told, once it was told something.
    fn stop_told(root: &std::path::Path) -> Option<Value> {
        let text = std::fs::read_to_string(root.join("stop.json")).ok()?;
        Some(serde_json::from_str(&text).expect("the hook's input is JSON"))
    }

    /// The job of a child of `parent` for the agent `doomed`, which reports
    /// through `link`.
    fn doomed(parent: &Session, root: &std::path::Path, label: &str, link: Link) -> Job {
        let agent = agent_file(root, "doomed", "");
        let id = match &link.to {
            Parent::Detached { seat, .. } => Some(seat.id()),
            _ => None,
        };
        Job {
            label: label.to_string(),
            session: parent.child(&agent, link.clone(), None),
            agent,
            prompt: "TASK".to_string(),
            link,
            worktree: None,
            process: None,
            watch: Some(watching(root, id.as_deref())),
        }
    }

    /// A child that panics, in the foreground: its thread ends in order,
    /// the `subagent_stop` hooks are told it failed, and the parent has a
    /// result that says what happened — an error, with the hook's note.
    #[test]
    fn a_child_that_panics_in_the_foreground_fails_with_its_stop_and_a_result() {
        let (root, _cleared) = cleared("panic-foreground");
        let parent = session(&root);
        let (events, inbox) = mpsc::channel();
        let to = Parent::Waiting { index: 0, events };
        let link = Link::new(Arc::new(AtomicBool::new(false)), to);
        let job = doomed(&parent, &root, "doomed", link);
        let thread = std::thread::spawn(move || {
            job.run_as(|_| panic!("index out of range (expected in this test)"))
        });
        assert!(thread.join().is_ok(), "the panic left the child's thread");

        // The last thing it said is how it ended; then the channel closes.
        let said: Vec<Event> = inbox.iter().collect();
        let Some(Event::Done { index: 0, outcome }) = said.last() else {
            panic!("no end among the {} events", said.len());
        };
        assert!(outcome.status == Status::Failed);
        assert!(
            outcome.text.starts_with(
                "error: the subagent crashed: index out of range (expected in this test)\n\n"
            ),
            "{}",
            outcome.text
        );
        assert!(outcome.text.contains("\n\n[doomed: 0 steps]"));
        assert!(
            outcome
                .text
                .ends_with("<hook-context>\nSTOP-NOTE\n</hook-context>"),
            "{}",
            outcome.text
        );
        assert_eq!(
            outcome.line,
            "⤶ doomed: crashed after 0 steps: index out of range (expected in this test)"
        );

        let told = stop_told(&root).expect("subagent_stop fired");
        assert_eq!(told["event"], "subagent_stop");
        assert_eq!(told["agent"], "doomed");
        assert_eq!(told["status"], "failed");
        assert_eq!(told["steps"], 0);
        assert_eq!(told["background"], false);
        let report = told["report"].as_str().unwrap();
        assert!(
            report.starts_with("error: the subagent crashed: index out of range"),
            "{report}"
        );
    }

    /// The same in the background: the agent is not left running, its
    /// notice says it failed and why, and its stop was fired — with its id.
    /// A panic that carries no text is a crash all the same.
    #[test]
    fn a_child_that_panics_in_the_background_fails_with_its_stop_and_a_notice() {
        use crate::tools::bash::Audience;
        for worded in [true, false] {
            let (root, _cleared) = cleared(&format!("panic-background-{worded}"));
            let parent = session(&root);
            let roster = parent.background.roster();
            let seat = roster.start(4, "doomed", "look around", |_| false);
            let seat = Arc::new(seat.unwrap());
            let rules = Rules {
                permissions: Default::default(),
                own: None,
                mode: parent.mode,
                reads: Vec::new(),
                place: Place::new(&root, None),
                tools: builtin_registry(),
                reviewer: std::sync::Mutex::new(approvals::Detached {
                    cfg: parent.cfg.clone(),
                    chatgpt: None,
                    context: Default::default(),
                }),
            };
            let stop = seat.stop_flag();
            let rules = Arc::new(rules);
            let link = Link::new(stop, Parent::Detached { seat, rules });
            let job = doomed(&parent, &root, "doomed agent-1", link);
            let thread = std::thread::spawn(move || {
                job.run_as(|_| match worded {
                    true => panic!("lost its footing (expected in this test)"),
                    false => std::panic::panic_any(7_u8),
                })
            });
            assert!(thread.join().is_ok());

            assert_eq!(roster.running(), 0);
            let told = roster.notices(Audience::Model);
            assert_eq!(told.len(), 1);
            let block = &told[0].block;
            assert!(block.contains("status=\"failed\""), "{block}");
            let (said, line) = match worded {
                true => (
                    "error: the subagent crashed: lost its footing (expected in this test)\n\n",
                    "⤶ doomed agent-1: crashed after 0 steps: lost its footing (expected in this \
                     test)",
                ),
                false => (
                    "error: the subagent crashed\n\n",
                    "⤶ doomed agent-1: crashed after 0 steps",
                ),
            };
            assert!(block.contains(said), "{block}");
            assert!(block.contains("STOP-NOTE"), "{block}");
            assert_eq!(told[0].line, line);

            let hook = stop_told(&root).expect("subagent_stop fired");
            assert_eq!(hook["status"], "failed");
            assert_eq!(hook["id"], "agent-1");
            assert_eq!(hook["background"], true);
        }
    }

    /// An agent's `effort:` is the variant its model is addressed with —
    /// its own model's, the `subagent` role's, or the session's as `/effort`
    /// left it — and without one the address stands as it is.
    #[test]
    fn an_agents_effort_readdresses_its_model() {
        let root = scratch("effort");
        let mut session = session(&root);
        session.set_model("main#low");
        let child = |session: &Session, front: &str| {
            let agent = agent_file(&root, "thinker", front);
            let child = session.child(&agent, loose_link(), None);
            child.main_model().to_string()
        };
        // None: the parent's model as the parent addresses it.
        assert_eq!(child(&session, "tools: read"), "main#low");
        assert_eq!(child(&session, "effort: high"), "main#high");
        assert_eq!(child(&session, "effort: off"), "main");
        // Its own model, with and without a variant in the address.
        assert_eq!(
            child(&session, "model: other\neffort: medium"),
            "other#medium"
        );
        assert_eq!(
            child(&session, "model: other#low\neffort: high"),
            "other#high"
        );
        assert_eq!(child(&session, "model: other#low\neffort: off"), "other");
        assert_eq!(child(&session, "model: other#low"), "other#low");

        // A name that is no variant here: `/agents` skips the file and says
        // why, and a `task` call for it is told the same.
        agent_file(&root, "thinker", "effort: hihg");
        let found = session.agents();
        assert!(found.get("thinker").is_none());
        let call = TaskCall::parse(r#"{"agent":"thinker","prompt":"x"}"#, &found);
        let refused = call.err().expect("not runnable");
        assert!(
            refused.starts_with("error: the agent \"thinker\" cannot be run — ")
                && refused.contains(
                    "thinker.md: `effort` names no variant: \"hihg\" — use off, high, low, medium"
                ),
            "{refused}"
        );
        let mut ui = Lines::default();
        dispatch(&mut session, "/agents", &mut ui);
        let at = ui.0.iter().position(|l| l == "skipped:").expect("a list");
        assert!(
            ui.0[at + 1].contains("`effort` names no variant"),
            "{:?}",
            ui.0
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `/agents` says when an agent's allow rules do not count — here, a
    /// file the project gained after the session looked at it.
    #[test]
    fn agents_lists_the_allow_rules_that_are_not_in_effect() {
        let root = scratch("withheld");
        let mut session = session(&root);
        agent_file(
            &root,
            "runner",
            "allow: bash(make *), bash\ndeny: bash(rm *)",
        );
        let mut ui = Lines::default();
        dispatch(&mut session, "/agents", &mut ui);
        let at = (ui.0.iter())
            .position(|l| l.contains("runner.md"))
            .expect("the agent is listed");
        assert!(ui.0[at].ends_with("rules: 2 allow, 1 deny"), "{:?}", ui.0);
        assert_eq!(
            ui.0[at + 1],
            "      ! 2 allow rules of its file are not in effect: the file gained them after \
             this session started, and they wait for /trust"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A [`Ui`] that speaks events: it keeps what it is shown in order,
    /// a reviewer's verdict as `approval: <its line>`.
    #[derive(Default)]
    struct Evented(Vec<String>);

    impl Ui for Evented {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, _: &str) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, text: &str) {
            self.0.push(text.to_string());
        }
        fn ask_approval(&mut self, _: &str, _: &str) -> Approval {
            Approval::Deny
        }
        fn approval_reviewed(&mut self, review: &reviewer::Record) {
            self.0.push(format!("approval: {}", review.line()));
        }
        fn turn_end(&mut self) {
            self.0.push("turn_end".to_string());
        }
        fn notice(&mut self, _: &str) {}
    }

    /// The approval reviewer's verdict on a background agent's call is
    /// given on the agent's thread; the session shows it — as the event a
    /// verdict on its own call is, after a line naming the agent — at its
    /// next look: the idle poll, the next prompt, between the steps of a
    /// turn, the end of a turn. Once, and ahead of the agent's end.
    #[test]
    fn a_background_agents_reviews_are_shown_as_approvals_when_the_session_looks() {
        use reviewer::{Decision, Risk};
        let root = scratch("reviewed");
        let mut session = session(&root);
        let roster = session.background.roster();
        let seat = roster.start(4, "explore", "find it", |_| false).unwrap();
        let verdict = |decision, reason: &str| reviewer::Record {
            tool: "bash".to_string(),
            arguments: r#"{"command":"make"}"#.to_string(),
            decision,
            risk: Some(Risk::Low),
            reason: reason.to_string(),
            model: "p/m".to_string(),
        };
        let asked = "⤷ the background agent explore agent-1 asked to run:";
        let shown = |reason: &str| format!("approval: ⚖ reviewer allowed bash (low): {reason}");

        // At the idle prompt.
        let mut ui = Evented::default();
        assert!(!session.poll_peers(&mut ui));
        seat.reviewed(&verdict(Decision::Allow, "first"));
        assert!(session.poll_peers(&mut ui));
        assert_eq!(ui.0, [asked.to_string(), shown("first")]);
        assert!(!session.poll_peers(&mut ui));

        // Between the steps of a turn, and when it ends.
        ui.0.clear();
        let agents = session.roster();
        {
            let mut turn = crate::agent::jobs::JobsUi {
                inner: &mut ui,
                agents: &agents,
                project: root.clone(),
            };
            seat.reviewed(&verdict(Decision::Allow, "second"));
            assert!(turn.take_queued().is_empty());
            seat.reviewed(&verdict(Decision::Allow, "third"));
            turn.turn_end();
            turn.turn_end();
        }
        let expected = [
            asked,
            &shown("second"),
            asked,
            &shown("third"),
            "turn_end",
            "turn_end",
        ];
        assert_eq!(ui.0, expected);

        // With the next prompt — and when the agent has ended meanwhile,
        // ahead of the line that says so.
        ui.0.clear();
        seat.reviewed(&verdict(Decision::Deny, "no"));
        seat.finish(done("REPORT"));
        let prompt = crate::agent::jobs::lead(&agents, &root, "go on", &mut ui);
        assert!(prompt.starts_with("<subagent id=\"agent-1\""), "{prompt}");
        assert_eq!(
            ui.0,
            [
                asked,
                "approval: ⚖ reviewer denied bash (low): no",
                "⤶ explore agent-1: done (3 steps)"
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_calls_are_summarized_in_a_line() {
        assert_eq!(summarize("read", r#"{"path":"src/x.rs"}"#), "read src/x.rs");
        assert_eq!(
            summarize("grep", r#"{"pattern":"fn main","path":"src"}"#),
            "grep fn main"
        );
        assert_eq!(
            summarize("bash", r#"{"command":"make\ntest"}"#),
            "bash make…"
        );
        assert_eq!(summarize("tree", "{}"), "tree");
        assert_eq!(summarize("tree", "not json"), "tree");
        let long = format!(r#"{{"path":"{}"}}"#, "a".repeat(300));
        assert_eq!(
            summarize("read", &long).chars().count(),
            MAX_ACTIVITY_CHARS + 1
        );
    }
}
