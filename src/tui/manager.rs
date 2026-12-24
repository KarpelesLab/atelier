//! Live terminal dashboard. A single reader refreshes the board in the
//! background. The keyboard always acts on the owner the user selected.
//!
//! The Manager agent (see `manager::agent`) has a row of its own above the
//! project sessions, whether or not it is running: its state, and what it
//! last said or what it asks. It is selected like a session (Enter opens
//! its conversation), and `o` gives it an order on a prompt line, starting
//! it the first time. An order is given on a thread of its own, so that a
//! start does not hold the screen.
//!
//! The order line has a history ([`Panel::orders`]): Up and Down go
//! through the orders given from a dashboard, as they go through what was
//! entered at a session's prompt. It is the module the prompt uses
//! ([`super::history`]), kept under a directory of the Manager agent's
//! own ([`ORDERS`]) — not with the project a dashboard happens to be
//! started in, and not with what is typed in the agent's conversation,
//! where a line can be a command. The other lines of the dashboard (a
//! prompt for one session, a directory) keep none.

use std::io::{self, Write};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::config::ScreenGuard;
use super::history::History;
use super::input::LineEditor;
use super::term::{self, Event, Key};
use super::{RawGuard, client, pad_to, truncate_tail_head};
use crate::manager::{Board, Entry, clean};
use crate::own::Live;

const REFRESH: Duration = Duration::from_millis(900);
const ACCENT: &str = "\x1b[1;36m";
const ATTENTION: &str = "\x1b[1;33m";
const SELECTED: &str = "\x1b[1;7m";

/// Where the order line's history is kept: the state of this directory
/// under the Manager agent's (`manager::agent::home`), which is no
/// project's and no session's.
const ORDERS: &str = "orders";

struct Saved {
    path: String,
    rows: Vec<crate::session::archive::Info>,
    selected: usize,
}

/// What the line being typed is for.
enum Purpose {
    /// A directory to open a session in, or (`history`) to browse the
    /// saved conversations of.
    Project { history: bool },
    /// Work for the session `target`: a prompt, or more for its turn.
    Message { target: Live, turn: Option<u64> },
    /// An order for the Manager agent.
    Order,
}

struct Draft {
    label: String,
    purpose: Purpose,
    input: LineEditor,
}

#[derive(Default)]
struct Panel {
    /// The project sessions: every session but the Manager agent's.
    board: Board,
    /// The Manager agent's session, when it is running.
    agent: Option<Entry>,
    /// The selection is on the Manager agent's row, not on `selected`.
    on_agent: bool,
    saved: Option<Saved>,
    selected: usize,
    note: String,
    draft: Option<Draft>,
    confirm: Option<crate::own::Record>,
    launching: Option<mpsc::Receiver<Result<u32>>>,
    /// An order on its way to the Manager agent: what to say of it.
    ordering: Option<mpsc::Receiver<Result<String>>>,
    /// The dashboard closes once that order is given.
    leaving: bool,
    focus: Option<u32>,
    /// The orders given from a dashboard, for the order line's Up and Down
    /// (see the module docs).
    orders: History,
}

impl Panel {
    fn current(&self) -> Option<&Entry> {
        match self.on_agent {
            true => self.agent.as_ref(),
            false => self.board.sessions.get(self.selected),
        }
    }

    fn update(&mut self, mut board: Board) {
        // The Manager agent is shown apart.
        let at = board.sessions.iter().position(|e| e.agent);
        let agent = at.map(|at| board.sessions.remove(at));
        self.selected = self
            .board
            .sessions
            .get(self.selected)
            .and_then(|old| {
                board.sessions.iter().position(|e| {
                    (e.pid, e.since, &e.project) == (old.pid, old.since, &old.project)
                        && (old.remote || e.id == old.id)
                })
            })
            .unwrap_or_else(|| self.selected.min(board.sessions.len().saturating_sub(1)));
        self.agent = agent;
        if self.draft.is_none()
            && self.confirm.is_none()
            && let Some(pid) = self.focus
            && let Some(index) = board.sessions.iter().position(|e| e.pid == pid && e.remote)
        {
            self.selected = index;
            self.on_agent = false;
            self.focus = None;
            self.note =
                format!("Background session ready · pid {pid} · Enter to open or m to send work");
        }
        self.board = board;
    }

