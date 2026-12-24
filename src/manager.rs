//! A read-only inventory of the coordinator's sessions and other instances.
//! Looking at the board neither claims a project nor attaches a remote.
//! Only the project owner knows what its UI is waiting for.
//!
//! # Sessions in the background
//!
//! Also here: the process a session runs in when it has no terminal of its
//! own ([`host`], `atelier manager --host`), and how one is started — by a
//! terminal that then shows it ([`start`]: what plain `atelier` does), or
//! by Manager for a directory ([`launch`]). The host owns the session as a
//! terminal would (see [`own`]); every terminal on it is a remote.
//!
//! A host is started in a session of its own (`setsid`), with no
//! controlling terminal, so that what happens to the terminal it was
//! started from — Ctrl-C, a hangup, the end of the shell's session — is
//! not its business, and so that nothing it runs finds that terminal
//! behind `/dev/tty`. Until the session is up it talks to whoever started
//! it:
//!
//! - **Standard output** carries the outcome, one JSON object on a line:
//!   `{"ready":true}` once the session takes remotes; `{"error":"…"}` when
//!   it could not be opened; `{"in_use":"…"}` when another process owns
//!   the directory's session after all; `{"unavailable":"…"}` when no
//!   background session can be had here at all (the starter then runs the
//!   session itself); `{"exit":N}` when what there was to say was said and
//!   the starter is to leave with that status. Before any of those, an
//!   attended host may ask: `{"ask":{question}}`, answered with one line on
//!   its standard input, `{"answer":{…}}`.
//! - **Standard error** is a file the starter reads as it grows, and shows
//!   on its own: everything a start has to say — trust lines, what the
//!   `session_start` hooks print, a resumed conversation, the local
//!   model's progress, warnings — reaches the terminal as it would have
//!   from a session started in it. The starter removes the file once the
//!   session is up; the host keeps writing to it, to nobody.

pub(crate) mod agent;
mod link;
mod mcp;
pub(crate) mod requests;
pub(crate) mod tools;

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{coord, own};

const USAGE: &str = "\
usage: atelier manager [list | --json]
       atelier manager order [--no-wait] [--] <order...>
       atelier manager agent [status | stop [--force]]
       atelier manager mcp [--no-approvals]

