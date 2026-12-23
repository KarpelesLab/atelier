//! The Manager agent: a session that runs the operator's other sessions.
//!
//! The dashboard shows the sessions and lets a person act on each. The
//! Manager agent is the same controls in an agent's hands: the operator
//! gives it an order — from the dashboard, from a shell (`atelier manager
//! order`), or in its own conversation — and it carries the order out by
//! directing the sessions with the Manager tools ([`super::tools`]), then
//! reports.
//!
//! # A session like the others
//!
//! It is a background session ([`super::host`]) on the same machinery as
//! any project's: a process of its own, a claim with the coordinator, a
//! socket terminals attach to, a conversation that is saved and resumed.
//! What makes it the Manager agent is where it runs: [`home`], a directory
//! of atelier's own beside the projects' state. The session of that
//! directory is opened with a role ([`open`], `agent::role`) instead of as
//! a coding session, and since a directory has one session there is one
//! Manager agent per user.
//!
//! # What it is given
//!
//! - **Tools**: the Manager tools ([`tools::agent_registry`]), and `ask`,
//!   `todo` and `memory` ([`OWN_TOOLS`]). Nothing that reads or changes a
//!   file or runs a command: it does no session's work. With a CLI backend
//!   the CLI's own tools that ask leave are refused.
//! - **A prompt**: its role ([`ROLE`]) and [`tools::guide`].
//! - **The operator's settings**: backend, providers, permission rules,
//!   hooks, instruction files and memory, from the user-global file — with
//!   `[manager] model` in place of the main model when set. No project
//!   file is read, no MCP server is connected, and it does not join the
//!   other instances: the only voice it hears is the operator's.
//! - **A fixed mode**, `auto-edit`, whatever the configured default: its
//!   calls to the Manager tools ask no approval of their own, and an `ask`
//!   rule of the operator's still asks, which `yolo` would not.
//! - **News**: when a session it sent work to finishes or needs attention
//!   after its own turn ended, it is told, and starts a turn — at most
//!   `[manager] wake_max` in a row without a word from the operator.
//!
//! # Giving it an order
//!
//! [`give`] is the one way in for the dashboard and the shell: it starts
//! the agent when it is not running ([`ensure`]), then starts a turn with
//! the order, or adds the order to the turn in progress.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::link::{self, Asking, Link, Request};
#[cfg(tui)]
use super::tools::{self, Policy};
use crate::own::{self, Live};
use crate::serve::code;

/// The Manager agent's session, as lists name it.
pub(crate) const NAME: &str = "Manager agent";

/// Its directory, beside `projects/` in atelier's state.
const DIR: &str = "manager";

/// The built-in tools it has besides the Manager tools.
#[cfg(tui)]
const OWN_TOOLS: [&str; 3] = ["ask", "todo", "memory"];

/// Turns its news may start in a row, when `[manager] wake_max` does not
/// say.
#[cfg(tui)]
const DEFAULT_WAKE_MAX: u32 = 20;

/// How long it has to come up.
#[cfg(tui)]
const START: Duration = Duration::from_secs(60);
/// How long a session that said it is ready has to show it.
#[cfg(tui)]
const SETTLE: Duration = Duration::from_secs(10);
/// How long an order that was waiting for the turn in progress has to
/// start a turn of its own once that one is over.
const NEXT_TURN: Duration = Duration::from_secs(60);
/// How long an order waits for a session that is between two states — a
/// turn about to start, a command about to end — to take it.
const BETWEEN: Duration = Duration::from_secs(15);

#[cfg(tui)]
const ROLE: &str = "\
You are the Manager agent of Atelier: the operator's supervisor for the Atelier sessions on this \
machine. Each session is a coding agent at work in one project directory. The operator gives you \
orders; you carry them out by directing those sessions with the tools below, and you report back \
plainly.

- Never do a session's work yourself. You have no tools that read or change files or run \
commands, by design: what needs doing in a project is done by the session of that project. Start \
one if none runs there.
- Pass on what the operator asked for, completely: a session knows nothing of this conversation. \
Say what is to be done and what counts as done.
- Follow up. Wait for the sessions you gave work to, read what they answered, and tell the \
operator, session by session, what was done, what failed and what is still waiting. Report as \
done only what you have read.
- When an order is unclear, or a session asks something only the operator can decide, ask the \
operator with the `ask` tool instead of guessing.
- You keep running when the operator looks away. A prompt that begins with \"[Atelier Manager]\" \
was not typed by them: it tells you that a session you gave work to has finished or needs \
attention.
- Your own session is on the list too, marked as yours. It is not one to manage.";

