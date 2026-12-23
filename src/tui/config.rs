//! Full-screen configuration editor, shown on `/config` (alternate screen).
//!
//! # At the terminal that owns the session
//!
//! [`Editing`] is the screen over the `Session`: an editable list of
//! settings, read from the session's accessors when the screen opens
//! (`config().model`, `auto_approve()`, `context_limit()`,
//! `review_enabled()`, `preflight_enabled()`, `settings()`) and applied with
//! its setters when the user leaves it (Esc / `q` / `s`), then
//! `session.save_settings()`. The user backend is saved separately through
//! `settings/set`. It is a screen one key at a time, not a loop: the
//! interface goes on behind it — the remotes are served, a turn one of them
//! starts runs — and hands it the keys (see [`super::screen`]).
//!
//! # At a remote
//!
//! A terminal that is a remote of somebody else's session (see
//! [`super::client`]) has no `Session` to read: [`remote`] is the same
//! screen over what the owner answered to `settings/get`, and it hands back
//! what was changed as the requests that change it there ([`Change`]) —
//! `settings/set` for each row the protocol can write, and `/mode` for
//! auto-approve, which it cannot (see [`crate::settings_api`]): the session
//! switches as it does here, and the project's file is left as it is.
//!
//! The session a remote looks at goes on behind the screen, so the screen
//! looks behind it now and then ([`Behind`]): it closes when the session
//! ends, and says in its title when something waits for the user.

use std::io::{self, Write};
use std::time::Duration;

use super::term::{self, Event, Key};
use anyhow::Result;
use serde_json::{Value, json};

use crate::agent::Session;
use crate::settings_api::{self, Kind, Spec};

/// What goes on behind a full-screen screen: the session goes on, at a
/// remote and at the terminal that owns it, and the screen is told.
#[derive(Default, PartialEq, Eq)]
pub(super) struct Behind {
    /// There is no session to show a screen of any more: close it.
    pub(super) gone: bool,
    /// What the user should know is going on, in a few words.
    pub(super) note: Option<String>,
}

/// How long a screen waits for a key before it looks behind it (and at
/// the window's size).
pub(super) const BEHIND_POLL: Duration = Duration::from_millis(200);

/// Which setting a row edits. The order here is the on-screen order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Model,
    AutoApprove,
    ContextLimit,
    ReviewMode,
    Preflight,
    Backend,
}

impl Row {
    /// Rows in display order.
    const ALL: [Row; 6] = [
        Row::Model,
        Row::AutoApprove,
        Row::ContextLimit,
        Row::ReviewMode,
        Row::Preflight,
        Row::Backend,
    ];

    /// The setting the row edits, in the table the protocol's
    /// `settings/get` describes it from too (see [`crate::settings_api`]).
    fn spec(self) -> &'static Spec {
        let key = match self {
            Row::Model => "defaults.model",
            Row::AutoApprove => "defaults.approve",
            Row::ContextLimit => "defaults.context_limit",
            Row::ReviewMode => "review.enabled",
            Row::Preflight => "review.preflight",
            Row::Backend => "defaults.backend",
        };
        settings_api::find(key).expect("every row is a setting of the table")
    }

    fn label(self) -> &'static str {
        self.spec().label.unwrap_or(self.spec().key)
    }

    /// Booleans and choices change in place.
    fn cycles(self) -> bool {
        matches!(self.spec().kind, Kind::Bool | Kind::Choice(_))
    }
}

/// The editable settings, held locally while the screen is open and applied to
/// the `Session` on exit.
#[derive(Clone)]
struct State {
    active_backend: String,
    backend: String,
    model: String,
    auto_approve: bool,
    context_limit: u32,
    review: bool,
    preflight: bool,
    /// Currently highlighted row.
    selected: usize,
    /// When editing a value row, the in-progress text buffer.
    editing: Option<String>,
    /// The screen of a remote: what it changes is sent to the owner.
    remote: bool,
    /// What goes on behind the screen, for its title.
    note: Option<String>,
}