Open the live session dashboard. Enter opens the selected session.
Answer questions, approve tools or send work there. Ctrl-D returns here.
Press m to send work, n to open a project or h to browse its saved conversations.
Use x to close an idle background session. Leaving Manager keeps sessions running.
Press o to give the Manager agent an order: it directs your sessions for you,
and keeps at it when the dashboard is closed.
Use list for a text snapshot, or --json for a machine-readable snapshot.
With redirected input or output, the default is list.
order gives the Manager agent an order from a shell and prints its reply.
agent says what the Manager agent is doing and what it last said; agent stop
closes it when it is idle, and with --force whatever it is doing.
mcp serves the same controls to an agent, as MCP tools on stdin/stdout.";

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
    /// Seconds until the session ends by itself (`[session] idle_exit`),
    /// if nobody attaches to it and nothing starts in it: only for a
    /// session that is set to, and only while that time is running.
    pub ends_in: Option<u64>,
    pub preview: String,
    pub reply: String,
    pub error: String,
    /// What the session is waiting on, as its owner's status lists it:
    /// `{"id", "kind", "params"}` (see `own::hub`). `preview` is its title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<Value>,
    /// The session is the Manager agent's (see [`agent`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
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
        // The background session of the Manager agent's directory is the
        // agent, and is called that. (Another kind of run there is a
        // session like any other, which `agent::find` reports as in its
        // way.)
        let agent = record
            .as_ref()
            .is_some_and(|r| r.kind == own::Kind::Managed)
            && agent::is_home(Path::new(project));
        let name = match agent {
            true => agent::NAME,
            false => peer["name"]
                .as_str()
                .or_else(|| Path::new(project).file_name()?.to_str())
                .unwrap_or(project),
        };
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
            ends_in: s["ends_in"].as_u64(),
            preview,
            reply: s["reply"].as_str().unwrap_or_default().into(),
            error: s["error"].as_str().unwrap_or_default().into(),
            request: s["requests"]
                .as_array()
                .and_then(|listed| listed.iter().find(|r| r["id"] == pending["id"]))
                .cloned(),
            agent,
            live: record.map(|record| own::Live { record, status }),
        }
    }

    pub fn waiting(&self) -> bool {
        matches!(self.state.as_str(), "approval" | "question")
    }

    /// The session's kind as people are shown it: the kind the
    /// coordinator's records — and so the JSON snapshot — name `managed`
    /// is a session in the background.
    pub fn kind_shown(&self) -> &str {
        match self.kind.as_str() {
            "managed" => "background",
            other => other,
        }
    }

    /// What the session is waiting on, past its title, for a screen or a
    /// snapshot with room for a line or two: a question's options, a tool
    /// call's arguments and risk signals. Each is a label and its text.
    pub fn asked(&self) -> Vec<(&'static str, String)> {
        let Some(request) = &self.request else {
            return Vec::new();
        };
        let p = &request["params"];
        let mut lines = Vec::new();
        if request["kind"] == "question" {
            let options: Vec<String> = (p["options"].as_array().into_iter().flatten())
                .enumerate()
                .map(|(n, option)| {
                    let label = option["label"].as_str().or(option.as_str());
                    format!("{}. {}", n + 1, label.unwrap_or_default())
                })
                .collect();
            if !options.is_empty() {
                lines.push(("Options", options.join("   ")));
            }
        } else {
            let arguments = match &p["arguments"] {
                Value::Null => String::new(),
                Value::String(raw) => raw.clone(),
                other => other.to_string(),
            };
            if !arguments.is_empty() {
                lines.push(("Arguments", arguments));
            }
            let risk: Vec<&str> = (p["risk"].as_array().into_iter().flatten())
                .filter_map(Value::as_str)
                .collect();
            if !risk.is_empty() {
                lines.push(("Risk", risk.join("; ")));
            }
        }
        lines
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
                    entry.pid,
                    entry.state,
                    entry.name,
                    entry.kind_shown(),
                    entry.model,
                    entry.project
                ))
            );
            if !entry.preview.is_empty() {
                println!("         {}", clean(&entry.preview));
            }
            for (label, text) in entry.asked() {
                let text: String = clean(&text).chars().take(400).collect();
                println!("         {label:<9} {text}");
            }
            if !entry.error.is_empty() {
                println!("         Error   {}", clean(&entry.error));
            } else if !entry.reply.is_empty() {
                println!("         Reply   {}", clean(&entry.reply));
            }
            if let Some(secs) = entry.ends_in {
                println!(
                    "         Ends    in {} if nobody attaches and nothing starts \
                     ([session] idle_exit)",
                    own::span(std::time::Duration::from_secs(secs))
                );
            }
        }
    }
}

pub(crate) fn run(args: &[String]) -> Result<u8> {
    match args {
        #[cfg(tui)]
        [s, rest @ ..] if s == "--host" => return Ok(host_main(rest)),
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
        [s, rest @ ..] if s == "mcp" => return mcp::run(rest),
        [s, rest @ ..] if s == "order" => return agent::order(rest),
        [s, rest @ ..] if s == "agent" => return agent::command(rest),
        _ => {
            eprintln!("{USAGE}");
            return Ok(crate::headless::EXIT_USAGE);
        }
    }
    Ok(0)
}

/// The host's own flag, before the session's: a terminal started it and
/// is there to be asked ([`start`]).
#[cfg(tui)]
const ATTENDED: &str = "--attended";

/// The host's own flag, with a pid: it takes the place of the host of
/// that pid, which let go of the session to be started again
/// ([`relaunch`]), and claims the session once that one is gone.
#[cfg(tui)]
const AFTER: &str = "--after";

