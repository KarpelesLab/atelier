//! The full screens of the terminal that owns the session: the settings
//! (`/config`, [`super::config`]) and the review of the workers' jobs and
//! results (`/workers`, [`super::workers`]).
//!
//! A screen takes the terminal — the alternate screen — but not the
//! interface. The session is shared (see [`super::host`]), and what its
//! remotes ask must not wait for somebody to press Esc here. So a screen
//! is a state of the [`Renderer`] rather than a loop of its own:
//!
//! - Wherever the interface reads its keyboard ([`Renderer::poll`]), the
//!   keys are the screen's while one is up ([`poll`]), and the caller gets
//!   none.
//! - Nothing is drawn on the normal screen meanwhile
//!   ([`Renderer::refresh`]): the lines wait, in their order, and are the
//!   transcript the user finds when the screen comes down.
//! - The idle loop and the turn's pump run as they always do. A remote's
//!   request is answered, the turn one starts runs, and the screen's title
//!   says what goes on behind it — a turn, a prompt that waits for an
//!   answer — as a remote's screen does (see [`super::config::Behind`]).
//!
//! What a screen needs of the session it cannot take from here, where the
//! session may be lent to a turn: it leaves word, and the idle loop does it
//! at its next look ([`settle`]). The settings a screen was left with are
//! applied and saved; the list or the report the review screen asked for
//! is read — on the normal screen, where what the reading asks about can
//! be answered — and the screen goes up again.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;

use super::config::{Editing, ScreenGuard};
use super::term::{self, Event, Key};
use super::workers::{Review, Step};
use super::{Renderer, TuiUi, build_status, host};
use crate::agent::{Session, Ui};

/// The alternate screen is this process's now. For the hook that puts the
/// terminal back when the process is made to exit ([`forced_exit`]): no
/// guard is dropped then.
static UP: AtomicBool = AtomicBool::new(false);

/// What to write to the terminal when the process is made to exit without
/// unwinding: out of the alternate screen, if a screen was up.
pub(super) fn forced_exit() -> &'static str {
    match UP.load(Ordering::Relaxed) {
        true => term::LEAVE_ALT_SCREEN,
        false => "",
    }
}

/// The alternate screen, for as long as a screen is up.
struct Guard {
    _screen: ScreenGuard,
}

impl Guard {
    fn enter() -> io::Result<Self> {
        let screen = ScreenGuard::enter()?;
        UP.store(true, Ordering::Relaxed);
        Ok(Self { _screen: screen })
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        UP.store(false, Ordering::Relaxed);
    }
}

enum Screen {
    Config(Editing),
    Workers(Review),
}

/// A screen that is up.
pub(super) struct Up {
    screen: Screen,
    /// What the review screen asked to have read, which [`settle`] reads
    /// once the session is free.
    want: Option<Step>,
    guard: Guard,
}

/// What a key leaves of the screen.
enum After {
    /// It is still up.
    Stay,
    /// It was closed.
    Close,
    /// It was closed on an action, which is this line for the user to
    /// look at and send.
    Fill(String),
}

impl Up {
    fn draw(&mut self) -> io::Result<()> {
        match &mut self.screen {
            Screen::Config(editing) => editing.draw(),
            Screen::Workers(review) => review.draw(),
        }
    }

    /// Returns whether the title changed.
    fn note(&mut self, note: Option<String>) -> bool {
        match &mut self.screen {
            Screen::Config(editing) => editing.note(note),
            Screen::Workers(review) => review.note(note),
        }
    }

    fn key(&mut self, k: Key) -> After {
        match &mut self.screen {
            Screen::Config(editing) => match editing.key(k) {
                true => After::Close,
                false => After::Stay,
            },
            Screen::Workers(review) => match review.key(k) {
                None => After::Stay,
                Some(Step::Close) => After::Close,
                Some(Step::Fill(command)) => After::Fill(command),
                Some(step @ (Step::Refresh(_) | Step::Open { .. })) => {
                    self.want = Some(step);
                    After::Stay
                }
            },
        }
    }
}

/// What goes on behind the screen, for its title.
fn behind(r: &Renderer) -> Option<String> {
    let reading = r.screen.as_ref().is_some_and(|up| up.want.is_some());
    let note = if r.approval_pending || r.question.is_some() {
        "⚠ the session waits for your answer: leave this screen to give it"
    } else if r.command.as_ref().is_some_and(|c| c.wants_input) {
        "⌨ a command waits for input: leave this screen to type to it"
    } else if r.working.is_some() && reading {
        "a turn is running: what you asked for is read when it ends"
    } else if r.working.is_some() {
        "a turn is running"
    } else {
        return None;
    };
    Some(note.to_string())
}

