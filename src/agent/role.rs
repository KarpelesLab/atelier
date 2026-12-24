//! A session with a role of its own.
//!
//! The Manager agent (see `manager::agent`) is a session like any other —
//! the same loop, the same backends, the same approvals and hooks, a
//! conversation that is saved and resumed — which is nobody's coding
//! session: it speaks from a prompt of its own and works with the tools it
//! was opened with. Unlike a standalone run (see `standalone`) it is a
//! conversation, and it runs in the mode it was given, not read-only.
//!
//! What a role changes, and all it changes:
//!
//! - **The system prompt** is the role's, in place of the coding agent's
//!   (see `prompt`). A CLI backend is launched to speak from it too
//!   ([`Session::cli_role`]): claude with the role as its system prompt,
//!   Codex with the role as its developer instructions — in place of what
//!   atelier tells a CLI about a coding session, which names tools this
//!   session does not have.
//! - **The CLI's own tools** are no part of it: the session works with the
//!   tools atelier relays to the CLI, which are the role's. The CLI is
//!   launched without its own where it can be (claude with none of its
//!   built-in tools, Codex with its native tools switched off, in a
//!   read-only sandbox that grants no escalation — see `claude` and
//!   `codex`), and one that asks leave all the same is refused
//!   ([`NO_NATIVE_TOOLS`]).
//! - **News** ([`Session::set_news`]): something the role brings the
//!   session while it is idle, which starts a turn through the same seam a
//!   peer's wake does (see `idle`), and is bounded as that is — a number of
//!   turns in a row, counted from the user's last word. The number is asked
//!   for each time there is news ([`News::cap`]), so whoever sets it is
//!   obeyed by the session that is running; news it holds back is said to
//!   be waiting, once, and kept for after the user's next word.
//!
//! Which tools the session has, and which settings it reads, is decided by
//! whoever opens it (`app::open_role`).

use std::time::{Duration, Instant};

use super::{Session, Ui};
use crate::permissions::Mode;

/// What a CLI backend is told when it asks leave for a tool of its own in
/// a session with a role.
pub(super) const NO_NATIVE_TOOLS: &str = "This session works with the tools atelier gives it \
                                          (mcp__atelier__*) and no others: this one is refused.";

/// What a CLI backend is told after the role it is launched to speak from:
/// where its tools come from, and what the block is that may lead a
/// message. (atelier's own loop says as much with its tool list and its
/// system message.)
const CLI_NOTE: &str = "\
You are reached through atelier. The tools your instructions name are the \
tools of its MCP server, `atelier`, and they are the only tools this session \
has. A user message may begin with an <atelier-context> block that atelier \
gathered just before sending it; the user did not type it.";

/// What a role brings an idle session: something to tell the model, which
/// starts a turn. All three are asked from the idle tick, and none may
/// block.
pub(crate) struct News {
    /// Whether there is something to tell. Asked at every idle tick.
    pub waiting: Box<dyn Fn() -> bool + Send>,
    /// Hand over what there is to tell: the prompt of the turn that then
    /// starts. Asked only when a turn may start; until then the news stays
    /// where it is.
    pub take: Box<dyn FnMut() -> Option<String> + Send>,
    /// How many turns news may start between two words of the user's, as
    /// that stands now: asked each time there is something to tell, not
    /// once — and, while it holds news back, every [`HELD_RECHECK`].
    pub cap: Box<dyn Fn() -> Cap + Send>,
}

/// How long news that the cap holds back waits before the cap is asked
/// again. An idle session looks several times a second, the cap may be a
/// file to read, and news can be held for days.
const HELD_RECHECK: Duration = Duration::from_secs(1);

/// The most turns a role's news may start between two words of the user's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cap {
    pub turns: u32,
    /// What sets it, for saying which limit holds news back: `[manager]
    /// wake_max = 3`.
    pub set_by: String,
}

/// Whether a role still expects news: something it started is under way
/// elsewhere, or there is news it has not told yet. A session that is
/// waiting like that is not idle for good (`[session] idle_exit`). It must
/// not block.
pub(crate) type Expecting = Box<dyn Fn() -> bool + Send>;

/// A session's role (see the module docs).
pub(super) struct Role {
    system: String,
    news: Option<News>,
    expecting: Option<Expecting>,
    /// Turns its news started since the user last said anything.
    started: u32,
    /// News is waiting that the cap holds back, and that was said.
    held: bool,
    /// When the cap last held news back (see [`HELD_RECHECK`]).
    asked: Option<Instant>,
}

impl Role {
    /// The system prompt of atelier's own loop.
    pub(super) fn system(&self) -> &str {
        &self.system
    }

    /// What a CLI backend is launched to speak from: the role, then what
    /// reaching it through atelier means.
    fn for_cli(&self) -> String {
        format!("{}\n\n{CLI_NOTE}", self.system.trim_end())
    }
}