impl State {
    fn from_session(session: &Session) -> Self {
        Self {
            active_backend: session.backend_name().to_string(),
            backend: crate::settings::Settings::load_user()
                .unwrap_or_default()
                .defaults
                .backend
                .unwrap_or_else(|| "auto".into()),
            model: session.config().model.clone(),
            auto_approve: session.auto_approve(),
            context_limit: session.context_limit(),
            review: session.review_enabled(),
            preflight: session.preflight_enabled(),
            selected: 0,
            editing: None,
            remote: false,
            note: None,
        }
    }

    /// The same from what the session's owner answered: `settings` is
    /// `settings/get`'s result, `session` what the owner says the session
    /// is (its backend, and the model a CLI names). The owner answers with
    /// every row; one an answer lacked would show off, the smallest limit
    /// or the built-in model, and is saved only if the user changes it.
    fn from_settings(settings: &Value, session: &Value) -> Self {
        let entries = settings["settings"].as_array();
        let entry = |row: Row| {
            let key = row.spec().key;
            entries.and_then(|list| list.iter().find(|e| e["key"] == key))
        };
        let value = |row: Row| entry(row).map_or(&Value::Null, |e| &e["value"]);
        let active = session["backend"].as_str().unwrap_or("?");
        // A CLI picks its own model, which the settings do not know: the
        // session says which, as it does on the owner's screen.
        let model = match active {
            "claude" | "codex" => &session["model"],
            _ => value(Row::Model),
        };
        // The user's own choice for new sessions, not what this one runs.
        let backend = entry(Row::Backend)
            .and_then(|e| e["layers"].as_array())
            .and_then(|layers| layers.iter().find(|l| l["source"] == "user"))
            .and_then(|layer| layer["value"].as_str());
        let limit = value(Row::ContextLimit).as_u64();
        Self {
            active_backend: active.to_string(),
            backend: backend.unwrap_or("auto").to_string(),
            model: model
                .as_str()
                .unwrap_or(crate::config::DEFAULT_MODEL)
                .into(),
            auto_approve: value(Row::AutoApprove) == true,
            context_limit: limit.and_then(|n| u32::try_from(n).ok()).unwrap_or(1),
            review: value(Row::ReviewMode) == true,
            preflight: value(Row::Preflight) == true,
            selected: 0,
            editing: None,
            remote: true,
            note: None,
        }
    }

    /// The value column for a row, rendered as text.
    fn value_text(&self, row: Row) -> String {
        match row {
            Row::Backend => format!("{} (user, next session)", self.backend),
            Row::Model => self.model.clone(),
            // From a remote it is the session's mode that changes.
            Row::AutoApprove if self.remote => {
                format!("{} (this session)", bool_text(self.auto_approve))
            }
            Row::AutoApprove => bool_text(self.auto_approve).to_string(),
            Row::ContextLimit => self.context_limit.to_string(),
            Row::ReviewMode => bool_text(self.review).to_string(),
            Row::Preflight => bool_text(self.preflight).to_string(),
        }
    }

    /// Cycle a setting through its available values.
    fn toggle(&mut self, row: Row) {
        match row {
            Row::Backend => {
                let choices = crate::config::BACKENDS;
                let next = choices
                    .iter()
                    .position(|&s| s == self.backend)
                    .map_or(0, |i| (i + 1) % choices.len());
                self.backend = choices[next].to_owned();
            }
            Row::AutoApprove => self.auto_approve = !self.auto_approve,
            Row::ReviewMode => self.review = !self.review,
            Row::Preflight => self.preflight = !self.preflight,
            _ => {}
        }
    }

    /// Begin editing the current value row, seeding the buffer with its text.
    fn begin_edit(&mut self, row: Row) {
        self.editing = Some(self.value_text(row));
    }

    /// Confirm the in-progress edit, writing the buffer back to the row.
    fn commit_edit(&mut self, row: Row) {
        let Some(buf) = self.editing.take() else {
            return;
        };
        match row {
            Row::Model => {
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    self.model = trimmed.to_string();
                }
            }
            Row::ContextLimit => self.context_limit = parse_context_limit(&buf),
            _ => {}
        }
    }
}

