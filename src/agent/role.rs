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
//!   turns in a row, counted from the user's last word.
//!
//! Which tools the session has, and which settings it reads, is decided by
//! whoever opens it (`app::open_role`).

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

/// What a role brings an idle session: asked at every idle tick, it hands
/// over what to tell the model when there is something — the prompt of the
/// turn that then starts — and keeps it otherwise. It must not block.
pub(crate) type News = Box<dyn FnMut() -> Option<String> + Send>;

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
    /// Turns its news may start between two words of the user's.
    news_max: u32,
    /// Turns its news started since the user last said anything.
    started: u32,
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
            news_max: 0,
            started: 0,
        });
    }

    /// The system text a CLI backend is launched with when this session has
    /// a role — which also says the CLI's own tools are not to be offered.
    /// `None` for a session without one: the CLI speaks from its own
    /// prompt, with what atelier adds for a coding session.
    pub(super) fn cli_role(&self) -> Option<String> {
        self.role.as_ref().map(Role::for_cli)
    }

    /// Let `news` start turns in this session while it is idle, at most
    /// `max` of them between two words of the user's. For a session with a
    /// role only.
    #[cfg_attr(not(all(unixlike, tui)), allow(dead_code))]
    pub(crate) fn set_news(&mut self, news: News, max: u32) {
        if let Some(role) = &mut self.role {
            role.news = Some(news);
            role.news_max = max;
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
    /// cap reached stays where it is, for after the user's next word.
    pub(super) fn role_news(&mut self, ui: &mut dyn Ui) -> Option<String> {
        let role = self.role.as_mut()?;
        if role.started >= role.news_max {
            return None;
        }
        let told = (role.news.as_mut()?)()?;
        role.started += 1;
        let first: String = (told.lines().next().unwrap_or_default().chars())
            .take(200)
            .collect();
        let held = match role.started == role.news_max {
            true => ": what comes next waits for your word",
            false => "",
        };
        ui.info(&format!(
            "⏰ {first} ({} of {} without you{held})",
            role.started, role.news_max
        ));
        Some(told)
    }

    /// The user said something: what the role starts from here counts from
    /// nothing again.
    pub(super) fn role_heard_user(&mut self) {
        if let Some(role) = &mut self.role {
            role.started = 0;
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

    /// News starts turns while the session is idle, never under the user's
    /// fingers, and only so many in a row.
    #[test]
    fn news_starts_turns_up_to_its_cap() {
        let (mut session, root) = scratch_session("role-news");
        let mut ui = Quiet::default();
        let queue = Arc::new(Mutex::new(Vec::<String>::new()));
        let news = {
            let queue = Arc::clone(&queue);
            Box::new(move || queue.lock().unwrap().pop())
        };
        // Without a role there is nobody to tell.
        session.set_news(news.clone(), 2);
        queue.lock().unwrap().push("lost".into());
        assert!(session.idle_tick(false, &mut ui).is_none());
        queue.lock().unwrap().clear();

        session.take_role("role".into(), Mode::AutoEdit);
        session.set_news(news, 2);
        assert!(session.idle_tick(false, &mut ui).is_none());
        let tell = |text: &str| queue.lock().unwrap().push(text.to_string());
        tell("[news] api finished\nits card");
        assert!(session.idle_tick(true, &mut ui).is_none());
        let started = session.idle_tick(false, &mut ui);
        assert_eq!(started.as_deref(), Some("[news] api finished\nits card"));
        assert_eq!(
            ui.infos.last().unwrap(),
            "⏰ [news] api finished (1 of 2 without you)"
        );
        tell("two");
        assert!(session.idle_tick(false, &mut ui).is_some());
        assert!(ui.infos.last().unwrap().ends_with("waits for your word)"));
        // The cap: what comes next is kept, and told after the user spoke.
        tell("three");
        assert!(session.idle_tick(false, &mut ui).is_none());
        assert_eq!(queue.lock().unwrap().len(), 1);
        session.user_typed();
        assert_eq!(session.idle_tick(false, &mut ui).as_deref(), Some("three"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