    /// Move the selection round the rows: the Manager agent's, then the
    /// sessions. With `waiting`, to the next one that needs an answer.
    fn select(&mut self, forward: bool, waiting: bool) {
        let rows = self.board.sessions.len() + 1;
        let at = match self.on_agent {
            true => 0,
            false => (self.selected + 1).min(rows - 1),
        };
        for i in 1..=rows {
            let j = (at + if forward { i } else { rows - i }) % rows;
            let waits = match j {
                0 => self.agent.as_ref().is_some_and(Entry::waiting),
                j => self.board.sessions[j - 1].waiting(),
            };
            if !waiting || waits {
                self.on_agent = j == 0;
                if j > 0 {
                    self.selected = j - 1;
                }
                self.note.clear();
                return;
            }
        }
        if waiting {
            self.note = "No unanswered questions or approvals".into();
        }
    }

    /// A line for the Manager agent: an order, which starts it when it is
    /// not running.
    fn order(&mut self) {
        if self.ordering.is_some() {
            self.note = "An order is still on its way to the Manager agent".into();
            return;
        }
        let label = match &self.agent {
            Some(agent) if agent.waiting() => {
                self.on_agent = true;
                self.note = "The Manager agent asks something first · press Enter to answer".into();
                return;
            }
            Some(agent) if agent.turn.is_some() => "Add to the Manager agent's turn",
            Some(_) => "Order for the Manager agent",
            None => "Order for the Manager agent · it starts now",
        };
        // (Once: with nowhere to keep it, the history is this dashboard's.)
        if let Ok(home) = crate::manager::agent::home() {
            self.orders.bind(&home.join(ORDERS));
        }
        self.orders.reset();
        self.draft = Some(Draft {
            label: label.into(),
            purpose: Purpose::Order,
            input: LineEditor::new(),
        });
        self.note.clear();
    }

    fn compose(&mut self) {
        // Work for the Manager agent is an order.
        if self.on_agent {
            return self.order();
        }
        let Some(e) = self.current() else { return };
        let Some(live) = e.live.as_ref().filter(|_| e.remote) else {
            self.note = "View only · this session has its own controller".into();
            return;
        };
        if e.request_only {
            self.note = "Requests only · press Enter to answer questions and approvals".into();
            return;
        }
        if e.waiting() {
            self.note = "Press Enter to answer the pending request first".into();
            return;
        }
        let verb = if e.turn.is_some() { "Steer" } else { "Prompt" };
        self.draft = Some(Draft {
            label: format!("{verb} {} · pid {}", e.name, e.pid),
            purpose: Purpose::Message {
                target: live.clone(),
                turn: e.turn,
            },
            input: LineEditor::new(),
        });
        self.note.clear();
    }

    fn project(&mut self, history: bool) {
        if self.launching.is_some() {
            self.note = "A project is still starting".into();
            return;
        }
        self.note = if history {
            "Blank browses saved conversations for the current directory"
        } else {
            "Blank opens the current directory and resumes any saved conversation"
        }
        .into();
        self.draft = Some(Draft {
            label: "Project directory".into(),
            purpose: Purpose::Project { history },
            input: LineEditor::new(),
        });
    }

    fn ask_close(&mut self) {
        let Some(entry) = self.current() else {
            if self.on_agent {
                self.note = "The Manager agent is not running".into();
            }
            return;
        };
        if let Some(live) = &entry.live
            && live.record.kind == crate::own::Kind::Managed
            && entry.remote
        {
            let record = live.record.clone();
            self.note = format!(
                "Close {} (pid {})?  y confirm · any other key cancels",
                entry.name, entry.pid
            );
            self.confirm = Some(record);
        } else {
            self.note = "Only an idle background session can be closed here: the others \
                         end where they run"
                .into();
        }
    }