/// How long a host that takes another's place waits for it to be gone: as
/// long as one that cannot let go is given before it ends where it is,
/// and then some.
#[cfg(tui)]
const AFTER_PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait for the host `pid`, which is on its way out, to be gone and the
/// session of `root` to be nobody's — or for [`AFTER_PATIENCE`].
#[cfg(tui)]
fn wait_out(pid: u32, root: &Path) {
    let deadline = std::time::Instant::now() + AFTER_PATIENCE;
    let held = || {
        own::alive(pid)
            || own::find(root)
                .ok()
                .flatten()
                .is_some_and(|live| live.record.pid == pid)
    };
    while held() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Start the session of `root` again in a new host, on the atelier that
/// is installed now: for a host whose session was asked to restart and has
/// let go (see `own::on_restart`). `flags` are the session's flags this
/// host was started with; the new one is given them with the conversation
/// this session holds in place of the one they named, and the mode it is
/// in — what `/resume`, `/new` or `/mode` changed since is what is carried
/// on. Nobody is there to show what it says while starting, or to be
/// asked: as when Manager starts one.
#[cfg(tui)]
fn relaunch(root: &Path, flags: &[String]) {
    let (conversation, mode) = own::resume_point();
    let args = crate::cli::parse(flags).map(|mut cli| {
        cli.saved = conversation.map(|id| (id, false));
        cli.resume = false;
        cli.live = None;
        if let Some(mode) = mode.and_then(|m| crate::permissions::Mode::parse(&m).ok()) {
            cli.mode = Some(mode);
        }
        let mut args = vec![AFTER.to_string(), std::process::id().to_string()];
        args.extend(cli.session_args());
        args
    });
    let started = args.map_err(anyhow::Error::msg).and_then(|args| {
        // The program that is installed now, not the one this process
        // has been since before it was replaced.
        let exe = match crate::update::started_exe() {
            Some(exe) => exe,
            None => crate::app::helper_exe()?,
        };
        spawn_as(&exe, root, &args, false)
    });
    match started {
        // On its own from here: it outlives this process. What it writes
        // while starting stays where it is, for a terminal that waits for
        // the session and has to say why none came ([`restart_said`]);
        // the next start takes the file away.
        Ok((child, log)) => {
            drop(child);
            std::mem::forget(log);
        }
        Err(e) => eprintln!("atelier: the session could not be started again: {e:#}"),
    }
}

/// What the host that was to take the place of the host `pid` wrote while
/// it started (see [`relaunch`]): why no session came, when none did. Its
/// last lines, for a terminal that waited for it.
#[cfg(tui)]
pub(crate) fn restart_said(pid: u32) -> Option<String> {
    let dir = coord::runtime_dir()?;
    let prefix = format!("host-{pid}-");
    let mut said = String::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".log"))
        {
            said.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
        }
    }
    let lines: Vec<&str> = said.lines().filter(|l| !l.trim().is_empty()).collect();
    let last = &lines[lines.len().saturating_sub(6)..];
    (!last.is_empty()).then(|| last.join("\n"))
}

/// One line to whoever started this process.
#[cfg(tui)]
fn tell(message: Value) -> std::io::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    writeln!(out, "{message}")?;
    out.flush()
}

/// `atelier manager --host …`, to the exit status.
#[cfg(tui)]
fn host_main(args: &[String]) -> u8 {
    let (attended, args) = match args {
        [first, rest @ ..] if first == ATTENDED => (true, rest),
        _ => (false, args),
    };
    let (after, args) = match args {
        [first, pid, rest @ ..] if first == AFTER => (pid.parse::<u32>().ok(), rest),
        _ => (None, args),
    };
    // The session of the Manager agent's directory is the Manager agent.
    agent::host_here();
    let ended = crate::app::finish(host(args, attended, after));
    // It let go to be started again (`/restart`): what it started is
    // stopped and the session is nobody's, so the next host can have it.
    own::restarted();
    match ended {
        Ok(()) => 0,
        // Said on stdout, which whoever started this reads; once the
        // session was up nobody does, and losing a front end does not end
        // a session.
        Err(e) => {
            let message = match e.downcast_ref::<own::Unavailable>() {
                Some(why) => json!({ "unavailable": why.0 }),
                None => json!({ "error": format!("{e:#}") }),
            };
            let _ = tell(message);
            // Nobody reads that of a host that takes another's place:
            // said where the terminals that wait for it look.
            if after.is_some() {
                eprintln!("the session could not be started again: {e:#}");
            }
            crate::headless::EXIT_ERROR
        }
    }
}

