//! The terminal interface as the host of a shared session: what it does
//! for the remotes attached to it (see [`crate::own::remote`] for the
//! other side of each call, and `docs/sessions.md` for what a remote is).
//!
//! The interface stays what it was — one thread at the keyboard and the
//! screen, the session lent to a worker for the length of a turn — and
//! looks in one more place wherever it looks for a key: the remotes'
//! [inbox](remote::inbox). A line a remote typed is served as a line typed
//! here is ([`at_idle`] hands it to the main loop), a message for the
//! running turn joins the queue the keyboard fills ([`in_turn`]), and what
//! needs the session without being a line — a query, a setting — is
//! answered on the spot. Everything the interface draws it also reports
//! (`remote::event`, next to each draw), and what it asks its user it asks
//! everybody ([`approval_from`], [`answer_from`]).

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;

use serde_json::{Value, json};

use super::{Front, PROMPT, Renderer, TuiUi, build_status};
use crate::agent::{Approval, Session};
use crate::events;
use crate::own::remote::{self, Answered, Asked, Held, Inbound, Snapshot};
use crate::rpc::{self, Failure, Id};
use crate::tools::ask::{Answer, Question};

/// A line a remote sent, to serve as one typed here — and the request to
/// answer once it is known what it was.
pub(super) struct FromRemote {
    pub(super) remote: u64,
    pub(super) id: Id,
    pub(super) how: How,
}

pub(super) enum How {
    /// `turn/start`: a prompt, whatever it looks like, with these images.
    Prompt(Vec<String>),
    /// `command/run`: a line that may be a command. `start`: a prompt is
    /// sent rather than handed back.
    Line { start: bool },
}

impl FromRemote {
    pub(super) fn respond(&self, result: Value) {
        remote::respond(self.remote, &self.id, result);
    }
}

/// The session as it is now, for what remotes are answered without it.
pub(super) fn snapshot(session: &Session) -> Snapshot {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut describe = crate::serve::describe(session, &cwd);
    describe["tools"] = Value::from(session.tool_names());
    Snapshot {
        describe,
        status: crate::serve::status(session, &cwd),
        history: session.transcript(),
        stored: !session.is_cli(),
        codex_thread: session.codex_thread().map(str::to_string),
        claude_session: session.claude_session().map(str::to_string),
    }
}

pub(super) fn publish(session: &Session) {
    remote::publish(|| snapshot(session));
}

/// How often a session looks at whether the atelier on disk is still the
/// one it runs.
const OUTLIVED_CHECK: std::time::Duration = std::time::Duration::from_secs(2);

/// A session outlives the program it was started from: atelier updates
/// itself, or is installed again, while the session goes on. Once the
/// program on disk is another one than this process runs, every front end
/// is told — those there now, and each terminal that attaches later —
/// with what to do about it: `/restart` where the session runs in the
/// background, quitting and starting again where it runs in a terminal.
/// Looked at between turns, now and then.
pub(super) fn outlived(r: &mut Renderer) -> std::io::Result<()> {
    let now = std::time::Instant::now();
    if r.outlived
        .is_some_and(|at| now.duration_since(at) < OUTLIVED_CHECK)
    {
        return Ok(());
    }
    r.outlived = Some(now);
    let Some(what) = crate::update::replaced() else {
        return Ok(());
    };
    let text = match r.front {
        Front::Managed => format!(
            "{what}: /restart starts this session again on it, in the conversation it holds \
             (/restart --force when something is running)"
        ),
        Front::Terminal | Front::Repl => format!(
            "{what}: quit and start `atelier --continue` to go on with this conversation on it"
        ),
    };
    remote::standing(&text);
    match r.front {
        Front::Managed => {}
        Front::Repl => eprintln!("{text}"),
        Front::Terminal => {
            r.push_line(format!("! {text}"), true);
            r.refresh()?;
        }
    }
    Ok(())
}

