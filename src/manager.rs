//! A read-only inventory of the coordinator's sessions and other instances.
//! Looking at the board neither claims a project nor attaches a remote.
//! Only the project owner knows what its UI is waiting for.

use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{coord, own};

const USAGE: &str = "\
usage: atelier manager [list | --json]

Open the live session dashboard. Enter opens the selected session.
Answer questions, approve tools or send work there. Ctrl-D returns here.
Use list for a text snapshot, or --json for a machine-readable snapshot.
With redirected input or output, the default is list.";

#[derive(Default, Serialize)]
pub(crate) struct Board {
    pub connected: bool,
    pub sessions: Vec<Entry>,
}

#[derive(Serialize)]
pub(crate) struct Entry {
    pub pid: u32,
    pub since: u64,
    pub name: String,
    pub project: String,
    pub kind: String,
    pub state: String,
    pub model: String,
    pub backend: String,
    pub mode: String,
    pub remote: bool,
    pub turn: Option<u64>,
    pub workers: u64,
    pub jobs: u64,
    pub agents: u64,
    pub preview: String,
    #[cfg(tui)]
    #[serde(skip)]
    pub live: Option<own::Live>,
}

/// Session names and excerpts are display data, never terminal controls.
pub(crate) fn clean(text: &str) -> String {
    text.replace(char::is_control, " ")
}

impl Entry {
    fn from_peer(peer: &Value, project: &str, record: Option<own::Record>) -> Self {
        let status = record.as_ref().and_then(own::inspect);
        let s = status.as_ref().unwrap_or(&Value::Null);
        let pending = &s["pending"];
        let state = match pending["kind"].as_str() {
            Some("question") => "question",
            Some("approval") => "approval",
            _ if s["busy"] == true || peer["status"] == "working" => "working",
            _ if record.is_some() && status.is_none() => "unavailable",
            _ => peer["status"].as_str().unwrap_or("idle"),
        };
        let kind = match &record {
            Some(r) => r.kind.name(),
            None if peer["parent"].is_string() => "subagent",
            None => "instance",
        };
        let name = peer["name"]
            .as_str()
            .or_else(|| Path::new(project).file_name()?.to_str())
            .unwrap_or(project);
        let preview = match pending["title"].as_str() {
            Some(tool) if state == "approval" => format!("Allow tool '{tool}'?"),
            Some(question) => question.to_owned(),
            None => s["prompt"].as_str().unwrap_or_default().to_owned(),
        };
        Self {
            pid: record
                .as_ref()
                .map_or_else(|| peer["pid"].as_u64().unwrap_or(0) as u32, |r| r.pid),
            since: record
                .as_ref()
                .map_or_else(|| peer["since"].as_u64().unwrap_or(0), |r| r.since),
            project: project.into(),
            name: name.into(),
            kind: kind.into(),
            state: state.into(),
            model: s["model"]
                .as_str()
                .or_else(|| peer["model"].as_str())
                .unwrap_or_default()
                .into(),
            backend: s["backend"].as_str().unwrap_or_default().into(),
            mode: s["mode"].as_str().unwrap_or_default().into(),
            remote: s["remote"] == true,
            turn: s["turn"].as_u64(),
            workers: s["workers"].as_u64().unwrap_or(0),
            jobs: s["jobs"].as_u64().unwrap_or(0),
            agents: s["agents"].as_u64().unwrap_or(0),
            preview,
            #[cfg(tui)]
            live: record.map(|record| own::Live { record, status }),
        }
    }

    pub fn waiting(&self) -> bool {
        matches!(self.state.as_str(), "approval" | "question")
    }
}

impl Board {
    pub fn read() -> Result<Self> {
        ensure!(
            !coord::disabled(),
            "coordinator disabled by {}",
            coord::ENV_DISABLE
        );
        let dir = coord::runtime_dir()
            .context("set HOME or ATELIER_COORDINATOR_DIR for the coordinator")?;
        let mut data = match coord::client::control_with(&dir, "list", json!({"claims":true})) {
            Ok(data) => data,
            Err(e)
                if e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                }) =>
            {
                return Ok(Self::default());
            }
            Err(e) => return Err(e),
        };
        // Older coordinators answer the two queries separately.
        if data["claims"].is_null() {
            data["claims"] = coord::client::control(&dir, "claims")?["claims"].take();
        }
        Self::merge(&data)
    }

    fn merge(data: &Value) -> Result<Self> {
        let mut peers: HashMap<_, _> = data["instances"]
            .as_array()
            .context("missing coordinator instances")?
            .iter()
            .filter_map(|p| Some((u32::try_from(p["pid"].as_u64()?).ok()?, p)))
            .collect();
        let mut sessions = Vec::new();
        for claim in data["claims"]
            .as_array()
            .context("missing coordinator claims")?
        {
            let Ok(record) = serde_json::from_value::<own::Record>(claim["owner"].clone()) else {
                continue;
            };
            let Some(dir) = claim["dir"].as_str() else {
                continue;
            };
            let peer = peers.remove(&record.pid).unwrap_or(&Value::Null);
            sessions.push(Entry::from_peer(peer, dir, Some(record)));
        }
        for peer in peers.into_values() {
            sessions.push(Entry::from_peer(
                peer,
                peer["cwd"].as_str().unwrap_or("?"),
                None,
            ));
        }
        sessions
            .sort_by(|a, b| (!a.waiting(), &a.name, a.pid).cmp(&(!b.waiting(), &b.name, b.pid)));
        Ok(Self {
            connected: true,
            sessions,
        })
    }

    fn print(&self) {
        if self.sessions.is_empty() {
            println!("No running Atelier sessions.");
        }
        for entry in &self.sessions {
            let access = if entry.remote { "" } else { " · view only" };
            println!(
                "{}",
                clean(&format!(
                    "{:>7}  {:12}  {} · {} · {} · {}{access}",
                    entry.pid, entry.state, entry.name, entry.kind, entry.model, entry.project
                ))
            );
            if !entry.preview.is_empty() {
                println!("         {}", clean(&entry.preview));
            }
        }
    }
}

pub(crate) fn run(args: &[String]) -> Result<u8> {
    match args {
        [] if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() => {
            #[cfg(tui)]
            crate::tui::manager::run()?;
            #[cfg(not(tui))]
            Board::read()?.print();
        }
        [] => Board::read()?.print(),
        [s] if s == "list" => Board::read()?.print(),
        [s] if s == "--json" => println!("{}", serde_json::to_string(&Board::read()?)?),
        [s] if s == "--help" || s == "-h" => println!("{USAGE}"),
        _ => {
            eprintln!("{USAGE}");
            return Ok(crate::headless::EXIT_USAGE);
        }
    }
    Ok(0)
}
