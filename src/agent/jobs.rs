//! Background work that announces its end.
//!
//! A `bash` call with `background: true` returns at once, and the job's end
//! used to be something the model had to ask about (`bash_output`). Now the
//! job tells: when it exits, the `bash` module leaves a notice (see
//! [`crate::tools::bash::Notice`]), and this module carries it to the two
//! who want to know. A subagent started in the background (`task` with
//! `background: true`) reports the same way: its notice is its report, kept
//! by the session's `subagent::Roster` until it is collected here.
//!
//! - **The user** sees one line (`⚙ job 3 finished (exit 0, 42s): cargo
//!   test`, `⤶ explore agent-1: done (7 steps)`), as soon as the session
//!   looks: between the steps of a running turn, or at the idle prompt
//!   ([`announce`], on the poll that also shows other instances' messages).
//! - **The model** gets a marked block (`<background-job …>`,
//!   `<subagent …>`), followed by a line saying it is the harness speaking,
//!   through the channel that already carries what arrives mid-turn —
//!   [`Ui::take_queued`], which the loop drains between steps ([`JobsUi`]
//!   adds the notices to it, the way `PeerUi` adds other instances'
//!   messages). Work that ends while the session is idle leads the next
//!   prompt ([`lead`]) — the user's, under atelier's own loop, where a
//!   finished job does **not** start a turn.
//!
//! Each end is announced once to each of them; where the work is kept (the
//! `bash` module, the roster) keeps count. What the two sources have in
//! common is [`Notice`]: a line, a block, and whether the user has seen the
//! line. Under a CLI backend (Claude, Codex) the same wrapper is in place,
//! so a notice reaches the CLI the way a message typed mid-turn does
//! (handed over while a tool runs, delivered at the turn's next step), or
//! with the next prompt. There the next prompt need not be the user's: a
//! session that is shown an end while it is idle ([`Session::look_at_jobs`])
//! starts a turn for it by itself (see `idle`), as claude does for a
//! background shell of its own.
//!
//! Jobs belong to the process, not to a conversation: a job a subagent
//! started is announced to the main conversation, which is the one still
//! there when it ends.
//!
//! One more thing travels this way, to the user alone: what the approval
//! reviewer decided about a background agent's calls ([`reviewed`]). The
//! verdict was given on the agent's thread, where there is no [`Ui`]; it is
//! shown on the same occasions as the ends are — and when a turn ends — as
//! what a verdict on the session's own call is, an `approval` event where
//! the interface speaks events. A session that ends where nobody will look
//! again shows what is left on its way out (`Session::close_background`).

use std::path::{Path, PathBuf};

use super::subagent::{self, Reviewed, Roster};
use super::{Approval, Session, Ui};
use crate::tools::ask::{Answer, Question};
use crate::tools::bash;

pub(super) use crate::tools::bash::Audience;

/// A piece of background work that ended, as whoever kept it describes it.
pub(super) struct Notice {
    /// One line for the user's transcript.
    pub(super) line: String,
    /// What the model is given: a marked block and the line saying whose
    /// message it is.
    pub(super) block: String,
    /// The user has already been shown [`line`](Self::line).
    pub(super) announced: bool,
}

/// What ended since `audience` was last told: jobs, then agents.
fn notices(agents: &Roster, project: &Path, audience: Audience) -> Vec<Notice> {
    let jobs = bash::notices(audience).into_iter().map(|job| Notice {
        line: job.line(),
        block: job.block(),
        announced: job.announced,
    });
    let workers = crate::workers::jobs::notices(project, audience)
        .into_iter()
        .map(|(summary, announced)| Notice {
            line: format!("Azusa {summary}"),
            block: format!("<azusa-job>{summary}</azusa-job>\nAtelier job update. Use vm_git jobs with the job id to inspect the report."),
            announced,
        });
    jobs.chain(agents.notices(audience))
        .chain(workers)
        .collect()
}

/// Whether `text`, a queued message, is one of the blocks made here rather
/// than something the user typed.
fn is_notice(text: &str) -> bool {
    text.starts_with(bash::NOTICE_OPEN)
        || text.starts_with(subagent::NOTICE_OPEN)
        || text.starts_with("<azusa-job>")
}

/// Show the user what the approval reviewer decided about background
/// agents' calls since the last look: each verdict as one on the session's
/// own call is shown (an `approval` event, a line), after a line saying
/// whose call it was — there was no prompt to say so. Returns whether
/// there was any.
fn reviewed(agents: &Roster, ui: &mut dyn Ui) -> bool {
    let reviews = agents.take_reviews();
    for Reviewed { label, record } in &reviews {
        ui.info(&format!("⤷ the background agent {label} asked to run:"));
        ui.approval_reviewed(record);
    }
    !reviews.is_empty()
}

