//! Browse jobs and Git results on a terminal. Tool calls, prompts
//! and notifications stay on the normal screen, outside the screen guard.
//!
//! The screen is the same at the terminal that owns the session (driven
//! by [`super::screen`]) and at a remote of it (driven by
//! [`super::client`]): a [`Review`] over the three sections `/workers list`
//! prints, which says after each look what it needs next ([`Step`]) — the
//! list read again, a report, a command put in the input line. Only where
//! that is read differs: from the session here, from its owner there
//! (`workers/list`, `workers/view`). Either way the session goes on behind
//! it: the remote's loop waits on the screen and looks behind it now and
//! then ([`Review::step`]), the owner's hands it one key at a time
//! ([`Review::key`]).

use std::io::{self, Write};

use super::config::{BEHIND_POLL, Behind, ScreenGuard};
use super::pad_to;
use super::term::{self, Event, Key};

struct Entry {
    id: String,
    summary: String,
}

impl Entry {
    // Ignore empty-state messages. Only a well-formed ID can be put
    // back into the editor. Everything after it is display text.
    fn parse(line: &str, job: bool) -> Option<Self> {
        let (id, summary) = line.split_once(' ')?;
        let token = if job { id.strip_prefix("job-")? } else { id };
        if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let kind = if job { "Job" } else { "Git" };
        Some(Self {
            id: id.to_string(),
            summary: format!("{kind}  …{}  {summary}", &token[24..]),
        })
    }

    fn job(&self) -> bool {
        self.id.starts_with("job-")
    }

    fn command(&self, key: Key) -> Option<String> {
        let action = match (self.job(), key) {
            (true, Key::Char('x')) => "cancel",
            (false, Key::Char('t')) => "test",
            (false, Key::Char('b')) => "rebase",
            (false, Key::Char('m')) => "merge",
            _ => return None,
        };
        let space = if action == "test" { " " } else { "" };
        Some(format!("/workers {action} {}{space}", self.id))
    }
}

struct Panel {
    header: String,
    entries: Vec<Entry>,
    index: usize,
    detail: Option<Vec<String>>,
    scroll: usize,
    offset: usize,
    /// What goes on behind the screen, for its header (see [`Behind`]).
    note: Option<String>,
}

/// What the screen needs once the user pressed a key that is not its own
/// to serve.
#[derive(Debug, PartialEq)]
pub(super) enum Step {
    /// Nothing more: the screen is closed.
    Close,
    /// The list read again, with this entry selected if it is still there.
    Refresh(Option<String>),
    /// The report `view` (`job`, `review`) of the entry `id`.
    Open { view: &'static str, id: String },
    /// This command in the input line, for the user to review and send.
    Fill(String),
}

impl Panel {
    fn new([status, jobs, results]: [String; 3], selected: Option<&str>) -> Self {
        let branch = status
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches("## ");
        let changes = status.lines().count().saturating_sub(1);
        let entries: Vec<_> = jobs
            .lines()
            .filter_map(|s| Entry::parse(s, true))
            .chain(results.lines().filter_map(|s| Entry::parse(s, false)))
            .collect();
        let index = entries
            .iter()
            .position(|e| Some(e.id.as_str()) == selected)
            .unwrap_or(0);
        Self {
            header: format!(" Azusa workers  ·  {branch}  ·  {changes} local changes"),
            entries,
            index,
            detail: None,
            scroll: 0,
            offset: 0,
            note: None,
        }
    }

    /// The report that was asked for ([`Step::Open`]), to show.
    fn report(&mut self, text: &str) {
        self.detail = Some(text.lines().map(String::from).collect());
    }

    fn entry(&self) -> Option<&Entry> {
        self.entries.get(self.index)
    }

    fn draw(&self, out: &mut impl Write, cols: u16, rows: u16, height: usize) -> io::Result<()> {
        write!(out, "{}{}", term::HIDE_CURSOR, term::CLEAR_SCREEN)?;
        let mut line = |y: u16, style: &str, text: &str| -> io::Result<()> {
            if y < rows {
                write!(
                    out,
                    "{}{style}{}{}",
                    term::move_to(0, y),
                    pad_to(text, cols.into()),
                    term::RESET
                )?;
            }
            Ok(())
        };
        match &self.note {
            Some(note) => line(0, term::REVERSE, &format!("{}  ·  {note}", self.header))?,
            None => line(0, term::REVERSE, &self.header)?,
        }
        let Some(entry) = self.entry() else {
            line(
                2,
                "",
                " No jobs or Git results yet. Ask the agent to delegate a task.",
            )?;
            return line(
                rows.saturating_sub(1),
                term::REVERSE,
                " r refresh   q close",
            );
        };
        let keys = if let Some(lines) = &self.detail {
            for (y, text) in lines.iter().skip(self.scroll).take(height).enumerate() {
                let color = match (entry.job(), text.as_bytes().first()) {
                    (false, Some(b'+')) => "\x1b[32m",
                    (false, Some(b'-')) => "\x1b[31m",
                    _ => "",
                };
                let shown = text
                    .chars()
                    .skip(self.offset)
                    .take(cols.into())
                    .collect::<String>();
                line(1 + y as u16, color, &shown)?;
            }
            " ↑↓ scroll   ←→ pan   Ctrl-U/D page   r refresh   Esc back   q close"
        } else {
            let top = (self.index / height) * height;
            for (y, row) in self.entries.iter().skip(top).take(height).enumerate() {
                let style = if y + top == self.index {
                    term::REVERSE
                } else {
                    ""
                };
                line(1 + y as u16, style, &row.summary)?;
            }
            " ↑↓ select   Enter review   r refresh   q close"
        };
        line(rows.saturating_sub(3), term::DIM, &entry.id)?;
        let actions = if entry.job() {
            " x cancel job"
        } else {
            " t test   b rebase   m merge"
        };
        line(
            rows.saturating_sub(2),
            "",
            &format!("{actions}   ·   edit command before running"),
        )?;
        line(rows.saturating_sub(1), term::REVERSE, keys)
    }