impl Session {
    /// Give this session a role: it speaks from `system` and runs in
    /// `mode`, whatever the configured default. See the module docs.
    #[cfg_attr(not(all(unixlike, tui)), allow(dead_code))]
    pub(crate) fn take_role(&mut self, system: String, mode: Mode) {
        self.set_mode(mode);
        // The background reviewer reads a coding turn's changes.
        self.review_enabled = false;
        self.role = Some(Role {
            system,
            news: None,
            expecting: None,
            started: 0,
            held: false,
            asked: None,
        });
    }

    /// The system text a CLI backend is launched with when this session has
    /// a role — which also says the CLI's own tools are not to be offered.
    /// `None` for a session without one: the CLI speaks from its own
    /// prompt, with what atelier adds for a coding session.
    pub(super) fn cli_role(&self) -> Option<String> {
        self.role.as_ref().map(Role::for_cli)
    }

    /// Let `news` start turns in this session while it is idle, as many
    /// between two words of the user's as its cap says. For a session with
    /// a role only.
    #[cfg_attr(not(all(unixlike, tui)), allow(dead_code))]
    pub(crate) fn set_news(&mut self, news: News) {
        if let Some(role) = &mut self.role {
            role.news = Some(news);
        }
    }

    /// Let `expecting` say whether the role of this session still waits
    /// for news ([`Expecting`]). For a session with a role only.
    #[cfg_attr(not(all(unixlike, tui)), allow(dead_code))]
    pub(crate) fn set_expecting(&mut self, expecting: Expecting) {
        if let Some(role) = &mut self.role {
            role.expecting = Some(expecting);
        }
    }

    /// Whether the role of this session still waits for news.
    pub(super) fn role_expects_news(&self) -> bool {
        self.role
            .as_ref()
            .and_then(|role| role.expecting.as_ref())
            .is_some_and(|expecting| expecting())
    }

    /// Start a turn for what the role has to tell, if it has something and
    /// the cap leaves room: the prompt of that turn. News that finds the
    /// cap reached stays where it is, for after the user's next word — and
    /// is said to be waiting, once, so that a session that has gone quiet
    /// is not taken for one with nothing to tell.
    pub(super) fn role_news(&mut self, ui: &mut dyn Ui) -> Option<String> {
        let role = self.role.as_mut()?;
        let news = role.news.as_mut()?;
        if !(news.waiting)() {
            role.held = false;
            return None;
        }
        // (What it held back a moment ago, it still does.)
        if role.held && role.asked.is_some_and(|at| at.elapsed() < HELD_RECHECK) {
            return None;
        }
        // Asked now, not when the session was opened: whoever lowers it
        // while the session runs is obeyed from this turn on.
        let cap = (news.cap)();
        if role.started >= cap.turns {
            role.asked = Some(Instant::now());
            if !std::mem::replace(&mut role.held, true) {
                ui.info(&match cap.turns {
                    0 => format!("⏰ news is waiting and starts no turn: {}", cap.set_by),
                    _ => format!(
                        "⏰ news is waiting and starts no turn: {} without you, which is as \
                         many as may be ({}). It is told after your next word",
                        match role.started {
                            1 => "1 turn was started".to_string(),
                            n => format!("{n} turns were started"),
                        },
                        cap.set_by
                    ),
                });
            }
            return None;
        }
        role.held = false;
        let told = (news.take)()?;
        role.started += 1;
        let first: String = (told.lines().next().unwrap_or_default().chars())
            .take(200)
            .collect();
        let held = match role.started >= cap.turns {
            true => ": what comes next waits for your word",
            false => "",
        };
        ui.info(&format!(
            "⏰ {first} ({} of {} without you{held})",
            role.started, cap.turns
        ));
        Some(told)
    }