    fn edit(&mut self, key: Key) {
        let Some(draft) = &mut self.draft else { return };
        let order = matches!(draft.purpose, Purpose::Order);
        match key {
            Key::Esc | Key::Ctrl('c' | 'd') => {
                self.draft = None;
                self.orders.reset();
                self.note.clear();
            }
            // The orders given before, as at a session's prompt.
            Key::Up | Key::Ctrl('p') if order => {
                self.orders.older(&mut draft.input);
            }
            Key::Down | Key::Ctrl('n') if order => {
                self.orders.newer(&mut draft.input);
            }
            Key::Char(c) if !c.is_control() => draft.input.insert(c),
            Key::Backspace => draft.input.backspace(),
            Key::Delete => draft.input.delete(),
            Key::Left => draft.input.left(),
            Key::Right => draft.input.right(),
            Key::Home | Key::Ctrl('a') => draft.input.home(),
            Key::End | Key::Ctrl('e') => draft.input.end(),
            Key::Enter
                if matches!(draft.purpose, Purpose::Project { .. })
                    || !draft.input.text().trim().is_empty() =>
            {
                let draft = self.draft.take().unwrap();
                let text = draft.input.text();
                self.note = match draft.purpose {
                    Purpose::Order => {
                        // As it is on the line, to be had again.
                        self.orders.add(draft.input.entry());
                        let (tx, rx) = mpsc::channel();
                        let order = text.trim().to_string();
                        std::thread::spawn(move || {
                            let said = crate::manager::agent::give(&order).map(|given| {
                                let said = match given.steered {
                                    true => format!(
                                        "Order added to the Manager agent's turn {}",
                                        given.turn
                                    ),
                                    false => format!(
                                        "Order given to the Manager agent · turn {}",
                                        given.turn
                                    ),
                                };
                                given.leave();
                                said
                            });
                            let _ = tx.send(said);
                        });
                        self.ordering = Some(rx);
                        match self.agent {
                            Some(_) => "Giving the order to the Manager agent…".into(),
                            None => "Starting the Manager agent…".into(),
                        }
                    }
                    Purpose::Project { history: true } => {
                        let path = text.trim();
                        match crate::manager::directory(path)
                            .and_then(|dir| crate::session::archive::Archive::at(&dir)?.list())
                        {
                            Ok(rows) if rows.is_empty() => "No saved conversations here".into(),
                            Ok(rows) => {
                                self.saved = Some(Saved {
                                    path: path.to_owned(),
                                    rows,
                                    selected: 0,
                                });
                                String::new()
                            }
                            Err(e) => format!("Cannot open history · {e:#}"),
                        }
                    }
                    Purpose::Project { history: false } => {
                        match crate::manager::launch(text.trim(), None) {
                            Ok(rx) => {
                                self.launching = Some(rx);
                                "Starting background session…".into()
                            }
                            Err(e) => format!("Cannot start · {e:#}"),
                        }
                    }
                    Purpose::Message { target, turn } => {
                        match client::message(&target, turn, text.trim()) {
                            Ok(()) => format!("Sent to pid {}", target.record.pid),
                            Err(e) => format!("Could not confirm delivery · {e:#}"),
                        }
                    }
                };
            }
            // The other keys that edit a line, as at a session's prompt:
            // by word, cutting and putting back.
            key => {
                draft.input.key(key);
            }
        }
    }

    /// Text was pasted: it goes into the line being written, when one is,
    /// and presses none of the dashboard's keys.
    fn paste(&mut self, text: &str) {
        if self.confirm.is_none()
            && self.saved.is_none()
            && let Some(draft) = &mut self.draft
        {
            draft.input.paste(text);
        }
    }

    fn pick(&mut self, key: Key) {
        let Some(saved) = &mut self.saved else { return };
        match key {
            Key::Esc | Key::Ctrl('c' | 'd') | Key::Char('q') => self.saved = None,
            Key::Down | Key::Char('j') => saved.selected = (saved.selected + 1) % saved.rows.len(),
            Key::Up | Key::Char('k') => {
                saved.selected = (saved.selected + saved.rows.len() - 1) % saved.rows.len()
            }
            Key::Enter | Key::Char('f') => {
                let id = &saved.rows[saved.selected].id;
                self.note =
                    match crate::manager::launch(&saved.path, Some((id, key == Key::Char('f')))) {
                        Ok(rx) => {
                            self.launching = Some(rx);
                            "Starting background session…".into()
                        }
                        Err(e) => format!("Cannot start · {e:#}"),
                    };
                self.saved = None;
            }
            _ => {}
        }
    }

