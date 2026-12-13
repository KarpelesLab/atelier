//! Browse jobs and Git results on the owner terminal. Tool calls, prompts
//! and notifications stay on the normal screen, outside the screen guard.

use std::io::{self, Write};

use super::config::ScreenGuard;
use super::term::{self, Event, Key};
use super::{Renderer, Session, TuiUi, pad_to};
use anyhow::Result;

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
        }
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
        line(0, term::REVERSE, &self.header)?;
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

    /// Leave the alternate screen for any operation that might trigger a
    /// permission prompt. An action shortcut only fills the input line.
    fn browse(&mut self) -> io::Result<Key> {
        let _guard = ScreenGuard::enter()?;
        loop {
            let (cols, rows) = term::size().unwrap_or((80, 24));
            let height = usize::from(rows.saturating_sub(4)).max(1);
            let max = self.detail.as_ref().map_or_else(
                || self.entries.len().saturating_sub(1),
                |lines| lines.len().saturating_sub(height),
            );
            self.scroll = self.scroll.min(max);
            let mut out = io::stdout().lock();
            self.draw(&mut out, cols, rows, height)?;
            out.flush()?;
            drop(out);
            let Event::Key(k) = term::read()? else {
                continue;
            };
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
                Key::Esc | Key::Ctrl('c') | Key::Char('q' | 'r') => return Ok(k),
                Key::Enter if self.entry().is_some() => return Ok(k),
                _ if self.entry().is_some_and(|e| e.command(k).is_some()) => return Ok(k),
                _ => {}
            }
        }
    }
}

/// Each refresh is explicit. Repeated polling would repeatedly trigger
/// pre-tool hooks and any permission prompts the user configured.
pub(super) fn run(session: &mut Session, r: &mut Renderer) -> Result<()> {
    let mut panel = Panel::new(session.worker_overview(&mut TuiUi { r })?, None);
    loop {
        let key = panel.browse()?;
        let entry = panel.entry();
        if key == Key::Char('r') && panel.detail.is_none() {
            panel = Panel::new(
                session.worker_overview(&mut TuiUi { r })?,
                entry.map(|e| e.id.as_str()),
            );
            continue;
        }
        let Some(entry) = entry else { return Ok(()) };
        if let Some(command) = entry.command(key) {
            for ch in command.chars() {
                r.editor.insert(ch);
            }
            return Ok(());
        }
        if !matches!(key, Key::Enter | Key::Char('r')) {
            return Ok(());
        }
        let action = if entry.job() { "job" } else { "review" };
        let report = session.worker_detail(action, &entry.id, &mut TuiUi { r })?;
        panel.detail = Some(report.lines().map(String::from).collect());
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
}