/// `/restart`, as a line of the session's: `None` when `line` is another
/// one, whether it is forced, or what is wrong with it.
pub(super) fn restart_asked(line: &str) -> Option<Result<bool, String>> {
    let mut words = line.split_whitespace();
    if words.next() != Some("/restart") {
        return None;
    }
    Some(match (words.next(), words.next()) {
        (None, _) => Ok(false),
        (Some("--force" | "-f" | "force"), None) => Ok(true),
        _ => Err("usage: /restart [--force]".to_string()),
    })
}

/// `/restart` where the session is hosted in the background: have the
/// host start it again on the atelier that is installed, in the
/// conversation it holds. `by`: the remote that asked. Agreed to, the
/// session is on its way out (`own::yielding`); the error says why it was
/// not — something would be interrupted, and it was not forced.
pub(super) fn restart(session: &Session, by: Option<u64>, force: bool) -> Result<(), String> {
    // Where it goes on from is what the session holds now.
    publish(session);
    remote::restart(by, force).map_err(|failure| failure.message)
}

/// How often a session with no terminal looks at whether it has been left
/// alone for as long as `[session] idle_exit` allows.
const UNATTENDED_CHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// `[session] idle_exit`, for a session with no terminal that is idle:
/// whether it is to end by itself now — nobody attached to it, nothing
/// running in it and nothing waiting to, for as long as the setting says
/// (see [`remote::unattended`]). The session is then on its way out, as
/// one that was asked to end, and the next one in the directory is told
/// what became of it. The setting is read each time, so a change of it
/// (`/config`, `/trust`) counts at once; a value that is no time is said to
/// the next front end, once, and the session stays.
pub(super) fn unattended(r: &mut Renderer, session: &Session) -> bool {
    let now = std::time::Instant::now();
    if (r.unattended.0).is_some_and(|at| now.duration_since(at) < UNATTENDED_CHECK) {
        return false;
    }
    r.unattended.0 = Some(now);
    let after = match session.layered().session.idle_exit() {
        Ok(after) => {
            r.unattended.1 = None;
            after
        }
        Err(why) => {
            if r.unattended.1.as_deref() != Some(why.as_str()) {
                r.greeting.push(format!("! {why}"));
                r.unattended.1 = Some(why);
            }
            None
        }
    };
    if !remote::unattended(after, session.standing_work()) {
        return false;
    }
    if let (Some(after), Ok(root)) = (after, std::env::current_dir()) {
        crate::own::idle_exit_noted(&root, after);
    }
    true
}

/// The conversation the session holds, for whether a command replaced it
/// (see [`Held::replaced_by`]): the remotes are told by the hub, which
/// compares what is published, and this terminal by its own loop.
pub(super) fn held(session: &Session) -> Held {
    Held {
        conversation: session.conversation_id().map(str::to_string),
        empty: session.transcript().is_empty(),
    }
}

/// The end of the conversation the session holds, as `session/history`
/// answers with it: what a terminal shows of a conversation it was not
/// there for.
pub(super) fn last_items(session: &Session) -> Value {
    let page = crate::serve::history::Page::parse(&json!({ "limit": super::client::HISTORY }));
    let mut history = match page {
        Ok(page) => page.cut(session.transcript()),
        Err(_) => json!({}),
    };
    history["stored"] = Value::Bool(!session.is_cli());
    history
}

/// One line of the transcript for a remote that came or went.
fn came_or_went(r: &mut Renderer, inbound: &Inbound) -> bool {
    match inbound {
        Inbound::Joined { remote, name } => {
            r.push_line(format!("· remote {remote} attached ({name})"), true);
        }
        Inbound::Left { remote } => r.push_line(format!("· remote {remote} detached"), true),
        _ => return false,
    }
    true
}