    /// The rows a list or a report has to show itself in, and how far its
    /// cursor goes — its selection, or the top of an open report.
    fn extent(&self) -> (u16, u16, usize, usize) {
        let (cols, rows) = term::size().unwrap_or((80, 24));
        let height = usize::from(rows.saturating_sub(4)).max(1);
        let max = self.detail.as_ref().map_or_else(
            || self.entries.len().saturating_sub(1),
            |lines| lines.len().saturating_sub(height),
        );
        (cols, rows, height, max)
    }

    /// Draw the screen as it is now, in the window as it is now.
    fn paint(&mut self) -> io::Result<()> {
        let (cols, rows, height, max) = self.extent();
        self.scroll = self.scroll.min(max);
        let mut out = io::stdout().lock();
        self.draw(&mut out, cols, rows, height)?;
        out.flush()
    }

    /// One key. `Some` when it is not the screen's own to serve: it closes
    /// the screen, or asks for something to be read.
    fn key(&mut self, k: Key) -> Option<Key> {
        let (_, _, height, max) = self.extent();
        self.scroll = self.scroll.min(max);
        let cursor = if self.detail.is_some() {
            &mut self.scroll
        } else {
            &mut self.index
        };
        match k {
            Key::Esc if self.detail.is_some() => {
                self.detail = None;
                self.scroll = 0;
                self.offset = 0;
            }
            Key::Down | Key::Char('j') => *cursor = (*cursor + 1).min(max),
            Key::Up | Key::Char('k') => *cursor = cursor.saturating_sub(1),
            Key::Ctrl('u') => *cursor = cursor.saturating_sub(height),
            Key::Ctrl('d') => *cursor = (*cursor + height).min(max),
            Key::Home => *cursor = 0,
            Key::End => *cursor = max,
            Key::Left if self.detail.is_some() => self.offset = self.offset.saturating_sub(16),
            Key::Right if self.detail.is_some() => self.offset = self.offset.saturating_add(16),
            Key::Esc | Key::Ctrl('c') | Key::Char('q' | 'r') => return Some(k),
            Key::Enter if self.entry().is_some() => return Some(k),
            _ if self.entry().is_some_and(|e| e.command(k).is_some()) => return Some(k),
            _ => {}
        }
        None
    }

    /// Leave the alternate screen for any operation that might trigger a
    /// permission prompt. An action shortcut only fills the input line.
    fn browse(&mut self, behind: &mut dyn FnMut() -> Behind) -> io::Result<Key> {
        let _guard = ScreenGuard::enter()?;
        // Drawn again after a key or a resize, not after every wait.
        let mut stale = true;
        loop {
            if std::mem::replace(&mut stale, true) {
                self.paint()?;
            }
            let k = match term::poll(BEHIND_POLL)? {
                Some(Event::Key(k)) => k,
                // (What is pasted is none of the screen's keys.)
                Some(Event::Resize | Event::Paste(_)) => continue,
                None => {
                    let now = behind();
                    // Nothing is left to browse: closed, as by its key.
                    if now.gone {
                        return Ok(Key::Char('q'));
                    }
                    stale = now.note != self.note;
                    self.note = now.note;
                    continue;
                }
            };
            if let Some(k) = self.key(k) {
                return Ok(k);
            }
        }
    }

    /// Show the screen until it needs something read or is done with:
    /// what the key that ended the look asks for.
    fn step(&mut self, behind: &mut dyn FnMut() -> Behind) -> io::Result<Step> {
        let key = self.browse(behind)?;
        Ok(self.asked(key))
    }