    /// The user said something: what the role starts from here counts from
    /// nothing again.
    pub(super) fn role_heard_user(&mut self) {
        if let Some(role) = &mut self.role {
            role.started = 0;
            role.held = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::{Quiet, scratch_session};
    use std::sync::{Arc, Mutex};

    /// A role replaces the coding prompt, and a CLI is launched to speak
    /// from it too — told once, not again in the context of a message.
    #[test]
    fn a_role_is_what_the_session_speaks_from() {
        let (mut session, root) = scratch_session("role-prompt");
        assert!(!session.system_message().contains("SUPERVISE"));
        assert_eq!(session.cli_role(), None);
        session.take_role("SUPERVISE the sessions.\n".into(), Mode::AutoEdit);
        assert_eq!(session.mode(), Mode::AutoEdit);
        let system = session.system_message();
        assert!(system.starts_with("SUPERVISE the sessions."), "{system}");
        assert!(!system.contains("AI coding assistant"), "{system}");
        let told = session.cli_role().expect("a role for the CLI");
        let (role, note) = told.split_once("\n\n").expect("the role, then a note");
        assert_eq!(role, "SUPERVISE the sessions.");
        assert!(
            note.starts_with("You are reached through atelier."),
            "{note}"
        );
        assert!(note.contains("<atelier-context>"), "{note}");
        let context = session.gather_context().unwrap_or_default();
        assert!(!context.contains("SUPERVISE"), "{context}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What a test tells the session, and the cap it sets for it.
    #[derive(Clone, Default)]
    struct Wire {
        queue: Arc<Mutex<Vec<String>>>,
        cap: Arc<Mutex<u32>>,
        /// How many times the cap was asked for.
        asked: Arc<Mutex<u32>>,
    }

    /// As if news had been held back for [`HELD_RECHECK`].
    fn later(session: &mut Session) {
        session.role.as_mut().unwrap().asked = None;
    }

    impl Wire {
        fn news(&self) -> News {
            let (waiting, take, cap) = (self.clone(), self.clone(), self.clone());
            News {
                waiting: Box::new(move || !waiting.queue.lock().unwrap().is_empty()),
                take: Box::new(move || take.queue.lock().unwrap().pop()),
                cap: Box::new(move || {
                    *cap.asked.lock().unwrap() += 1;
                    let turns = *cap.cap.lock().unwrap();
                    Cap {
                        turns,
                        set_by: format!("cap = {turns}"),
                    }
                }),
            }
        }

        fn tell(&self, text: &str) {
            self.queue.lock().unwrap().push(text.to_string());
        }

        fn cap(&self, turns: u32) {
            *self.cap.lock().unwrap() = turns;
        }

        fn waiting(&self) -> usize {
            self.queue.lock().unwrap().len()
        }

        fn asked(&self) -> u32 {
            *self.asked.lock().unwrap()
        }
    }

    /// News starts turns while the session is idle, never under the user's
    /// fingers, and only so many in a row.
    #[test]
    fn news_starts_turns_up_to_its_cap() {
        let (mut session, root) = scratch_session("role-news");
        let mut ui = Quiet::default();
        let wire = Wire::default();
        wire.cap(2);
        // Without a role there is nobody to tell.
        session.set_news(wire.news());
        wire.tell("lost");
        assert!(session.idle_tick(false, &mut ui).is_none());
        wire.queue.lock().unwrap().clear();

        session.take_role("role".into(), Mode::AutoEdit);
        session.set_news(wire.news());
        assert!(session.idle_tick(false, &mut ui).is_none());
        wire.tell("[news] api finished\nits card");
        assert!(session.idle_tick(true, &mut ui).is_none());
        let started = session.idle_tick(false, &mut ui);
        assert_eq!(started.as_deref(), Some("[news] api finished\nits card"));
        assert_eq!(
            ui.infos.last().unwrap(),
            "⏰ [news] api finished (1 of 2 without you)"
        );
        wire.tell("two");
        assert!(session.idle_tick(false, &mut ui).is_some());
        assert!(ui.infos.last().unwrap().ends_with("waits for your word)"));
        // The cap: what comes next is kept, said to be waiting — once —
        // and told after the user spoke.
        wire.tell("three");
        let said = ui.infos.len();
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert_eq!(wire.waiting(), 1);
        assert_eq!(
            ui.infos.last().unwrap(),
            "⏰ news is waiting and starts no turn: 2 turns were started without you, which is \
             as many as may be (cap = 2). It is told after your next word"
        );
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert_eq!(ui.infos.len(), said + 1);
        session.user_typed();
        assert_eq!(session.idle_tick(false, &mut ui).as_deref(), Some("three"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The cap is the one in force when there is news, not the one the
    /// session was opened under: lowered, it holds the next news back;
    /// raised, it lets go of what it held.
    #[test]
    fn the_cap_on_news_is_asked_each_time_there_is_some() {
        let (mut session, root) = scratch_session("role-cap");
        let mut ui = Quiet::default();
        let wire = Wire::default();
        wire.cap(5);
        session.take_role("role".into(), Mode::AutoEdit);
        session.set_news(wire.news());
        wire.tell("one");
        assert_eq!(session.idle_tick(false, &mut ui).as_deref(), Some("one"));
        assert!(ui.infos.last().unwrap().ends_with("(1 of 5 without you)"));

        // Lowered to nothing while the session runs: no turn starts.
        wire.cap(0);
        wire.tell("two");
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert_eq!(
            ui.infos.last().unwrap(),
            "⏰ news is waiting and starts no turn: cap = 0"
        );
        // Not even after the user's word.
        session.user_typed();
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert_eq!(wire.waiting(), 1);
        assert_eq!(
            ui.infos.last().unwrap(),
            "⏰ news is waiting and starts no turn: cap = 0"
        );

        // Raised again: what was held is told, and counted from there —
        // at the next look at the cap, which is not every look at the news.
        wire.cap(1);
        let asked = wire.asked();
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert_eq!(wire.asked(), asked);
        later(&mut session);
        assert_eq!(session.idle_tick(false, &mut ui).as_deref(), Some("two"));
        assert!(
            ui.infos
                .last()
                .unwrap()
                .ends_with("(1 of 1 without you: what comes next waits for your word)")
        );
        wire.tell("three");
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert!(
            ui.infos
                .last()
                .unwrap()
                .contains("1 turn was started without you"),
            "{:?}",
            ui.infos.last()
        );
        wire.cap(2);
        later(&mut session);
        assert_eq!(session.idle_tick(false, &mut ui).as_deref(), Some("three"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