/// Note the remotes that came or went, as far as that is the next thing
/// to look at: before what the session says by itself, which they were
/// there for — the transcript has both in the order they happened.
pub(super) fn note_remotes(r: &mut Renderer) {
    r.inbox.extend(remote::inbox());
    let mut any = false;
    while matches!(
        r.inbox.front(),
        Some(Inbound::Joined { .. } | Inbound::Left { .. })
    ) {
        if let Some(inbound) = r.inbox.pop_front() {
            any |= came_or_went(r, &inbound);
        }
    }
    if any {
        let _ = r.refresh();
    }
}

/// What remotes asked for while the session is idle. Returns the first
/// line among it that is to be served as typed; what follows it waits in
/// `r.inbox` for the next look.
pub(super) fn at_idle(
    r: &mut Renderer,
    session: &mut Session,
    turn: u32,
) -> Option<(String, FromRemote)> {
    r.inbox.extend(remote::inbox());
    while let Some(inbound) = r.inbox.pop_front() {
        if came_or_went(r, &inbound) {
            let _ = r.refresh();
            continue;
        }
        match inbound {
            Inbound::Prompt {
                remote,
                id,
                text,
                images,
            } => {
                let how = How::Prompt(images);
                return Some((text, FromRemote { remote, id, how }));
            }
            Inbound::Line {
                remote,
                id,
                line,
                start,
            } => {
                let how = How::Line { start };
                return Some((line, FromRemote { remote, id, how }));
            }
            // The turn it was for ended first: it is a prompt of its own,
            // as a line still queued here at the end of a turn is.
            Inbound::Steer { remote, text } => {
                r.enqueue_from(text, remote);
                let _ = r.refresh();
            }
            Inbound::Interrupt { .. } => {}
            // Free again before the answer goes, so that whoever reads it
            // can ask for the next thing at once.
            Inbound::Query { remote, id, query } => {
                let result = query.answer(session);
                remote::release();
                remote::respond(remote, &id, result);
            }
            Inbound::Settings {
                remote,
                id,
                set,
                params,
            } => {
                let root = std::env::current_dir().unwrap_or_default();
                let result = if set {
                    crate::settings_api::set(session, &root, &params)
                } else {
                    Ok(crate::settings_api::get(session, &root))
                };
                if set {
                    // A setting changes what the strip shows, and what the
                    // remotes are told the session is.
                    r.status = build_status(session, turn);
                    publish(session);
                    let _ = r.refresh();
                }
                remote::release();
                match result {
                    Ok(result) => remote::respond(remote, &id, result),
                    Err(failure) => remote::fail(remote, &id, failure),
                }
            }
            // What the `/workers` screen of this terminal reads, for the
            // same screen at a remote.
            Inbound::Workers { remote, id, view } => {
                let mut ui = TuiUi { r: &mut *r };
                let result = crate::serve::workers::read(session, view.as_ref(), &mut ui);
                r.status = build_status(session, turn);
                let _ = r.refresh();
                remote::release();
                match result {
                    Ok(result) => remote::respond(remote, &id, result),
                    Err(failure) => remote::fail(remote, &id, failure),
                }
            }
            // The turn it was asked of ended first: what it left queued is
            // what there is to drop.
            Inbound::Unsteer { remote, id, turn } => unsteer(r, remote, &id, turn),
            Inbound::StopLoops { remote, id } => {
                let stopped = session.stop_loops(&mut TuiUi { r: &mut *r });
                let _ = r.refresh();
                remote::release();
                remote::respond(remote, &id, json!({ "stopped": stopped }));
            }
            Inbound::Joined { .. } | Inbound::Left { .. } => {}
        }
    }
    None
}

/// Tell the remotes that what waited for the turn is gone, and at whose
/// word (`None`: this terminal's): one of them may have queued it.
pub(super) fn dropped_event(count: usize, by: Option<u64>) {
    remote::event(
        "dropped",
        || json!({ "count": count, "by": remote::origin(by) }),
    );
}