    fn draw(&self, cols: u16, rows: u16) -> String {
        use std::fmt::Write;
        let mut buf = String::from(term::HIDE_CURSOR);
        let width = usize::from(cols.saturating_sub(1));
        let mut line = |y: u16, style: &str, text: &str| {
            if y < rows {
                let text = truncate_tail_head(&clean(text), width);
                let _ = write!(
                    buf,
                    "{}{}{style}{text}{}",
                    term::move_to(0, y),
                    term::CLEAR_LINE,
                    term::RESET
                );
            }
        };
        if let Some(saved) = &self.saved {
            let capacity = usize::from(rows.saturating_sub(3)).max(1);
            let offset = (saved.selected + 1).saturating_sub(capacity);
            line(
                0,
                ACCENT,
                &format!(
                    " Saved conversations · {} · {}",
                    saved.rows.len(),
                    saved.path
                ),
            );
            for (i, item) in saved.rows.iter().enumerate().skip(offset).take(capacity) {
                let style = if i == saved.selected { SELECTED } else { "" };
                line(1 + (i - offset) as u16, style, &format!(" {}", item.line()));
            }
            line(
                rows.saturating_sub(1),
                term::REVERSE,
                " ↑↓ move  Enter resume  f fork  Esc back ",
            );
            return buf;
        }
        let sessions = &self.board.sessions;
        // What the Manager agent asks the operator waits like the rest.
        let everyone = || sessions.iter().chain(&self.agent);
        let waiting = everyone().filter(|e| e.waiting()).count();
        let running = everyone().filter(|e| e.state == "working").count();
        // The next session to end by itself, where one is set to
        // (`[session] idle_exit`) and that time is running.
        let ending = match everyone().filter_map(|e| e.ends_in).min() {
            Some(secs) => format!("  ·  next idle exit in {}", span(secs)),
            None => String::new(),
        };
        let summary = format!(
            " Atelier Manager    {} sessions  ·  {waiting} waiting  ·  {running} working{ending}",
            sessions.len()
        );
        line(0, ACCENT, &summary);
        let bottom = rows.saturating_sub(1);
        let detail = if rows >= 14 {
            rows - 8
        } else {
            bottom.saturating_sub(2)
        };
        let capacity = usize::from(detail.saturating_sub(4)).max(1);
        let offset = self.selected.saturating_add(1).saturating_sub(capacity);
        let name_width = (width / 4).clamp(12, 30);
        let columns = |name: &str, state: &str, model: &str, project: &str| {
            let name = pad_to(&truncate_tail_head(name, name_width), name_width);
            if width < 66 {
                format!(" {name}  {state:<12}  {project}")
            } else {
                let model = pad_to(&truncate_tail_head(model, 17), 17);
                format!(" {name}  {state:<12}  {model}  {project}")
            }
        };
        // The Manager agent's row, apart from the sessions it directs:
        // where they have a directory it has what it last said, or asks.
        let mark = if self.on_agent { "›" } else { " " };
        let title = format!("{mark} {}", crate::manager::agent::NAME);
        let (style, row) = match &self.agent {
            Some(agent) => {
                let said = if agent.waiting() {
                    format!("asks: {}", agent.preview)
                } else if !agent.error.is_empty() {
                    format!("error: {}", agent.error)
                } else if !agent.reply.is_empty() {
                    agent.reply.clone()
                } else if agent.turn.is_some() {
                    agent.preview.clone()
                } else {
                    "o gives it an order".to_string()
                };
                let style = if self.on_agent {
                    SELECTED
                } else if agent.waiting() {
                    ATTENTION
                } else {
                    ""
                };
                (style, columns(&title, &agent.state, &agent.model, &said))
            }
            None => {
                let style = if self.on_agent { SELECTED } else { term::DIM };
                let hint = "o gives it an order, and starts it";
                (style, columns(&title, "not running", "", hint))
            }
        };
        line(1, style, &row);
        line(
            2,
            term::DIM,
            &columns("SESSION", "STATE", "MODEL", "DIRECTORY"),
        );
        for (i, entry) in sessions.iter().enumerate().skip(offset).take(capacity) {
            let selected = !self.on_agent && self.selected == i;
            let style = if selected {
                SELECTED
            } else if entry.waiting() {
                ATTENTION
            } else if entry.remote {
                ""
            } else {
                term::DIM
            };
            let title = format!("{} {}", if selected { "›" } else { " " }, entry.name);
            let row = columns(&title, &entry.state, &entry.model, &entry.project);
            line(3 + (i - offset) as u16, style, &row);
        }
        if let Some(entry) = self.current() {
            if rows >= 14 {
                let access = if entry.request_only {
                    "requests only · Enter to open"
                } else if entry.remote {
                    "Enter to open"
                } else {
                    "view only"
                };
                let info = [entry.kind_shown(), &entry.backend, &entry.mode]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                let place = match self.on_agent {
                    true => "directs your sessions · o to give it an order".to_string(),
                    false => format!("{}/{}", self.selected + 1, sessions.len()),
                };
                line(
                    detail,
                    ACCENT,
                    &format!(" {}   ·   {place}   ·   {access}", entry.name),
                );
                line(
                    detail + 1,
                    "",
                    &format!(" {}  ·  pid {}  ·  {info}", entry.project, entry.pid),
                );
                line(
                    detail + 2,
                    term::DIM,
                    &format!(
                        " {} VM workers   {} shell jobs   {} subagents   {}",
                        entry.workers,
                        entry.jobs,
                        entry.agents,
                        entry.conversation_id.as_deref().unwrap_or_default()
                    ),
                );
                let label = match entry.state.as_str() {
                    "question" => "Question",
                    "approval" => "Approval",
                    _ if entry.turn.is_some() => "Prompt",
                    _ => "Last prompt",
                };
                if !entry.preview.is_empty() {
                    line(
                        detail + 3,
                        if entry.waiting() { ATTENTION } else { "" },
                        &format!(" {label}   {}", entry.preview),
                    );
                }
                // What is asked, as far as there is room: the session
                // itself has it whole (Enter).
                let asked = match entry.waiting() {
                    true => entry.asked(),
                    false => Vec::new(),
                };
                for (i, (label, text)) in asked.iter().take(2).enumerate() {
                    line(detail + 4 + i as u16, "", &format!(" {label}   {text}"));
                }
                if !asked.is_empty() {
                } else if !entry.error.is_empty() {
                    line(detail + 4, ATTENTION, &format!(" Error   {}", entry.error));
                } else if !entry.reply.is_empty() {
                    let label = if entry.turn.is_some() {
                        "Replying"
                    } else {
                        "Last reply"
                    };
                    line(detail + 4, "", &format!(" {label}   {}", entry.reply));
                }
                // (A session that waits for an answer is not counting.)
                if let Some(secs) = entry.ends_in {
                    line(
                        detail + 5,
                        "",
                        &format!(
                            " Ends in   {} if nobody attaches and nothing starts \
                             ([session] idle_exit)",
                            span(secs)
                        ),
                    );
                }
            }
        } else if self.on_agent {
            if rows >= 14 {
                line(
                    detail,
                    ACCENT,
                    &format!(" {}   ·   not running", crate::manager::agent::NAME),
                );
                line(
                    detail + 1,
                    "",
                    " Press o to give it an order: it directs your sessions for you, and reports.",
                );
                line(
                    detail + 2,
                    term::DIM,
                    " It starts on the first order and keeps running when this dashboard is closed.",
                );
            }
        } else {
            let why = if self.board.connected {
                "No running sessions"
            } else {
                "Waiting for the coordinator"
            };
            line(4, "", &format!(" {why} · press n to open a project"));
        }
        line(
            bottom.saturating_sub(1),
            ATTENTION,
            &format!(" {}", self.note),
        );
        if let Some(draft) = &self.draft {
            line(
                bottom.saturating_sub(2),
                ACCENT,
                &format!(
                    " {} · Enter {} · Esc cancel",
                    draft.label,
                    match draft.purpose {
                        Purpose::Project { .. } => "open",
                        Purpose::Message { .. } | Purpose::Order => "send",
                    }
                ),
            );
            let (text, cursor) = draft.input.view(width, 3);
            line(bottom, "", &format!(" › {text}"));
            let _ = write!(
                buf,
                "{}{}",
                term::move_to(cursor.min(width) as u16, bottom),
                term::SHOW_CURSOR
            );
        } else {
            let help = if self.current().is_some_and(|entry| entry.request_only) {
                " ↑↓  w waiting  Enter requests only  o order  n new  h history  q quit"
            } else {
                " ↑↓  w waiting  Enter open  m send  o order  n new  h history  x close  q quit"
            };
            line(bottom, term::REVERSE, &pad_to(help, width));
        }
        buf
    }
}

