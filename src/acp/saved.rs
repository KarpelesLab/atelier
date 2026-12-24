//! The conversations atelier has saved for a directory, as the protocol's
//! sessions: listed (`session/list`), found again by the id a client has
//! for them (`session/load`, `session/resume`), forgotten
//! (`session/delete`).
//!
//! # Two ids
//!
//! A saved conversation has an id of atelier's — 16 hex digits, what
//! `atelier sessions` lists and `--resume` takes — which it gets when its
//! first prompt ends ([`crate::session::archive`]). A session a client
//! opened with `session/new` has had an id since before that (`sess_…`),
//! and the client goes on knowing it by that one. So which conversation a
//! client's session id stands for is written down, in `acp-sessions.json`
//! in the project's state directory ([`crate::state`]), and brought up to
//! date after every prompt: a `/new` or a `/resume` typed in a session
//! changes what it holds.
//!
//! Wherever a session id is taken, both are: the client's, and atelier's
//! own. `session/list` names a conversation by the client's id where it has
//! one — the latest, should several sessions have held it — and by
//! atelier's otherwise, as for one made at the terminal.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent::takes_up;
use crate::session::archive::Archive;

/// The file of the project's state directory that holds the clients' ids.
const NAMES: &str = "acp-sessions.json";

/// The most ids kept: the oldest go first. One is written per session that
/// was prompted, and none is ever needed again once its conversation is
/// gone.
const KEPT: usize = 2000;

/// How many sessions one answer to `session/list` holds.
pub(super) const PAGE: usize = 100;

/// The ids clients gave, oldest first: a session id appears once.
#[derive(Default, Serialize, Deserialize)]
struct Names {
    sessions: Vec<Name>,
}

#[derive(Serialize, Deserialize)]
struct Name {
    /// The client's id for the session.
    session: String,
    /// atelier's id of the conversation it held last.
    conversation: String,
}

fn names_file(dir: &Path) -> Option<PathBuf> {
    Some(crate::state::dir(dir)?.join(NAMES))
}

/// The ids written down for `dir`; none when the file is not there or
/// cannot be read (it is rebuilt as sessions are prompted).
fn names(dir: &Path) -> Names {
    let text = names_file(dir).and_then(|file| std::fs::read(file).ok());
    text.and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default()
}

/// Write `names` down, in one step: a reader never sees half a file.
fn store(dir: &Path, names: &Names) -> std::io::Result<()> {
    let Some(file) = names_file(dir) else {
        return Ok(());
    };
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let partial = file.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&partial, serde_json::to_vec(names)?)?;
    std::fs::rename(&partial, &file).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })
}

/// The conversation of `dir` a client means by `session` — its own id for
/// it, or atelier's — if it is still saved: its id, as atelier has it.
pub(super) fn find(dir: &Path, session: &str) -> Option<String> {
    let archive = Archive::at(dir).ok()?;
    let names = names(dir);
    let named = names.sessions.iter().find(|n| n.session == session);
    let id = named.map_or(session, |n| n.conversation.as_str());
    // A name that is no conversation's id is refused by the archive.
    Some(archive.load(id).ok()?.info.id)
}

/// From now on `session` — the id a client has for a session — stands for
/// `conversation`, and is what that conversation is listed under. Nothing
/// is written where that is so already: the id is the last one given for
/// it, or is atelier's own and no client has given another.
pub(super) fn remember(dir: &Path, session: &str, conversation: &str) {
    let mut names = names(dir);
    let of_it = |n: &&Name| n.conversation == conversation;
    match names.sessions.iter().rev().find(of_it) {
        Some(name) if name.session == session => return,
        None if session == conversation => return,
        _ => {}
    }
    names.sessions.retain(|n| n.session != session);
    names.sessions.push(Name {
        session: session.to_string(),
        conversation: conversation.to_string(),
    });
    let excess = names.sessions.len().saturating_sub(KEPT);
    names.sessions.drain(..excess);
    // Not written: the conversation is then listed under the id it had.
    let _ = store(dir, &names);
}