/// What [`announce`] had to show.
pub(super) struct Shown {
    /// The jobs and agents that ended: the model has yet to hear of them.
    pub(super) ended: usize,
    /// There were verdicts of the approval reviewer.
    reviewed: bool,
}

impl Shown {
    /// Whether there was anything.
    pub(super) fn any(&self) -> bool {
        self.reviewed || self.ended > 0
    }
}

/// Show the user what ended since the last look, without telling the model
/// yet.
pub(super) fn announce(agents: &Roster, project: &Path, ui: &mut dyn Ui) -> Shown {
    // The ends first, the verdicts after: every verdict on a call of an
    // agent whose end is told here is then among them, and shown before it.
    let notices = notices(agents, project, Audience::User);
    let reviewed = reviewed(agents, ui);
    for notice in &notices {
        ui.info(&notice.line);
    }
    Shown {
        ended: notices.len(),
        reviewed,
    }
}

impl Session {
    /// The look an interface takes at the idle prompt: show the user what
    /// ended since the last one ([`announce`]), and keep in mind that the
    /// model has not heard of it — which, under a CLI backend, is reason to
    /// start a turn (see `idle`). Returns whether there was anything.
    pub(super) fn look_at_jobs(&mut self, ui: &mut dyn Ui) -> bool {
        let shown = announce(&self.roster(), &self.root, ui);
        if shown.ended > 0 {
            self.work_ended();
        }
        shown.any()
    }
}

/// The model's notices as queued messages, showing the user the ones they
/// have not seen.
fn blocks(agents: &Roster, project: &Path, ui: &mut dyn Ui) -> Vec<String> {
    let notices = notices(agents, project, Audience::Model);
    reviewed(agents, ui);
    for notice in notices.iter().filter(|n| !n.announced) {
        ui.info(&notice.line);
    }
    notices.into_iter().map(|n| n.block).collect()
}

/// `prompt` with the notices of what ended since the last turn in front of
/// it.
pub(super) fn lead(agents: &Roster, project: &Path, prompt: &str, ui: &mut dyn Ui) -> String {
    let mut input = String::new();
    for block in blocks(agents, project, ui) {
        input.push_str(&block);
        input.push_str("\n\n");
    }
    input.push_str(prompt);
    input
}

/// Wraps the turn's [`Ui`] so the notices of jobs and agents that end while
/// it runs join the messages the user queued — both backends then deliver
/// them to the model at its next step.
pub(super) struct JobsUi<'a> {
    pub(super) inner: &'a mut dyn Ui,
    /// The session's background agents.
    pub(super) agents: &'a Roster,
    pub(super) project: PathBuf,
}

impl Ui for JobsUi<'_> {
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
    fn file_change(&mut self, tool: &str, change: &crate::tools::change::FileChange) {
        self.inner.file_change(tool, change);
    }
    fn turn_end(&mut self) {
        // The verdicts given since the turn's last step, while there is
        // still a turn to show them in.
        reviewed(self.agents, &mut *self.inner);
        self.inner.turn_end();
    }
    fn info(&mut self, text: &str) {
        self.inner.info(text);
    }
    fn activity(&mut self, text: &str) {
        self.inner.activity(text);
    }
    fn progress(&mut self, progress: &crate::oxinfer::progress::Progress, milestone: bool) {
        self.inner.progress(progress, milestone);
    }
    fn ask_approval(&mut self, tool: &str, arguments: &str) -> Approval {
        self.inner.ask_approval(tool, arguments)
    }
    fn unattended(&mut self) -> bool {
        self.inner.unattended()
    }
    fn approval_reviewed(&mut self, review: &crate::permissions::reviewer::Record) {
        self.inner.approval_reviewed(review);
    }
    fn ask_user(&mut self, question: &Question) -> Option<Answer> {
        self.inner.ask_user(question)
    }
    fn notice(&mut self, text: &str) {
        self.inner.notice(text);
    }
    fn subconscious(&mut self, text: &str) {
        self.inner.subconscious(text);
    }
    fn take_queued(&mut self) -> Vec<String> {
        let mut queued = self.inner.take_queued();
        queued.extend(blocks(self.agents, &self.project, &mut *self.inner));
        queued
    }
    fn queued_delivered(&mut self, text: &str) {
        // The end of a job or an agent was shown as its line; only what the
        // user typed is echoed on delivery.
        if !is_notice(text) {
            self.inner.queued_delivered(text);
        }
    }
    fn interrupted(&mut self) -> bool {
        self.inner.interrupted()
    }
    fn command_console(&mut self) -> bool {
        self.inner.command_console()
    }
    fn command_event(&mut self, event: crate::tools::terminal::CommandEvent) {
        self.inner.command_event(event);
    }
    fn command_input(&mut self) -> Vec<crate::tools::terminal::CommandInput> {
        self.inner.command_input()
    }
}