/// The session is up, and whoever started this process was told: its
/// going away is no longer this process's end.
#[cfg(tui)]
static UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What starting a session says and asks when its terminal is another
/// process's: said on stderr, which the starter shows (see the module
/// docs), and asked of the starter when one is there.
#[cfg(tui)]
struct Startup {
    /// The starter's answers, when a terminal started this and waits
    /// ([`attend`]).
    answers: Option<std::sync::mpsc::Receiver<String>>,
}

/// Read what the terminal that started this process answers, on standard
/// input. Its end before the session is up is the terminal gone — closed,
/// or its atelier interrupted — and nobody will ever show this session:
/// the process ends there, rather than start a session behind the user's
/// back.
#[cfg(tui)]
fn attend() -> std::sync::mpsc::Receiver<String> {
    use std::io::BufRead;
    use std::sync::atomic::Ordering;
    let (tx, answers) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
        if !UP.load(Ordering::SeqCst) {
            crate::app::finish(());
            std::process::exit(crate::headless::EXIT_ERROR.into());
        }
    });
    answers
}

/// The starter's answer to a question, as it goes on the wire.
#[cfg(tui)]
fn answer_given(answer: Option<crate::tools::ask::Answer>) -> Value {
    use crate::tools::ask::Answer;
    match answer {
        Some(Answer::Labels(labels)) => json!({ "labels": labels }),
        Some(Answer::Text(text)) => json!({ "text": text }),
        Some(Answer::Declined) | None => json!({ "declined": true }),
    }
}

/// The same, read back: anything that is no answer to `question` is a
/// question declined.
#[cfg(tui)]
fn answer_read(line: &str, question: &crate::tools::ask::Question) -> crate::tools::ask::Answer {
    use crate::tools::ask::Answer;
    let said = serde_json::from_str::<Value>(line).unwrap_or_default();
    let answer = &said["answer"];
    if answer["declined"] == true {
        return Answer::Declined;
    }
    crate::events::answer(answer, question).unwrap_or(Answer::Declined)
}

#[cfg(tui)]
impl crate::agent::Ui for Startup {
    fn reasoning(&mut self, _: &str) {}
    fn content(&mut self, _: &str) {}
    fn tool_start(&mut self, _: &str, _: &str) {}
    fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
    fn info(&mut self, text: &str) {
        eprintln!("{text}");
    }
    fn notice(&mut self, text: &str) {
        eprintln!("{text}");
    }
    // Nothing runs a tool before the session is up.
    fn ask_approval(&mut self, _: &str, _: &str) -> crate::agent::Approval {
        crate::agent::Approval::Deny
    }
    fn ask_user(
        &mut self,
        question: &crate::tools::ask::Question,
    ) -> Option<crate::tools::ask::Answer> {
        use crate::tools::ask::Answer;
        // Nobody to ask.
        let answers = self.answers.as_ref()?;
        // A starter that is gone answers nothing: declined.
        if tell(json!({ "ask": crate::events::question(question) })).is_err() {
            return Some(Answer::Declined);
        }
        Some(match answers.recv() {
            Ok(line) => answer_read(&line, question),
            Err(_) => Answer::Declined,
        })
    }
}