/// `turn/unsteer`: Ctrl-C on an empty line at a remote, where it drops
/// what waits for the turn.
fn unsteer(r: &mut Renderer, remote: u64, id: &Id, turn: u64) {
    let dropped = r.clear_queue();
    if dropped > 0 {
        let line = format!("! dropped {dropped} queued message(s) (asked at remote {remote})");
        r.push_line(line, true);
        let _ = r.refresh();
        dropped_event(dropped, Some(remote));
    }
    remote::respond(remote, id, json!({ "turn": turn, "dropped": dropped }));
}

/// What remotes asked for while a turn runs: messages for it join the
/// queue, an interrupt is Ctrl-C, and what needs the session is refused —
/// the session is the turn's.
pub(super) fn in_turn(
    r: &mut Renderer,
    answers: &Sender<Approval>,
    replies: &Sender<Answer>,
) -> bool {
    let inbound: VecDeque<Inbound> = remote::inbox().into();
    let any = !inbound.is_empty();
    for inbound in inbound {
        if came_or_went(r, &inbound) {
            continue;
        }
        match inbound {
            Inbound::Steer { remote, text } => r.enqueue_from(text, remote),
            Inbound::Interrupt { remote } => {
                // What the turn waits on is answered as Ctrl-C answers it.
                if std::mem::take(&mut r.approval_pending) {
                    let _ = answers.send(Approval::Deny);
                }
                if r.question.take().is_some() {
                    let _ = replies.send(Answer::Declined);
                }
                if !r.stop.swap(true, Ordering::Relaxed) {
                    r.commit_pending_if_any();
                    r.push_line(format!("! stopping… (asked at remote {remote})"), true);
                }
            }
            Inbound::Prompt { remote, id, .. }
            | Inbound::Line { remote, id, .. }
            | Inbound::Query { remote, id, .. }
            | Inbound::Settings { remote, id, .. } => remote::fail_busy(remote, &id),
            Inbound::Unsteer { remote, id, turn } => unsteer(r, remote, &id, turn),
            Inbound::Workers { remote, id, .. } | Inbound::StopLoops { remote, id } => {
                remote::fail_busy(remote, &id);
            }
            Inbound::Joined { .. } | Inbound::Left { .. } => {}
        }
    }
    any
}

/// The line a remote typed, as the owner's transcript shows it.
pub(super) fn echo(r: &mut Renderer, line: &str, remote: u64) {
    r.push_line(format!("{PROMPT}{line}  ← remote {remote}"), false);
}

/// Refuse a remote's line that could not be served.
pub(super) fn refuse(from: &FromRemote, why: String) {
    let failure = Failure::new(rpc::code::INTERNAL_ERROR, why);
    remote::release();
    remote::fail(from.remote, &from.id, failure);
}

pub(super) fn decision(approval: &Approval) -> &'static str {
    match approval {
        Approval::Once => "once",
        Approval::Always => "always",
        Approval::Deny => "deny",
    }
}

/// How an approval went, in words for the transcript.
pub(super) fn verdict(approval: &Approval) -> &'static str {
    match approval {
        Approval::Once => "allowed once",
        Approval::Always => "allowed, and from now on",
        Approval::Deny => "denied",
    }
}

/// The `approval/request` for a call, as `serve` sends it.
pub(super) fn approval_params(tool: &str, arguments: &str) -> Value {
    json!({
        "tool": tool,
        "arguments": events::arguments(arguments),
        "risk": crate::risk::signals(tool, arguments),
    })
}

/// A remote's answer to an approval put to all, if one has come: the first
/// that is a decision. An answer that is none is no answer; the prompt
/// stays up for everybody.
pub(super) fn approval_from(asked: &Asked) -> Option<(u64, Approval)> {
    while let Ok((remote, answer)) = asked.answers.try_recv() {
        let Answered::Result(answer) = answer else {
            continue;
        };
        let approval = match answer["decision"].as_str() {
            Some("once") => Approval::Once,
            Some("always") => Approval::Always,
            Some("deny") => Approval::Deny,
            _ => continue,
        };
        return Some((remote, approval));
    }
    None
}