/// The title and the time of the last change of conversation `id` of `dir`,
/// as the protocol gives them.
pub(super) fn info(dir: &Path, id: &str) -> Option<(String, String)> {
    let info = Archive::at(dir).ok()?.load(id).ok()?.info;
    Some((info.title, timestamp(info.updated_ms)))
}

/// The saved conversations of `dirs` as the protocol's `SessionInfo`, the
/// one changed last first.
///
/// Only those a session can take up are among them: `backend` says what a
/// session opened in a directory would save its conversations as, and one
/// another backend made — which `session/load` would refuse — is left out
/// (see [`takes_up`]). Where `backend` has no answer, everything is listed.
pub(super) fn list(
    dirs: &[PathBuf],
    backend: &dyn Fn(&Path) -> Option<&'static str>,
) -> Vec<Value> {
    let mut found: Vec<(u64, Value)> = Vec::new();
    for dir in dirs {
        let Some(mut infos) = Archive::at(dir).ok().and_then(|a| a.list().ok()) else {
            continue;
        };
        if let Some(own) = backend(dir) {
            infos.retain(|info| takes_up(own, &info.backend));
        }
        // The last session to have held a conversation names it.
        let names = names(dir);
        let named: HashMap<&str, &str> = names
            .sessions
            .iter()
            .map(|n| (n.conversation.as_str(), n.session.as_str()))
            .collect();
        for info in infos {
            let session = named.get(info.id.as_str()).copied().unwrap_or(&info.id);
            let entry = json!({
                "sessionId": session,
                "cwd": dir,
                "title": info.title,
                "updatedAt": timestamp(info.updated_ms),
                "_meta": { "atelier": {
                    "conversation": info.id,
                    "backend": info.backend,
                    "turns": info.turns,
                } },
            });
            found.push((info.updated_ms, entry));
        }
    }
    found.sort_by_key(|(updated, _)| std::cmp::Reverse(*updated));
    found.into_iter().map(|(_, entry)| entry).collect()
}

/// What became of a session a client asked to have deleted.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Deleted {
    /// It is no longer saved.
    Gone,
    /// `dir` has no such session.
    Unknown,
    /// It is the conversation a session of this connection holds.
    Open,
}

/// Forget the conversation of `dir` a client means by `session`, unless a
/// session of this connection holds it — one of `open`, each by either of
/// its ids — which would save it again at its next prompt.
pub(super) fn delete(dir: &Path, session: &str, open: &[String]) -> anyhow::Result<Deleted> {
    let Some(id) = find(dir, session) else {
        return Ok(Deleted::Unknown);
    };
    if open
        .iter()
        .any(|held| find(dir, held).as_ref() == Some(&id))
    {
        return Ok(Deleted::Open);
    }
    Archive::at(dir)?.remove(&id)?;
    let mut names = names(dir);
    let before = names.sessions.len();
    names.sessions.retain(|n| n.conversation != id);
    if names.sessions.len() != before {
        store(dir, &names)?;
    }
    Ok(Deleted::Gone)
}

/// `ms` milliseconds after the Unix epoch as an ISO 8601 time, in UTC to
/// the second: `2026-11-13T09:30:00Z`.
pub(super) fn timestamp(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // The civil date of a day number (days since 1970-01-01), by the
    // usual era arithmetic: years start in March, so the leap day is last.
    let z = days + 719_468;
    let (era, day_of_era) = (z / 146_097, z % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_written_as_the_protocol_reads_it() {
        assert_eq!(timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(timestamp(951_782_399_999), "2000-02-28T23:59:59Z");
        // A leap day, and the day after it.
        assert_eq!(timestamp(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(timestamp(951_868_800_000), "2000-03-01T00:00:00Z");
        assert_eq!(timestamp(1_794_562_200_000), "2026-11-13T09:30:00Z");
        assert_eq!(timestamp(4_102_444_799_000), "2099-12-31T23:59:59Z");
    }
}