/// `secs` seconds as a glance reads them (see `own::span`).
fn span(secs: u64) -> String {
    crate::own::span(Duration::from_secs(secs))
}

pub(crate) fn run() -> Result<()> {
    let mut panel = Panel::default();
    let mut visible_since = Instant::now();
    let (send, updates) = mpsc::sync_channel(1);
    let (refresh, wake) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        while send.send((Instant::now(), Board::read())).is_ok() {
            if matches!(
                wake.recv_timeout(REFRESH),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                break;
            }
        }
    });
    loop {
        let raw = RawGuard::enable()?;
        let screen = ScreenGuard::enter()?;
        let mut previous = String::new();
        let live = loop {
            if let Some(rx) = &panel.launching {
                match rx.try_recv() {
                    Ok(Ok(pid)) => {
                        panel.focus = Some(pid);
                        panel.launching = None;
                        let _ = refresh.try_send(());
                    }
                    Err(TryRecvError::Empty) => {}
                    error => {
                        panel.note = match error {
                            Ok(Err(e)) => format!("Cannot start · {e:#}"),
                            _ => "Session ended before starting".into(),
                        };
                        panel.launching = None;
                    }
                }
            }
            if let Some(rx) = &panel.ordering {
                match rx.try_recv() {
                    Err(TryRecvError::Empty) => {}
                    said => {
                        // Given: the dashboard was only waiting for that.
                        if panel.leaving && matches!(said, Ok(Ok(_))) {
                            return Ok(());
                        }
                        panel.leaving = false;
                        panel.note = match said {
                            Ok(Ok(said)) => said,
                            Ok(Err(e)) => format!("Order not given · {e:#}"),
                            Err(_) => "Order not given".into(),
                        };
                        panel.ordering = None;
                        let _ = refresh.try_send(());
                    }
                }
            }
            match updates.try_recv() {
                // A snapshot queued while attached may still show a
                // question we just answered or a turn that already ended.
                Ok((started, _)) if started < visible_since => {
                    let _ = refresh.try_send(());
                }
                Ok((_, Ok(board))) => panel.update(board),
                Ok((_, Err(e))) => panel.note = format!("{e:#}"),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => bail!("session reader stopped"),
            }
            let (cols, rows) = term::size().unwrap_or((80, 24));
            let frame = panel.draw(cols, rows);
            if previous != frame {
                let mut out = io::stdout().lock();
                write!(out, "{}{frame}", term::CLEAR_SCREEN)?;
                out.flush()?;
                previous = frame;
            }
            let key = match term::poll(Duration::from_millis(100))? {
                Some(Event::Key(key)) => key,
                Some(Event::Paste(text)) => {
                    panel.paste(&text);
                    continue;
                }
                _ => continue,
            };
            if let Some(record) = panel.confirm.take() {
                panel.note = if key == Key::Char('y') {
                    match crate::own::close_managed(&record) {
                        Ok(()) => format!("Closing background session · pid {}", record.pid),
                        Err(e) => format!("Cannot close · {e:#}"),
                    }
                } else {
                    "Left session running".into()
                };
            } else if panel.saved.is_some() {
                panel.pick(key);
            } else if panel.draft.is_some() {
                panel.edit(key);
            } else {
                match key {
                    // An order that is on its way is given first: leaving
                    // in the middle of a start would lose it.
                    Key::Char('q') | Key::Esc | Key::Ctrl('c' | 'd')
                        if panel.ordering.is_some() && !panel.leaving =>
                    {
                        panel.leaving = true;
                        panel.note =
                            "Giving the order, then leaving · q again leaves now and may lose it"
                                .into();
                    }
                    Key::Char('q') | Key::Esc | Key::Ctrl('c' | 'd') => return Ok(()),
                    Key::Up | Key::Char('k') => panel.select(false, false),
                    Key::Down | Key::Char('j') => panel.select(true, false),
                    Key::Char('w') => panel.select(true, true),
                    Key::Char('r') => {
                        panel.note.clear();
                        let _ = refresh.try_send(());
                    }
                    Key::Char('m') => panel.compose(),
                    Key::Char('o') => panel.order(),
                    Key::Char('n') => panel.project(false),
                    Key::Char('h') => panel.project(true),
                    Key::Char('x') => panel.ask_close(),
                    Key::Enter => {
                        if let Some(live) = panel
                            .current()
                            .filter(|e| e.remote)
                            .and_then(|e| e.live.clone())
                        {
                            break live;
                        }
                        panel.note = match panel.current() {
                            None if panel.on_agent => {
                                "The Manager agent is not running · press o to give it an order"
                                    .into()
                            }
                            None => String::new(),
                            Some(_) => "This session is view only".into(),
                        };
                    }
                    _ => {}
                }
            }
        };
        drop(screen);
        drop(raw);
        panel.note = match client::run(&live) {
            Ok(_) => "Back in Manager".into(),
            Err(e) => format!("Cannot open session · {e:#}"),
        };
        visible_since = Instant::now();
        let _ = refresh.try_send(());
    }
}