/// The same for a question.
pub(super) fn answer_from(asked: &Asked, question: &Question) -> Option<(u64, Answer)> {
    while let Ok((remote, answer)) = asked.answers.try_recv() {
        let Answered::Result(answer) = answer else {
            continue;
        };
        if answer["declined"] == true {
            return Some((remote, Answer::Declined));
        }
        if let Ok(answer) = events::answer(&answer, question) {
            return Some((remote, answer));
        }
    }
    None
}

/// An answer as `request/cancelled` carries it to the front ends that did
/// not give it, and in words for the transcript.
pub(super) fn answer_given(answer: &Answer) -> (Value, String) {
    match answer {
        Answer::Labels(labels) => (json!({ "labels": labels }), labels.join(", ")),
        Answer::Text(text) => (json!({ "text": text }), text.clone()),
        Answer::Declined => (json!({ "declined": true }), "declined".to_string()),
    }
}

/// [`TuiUi`]'s approval prompt between turns, where the keyboard is read
/// here: the keys, and the remotes' answers, whichever comes first.
pub(super) fn ask_approval(ui: &mut TuiUi<'_>, tool: &str, arguments: &str) -> Approval {
    use super::term::Event;
    let asked = remote::request("approval/request", || approval_params(tool, arguments));
    let settle = |by: Option<u64>, approval: &Approval| {
        if let Some(asked) = &asked {
            remote::settle(asked.id, by, json!({ "decision": decision(approval) }));
        }
    };
    // Said in the strip, and in the title of a screen that is up, as an
    // approval a turn waits for is.
    ui.r.approval_pending = true;
    let approval = loop {
        if let Some((remote, approval)) = asked.as_ref().and_then(approval_from) {
            settle(Some(remote), &approval);
            let line = format!("  ↳ {} at remote {remote}", verdict(&approval));
            ui.r.push_line(line, true);
            break approval;
        }
        match ui.r.poll(super::KEY_POLL) {
            Ok(Some(Event::Key(k))) => {
                if let Some(approval) = super::approval_key(k) {
                    settle(None, &approval);
                    break approval;
                }
            }
            Ok(_) => {}
            Err(_) => {
                settle(None, &Approval::Deny);
                break Approval::Deny;
            }
        }
    };
    ui.r.approval_pending = false;
    let _ = ui.r.refresh();
    approval
}

/// The same for a question asked between turns.
pub(super) fn ask_user(ui: &mut TuiUi<'_>, question: &Question) -> Option<Answer> {
    use super::term::Event;
    let asked = remote::request("question/request", || events::question(question));
    let settle = |by: Option<u64>, answer: &Answer| {
        if let Some(asked) = &asked {
            remote::settle(asked.id, by, json!({ "answer": answer_given(answer).0 }));
        }
    };
    ui.r.ask(question.clone());
    loop {
        let _ = ui.r.refresh();
        let from_remote = asked.as_ref().and_then(|a| answer_from(a, question));
        if let Some((remote, answer)) = from_remote {
            settle(Some(remote), &answer);
            ui.r.question = None;
            let line = format!(
                "  ↳ answered at remote {remote}: {}",
                answer_given(&answer).1
            );
            ui.r.push_line(line, true);
            let _ = ui.r.refresh();
            return Some(answer);
        }
        match ui.r.poll(super::KEY_POLL) {
            Ok(Some(Event::Key(k))) => {
                if let Some(answer) = super::question_key(ui.r, k) {
                    settle(None, &answer);
                    let _ = ui.r.refresh();
                    return Some(answer);
                }
            }
            Ok(_) => {}
            Err(_) => {
                ui.r.question = None;
                settle(None, &Answer::Declined);
                return Some(Answer::Declined);
            }
        }
    }
}