    /// What `key`, which [`browse`](Self::browse) did not serve, asks for.
    fn asked(&self, key: Key) -> Step {
        let entry = self.entry();
        if key == Key::Char('r') && self.detail.is_none() {
            return Step::Refresh(entry.map(|e| e.id.clone()));
        }
        let Some(entry) = entry else {
            return Step::Close;
        };
        if let Some(command) = entry.command(key) {
            return Step::Fill(command);
        }
        if !matches!(key, Key::Enter | Key::Char('r')) {
            return Step::Close;
        }
        Step::Open {
            view: if entry.job() { "job" } else { "review" },
            id: entry.id.clone(),
        }
    }
}

/// The screen, between two things read for it: the caller reads what a
/// [`Step`] names — from the session, or from its owner (`workers/list`,
/// `workers/view`) — on the normal screen, where a prompt that reading
/// causes can be answered, and comes back with it.
///
/// Each refresh is explicit. Repeated polling would repeatedly trigger
/// pre-tool hooks and any permission prompts the user configured.
pub(super) struct Review(Panel);

impl Review {
    /// The screen over the three sections `workers/list` answered with,
    /// the entry `selected` under the cursor if it is among them.
    pub(super) fn open(sections: [String; 3], selected: Option<&str>) -> Self {
        Review(Panel::new(sections, selected))
    }

    /// The report that was asked for, to show at the next look.
    pub(super) fn report(&mut self, text: &str) {
        self.0.report(text);
    }

    /// Show the screen until it needs something or is closed. `behind`
    /// says what the session does meanwhile.
    pub(super) fn step(&mut self, behind: &mut dyn FnMut() -> Behind) -> io::Result<Step> {
        self.0.step(behind)
    }

    /// The same one key at a time, for a caller that holds the alternate
    /// screen itself and has other things to look at between two keys:
    /// what the key asks for, when it is not the screen's own to serve.
    pub(super) fn key(&mut self, k: Key) -> Option<Step> {
        let key = self.0.key(k)?;
        Some(self.0.asked(key))
    }

    /// What goes on behind the screen, for its header. Returns whether
    /// that is news, and the screen to be drawn again.
    pub(super) fn note(&mut self, note: Option<String>) -> bool {
        let news = self.0.note != note;
        self.0.note = note;
        news
    }

    pub(super) fn draw(&mut self) -> io::Result<()> {
        self.0.paint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_uses_valid_ids_and_keeps_actions_separate() {
        let id = "0123456789abcdef0123456789abcdef";
        let panel = Panel::new(
            [
                "## main\n M note".into(),
                format!("job-{id} running test 2s\n{id} invalid"),
                format!("{id} c0ffee tidy\n../bad invalid"),
            ],
            Some(id),
        );
        assert_eq!(panel.entries.len(), 2);
        assert!(panel.entries[0].command(Key::Char('m')).is_none());
        let git = panel.entry().unwrap();
        assert_eq!(
            git.command(Key::Char('t')).unwrap(),
            format!("/workers test {id} ")
        );
        assert_eq!(
            git.command(Key::Char('m')).unwrap(),
            format!("/workers merge {id}")
        );
        assert!(git.command(Key::Char('x')).is_none());
        let mut buf = Vec::new();
        panel.draw(&mut buf, 90, 24, 20).unwrap();
        let text = String::from_utf8(buf).unwrap();
        for s in ["main", "running test", "tidy", "Enter review"] {
            assert!(text.contains(s), "{text}");
        }
        panel.draw(&mut Vec::new(), 1, 1, 1).unwrap();
    }

    #[test]
    fn a_key_the_screen_does_not_serve_says_what_it_needs() {
        let id = "0123456789abcdef0123456789abcdef";
        let sections = || {
            [
                String::new(),
                format!("job-{id} running test 2s"),
                format!("{id} c0ffee tidy"),
            ]
        };
        let mut panel = Panel::new(sections(), None);
        // The first entry is the job: its report, its cancellation.
        let job = format!("job-{id}");
        let report = Step::Open {
            view: "job",
            id: job.clone(),
        };
        assert_eq!(panel.asked(Key::Enter), report);
        assert_eq!(
            panel.asked(Key::Char('x')),
            Step::Fill(format!("/workers cancel {job}"))
        );
        assert_eq!(panel.asked(Key::Char('r')), Step::Refresh(Some(job)));
        assert_eq!(panel.asked(Key::Esc), Step::Close);
        assert_eq!(panel.asked(Key::Char('q')), Step::Close);
        // The second is the result: its review, read again with `r` once
        // it is open.
        panel.index = 1;
        let review = Step::Open {
            view: "review",
            id: id.into(),
        };
        assert_eq!(panel.asked(Key::Enter), review);
        panel.report("one\ntwo");
        assert_eq!(panel.detail.as_ref().map(Vec::len), Some(2));
        assert_eq!(panel.asked(Key::Char('r')), review);
        // The title says what goes on behind the screen.
        panel.note = Some("a turn is running".into());
        let mut buf = Vec::new();
        panel.draw(&mut buf, 120, 24, 20).unwrap();
        assert!(
            String::from_utf8(buf)
                .unwrap()
                .contains("a turn is running")
        );
        // With nothing to select there is only the list to read again.
        let empty = Panel::new([String::new(), String::new(), String::new()], None);
        assert_eq!(empty.asked(Key::Char('r')), Step::Refresh(None));
        assert_eq!(empty.asked(Key::Enter), Step::Close);
    }
}
