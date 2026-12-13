//! A read-only inventory of the coordinator's sessions and other instances.
//! Looking at the board neither claims a project nor attaches a remote.
//! Only the project owner knows what its UI is waiting for.

pub(crate) mod requests;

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
Press m to send work, n to open a project or h to browse its saved conversations.
Use x to close an idle managed session. Leaving Manager keeps sessions running.
Use list for a text snapshot, or --json for a machine-readable snapshot.
With redirected input or output, the default is list.";

#[derive(Default, Serialize)]
pub(crate) struct Board {
    pub connected: bool,
    pub sessions: Vec<Entry>,
}

#[derive(Serialize)]
pub(crate) struct Entry {
    pub id: Option<String>,
    pub pid: u32,
    pub conversation_id: Option<String>,
    pub since: u64,
    pub name: String,
    pub project: String,
    pub kind: String,
    pub state: String,
    pub model: String,
    pub backend: String,
    pub mode: String,
    pub remote: bool,
    pub request_only: bool,
    pub turn: Option<u64>,
    pub workers: u64,
    pub jobs: u64,
    pub agents: u64,
    pub preview: String,
    pub reply: String,
    pub error: String,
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
            id: peer["id"].as_str().map(str::to_owned),
            conversation_id: s["conversation_id"].as_str().map(str::to_owned),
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
            request_only: s["request_only"] == true,
            turn: s["turn"].as_u64(),
            workers: s["workers"].as_u64().unwrap_or(0),
            jobs: s["jobs"].as_u64().unwrap_or(0),
            agents: s["agents"].as_u64().unwrap_or(0),
            preview,
            reply: s["reply"].as_str().unwrap_or_default().into(),
            error: s["error"].as_str().unwrap_or_default().into(),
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
        // A process can register several instances. Pair each claim with
        // at most one, preferring the instance in that directory.
        let mut peers: Vec<_> = data["instances"]
            .as_array()
            .context("missing coordinator instances")?
            .iter()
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
            let matching = peers
                .iter()
                .position(|p| p["pid"] == record.pid && p["cwd"] == dir)
                .or_else(|| peers.iter().position(|p| p["pid"] == record.pid));
            let peer = matching.map_or(&Value::Null, |i| peers.swap_remove(i));
            sessions.push(Entry::from_peer(peer, dir, Some(record)));
        }
        for peer in peers {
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
            let access = if entry.request_only {
                " · requests only"
            } else if entry.remote {
                ""
            } else {
                " · view only"
            };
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
            if !entry.error.is_empty() {
                println!("         Error   {}", clean(&entry.error));
            } else if !entry.reply.is_empty() {
                println!("         Reply   {}", clean(&entry.reply));
            }
        }
    }
}

pub(crate) fn run(args: &[String]) -> Result<u8> {
    match args {
        #[cfg(tui)]
        [s, rest @ ..] if s == "--host" => {
            // stdout is a startup handshake only. Losing the dashboard
            // does not end a managed session.
            use std::io::Write;
            let result = crate::app::finish(host(rest));
            if let Err(e) = &result {
                let _ = writeln!(std::io::stdout(), "{}", json!({"error":format!("{e:#}")}));
            }
            return result.map(|_| 0);
        }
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

/// A background session owns its project exactly as a terminal would. Do
/// not start any project code before the coordinator grants the claim.
#[cfg(tui)]
fn host(args: &[String]) -> Result<()> {
    let selected = match args {
        [] => None,
        [op, id] if matches!(op.as_str(), "--resume" | "--fork") => {
            Some((id.as_str(), op == "--fork"))
        }
        _ => anyhow::bail!("invalid selection for managed session"),
    };
    let root = std::env::current_dir()?;
    match own::start(&root, own::Kind::Managed, None, false)? {
        own::Start::Go { .. } => {}
        own::Start::InUse(live) => anyhow::bail!("Project already open · pid {}", live.record.pid),
        _ => anyhow::bail!("Could not claim project"),
    }
    let mut session = crate::app::open_selected(None, None, false, selected.map(|(id, _)| id))?;
    if let Some((id, fork)) = selected {
        session.select_saved(id, fork)?;
    } else {
        session.try_resume()?;
    }
    session.start_hooks(false);
    crate::tui::run_session(session, true)
}

#[cfg(tui)]
pub(crate) fn directory(path: &str) -> Result<std::path::PathBuf> {
    let project = match path {
        "" => std::env::current_dir()?,
        "~" => std::env::var_os("HOME").context("HOME is unset")?.into(),
        _ if path.starts_with("~/") => {
            Path::new(&std::env::var_os("HOME").context("HOME is unset")?).join(&path[2..])
        }
        _ => Path::new(path).to_owned(),
    }
    .canonicalize()
    .context("opening project directory")?;
    ensure!(project.is_dir(), "choose a directory");
    Ok(project)
}

#[cfg(tui)]
pub(crate) fn launch(
    path: &str,
    saved: Option<(&str, bool)>,
) -> Result<std::sync::mpsc::Receiver<Result<u32>>> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    ensure!(
        !coord::disabled(),
        "coordinator disabled by {}",
        coord::ENV_DISABLE
    );
    let project = directory(path)?;
    let dir = std::path::absolute(coord::runtime_dir().context("no coordinator directory")?)?;
    let mut cmd = Command::new(crate::app::helper_exe()?);
    cmd.args(["manager", "--host"]);
    if let Some((id, fork)) = saved {
        cmd.args([if fork { "--fork" } else { "--resume" }, id]);
    }
    let mut child = cmd
        .env(coord::ENV_DIR, dir)
        .current_dir(project)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting managed session")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut started = || -> Result<u32> {
            let mut line = String::new();
            BufReader::new(child.stdout.take().expect("piped stdout")).read_line(&mut line)?;
            let response: Value =
                serde_json::from_str(&line).context("no startup reply from managed session")?;
            ensure!(
                response["ready"] == true,
                "{}",
                response["error"]
                    .as_str()
                    .unwrap_or("could not open project")
            );
            Ok(child.id())
        };
        let _ = tx.send(started());
        let _ = child.wait();
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_claims_to_instances_without_collapsing_a_shared_process() {
        let board = Board::merge(&json!({
            "claims":[{"dir":"/two", "owner":{
                "kind":"acp","pid":1234,"started":"1","since":12
            }}],
            "instances":[
                {"pid":1234, "id":"one", "name":"one", "cwd":"/one"},
                {"pid":1234, "id":"two", "name":"two", "cwd":"/two"}
            ]
        }))
        .unwrap();
        assert_eq!(board.sessions.len(), 2);
        assert_eq!(board.sessions[0].id.as_deref(), Some("one"));
        assert_eq!(board.sessions[0].kind, "instance");
        assert_eq!(board.sessions[1].id.as_deref(), Some("two"));
        assert_eq!(board.sessions[1].kind, "acp");
    }
}