/// Put `screen` up over the normal screen as it stands.
fn raise(r: &mut Renderer, screen: Screen) -> io::Result<()> {
    r.refresh()?;
    let mut up = Up {
        screen,
        want: None,
        guard: Guard::enter()?,
    };
    up.note(behind(r));
    up.draw()?;
    r.screen = Some(up);
    Ok(())
}

/// Take the screen down: the normal screen again, with what was said
/// behind it.
fn lower(r: &mut Renderer) -> io::Result<Option<Screen>> {
    let Some(Up { screen, guard, .. }) = r.screen.take() else {
        return Ok(None);
    };
    drop(guard);
    r.refresh()?;
    Ok(Some(screen))
}

/// `/config` at this terminal: the settings screen, over the session as it
/// is now.
pub(super) fn config(r: &mut Renderer, session: &Session) -> io::Result<()> {
    raise(r, Screen::Config(Editing::open(session)))
}

/// `/workers` at this terminal: the review screen, over the list as it is
/// read now. An error when there is nothing to browse.
pub(super) fn workers(r: &mut Renderer, session: &mut Session) -> Result<()> {
    let sections = session.worker_overview(&mut TuiUi { r })?;
    raise(r, Screen::Workers(Review::open(sections, None)))?;
    Ok(())
}

/// The keyboard while a screen is up: wait for a key as
/// [`Renderer::poll`] does, and give it to the screen. The title follows
/// what goes on behind it.
pub(super) fn poll(r: &mut Renderer, wait: Duration) -> io::Result<()> {
    let event = term::poll(wait)?;
    let Some(up) = r.screen.as_mut() else {
        return Ok(());
    };
    let (mut stale, after) = match event {
        None => (false, After::Stay),
        Some(Event::Resize) => (true, After::Stay),
        // What is pasted is text for a field of the settings screen, and
        // none of a screen's keys.
        Some(Event::Paste(text)) => match &mut up.screen {
            Screen::Config(editing) => (editing.paste(&text), After::Stay),
            Screen::Workers(_) => (false, After::Stay),
        },
        Some(Event::Key(k)) => (true, up.key(k)),
    };
    let filled = match after {
        After::Stay => {
            let note = behind(r);
            if let Some(up) = r.screen.as_mut() {
                stale |= up.note(note);
                if stale {
                    up.draw()?;
                }
            }
            return Ok(());
        }
        After::Close => None,
        After::Fill(command) => Some(command),
    };
    // Saved by the idle loop, which has the session.
    if let Some(Screen::Config(editing)) = lower(r)? {
        r.settings = Some(editing);
        if r.working.is_some() {
            r.push_line("· the settings are saved when the turn ends".into(), true);
        }
    }
    for ch in filled.iter().flat_map(|command| command.chars()) {
        r.editor.insert(ch);
    }
    r.refresh()
}

/// What the screens left for the session, now that it is free: the
/// settings one was left with, and what the review screen asked to have
/// read. Looked at by the idle loop.
pub(super) fn settle(r: &mut Renderer, session: &mut Session, turn: u32) -> Result<()> {
    if let Some(editing) = r.settings.take() {
        save(r, session, editing);
        r.status = build_status(session, turn);
        host::publish(session);
        r.refresh()?;
    }
    let Some(step) = r.screen.as_mut().and_then(|up| up.want.take()) else {
        return Ok(());
    };
    // Read on the normal screen: the tools' hooks run, and what the rules
    // ask about is asked there, and of the remotes.
    let Some(Screen::Workers(mut review)) = lower(r)? else {
        return Ok(());
    };
    let read = match &step {
        Step::Refresh(selected) => session
            .worker_overview(&mut TuiUi { r })
            .map(|sections| Review::open(sections, selected.as_deref())),
        Step::Open { view, id } => session
            .worker_detail(view, id, &mut TuiUi { r })
            .map(|text| {
                review.report(&text);
                review
            }),
        Step::Close | Step::Fill(_) => return Ok(()),
    };
    r.status = build_status(session, turn);
    match read {
        Ok(review) => raise(r, Screen::Workers(review))?,
        Err(e) => TuiUi { r }.info(&format!("{e:#}").replace(char::is_control, " ")),
    }
    Ok(())
}

/// The interface is leaving: a screen that is up comes down, and the
/// settings it shows are saved as leaving it saves them.
pub(super) fn shut(r: &mut Renderer, session: &mut Session) {
    if let Ok(Some(Screen::Config(editing))) = lower(r) {
        r.settings = Some(editing);
    }
    if let Some(editing) = r.settings.take() {
        save(r, session, editing);
    }
}

/// Apply and persist what a settings screen changed; what could not be
/// saved is said in the transcript.
fn save(r: &mut Renderer, session: &mut Session, editing: Editing) {
    for line in editing.save(session) {
        r.push_line(format!("! {line}"), false);
    }
}
