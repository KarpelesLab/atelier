//! Live terminal dashboard. A single reader refreshes the board in the
//! background. The keyboard always acts on the owner the user selected.

use std::io::{self, Write};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::config::ScreenGuard;
use super::input::LineEditor;
use super::term::{self, Event, Key};
use super::{RawGuard, client, pad_to, truncate_tail_head};
use crate::manager::{Board, Entry, clean};
use crate::own::Live;

const REFRESH: Duration = Duration::from_millis(900);
const ACCENT: &str = "\x1b[1;36m";
const ATTENTION: &str = "\x1b[1;33m";
const SELECTED: &str = "\x1b[1;7m";

struct Saved {
    path: String,
    rows: Vec<crate::session::archive::Info>,
    selected: usize,
}

struct Draft {
    history: bool,
    label: String,
    target: Option<Live>,
    turn: Option<u64>,
    input: LineEditor,
}

#[derive(Default)]
struct Panel {
    board: Board,
    saved: Option<Saved>,
    selected: usize,
    note: String,
    draft: Option<Draft>,
    confirm: Option<crate::own::Record>,
    launching: Option<mpsc::Receiver<Result<u32>>>,
    focus: Option<u32>,
}

impl Panel {
    fn current(&self) -> Option<&Entry> {
        self.board.sessions.get(self.selected)
    }

    fn update(&mut self, board: Board) {
        self.selected = self
            .current()
            .and_then(|old| {
                board.sessions.iter().position(|e| {
                    (e.pid, e.since, &e.project) == (old.pid, old.since, &old.project)
                        && (old.remote || e.id == old.id)
                })
            })
            .unwrap_or_else(|| self.selected.min(board.sessions.len().saturating_sub(1)));
        if self.draft.is_none()
            && self.confirm.is_none()
            && let Some(pid) = self.focus
            && let Some(index) = board.sessions.iter().position(|e| e.pid == pid && e.remote)
        {
            self.selected = index;
            self.focus = None;
            self.note =
                format!("Background session ready · pid {pid} · Enter to open or m to send work");
        }
        self.board = board;
    }

    fn select(&mut self, forward: bool, waiting: bool) {
        let n = self.board.sessions.len();
        for i in 1..=n {
            let j = (self.selected + if forward { i } else { n - i }) % n;
            if !waiting || self.board.sessions[j].waiting() {
                self.selected = j;
                self.note.clear();
                return;
            }
        }
        if waiting {
            self.note = "No unanswered questions or approvals".into();
        }
    }

    fn compose(&mut self) {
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
            history: false,
            label: format!("{verb} {} · pid {}", e.name, e.pid),
            target: Some(live.clone()),
            turn: e.turn,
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
            history,
            label: "Project directory".into(),
            target: None,
            turn: None,
            input: LineEditor::new(),
        });
    }

    fn ask_close(&mut self) {
        let Some(entry) = self.current() else { return };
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
        match key {
            Key::Esc | Key::Ctrl('c' | 'd') => {
                self.draft = None;
                self.note.clear();
            }
            Key::Char(c) if !c.is_control() => draft.input.insert(c),
            Key::Backspace => draft.input.backspace(),
            Key::Delete => draft.input.delete(),
            Key::Left => draft.input.left(),
            Key::Right => draft.input.right(),
            Key::Home | Key::Ctrl('a') => draft.input.home(),
            Key::End | Key::Ctrl('e') => draft.input.end(),
            Key::Ctrl('u') => draft.input.clear(),
            Key::Enter if draft.target.is_none() || !draft.input.text().trim().is_empty() => {
                let draft = self.draft.take().unwrap();
                let text = draft.input.text();
                self.note = match draft.target {
                    None if draft.history => {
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
                    None => match crate::manager::launch(text.trim(), None) {
                        Ok(rx) => {
                            self.launching = Some(rx);
                            "Starting background session…".into()
                        }
                        Err(e) => format!("Cannot start · {e:#}"),
                    },
                    Some(target) => match client::message(&target, draft.turn, text.trim()) {
                        Ok(()) => format!("Sent to pid {}", target.record.pid),
                        Err(e) => format!("Could not confirm delivery · {e:#}"),
                    },
                };
            }
            _ => {}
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
        let waiting = sessions.iter().filter(|e| e.waiting()).count();
        let running = sessions.iter().filter(|e| e.state == "working").count();
        let summary = format!(
            " Atelier Manager    {} sessions  ·  {waiting} waiting  ·  {running} working",
            sessions.len()
        );
        line(0, ACCENT, &summary);
        let bottom = rows.saturating_sub(1);
        let detail = if rows >= 14 {
            rows - 8
        } else {
            bottom.saturating_sub(2)
        };
        let capacity = usize::from(detail.saturating_sub(3)).max(1);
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
        line(
            1,
            term::DIM,
            &columns("SESSION", "STATE", "MODEL", "DIRECTORY"),
        );
        for (i, entry) in sessions.iter().enumerate().skip(offset).take(capacity) {
            let selected = self.selected == i;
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
            line(2 + (i - offset) as u16, style, &row);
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
                line(
                    detail,
                    ACCENT,
                    &format!(
                        " {}   ·   {}/{}   ·   {access}",
                        entry.name,
                        self.selected + 1,
                        sessions.len()
                    ),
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
            }
        } else {
            let why = if self.board.connected {
                "No running sessions"
            } else {
                "Waiting for the coordinator"
            };
            line(3, "", &format!(" {why} · press n to open a project"));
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
                    if draft.target.is_some() {
                        "send"
                    } else {
                        "open"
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
                " ↑↓ move  w waiting  Enter requests only  n new  h history  q quit"
            } else {
                " ↑↓ move  w waiting  Enter open  m message  n new  h history  x close  q quit"
            };
            line(bottom, term::REVERSE, &pad_to(help, width));
        }
        buf
    }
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
            let Some(Event::Key(key)) = term::poll(Duration::from_millis(100))? else {
                continue;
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
                    Key::Char('q') | Key::Esc | Key::Ctrl('c' | 'd') => return Ok(()),
                    Key::Up | Key::Char('k') => panel.select(false, false),
                    Key::Down | Key::Char('j') => panel.select(true, false),
                    Key::Char('w') => panel.select(true, true),
                    Key::Char('r') => {
                        panel.note.clear();
                        let _ = refresh.try_send(());
                    }
                    Key::Char('m') => panel.compose(),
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
                        panel.note = "This session is view only".into();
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