fn bool_text(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

/// Parse a context-limit edit buffer into a value clamped to `>= 1`. Non-digit
/// characters are ignored (the editor already rejects them, but this stays
/// robust); an empty/zero result clamps up to `1`.
fn parse_context_limit(s: &str) -> u32 {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().unwrap_or(0).max(1)
}

/// Enters the alternate screen and hides the cursor on construction; its `Drop`
/// leaves the alternate screen and shows the cursor again — so every exit path,
/// including a mid-function `?` early return or a panic, restores the terminal.
pub(super) struct ScreenGuard;

impl ScreenGuard {
    pub(super) fn enter() -> io::Result<Self> {
        let mut out = io::stdout();
        write!(out, "{}{}", term::ENTER_ALT_SCREEN, term::HIDE_CURSOR)?;
        out.flush()?;
        Ok(ScreenGuard)
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = write!(
            out,
            "{}{}{}",
            term::RESET,
            term::SHOW_CURSOR,
            term::LEAVE_ALT_SCREEN
        );
        let _ = out.flush();
    }
}

/// The screen itself, on the alternate screen its caller entered: edit
/// `state` until the user leaves, or there is nothing behind it any more.
fn edit(state: &mut State, behind: &mut dyn FnMut() -> Behind) -> Result<()> {
    draw(state)?;
    loop {
        match term::poll(BEHIND_POLL)? {
            None => {
                let now = behind();
                if now.gone {
                    return Ok(());
                }
                if now.note != state.note {
                    state.note = now.note;
                    draw(state)?;
                }
            }
            Some(Event::Resize) => draw(state)?,
            Some(Event::Paste(text)) => {
                if paste(state, &text) {
                    draw(state)?;
                }
            }
            Some(Event::Key(k)) => {
                if handle_key(state, k) {
                    return Ok(());
                }
                draw(state)?;
            }
        }
    }
}

/// What is pasted is text for the field being edited, and none of the
/// screen's keys. Returns whether it changed anything.
fn paste(state: &mut State, text: &str) -> bool {
    if state.editing.is_none() {
        return false;
    }
    for c in text.chars().filter(|c| !c.is_control()) {
        handle_key(state, Key::Char(c));
    }
    true
}

/// The settings screen of the terminal that owns the session, between two
/// keys: the live values as they were read from the `Session` when it
/// opened, and as the user has edited them since. Whoever shows it holds
/// the alternate screen (see [`ScreenGuard`]) and hands it the keys.
pub(super) struct Editing {
    state: State,
    before: State,
}

impl Editing {
    pub(super) fn open(session: &Session) -> Self {
        let before = State::from_session(session);
        Self {
            state: before.clone(),
            before,
        }
    }

    /// One key. Returns `true` when the user leaves the screen: what was
    /// edited is then to be [saved](Self::save).
    pub(super) fn key(&mut self, k: Key) -> bool {
        handle_key(&mut self.state, k)
    }

    /// What was pasted, which is text for the field being edited. Returns
    /// whether the screen is to be drawn again.
    pub(super) fn paste(&mut self, text: &str) -> bool {
        paste(&mut self.state, text)
    }

    /// What goes on behind the screen, for its title. Returns whether that
    /// is news, and the screen to be drawn again.
    pub(super) fn note(&mut self, note: Option<String>) -> bool {
        let news = self.state.note != note;
        self.state.note = note;
        news
    }

    pub(super) fn draw(&self) -> io::Result<()> {
        draw(&self.state)
    }

    /// Apply what was changed to the session and persist it, as leaving
    /// the screen does. Returns what could not be saved, one line each.
    pub(super) fn save(self, session: &mut Session) -> Vec<String> {
        let Self { state, before } = self;
        let mut failed = Vec::new();
        if state.backend != before.backend
            && let Err(e) = settings_api::set(
                session,
                &std::env::current_dir().unwrap_or_default(),
                &serde_json::json!({"key":"defaults.backend", "value":state.backend}),
            )
        {
            failed.push(format!("failed to save settings: {}", e.message));
        }
        if apply(session, &state, &before)
            && let Err(e) = session.save_settings()
        {
            failed.push(format!("failed to save settings: {e:#}"));
        }
        failed
    }
}

/// What a remote's screen changed, as what to ask of the session's owner.
#[derive(Debug, PartialEq)]
pub(super) enum Change {
    /// A `settings/set` with these params, for the row `label`.
    Set { label: &'static str, params: Value },
    /// A command line, served there as if typed.
    Line(String),
}

/// The settings screen at a remote: the same screen over what the owner
/// answered (`settings/get`'s result and the session's status), and what
/// the user changed on it, for the owner to carry out.
pub(super) fn remote(
    settings: &Value,
    session: &Value,
    behind: &mut dyn FnMut() -> Behind,
) -> Result<Vec<Change>> {
    let before = State::from_settings(settings, session);
    let mut state = before.clone();
    {
        let _guard = ScreenGuard::enter()?;
        edit(&mut state, behind)?;
    }
    Ok(changes(&state, &before))
}

/// The rows that were changed, as the owner's own screen saves them: the
/// backend to the user's file, the others to the project's, and only those
/// that changed (see [`apply`]).
fn changes(state: &State, before: &State) -> Vec<Change> {
    let mut out = Vec::new();
    let mut set = |row: Row, value: Value, project: bool| {
        let mut params = json!({ "key": row.spec().key, "value": value });
        if project {
            params["scope"] = Value::from("project");
        }
        out.push(Change::Set {
            label: row.label(),
            params,
        });
    };
    if state.backend != before.backend {
        set(Row::Backend, Value::from(&*state.backend), false);
    }
    if state.model != before.model {
        set(Row::Model, Value::from(&*state.model), true);
    }
    if state.context_limit != before.context_limit {
        set(Row::ContextLimit, Value::from(state.context_limit), true);
    }
    if state.review != before.review {
        set(Row::ReviewMode, Value::Bool(state.review), true);
    }
    if state.preflight != before.preflight {
        set(Row::Preflight, Value::Bool(state.preflight), true);
    }
    // `settings/set` does not write the approval switch (it would have a
    // file switch every prompt off): the session's mode is what a remote
    // changes, to where the owner's screen would leave it.
    if state.auto_approve != before.auto_approve {
        let mode = match state.auto_approve {
            true => crate::permissions::Mode::Yolo,
            false => crate::permissions::Mode::AutoEdit,
        };
        out.push(Change::Line(format!("/mode {}", mode.name())));
    }
    out
}

/// Handle one key. Returns `true` when the editor should save & exit.
fn handle_key(state: &mut State, k: Key) -> bool {
    let row = Row::ALL[state.selected];

    // --- Inline edit mode: keys edit the buffer, never the top-level nav. ---
    if let Some(buf) = state.editing.as_mut() {
        match k {
            Key::Esc => {
                // Cancel the edit; the value is left unchanged.
                state.editing = None;
            }
            Key::Enter => state.commit_edit(row),
            Key::Backspace => {
                buf.pop();
            }
            Key::Char(c) => {
                // The number row only accepts digits.
                if row == Row::ContextLimit {
                    if c.is_ascii_digit() {
                        buf.push(c);
                    }
                } else {
                    buf.push(c);
                }
            }
            _ => {}
        }
        return false;
    }

    // --- Top-level navigation. ---
    match k {
        Key::Up | Key::Char('k') => {
            if state.selected == 0 {
                state.selected = Row::ALL.len() - 1;
            } else {
                state.selected -= 1;
            }
        }
        Key::Down | Key::Char('j') => {
            state.selected = (state.selected + 1) % Row::ALL.len();
        }
        Key::Char(' ') => {
            if row.cycles() {
                state.toggle(row);
            }
        }
        Key::Enter => {
            if row.cycles() {
                state.toggle(row);
            } else {
                state.begin_edit(row);
            }
        }
        // Esc / q / s at the top level all save & exit.
        Key::Esc | Key::Char('q' | 's') => return true,
        _ => {}
    }
    false
}

/// Apply the edited values back onto the session — only those that were
/// changed: what the screen showed may come from the user-global file or
/// the environment, and writing it unchanged into the project's file would
/// pin it there, over the user's later choices.
fn apply(session: &mut Session, state: &State, before: &State) -> bool {
    let mut changed = false;
    if state.model != before.model {
        changed = true;
        session.set_default_model(&state.model);
    }
    if state.auto_approve != before.auto_approve {
        changed = true;
        session.set_auto_approve(state.auto_approve);
    }
    // Unchanged, the threshold stays what follows from the model's context
    // window rather than becoming a setting.
    if state.context_limit != before.context_limit {
        changed = true;
        session.set_context_limit(state.context_limit);
    }
    if state.review != before.review {
        changed = true;
        session.set_review_enabled(state.review);
    }
    if state.preflight != before.preflight {
        changed = true;
        session.set_preflight_enabled(state.preflight);
    }
    changed
}

/// The screen title.
const TITLE: &str = "atelier · settings";
/// Column where the value text starts (labels are left-padded into this gutter).
const VALUE_COL: usize = 18;

/// Repaint the whole screen. Robust to tiny terminals (rows that don't fit are
/// simply not drawn; nothing panics).
fn draw(state: &State) -> io::Result<()> {
    let (cols, rows) = term::size().unwrap_or((80, 24));
    let width = cols.max(1) as usize;
    let mut out = io::stdout();

    write!(
        out,
        "{}{}{}",
        term::HIDE_CURSOR,
        term::CLEAR_SCREEN,
        term::move_to(0, 0)
    )?;

    // Title bar (reverse video, full width).
    let mut line: u16 = 0;
    let mut title = format!(" {TITLE} · active backend {}", state.active_backend);
    if let Some(note) = &state.note {
        title.push_str(&format!(" · {note}"));
    }
    put_line(&mut out, &mut line, rows, &pad_to(&title, width), true)?;
    put_blank(&mut out, &mut line, rows)?;

    for (i, &row) in Row::ALL.iter().enumerate() {
        let selected = i == state.selected;
        let editing = selected && state.editing.is_some();
        let value = match &state.editing {
            Some(buf) if selected => format!("{buf}▌"),
            _ => state.value_text(row),
        };
        let label = format!(
            "{:>width$}",
            row.label(),
            width = VALUE_COL.saturating_sub(2)
        );
        let text = format!("  {label}  {value}");
        // Highlight the selected row (reverse video) unless we're actively
        // editing it, where a caret already marks the focus.
        put_line(
            &mut out,
            &mut line,
            rows,
            &pad_to(&text, width),
            selected && !editing,
        )?;
    }

    put_blank(&mut out, &mut line, rows)?;

    let hint = if state.editing.is_some() {
        "type to edit · Enter confirm · Esc cancel"
    } else {
        "↑/↓ move · Enter edit/toggle · Space toggle · s/Esc/q save & exit"
    };
    put_line(
        &mut out,
        &mut line,
        rows,
        &pad_to(&format!(" {hint}"), width),
        true,
    )?;

    out.flush()
}

/// Print one line at the current row if it fits, then advance the row cursor.
/// `reverse` renders it in reverse video (for the title/footer/selection).
fn put_line(
    out: &mut io::Stdout,
    line: &mut u16,
    rows: u16,
    text: &str,
    reverse: bool,
) -> io::Result<()> {
    if *line >= rows {
        *line += 1;
        return Ok(());
    }
    let style = if reverse { term::REVERSE } else { "" };
    write!(
        out,
        "{}{style}{text}{}",
        term::move_to(0, *line),
        term::RESET
    )?;
    *line += 1;
    Ok(())
}

fn put_blank(out: &mut io::Stdout, line: &mut u16, rows: u16) -> io::Result<()> {
    put_line(out, line, rows, "", false)
}

/// Clip `s` to `width` columns and right-pad with spaces to exactly fill it, so
/// a reverse-video bar spans the terminal.
fn pad_to(s: &str, width: usize) -> String {
    let mut out: String = s.chars().take(width).collect();
    let len = out.chars().count();
    if len < width {
        out.push_str(&" ".repeat(width - len));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_limit_clamps_and_filters() {
        assert_eq!(parse_context_limit("100"), 100);
        // Zero and empty clamp up to 1.
        assert_eq!(parse_context_limit("0"), 1);
        assert_eq!(parse_context_limit(""), 1);
        // Non-digits are ignored; the digits that remain parse.
        assert_eq!(parse_context_limit("1a2b3"), 123);
        assert_eq!(parse_context_limit("abc"), 1);
    }

    #[test]
    fn bool_text_renders() {
        assert_eq!(bool_text(true), "on");
        assert_eq!(bool_text(false), "off");
    }

    #[test]
    fn pad_to_fills_and_clips() {
        assert_eq!(pad_to("ab", 5), "ab   ");
        assert_eq!(pad_to("abcdef", 3), "abc");
        assert_eq!(pad_to("x", 0), "");
    }

    #[test]
    fn rows_are_the_screen_settings_of_the_table() {
        let rows: Vec<_> = Row::ALL.iter().map(|r| r.spec().key).collect();
        let table: Vec<_> = settings_api::screen().map(|s| s.key).collect();
        assert_eq!(rows, table);
        assert_eq!(Row::ContextLimit.label(), "context limit");
    }

    #[test]
    fn row_kinds() {
        assert!(Row::Backend.cycles());
        assert!(Row::AutoApprove.cycles());
        assert!(Row::ReviewMode.cycles());
        assert!(Row::Preflight.cycles());
        assert!(!Row::Model.cycles());
        assert!(!Row::ContextLimit.cycles());
    }

    /// What a session's owner answers to `settings/get`, as far as the
    /// screen reads it.
    fn answered() -> Value {
        let entry = |key: &str, value: Value, layers: Value| json!({ "key": key, "value": value, "layers": layers });
        json!({ "settings": [
            entry("defaults.model", json!("big"), json!([])),
            entry("defaults.approve", json!(true), json!([])),
            entry("defaults.context_limit", json!(4096), json!([])),
            entry("review.enabled", json!(true), json!([])),
            entry("review.preflight", json!(false), json!([])),
            entry("defaults.backend", json!("oxinfer"), json!([
                { "source": "env", "value": "oxinfer" },
                { "source": "user", "value": "claude" },
            ])),
        ]})
    }

    #[test]
    fn a_remotes_screen_shows_what_the_owner_answered() {
        let session = json!({ "backend": "oxinfer", "model": "big", "mode": "yolo" });
        let state = State::from_settings(&answered(), &session);
        assert!(state.remote);
        assert_eq!(state.active_backend, "oxinfer");
        // The user's own choice, not what the environment makes of it.
        assert_eq!(state.backend, "claude");
        assert_eq!(state.model, "big");
        assert!(state.auto_approve && state.review && !state.preflight);
        assert_eq!(state.context_limit, 4096);
        assert_eq!(state.value_text(Row::AutoApprove), "on (this session)");

        // A CLI names its own model, and an answer may lack a setting.
        let session = json!({ "backend": "claude", "model": "claude (sonnet)" });
        let state = State::from_settings(&json!({ "settings": [] }), &session);
        assert_eq!(state.model, "claude (sonnet)");
        assert_eq!(state.backend, "auto");
        assert!(!state.auto_approve && !state.review);
    }

    #[test]
    fn a_remotes_screen_hands_back_what_was_changed() {
        let session = json!({ "backend": "oxinfer", "model": "big", "mode": "yolo" });
        let before = State::from_settings(&answered(), &session);
        assert_eq!(changes(&before, &before), Vec::new());

        let mut state = before.clone();
        state.model = "small".into();
        state.context_limit = 8192;
        state.review = false;
        state.preflight = true;
        state.backend = "auto".into();
        state.auto_approve = false;
        let set = |label: &'static str, params: Value| Change::Set { label, params };
        assert_eq!(
            changes(&state, &before),
            vec![
                // The backend is the user's; the others are the project's,
                // as the owner's screen saves them.
                set(
                    Row::Backend.label(),
                    json!({ "key": "defaults.backend", "value": "auto" })
                ),
                set(
                    "model",
                    json!({ "key": "defaults.model", "value": "small", "scope": "project" })
                ),
                set(
                    "context limit",
                    json!({ "key": "defaults.context_limit", "value": 8192, "scope": "project" })
                ),
                set(
                    Row::ReviewMode.label(),
                    json!({ "key": "review.enabled", "value": false, "scope": "project" })
                ),
                set(
                    Row::Preflight.label(),
                    json!({ "key": "review.preflight", "value": true, "scope": "project" })
                ),
                // Not a setting the protocol writes: the session's mode.
                Change::Line("/mode auto-edit".into()),
            ]
        );
        state = before.clone();
        state.auto_approve = true;
        assert_eq!(changes(&state, &before), Vec::new());
        let mut off = before.clone();
        off.auto_approve = false;
        assert_eq!(
            changes(&before, &off),
            vec![Change::Line("/mode yolo".into())]
        );
    }
}