/// Where the Manager agent's session runs: a directory of the user's own,
/// in atelier's state (`$XDG_STATE_HOME/atelier/manager`, else
/// `~/.local/state/atelier/manager`; `ATELIER_STATE_DIR` moves it with the
/// rest). Whether or not it exists yet.
fn place() -> Option<PathBuf> {
    crate::state::own_dir(DIR)
}

/// That directory, made if it was not there: only its user can enter it.
pub(crate) fn home() -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = place().context(
        "nowhere to keep the Manager agent's session: set HOME, XDG_STATE_HOME or \
         ATELIER_STATE_DIR",
    )?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    dir.canonicalize()
        .with_context(|| format!("opening {}", dir.display()))
}

/// Whether `dir` is the Manager agent's directory.
pub(crate) fn is_home(dir: &Path) -> bool {
    place().is_some_and(|home| home == dir || home.canonicalize().is_ok_and(|real| real == dir))
}

/// This process hosts the Manager agent's session.
#[cfg(tui)]
static HOSTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called by a host process before it opens its session: one started in
/// the Manager agent's directory hosts the Manager agent.
#[cfg(tui)]
pub(super) fn host_here() {
    let here = std::env::current_dir().is_ok_and(|dir| is_home(&dir));
    HOSTING.store(here, std::sync::atomic::Ordering::SeqCst);
}

/// Whether this process hosts the Manager agent's session ([`host_here`]).
#[cfg(tui)]
pub(super) fn hosting() -> bool {
    HOSTING.load(std::sync::atomic::Ordering::SeqCst)
}

/// The Manager agent's session, in the current directory (see the module
/// docs). What opening it has to say and ask goes to `ui`.
#[cfg(tui)]
pub(super) fn open(ui: &mut dyn crate::agent::Ui) -> Result<crate::agent::Session> {
    // A file that cannot be read may have said no.
    let policy = Policy::from_user().unwrap_or_else(|e| {
        ui.notice(&format!("{e:#}; tool approvals stay with the operator"));
        Policy { approvals: false }
    });
    let manager = crate::settings::Settings::load_user()
        .map(|user| user.manager)
        .unwrap_or_default();
    let (mut tools, news, expecting) = tools::agent_registry(policy);
    tools.absorb(crate::tools::builtin_registry().filtered(|name| OWN_TOOLS.contains(&name)));
    let mut session = crate::app::open_role(
        format!("{ROLE}\n\n{}", tools::guide(policy)),
        tools,
        manager.model.as_deref(),
        crate::permissions::Mode::AutoEdit,
        ui,
    )?;
    session.set_news(news, manager.wake_max.unwrap_or(DEFAULT_WAKE_MAX));
    // (While it waits to hear of a session, it is not left alone for good.)
    session.set_expecting(expecting);
    Ok(session)
}

/// The Manager agent's session, when it is running.
pub(crate) fn find() -> Result<Option<Live>> {
    let home = home()?;
    match own::find(&home)? {
        Some(live) if live.record.kind != own::Kind::Managed => bail!(
            "the Manager agent's directory ({}) is taken by another session (pid {}, {}): end \
             that one first",
            home.display(),
            live.record.pid,
            live.record.kind.name()
        ),
        found => Ok(found),
    }
}

/// The Manager agent's session, started if it is not running.
pub(crate) fn ensure() -> Result<Live> {
    if let Some(live) = find()? {
        return Ok(live);
    }
    start()
}