/// A background session owns its project exactly as a terminal would. Do
/// not start any project code before the coordinator grants the claim.
///
/// `args` are the flags that shape a session, as `atelier` takes them (see
/// `cli::Cli::session_args`), and `--take-over` when the session's owner
/// is to be stopped first. `attended`: whoever started this is a terminal
/// that waits to show the session, and is gone for good if it goes before
/// the session is up.
#[cfg(tui)]
fn host(args: &[String], attended: bool, after: Option<u32>) -> Result<()> {
    let cli = crate::cli::parse(args).map_err(anyhow::Error::msg)?;
    ensure!(
        cli.print.is_none()
            && cli.serve.is_none()
            && cli.acp.is_none()
            && cli.listen.is_none()
            && !cli.help
            && !cli.foreground
            && !cli.manager_requests
            && matches!(cli.live, None | Some(own::Choice::TakeOver)),
        "invalid arguments for a background session"
    );
    // As `atelier` itself reads them (see `app::run`).
    let mode = cli
        .mode
        .map_or_else(crate::permissions::Mode::from_env, |m| Ok(Some(m)))
        .map_err(anyhow::Error::msg)?;
    if let Some(mode) = cli.mode {
        crate::settings_api::mode_from_flag(mode);
    }
    crate::update::spawn_background_check();
    let answers = attended.then(attend);
    // Said to the starter, on the stderr it shows — or, when nobody shows
    // it, kept for the first front end.
    let mut notes = (!attended).then(Vec::new);
    let mut say = |line: String| match &mut notes {
        Some(notes) => notes.push(line),
        None => eprintln!("{line}"),
    };
    let root = std::env::current_dir()?;
    if let Some(pid) = after {
        wait_out(pid, &root);
    }
    let took_over = match own::start(&root, own::Kind::Managed, cli.live, false)? {
        own::Start::Go { took_over } => {
            // The session that ran here before ended by itself: said to
            // whoever starts the next one, with how to go on from it.
            if let Some((ago, after)) = own::idle_exit_taken(&root) {
                let picked = cli.resume || took_over || cli.saved.is_some() || agent::hosting();
                say(format!(
                    "the session that ran here in the background ended by itself {} ago: \
                     nobody had been attached to it, and nothing had run in it, for {} \
                     ([session] idle_exit).{}",
                    own::span(ago),
                    own::span(after),
                    match picked {
                        true => "",
                        false => " `atelier --continue` picks its conversation up.",
                    }
                ));
            }
            // This session can be started again from a front end.
            let (root, flags) = (root.clone(), args.to_vec());
            own::on_restart(move || relaunch(&root, &flags));
            took_over
        }
        // Somebody else got there first: the starter looks again.
        own::Start::InUse(live) => {
            let _ = tell(json!({
                "in_use": format!("Project already open · pid {}", live.record.pid),
            }));
            return Ok(());
        }
        own::Start::Exit(code) => {
            let _ = tell(json!({ "exit": code }));
            return Ok(());
        }
        own::Start::Attach(_) => anyhow::bail!("Could not claim project"),
    };
    let backend = if cli.codex {
        Some("codex")
    } else if cli.claude {
        Some("claude")
    } else {
        cli.local.then_some("local")
    };
    let mut session = match agent::hosting() {
        // The Manager agent's session: its own tools, prompt and mode.
        true => agent::open(&mut Startup { answers })?,
        false => crate::app::open_selected_asking(
            backend,
            mode,
            cli.local,
            cli.saved.as_ref().map(|(id, _)| id.as_str()),
            &mut Startup { answers },
        )?,
    };
    if let Some((id, fork)) = &cli.saved {
        say(session.select_saved(id, *fork)?);
    } else if cli.resume || took_over {
        say(session.try_resume()?);
    }
    // Whoever attaches can `/trust`: the session is an interactive one.
    for line in session.start_hooks(true) {
        say(line);
    }
    let mut up = || {
        UP.store(true, std::sync::atomic::Ordering::SeqCst);
        match tell(json!({ "ready": true })) {
            // Nobody will ever show a session whose terminal left before
            // it was up; Manager's is listed there whatever became of the
            // reply.
            Err(e) if attended => {
                Err(anyhow::Error::new(e).context("the terminal that started it"))
            }
            _ => Ok(()),
        }
    };
    let hosted = crate::tui::Hosted { up: &mut up, notes };
    crate::tui::run_session(session, Some(hosted))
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

/// What a host writes on its standard error while it starts, in a file
/// of the coordinator's directory: read as it grows, and removed with
/// this.
#[cfg(tui)]
struct Log {
    path: std::path::PathBuf,
    file: std::fs::File,
}

#[cfg(tui)]
impl Log {
    /// A new file in `dir`, and the end of it the host writes to. `None`
    /// when there is nowhere to put one: the host then starts unheard.
    fn create(dir: &Path) -> Option<(Log, std::fs::File)> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .ok()?;
        Self::sweep(dir);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("host-{}-{n}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let writer = std::fs::OpenOptions::new()
            .create_new(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .ok()?;
        let file = std::fs::File::open(&path).ok()?;
        Some((Log { path, file }, writer))
    }

    /// Take away the files of starters that are gone: one that was killed
    /// while its session started could not remove its own.
    fn sweep(dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let pid = name.to_str().and_then(|n| {
                let (pid, _) = n
                    .strip_prefix("host-")?
                    .strip_suffix(".log")?
                    .split_once('-')?;
                pid.parse().ok()
            });
            if pid.is_some_and(|pid| !own::alive(pid)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// What was written since last read.
    fn more(&mut self) -> Vec<u8> {
        use std::io::Read;
        let mut bytes = Vec::new();
        let _ = self.file.read_to_end(&mut bytes);
        bytes
    }

    /// Show what was written since last read, on this process's stderr.
    fn show(&mut self) {
        use std::io::Write;
        let bytes = self.more();
        if !bytes.is_empty() {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(&bytes);
            let _ = err.flush();
        }
    }
}

#[cfg(tui)]
impl Drop for Log {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Start `atelier manager --host` for `project`, with the session's
/// `args`: in a session of its own, its standard output a pipe for
/// the outcome and its standard error a [`Log`] (see the module docs).
#[cfg(tui)]
fn spawn(
    project: &Path,
    args: &[String],
    attended: bool,
) -> Result<(std::process::Child, Option<Log>)> {
    ensure!(
        !coord::disabled(),
        "coordinator disabled by {}",
        coord::ENV_DISABLE
    );
    spawn_as(&crate::app::helper_exe()?, project, args, attended)
}

/// [`spawn`], of the atelier at `exe`.
#[cfg(tui)]
fn spawn_as(
    exe: &Path,
    project: &Path,
    args: &[String],
    attended: bool,
) -> Result<(std::process::Child, Option<Log>)> {
    use std::process::{Command, Stdio};
    let dir = std::path::absolute(coord::runtime_dir().context("no coordinator directory")?)?;
    let (log, stderr) = Log::create(&dir).unzip();
    let mut cmd = Command::new(exe);
    cmd.args(["manager", "--host"]);
    if attended {
        cmd.arg(ATTENDED);
    }
    // The leader of its own session, and so of its own process group:
    // not the starting terminal's, which it is to outlive.
    crate::tools::pty::own_session(&mut cmd);
    let child = cmd
        .args(args)
        .env(coord::ENV_DIR, dir)
        .current_dir(project)
        .stdin(if attended {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(stderr.map_or_else(Stdio::null, Stdio::from))
        .spawn()
        .context("starting the session's process")?;
    Ok((child, log))
}

/// What a host said of its start (see the module docs), read from the
/// line it wrote.
#[cfg(tui)]
enum Said {
    Ready,
    Ask(Value),
    Error(String),
    InUse(String),
    Unavailable(String),
    Exit(u8),
}

#[cfg(tui)]
impl Said {
    fn parse(line: &str) -> Option<Said> {
        let said: Value = serde_json::from_str(line).ok()?;
        let text = |key: &str| said[key].as_str().map(str::to_string);
        if said["ready"] == true {
            Some(Said::Ready)
        } else if said["ask"].is_object() {
            Some(Said::Ask(said["ask"].clone()))
        } else if let Some(why) = text("error") {
            Some(Said::Error(why))
        } else if let Some(why) = text("in_use") {
            Some(Said::InUse(why))
        } else if let Some(why) = text("unavailable") {
            Some(Said::Unavailable(why))
        } else {
            let code = said["exit"].as_u64()?;
            Some(Said::Exit(
                u8::try_from(code).unwrap_or(crate::headless::EXIT_ERROR),
            ))
        }
    }
}

/// How starting a session's host for a terminal went ([`start`]).
#[cfg(tui)]
pub(crate) enum Started {
    /// The session is up, hosted by the process of this pid.
    Ready(u32),
    /// Another process owns the directory's session after all.
    InUse,
    /// No background session can be had here, and why.
    Unavailable(String),
    /// The host said what there was to say: leave with this status.
    Exit(u8),
}

/// Start the session of `project` in a process of its own, for the
/// terminal this one is at: what the host has to say while it starts is
/// shown here, what it asks is asked here, and this returns once the
/// session is up — or will not be, with the host's own words for why.
/// `args`: the session's flags (`cli::Cli::session_args`), and
/// `--take-over`.
#[cfg(tui)]
pub(crate) fn start(project: &Path, args: &[String]) -> Result<Started> {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;
    let (mut child, mut log) = spawn(project, args, true)?;
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stdin = child.stdin.take();
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let show = |log: &mut Option<Log>| {
        if let Some(log) = log {
            log.show();
        }
    };
    let said = loop {
        match lines.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                // What it wrote before this line comes before it.
                show(&mut log);
                match Said::parse(&line) {
                    Some(Said::Ask(question)) => {
                        let answer = crate::tools::ask::Question::from_args(&question)
                            .ok()
                            .and_then(|question| {
                                use crate::agent::Ui;
                                crate::agent::StdoutUi::new().ask_user(&question)
                            });
                        if let Some(stdin) = &mut stdin {
                            let answer = json!({ "answer": answer_given(answer) });
                            let _ = writeln!(stdin, "{answer}");
                            let _ = stdin.flush();
                        }
                    }
                    Some(said) => break Some(said),
                    None => {}
                }
            }
            Err(RecvTimeoutError::Timeout) => show(&mut log),
            // It ended without a word: whatever it had to say is in the
            // log, a panic's message included.
            Err(RecvTimeoutError::Disconnected) => break None,
        }
    };
    drop(stdin);
    show(&mut log);
    drop(log);
    let pid = child.id();
    // Reaped whenever it ends: now, unless it hosts the session.
    let mut reap = move || child.wait();
    match said {
        Some(Said::Ready) => {
            std::thread::spawn(reap);
            Ok(Started::Ready(pid))
        }
        Some(Said::InUse(_)) => {
            let _ = reap();
            Ok(Started::InUse)
        }
        Some(Said::Unavailable(why)) => {
            let _ = reap();
            Ok(Started::Unavailable(why))
        }
        Some(Said::Exit(code)) => {
            let _ = reap();
            Ok(Started::Exit(code))
        }
        Some(Said::Error(why)) => {
            let _ = reap();
            anyhow::bail!("{why}")
        }
        Some(Said::Ask(_)) | None => {
            let how = reap().map_or_else(|e| e.to_string(), |status| status.to_string());
            anyhow::bail!("the session's process ended while it was starting ({how})")
        }
    }
}

/// Start the session of the directory `path` in a process of its own, for
/// Manager: nobody is at a terminal of it, so nothing is asked and what it
/// says while starting is kept only to explain a start that failed.
/// `saved`: the conversation to open (`true`: as a fork); without one the
/// directory's current conversation is resumed. The receiver gets the
/// host's pid once the session is up.
#[cfg(tui)]
pub(crate) fn launch(
    path: &str,
    saved: Option<(&str, bool)>,
) -> Result<std::sync::mpsc::Receiver<Result<u32>>> {
    use std::io::{BufRead, BufReader};
    let project = directory(path)?;
    let args: Vec<String> = match saved {
        Some((id, fork)) => vec![
            if fork { "--fork" } else { "--resume" }.to_string(),
            id.to_string(),
        ],
        None => vec!["--continue".to_string()],
    };
    let (mut child, mut log) = spawn(&project, &args, false)?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut started = || -> Result<u32> {
            let stdout = child.stdout.take().expect("piped stdout");
            let said = BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .find_map(|line| Said::parse(&line).filter(|said| !matches!(said, Said::Ask(_))));
            match said {
                Some(Said::Ready) => Ok(child.id()),
                Some(Said::Error(why) | Said::InUse(why)) => anyhow::bail!("{why}"),
                Some(Said::Unavailable(why)) => Err(own::Unavailable(why).into()),
                Some(Said::Exit(_) | Said::Ask(_)) => anyhow::bail!("could not open project"),
                // It ended without a word: its last ones are the reason.
                None => {
                    let said = log.as_mut().map(Log::more).unwrap_or_default();
                    let said = String::from_utf8_lossy(&said);
                    let last: Vec<&str> = said.lines().rev().take(3).collect();
                    let last: Vec<&str> = last.into_iter().rev().collect();
                    anyhow::bail!(
                        "no startup reply from the session's process{}{}",
                        if last.is_empty() { "" } else { ": " },
                        clean(&last.join(" · "))
                    )
                }
            }
        };
        let result = started();
        drop(log);
        let _ = tx.send(result);
        let _ = child.wait();
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a host says of its start is read as what it is, and anything
    /// else is not taken for an outcome.
    #[cfg(tui)]
    #[test]
    fn a_hosts_words_are_read_as_what_they_are() {
        assert!(matches!(
            Said::parse(r#"{"ready":true}"#),
            Some(Said::Ready)
        ));
        assert!(matches!(
            Said::parse(r#"{"error":"no such model"}"#),
            Some(Said::Error(why)) if why == "no such model"
        ));
        assert!(matches!(
            Said::parse(r#"{"in_use":"Project already open · pid 7"}"#),
            Some(Said::InUse(why)) if why.ends_with("pid 7")
        ));
        assert!(matches!(
            Said::parse(r#"{"unavailable":"no coordinator"}"#),
            Some(Said::Unavailable(why)) if why == "no coordinator"
        ));
        assert!(matches!(Said::parse(r#"{"exit":8}"#), Some(Said::Exit(8))));
        assert!(matches!(
            Said::parse(r#"{"ask":{"question":"Go?","options":["Yes","No"]}}"#),
            Some(Said::Ask(_))
        ));
        for other in ["", "ready", r#"{"ready":false}"#, r#"{"note":"x"}"#, "[1]"] {
            assert!(Said::parse(other).is_none(), "{other:?}");
        }
    }

    /// A question put to the terminal that started a session comes back
    /// answered as it was answered there.
    #[cfg(tui)]
    #[test]
    fn a_starters_answer_is_read_back_as_given() {
        use crate::tools::ask::{Answer, Choice, Question};
        let asked = Question {
            question: "Download the model (12 GB) now?".into(),
            options: vec![
                Choice {
                    label: "Download".into(),
                    description: Some("it can take a while".into()),
                },
                Choice {
                    label: "Not now".into(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_other: false,
        };
        // As the starter reads it from the host's line.
        let Some(Said::Ask(wire)) =
            Said::parse(&json!({ "ask": crate::events::question(&asked) }).to_string())
        else {
            panic!("a question");
        };
        let question = Question::from_args(&wire).unwrap();
        assert_eq!(question, asked);
        let line = |answer| json!({ "answer": answer_given(answer) }).to_string();
        let picked = Answer::Labels(vec!["Download".into()]);
        assert_eq!(answer_read(&line(Some(picked.clone())), &asked), picked);
        assert_eq!(
            answer_read(&line(Some(Answer::Declined)), &asked),
            Answer::Declined
        );
        assert_eq!(answer_read(&line(None), &asked), Answer::Declined);
        // What is no answer to the question declines it.
        for other in ["", "{}", r#"{"answer":{"labels":["Maybe"]}}"#] {
            assert_eq!(answer_read(other, &asked), Answer::Declined, "{other:?}");
        }
    }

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