#[cfg(tui)]
fn start() -> Result<Live> {
    let home = home()?;
    let path = home.to_str().context("the directory's path is not UTF-8")?;
    let failed = link::start(path, None, START).err();
    // Ready is said a moment before the session takes remotes; and a start
    // that lost to another one finds that one's session.
    let deadline = Instant::now() + SETTLE;
    loop {
        let found = find()?;
        let up = |live: &&Live| live.status.as_ref().is_some_and(|s| s["remote"] == true);
        if let Some(live) = found.as_ref().filter(up) {
            return Ok(live.clone());
        }
        if Instant::now() >= deadline || (failed.is_some() && found.is_none()) {
            return Err(match failed {
                Some(e) => e.context("starting the Manager agent"),
                None => {
                    anyhow::anyhow!("the Manager agent started and is not answering yet: try again")
                }
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(not(tui))]
fn start() -> Result<Live> {
    bail!(
        "the Manager agent is not running, and this build has no terminal interface, which hosts \
         background sessions"
    )
}

/// An order, given: the attachment it went through, for whoever follows
/// the turn.
pub(crate) struct Given {
    link: Link,
    /// The Manager agent's process.
    pub pid: u32,
    /// The turn the order is part of: the one it started, or the one in
    /// progress it was added to.
    pub turn: u64,
    /// It was added to a turn in progress, and waits for the model's next
    /// step — or for a turn of its own, if that one ends first.
    pub steered: bool,
    text: String,
}

/// Give the Manager agent the order `text`, starting it if it is not
/// running. A turn starts with it, or it joins the turn in progress. The
/// error says why it was not given: nothing is left half-sent.
pub(crate) fn give(text: &str) -> Result<Given> {
    let live = ensure()?;
    let mut link = Link::open(&live.record)?;
    // What it waits on is asked of the operator, and an order is no answer.
    if let Some(request) = link.pending().first() {
        let asked = asked(request);
        link.close();
        bail!(
            "the Manager agent is waiting for the operator's answer, and takes no order until \
             it has one. {asked}\nAnswer in Atelier Manager (`atelier manager`: Enter on the \
             Manager agent), then give the order again"
        );
    }
    let mut running = link.turn;
    // (Again, for a while: a turn can start or end between looking and
    // sending, and what another remote just sent is a moment in becoming
    // the turn this order joins.)
    let deadline = Instant::now() + BETWEEN;
    while Instant::now() < deadline {
        let sent = match running {
            Some(turn) => link.call(
                "turn/steer",
                json!({ "text": text, "turn": turn }),
                link::PATIENT,
            ),
            None => link.call("turn/start", json!({ "text": text }), link::PATIENT),
        };
        let refused =
            |e: &anyhow::Error| link::refusal(e).map(|r| (r.code, r.data["turn"].as_u64()));
        match sent {
            Ok(result) => {
                let turn = result["turn"].as_u64().or(running).unwrap_or(0);
                return Ok(Given {
                    link,
                    pid: live.record.pid,
                    turn,
                    steered: running.is_some(),
                    text: text.to_string(),
                });
            }
            Err(e) => match refused(&e) {
                Some((code::TURN_RUNNING, Some(turn))) if running.is_none() => {
                    running = Some(turn);
                }
                // Busy with something that is not a turn, or not one yet.
                Some((code::TURN_RUNNING, None)) if running.is_none() => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Some((code::NO_TURN, _)) if running.is_some() => running = None,
                Some(_) => {
                    link.close();
                    bail!("the Manager agent refused the order: {e:#}");
                }
                None => bail!(
                    "delivery to the Manager agent is not confirmed: {e:#}. It may still take \
                     the order: look in Atelier Manager before giving it again"
                ),
            },
        }
    }
    link.close();
    bail!(
        "the Manager agent is busy with something that is not a turn (a command typed at its \
         terminal, or a turn about to start): the order was not given. Try again"
    )
}

/// How the turn of an order ended.
pub(crate) struct Outcome {
    /// `turn/ended`'s `status`.
    pub status: String,
    /// What went wrong, when something did.
    pub error: Option<String>,
    /// The Manager agent's reply: its last message of the turn.
    pub reply: String,
}

impl Given {
    /// Let go of the Manager agent: the turn goes on.
    pub(crate) fn leave(self) {
        self.link.close();
    }

    /// Wait for the turn the order is part of to end. The error is a turn
    /// whose end will not be seen from here — the agent stopped to ask the
    /// operator, the order was dropped, the session ended — and says which.
    pub(crate) fn wait(mut self) -> Result<Outcome> {
        // The turn the order is known to be part of; until then it waits
        // behind the turn it was added to.
        let mut part_of = (!self.steered).then_some(self.turn);
        let mut said: std::collections::HashMap<u64, String> = Default::default();
        let mut deadline: Option<Instant> = None;
        let order = self.text.trim().to_string();
        let ours = |text: &Value| text.as_str().is_some_and(|t| t.contains(&order));
        let ended = loop {
            if deadline.is_some_and(|at| Instant::now() >= at) {
                bail!(
                    "the turn the order was added to ended, and none started with the order: it \
                     may have been dropped. Look in Atelier Manager"
                );
            }
            let Some(message) = self.link.read(Duration::from_millis(500)).map_err(|e| {
                e.context("the Manager agent's session ended, or closed the connection")
            })?
            else {
                continue;
            };
            let p = &message["params"];
            let turn = p["turn"].as_u64();
            match message["method"].as_str() {
                Some("event/text") => {
                    if let (Some(turn), Some(text)) = (turn, p["text"].as_str()) {
                        said.entry(turn).or_default().push_str(text);
                    }
                }
                Some("event/delivered") if part_of.is_none() && ours(&p["text"]) => part_of = turn,
                Some("turn/started") if part_of.is_none() && ours(&p["text"]) => {
                    part_of = turn;
                    deadline = None;
                }
                Some("event/dropped") if part_of.is_none() => bail!(
                    "what waited for the Manager agent's turn was dropped ({}), the order with \
                     it: it was not taken",
                    p["by"].as_str().unwrap_or("at its terminal")
                ),
                Some("turn/ended") if turn.is_some() && turn == part_of => break p.clone(),
                // The turn it waited behind is over: it is the next prompt.
                Some("turn/ended") if part_of.is_none() => {
                    deadline = Some(Instant::now() + NEXT_TURN);
                }
                Some(method @ ("question/request" | "approval/request")) => {
                    let kind = match method {
                        "question/request" => Asking::Question,
                        _ => Asking::Approval,
                    };
                    let request = Request {
                        id: message["id"].as_u64().unwrap_or(0),
                        kind,
                        params: p.clone(),
                        clipped: false,
                    };
                    let asked = asked(&request);
                    self.link.close();
                    bail!(
                        "the Manager agent stopped to ask the operator, and its turn waits for \
                         the answer. {asked}\nAnswer in Atelier Manager (`atelier manager`: Enter \
                         on the Manager agent)"
                    );
                }
                Some("session/closed") => bail!(
                    "the Manager agent's session ended ({}) before its turn did",
                    p["reason"].as_str().unwrap_or("closed")
                ),
                _ => {}
            }
        };
        // Its last message is the reply; what it said on the way to it is
        // in its conversation.
        let turn = part_of.unwrap_or(self.turn);
        let reply = last_reply(&mut self.link)
            .or_else(|| said.remove(&turn))
            .unwrap_or_default();
        self.link.close();
        Ok(Outcome {
            status: ended["status"].as_str().unwrap_or("completed").to_string(),
            error: ended["error"].as_str().map(str::to_string),
            reply: reply.trim().to_string(),
        })
    }
}

/// The last thing the session said, as its history has it now that it is
/// idle: a CLI backend's latest reply, or the last assistant message.
fn last_reply(link: &mut Link) -> Option<String> {
    let page = link
        .call(
            "session/history",
            json!({ "limit": 30 }),
            Duration::from_secs(10),
        )
        .ok()?;
    let filled = |text: &&str| !text.trim().is_empty();
    if let Some(reply) = page["recent"]["reply"].as_str().filter(filled) {
        return Some(reply.to_string());
    }
    let items = page["items"].as_array()?;
    // Only what was said since the last prompt is this turn's.
    (items.iter().rev())
        .take_while(|item| item["type"] != "user")
        .filter(|item| item["type"] == "assistant")
        .find_map(|item| item["text"].as_str().filter(filled))
        .map(str::to_string)
}

/// What the Manager agent asks the operator, for a shell: in a few lines.
fn asked(request: &Request) -> String {
    let p = &request.params;
    let short = |text: &str, max: usize| -> String {
        let text = super::clean(text.trim());
        match text.char_indices().nth(max) {
            Some((cut, _)) => format!("{}…", &text[..cut]),
            None => text,
        }
    };
    match request.kind {
        Asking::Question => {
            let mut lines = vec![format!(
                "It asks: {}",
                short(p["question"].as_str().unwrap_or_default(), 600)
            )];
            for (n, option) in p["options"].as_array().into_iter().flatten().enumerate() {
                let label = option["label"].as_str().or(option.as_str());
                lines.push(format!(
                    "  {}. {}",
                    n + 1,
                    short(label.unwrap_or_default(), 200)
                ));
            }
            lines.join("\n")
        }
        Asking::Approval => {
            let arguments = match &p["arguments"] {
                Value::String(raw) => raw.clone(),
                other => other.to_string(),
            };
            format!(
                "It asks leave to run `{}`: {}",
                short(p["tool"].as_str().unwrap_or("?"), 100),
                short(&arguments, 400)
            )
        }
    }
}

const USAGE: &str = "\
usage: atelier manager order [--no-wait] [--] <order...>

Give the Manager agent an order, starting it if it is not running. It
carries the order out by directing your other sessions (see docs/manager.md).
The order is the remaining arguments, or standard input when there are none.

Waits for the agent's turn to end and prints its reply. An order given while
a turn is in progress is added to that turn.

  --no-wait   return once the order is given: the agent works on in the
              background, and `atelier manager` shows it

Exit status: 0 when the turn completed (or, with --no-wait, the order was
given); 1 when it was not given, the turn failed or was interrupted, or the
agent stopped to ask you something; 2 for a usage error.";

/// `atelier manager order …`, to the exit status.
pub(super) fn order(args: &[String]) -> Result<u8> {
    use crate::headless::{EXIT_ERROR, EXIT_USAGE};
    let mut wait = true;
    let mut words: Vec<&str> = Vec::new();
    let mut options = true;
    for arg in args {
        match arg.as_str() {
            "--" if options => options = false,
            "-h" | "--help" if options => {
                println!("{USAGE}");
                return Ok(0);
            }
            "--no-wait" if options => wait = false,
            other if options && other.starts_with('-') && other.len() > 1 => {
                eprintln!("atelier: unknown argument '{other}'\n\n{USAGE}");
                return Ok(EXIT_USAGE);
            }
            word => words.push(word),
        }
    }
    let mut text = words.join(" ");
    if text.trim().is_empty() {
        use std::io::{IsTerminal, Read};
        if !std::io::stdin().is_terminal() {
            std::io::stdin()
                .read_to_string(&mut text)
                .context("reading the order from standard input")?;
        }
    }
    let text = text.trim();
    if text.is_empty() {
        eprintln!("atelier: no order given\n\n{USAGE}");
        return Ok(EXIT_USAGE);
    }
    let given = match give(text) {
        Ok(given) => given,
        Err(e) => {
            eprintln!("atelier: {e:#}");
            return Ok(EXIT_ERROR);
        }
    };
    let how = match given.steered {
        true => format!("added to its turn {}", given.turn),
        false => format!("turn {}", given.turn),
    };
    if !wait {
        eprintln!(
            "atelier: order given to the Manager agent (pid {}, {how}). `atelier manager` \
             shows it.",
            given.pid
        );
        given.leave();
        return Ok(0);
    }
    match given.wait() {
        Ok(outcome) => {
            if !outcome.reply.is_empty() {
                println!("{}", outcome.reply);
            }
            match (outcome.status.as_str(), outcome.error) {
                ("completed", _) => Ok(0),
                (status, Some(error)) => {
                    eprintln!("atelier: the Manager agent's turn ended in {status}: {error}");
                    Ok(EXIT_ERROR)
                }
                (status, None) => {
                    eprintln!("atelier: the Manager agent's turn ended: {status}");
                    Ok(EXIT_ERROR)
                }
            }
        }
        Err(e) => {
            eprintln!("atelier: {e:#}");
            Ok(EXIT_ERROR)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_directory_is_atelier_s_own_and_no_project_s() {
        let home = home().unwrap();
        assert!(home.is_dir());
        assert!(home.ends_with(DIR), "{}", home.display());
        assert!(is_home(&home));
        assert!(!is_home(home.parent().unwrap()));
        assert!(!is_home(&home.join("sub")));
        // Beside the projects' state, not among it.
        let state = crate::state::dir(&home).unwrap();
        assert!(state.parent().unwrap().ends_with("projects"), "{state:?}");
        assert_eq!(home.parent(), state.parent().unwrap().parent());
    }

    #[test]
    fn what_it_asks_is_said_in_a_few_lines() {
        let question = Request {
            id: 1,
            kind: Asking::Question,
            params: json!({
                "question": "Which\x1b[2J branch?",
                "options": [{ "label": "main" }, "next"],
            }),
            clipped: false,
        };
        assert_eq!(
            asked(&question),
            "It asks: Which [2J branch?\n  1. main\n  2. next"
        );
        let approval = Request {
            id: 2,
            kind: Asking::Approval,
            params: json!({ "tool": "session_stop", "arguments": { "session": "x".repeat(900) } }),
            clipped: false,
        };
        let asked = asked(&approval);
        assert!(
            asked.starts_with("It asks leave to run `session_stop`: {"),
            "{asked}"
        );
        assert!(
            asked.ends_with('…') && asked.chars().count() < 500,
            "{asked}"
        );
    }

    #[cfg(tui)]
    #[test]
    fn its_prompt_names_only_tools_it_has() {
        for approvals in [true, false] {
            let policy = Policy { approvals };
            let (mut tools, _news, _expecting) = tools::agent_registry(policy);
            tools.absorb(crate::tools::builtin_registry().filtered(|n| OWN_TOOLS.contains(&n)));
            let prompt = format!("{ROLE}\n\n{}", tools::guide(policy));
            for word in prompt.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                if word.starts_with("session_") || word.starts_with("sessions_") {
                    assert!(tools.get(word).is_some(), "{word}");
                }
            }
            for name in OWN_TOOLS {
                assert!(tools.get(name).is_some(), "{name}");
            }
            // Nothing that does a session's work.
            for name in ["bash", "write", "edit", "read", "task", "web_fetch"] {
                assert!(tools.get(name).is_none(), "{name}");
            }
        }
    }
}
