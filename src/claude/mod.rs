//! Claude backend: atelier as a frontend for the user's own Claude Code CLI.
//!
//! In Claude mode atelier doesn't call a model API itself. It launches the
//! `claude` binary the user has already installed and signed in to —
//! unmodified — in headless stream-json mode, and acts as its interface:
//! each user turn is written to the child's stdin as a JSON line, and the
//! child's event stream (text/thinking deltas, tool calls and results,
//! permission requests, the end-of-turn result) is rendered through the same
//! [`Ui`] as the OpenAI-compatible loop. atelier never sees credentials;
//! authentication is whatever the user's `claude` is configured with.
//!
//! The agent loop, built-in tools and compaction are Claude Code's. atelier
//! contributes its configured MCP servers (`--mcp-config`), its per-turn
//! project context (prepended to each user turn), and the UI — including
//! permission prompts, which arrive as `can_use_tool` control requests
//! (`--permission-prompt-tool stdio`).
//!
//! # Permission requests
//!
//! A request for one of claude's own tools is judged like a call to
//! atelier's: its name and arguments are mapped to the tool the permission
//! rules know ([`rule_subject`]: `Bash` is `bash`, `Edit` is `edit`, …) and
//! put to the session's rules and mode ([`ToolHost::permit`], see
//! [`crate::permissions`]). So a `deny = ["bash(rm *)"]` stops claude's
//! `Bash` as it stops atelier's, plan mode refuses claude's `Write`, an
//! allow rule answers without a prompt, and "always" saves an atelier rule.
//! Only what the rules leave open reaches [`Ui::ask_approval`].
//!
//! One child process lives for the whole conversation (stream-json input
//! accepts any number of turns). It is restarted with `--resume <session>`
//! when it has to be relaunched (MCP config changed, or it died).
//!
//! # Subagents
//!
//! What a subagent does arrives on the same stream, marked with the id of
//! the `Agent`/`Task` call that started it (`parent_tool_use_id`). Its tool
//! calls, and the ones that fail, are shown as [`Ui::activity`] lines under
//! that call (`  ⤷ Bash ls /`), named after the call's `description` when
//! several subagents run or the one reporting runs in the background. Its
//! text, reasoning and token counts stay out of the conversation's: claude
//! hands its final report back as the `Agent` call's result.
//!
//! # Turns, background work, and stopping
//!
//! Background subagents and shells live inside the child, and finishing ones
//! make claude run turns of its own (to report back) whenever it likes — so
//! the output stream is read continuously by a thread, a turn is tracked by
//! the `uuid` atelier gives its user message (`command_lifecycle` events say
//! when that message's turn has completed), and output arriving between
//! turns is rendered by [`Bridge::pump`].
//!
//! Messages the user types while a turn runs ([`Ui::take_queued`]) are handed
//! to claude while a tool is running: claude delivers queued messages at the
//! turn's next step, after the tool results, the way its own TUI does. Until
//! then they stay in atelier's queue, where Ctrl-C can still drop them (once
//! handed over, a stop delivers them along with the stop message). The turn
//! ends when every message sent during it has completed.
//!
//! **Background work is never killed unless the user explicitly asks.** That
//! rules out claude's own `interrupt` request, which stops background agents
//! along with the turn. Ctrl-C instead *preempts* the turn: atelier queues a
//! short stop message and asks claude to deliver it now (`interrupt` with
//! `send_now`), which ends the running turn the way a newly typed message
//! does and leaves background work alone. The same rule is why the process
//! is only ever dropped (which ends everything in it) with no background
//! tasks running, or on an explicit `/new force` / repeated quit.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::agent::{Ui, clip, summarize};
use crate::permissions;
use crate::provider::ToolSpec;
use crate::settings::Settings;

use crate::cli_bridge::Process;
#[cfg(unixlike)]
use crate::cli_bridge::host;
pub(crate) use crate::cli_bridge::new_uuid;
pub use crate::cli_bridge::{Incoming, ToolHost};
#[cfg(unixlike)]
pub use host::relay;

/// Appended to Claude Code's own system prompt so it knows about the
/// context block atelier prepends to user turns.
const APPEND_SYSTEM_PROMPT: &str = "\
The user is talking to you through atelier, a terminal frontend. A user \
message may begin with an <atelier-context> block that atelier gathered \
automatically just before sending (git status, diff, project layout, build \
diagnostics). Treat it as the current state of the project; the user did \
not type it.";

/// Added when atelier's tools are offered alongside claude's own.
const TOOLS_ALONGSIDE: &str = "\
atelier's own tools are available as `mcp__atelier__*` (file tools confined \
to the project with read-before-edit tracking, a sandboxed `node` scripting \
tool, and more); use them where they fit.";

/// Added when atelier's tools replace claude's overlapping built-ins.
const TOOLS_REPLACING: &str = "\
In this session your built-in file, shell and fetch tools (Read, Write, \
Edit, NotebookEdit, Bash, Monitor, WebFetch, …) are switched off; atelier's \
tools (`mcp__atelier__*`) replace them, and run with atelier's own \
approval policy. They take a `path` argument relative to the project root. \
- `read` instead of Read: text with line numbers, images (you see them), \
PDFs (`pages` for large ones), notebooks; files outside the project need \
the user's approval. \
- `write`, `edit`, `multiedit`, `apply_patch` (unified diff) instead of \
Write/Edit; `notebook_edit` instead of NotebookEdit. Read a file before \
editing it. \
- `bash` instead of Bash. For long-running commands (servers, watchers, big \
builds) pass `background: true`, then `bash_output` to read new output or \
wait for it to finish or print a pattern (`wait_ms`, `until`) — instead of \
Monitor — and `bash_kill` to stop it. Never pipe a command into tail, head \
or grep to shorten its output: pass bash's `tail`, `head` or `grep` \
parameter instead, which keeps the command's own exit status and all of its \
output (`bash_output` with the id the result names shows another part). \
Pass `interactive: true` for a command the user will have to type to (a \
password, a 2FA code, a login); never answer such a prompt yourself. \
- `grep`, `glob`, `ls`, `tree` to search and explore; `symbols` to navigate \
code (where a name is defined, who uses it, what a file declares); \
`web_fetch` instead of WebFetch; `todo` for a task list; `node` for sandboxed JavaScript. \
- `ask` instead of AskUserQuestion, to put a question with options to the \
user.";

/// claude's built-ins that atelier's tools replace, switched off when those
/// are offered (unless the user keeps them). Names from several claude
/// versions; ones a given version lacks are ignored.
const REPLACED_BUILTINS: &[&str] = &[
    "Read",
    "Write",
    "Edit",
    "MultiEdit",
    "NotebookEdit",
    "NotebookRead",
    "Bash",
    "BashOutput",
    "KillBash",
    "KillShell",
    "Monitor",
    "Glob",
    "Grep",
    "LS",
    "WebFetch",
    "TodoWrite",
    "AskUserQuestion",
];

/// Delivered (preempting the running turn) when the user presses Ctrl-C.
const STOP_MESSAGE: &str = "\
[atelier] The user pressed Ctrl-C to stop this turn. Stop here: do not \
continue the interrupted work or start anything new. Background agents and \
tasks are still running; leave them alone. Reply with one short line saying \
where you stopped.";

/// The `result` subtype claude ends a turn with when `--max-turns` ran out
/// (such a result carries no text, so the subtype is what gets reported).
const MAX_TURNS_RESULT: &str = "error_max_turns";

/// How often a waiting turn checks whether the user asked to stop.
const POLL: Duration = Duration::from_millis(50);

/// How long [`Bridge::models`] waits for claude to answer.
const MODELS_TIMEOUT: Duration = Duration::from_secs(15);

/// claude's tools that start a subagent (`Task` in older versions).
const AGENT_TOOLS: &[&str] = &["Agent", "Task"];

/// Calls a subagent makes that are claude's plumbing rather than its work
/// (handing its report back), so not shown.
const UNSHOWN_SUBAGENT_TOOLS: &[&str] = &["SubagentHandback"];

/// What `/models` offers when claude can't be asked: the aliases `--model`
/// takes in every recent version.
const MODEL_ALIASES: &[(&str, &str)] = &[
    ("default", "claude's recommended model"),
    ("opus", "the latest Opus"),
    ("sonnet", "the latest Sonnet"),
    ("haiku", "the latest Haiku"),
];

/// How to launch the CLI.
pub struct Launch<'a> {
    /// The `claude` executable.
    pub bin: &'a str,
    /// `--model`, when the user picked one; otherwise Claude Code's default.
    pub model: Option<&'a str>,
    /// Claude session to continue (`--resume`).
    pub resume: Option<&'a str>,
    /// Keep claude's built-ins that overlap atelier's tools, instead of
    /// switching them off.
    pub keep_builtins: bool,
    /// `--max-turns`: the most agentic turns claude takes per prompt before
    /// ending it with an `error_max_turns` result.
    pub max_turns: Option<u32>,
}

/// Per-session overrides used by Atelier's CLI frontend.
#[derive(Default)]
pub(crate) struct Options<'a> {
    pub budget: Option<std::sync::Arc<crate::usage::Budget>>,
    pub fork: bool,
    pub through: Option<&'a str>,
    pub effort: Option<&'a str>,
    /// System prompt for a standalone, read-only review.
    pub review: Option<&'a str>,
    /// The session's own system prompt, for a session that is not a coding
    /// session but has a role (see `agent::role`): claude speaks from it in
    /// place of its own prompt, and is launched with none of its built-in
    /// tools — whatever `keep_builtins` says — and no MCP server but
    /// atelier's relay. `None` is a coding session: claude's own prompt,
    /// with what atelier adds to it.
    pub system: Option<&'a str>,
}

/// A running `claude` child speaking stream-json.
pub struct Bridge {
    /// Serves atelier's tools to claude; `None` when there are none to offer
    /// (or no Unix sockets).
    #[cfg(unixlike)]
    _host: Option<host::Host>,
    process: Process,
    /// Claude's session id, from the `init` event (stable across turns).
    session_id: Option<String>,
    pub(crate) last_message: Option<String>,
    /// Model actually serving the session, from the `init` event.
    model: Option<String>,
    /// tool_use id -> tool name, so results can be labeled.
    tool_names: HashMap<String, String>,
    /// Subagents that may still report, by the id of the call that started
    /// them (see [the module docs](self#subagents)).
    agents: HashMap<String, Subagent>,
    /// The models claude offers, once asked ([`Bridge::models`]).
    models: Option<Vec<ModelChoice>>,
    /// Streamed text stopped mid-line: subagent activity is held in `held`
    /// until the line is complete.
    mid_line: bool,
    held: Vec<String>,
    /// Background tasks (subagents, background shells, monitors) running in
    /// the child, per its latest `background_tasks_changed`.
    background: usize,
    /// Context size at the latest model request.
    context: u32,
    /// Output tokens not yet collected by [`Bridge::take_output`].
    output: u64,
    usage: crate::usage::cli::Claude,
    budget: Option<std::sync::Arc<crate::usage::Budget>>,
    pending_usage: crate::usage::cli::ClaudeLive,
    pub(crate) reports: Vec<crate::usage::cli::Report>,
    /// Model requests (assistant messages reporting usage) not yet collected
    /// by [`Bridge::take_steps`].
    steps: u32,
    /// The final answer of the last turn that completed, until collected by
    /// [`Bridge::take_answer`] (for `turn_end` hooks).
    answer: Option<String>,
    /// The `stop_reason` of the `result` that ended the awaited turn
    /// (`end_turn`, `max_tokens`, `refusal`, …), if claude gave one.
    stop: Option<String>,
}

/// Progress of the turn [`Bridge::turn`] is waiting on.
struct TurnState {
    /// uuids of the user messages whose completion ends the turn: the user's
    /// own and those handed over mid-turn, or the stop message once Ctrl-C
    /// was pressed.
    awaiting: Vec<String>,
    /// Messages handed over mid-turn and not yet started, by uuid, so the
    /// transcript can show each one when claude delivers it.
    injected: HashMap<String, String>,
    /// Tool calls of this turn still running: queued messages are handed
    /// over only then (see the module docs).
    tools: HashSet<String>,
    /// An awaited message has started running (results seen before that
    /// belong to some other turn, e.g. one reporting a finished background
    /// agent).
    started: bool,
    /// Ctrl-C was pressed and the stop message sent.
    stopping: bool,
    /// The failure reported by the awaited turn's `result`, if any.
    error: Option<String>,
    done: bool,
}

/// A subagent claude started: what its activity lines are attributed to.
struct Subagent {
    /// The `description` its `Agent` call gave (else its type).
    label: String,
    /// It runs in the background: its call returned at once, and it goes
    /// on reporting until claude says it finished.
    background: bool,
}

/// A model claude offers, as its `initialize` response lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    /// What `--model` (and `/model`) takes: `opus`, `sonnet`, a full id.
    pub value: String,
    /// claude's one-line description.
    pub description: String,
}

/// How atelier's tools appear in claude: `mcp__atelier__<tool>`.
#[cfg(unixlike)]
const TOOL_PREFIX: &str = "mcp__atelier__";

impl Bridge {
    /// Spawn the CLI in `root`, wired to the MCP servers in `settings` and
    /// offering atelier's `tools`.
    pub fn spawn(
        launch: &Launch,
        root: &Path,
        settings: &Settings,
        tools: Vec<ToolSpec>,
    ) -> Result<Self> {
        Self::spawn_at(launch, root, settings, tools, Options::default())
    }

    pub(crate) fn spawn_at(
        launch: &Launch,
        root: &Path,
        settings: &Settings,
        tools: Vec<ToolSpec>,
        options: Options<'_>,
    ) -> Result<Self> {
        let Options {
            budget,
            fork,
            through,
            effort,
            review,
            system,
        } = options;
        let (tx, incoming) = mpsc::channel();
        let mut cmd = Command::new(launch.bin);
        // In delegate mode all host tool calls must pass Atelier's gate,
        // including calls Claude might otherwise approve internally. A
        // session with a role has the tools of its role, which atelier
        // relays, and none of claude's.
        let relay_only =
            review.is_some() || system.is_some() || tools.iter().any(|t| t.name == "vm_task");
        if relay_only {
            cmd.args(["--tools", "", "--strict-mcp-config"]);
        }
        if review.is_some() {
            cmd.args([
                "--restricted",
                "--disable-slash-commands",
                "--no-session-persistence",
            ]);
        }
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
        ]);
        if let Some(m) = launch.model {
            cmd.args(["--model", m]);
        }
        if let Some(level) = effort.filter(|level| *level != "off") {
            cmd.args(["--effort", level]);
        }
        if let Some(id) = launch.resume {
            cmd.args(["--resume", id]);
            if fork {
                cmd.arg("--fork-session");
                if let Some(message) = through {
                    cmd.args(["--resume-session-at", message]);
                }
            }
        }
        if let Some(n) = launch.max_turns {
            cmd.args(["--max-turns", &n.to_string()]);
        }
        let mut mcp = if relay_only {
            None
        } else {
            mcp_config(settings)
        };
        // atelier's own tools, unless a configured server already took the
        // name. claude may run them without asking: atelier applies its own
        // policy (confined file tools run, `bash` and the like ask).
        #[cfg(unixlike)]
        let host = if tools.is_empty()
            || mcp
                .as_ref()
                .is_some_and(|c| !c["mcpServers"][host::SERVER_NAME].is_null())
        {
            None
        } else {
            let h = host::Host::start(tools, tx.clone())?;
            mcp.get_or_insert_with(|| json!({ "mcpServers": {} }))["mcpServers"]
                [host::SERVER_NAME] = h.mcp_entry()?;
            cmd.args(["--allowedTools", &format!("mcp__{}", host::SERVER_NAME)]);
            Some(h)
        };
        #[cfg(not(unixlike))]
        let (host, _) = (None::<()>, tools);
        // Only take claude's tools away when atelier's are there instead.
        let replacing = host.is_some() && !launch.keep_builtins && !relay_only;
        if replacing {
            cmd.arg("--disallowedTools").args(REPLACED_BUILTINS);
        }
        if let Some(system) = review.or(system) {
            cmd.args(["--system-prompt", system]);
        } else {
            let prompt = match (host.is_some(), replacing) {
                (_, true) => format!("{APPEND_SYSTEM_PROMPT}\n\n{TOOLS_REPLACING}"),
                (true, false) => format!("{APPEND_SYSTEM_PROMPT}\n\n{TOOLS_ALONGSIDE}"),
                (false, _) => APPEND_SYSTEM_PROMPT.to_string(),
            };
            cmd.args(["--append-system-prompt", &prompt]);
        }
        if let Some(cfg) = mcp {
            cmd.args(["--mcp-config", &cfg.to_string()]);
        }
        let process =
            Process::spawn(cmd.current_dir(root), "claude", tx, incoming).with_context(|| {
                format!(
                    "launching '{}' (is Claude Code installed? set ATELIER_CLAUDE_BIN to its path)",
                    launch.bin
                )
            })?;
        Ok(Self {
            process,
            #[cfg(unixlike)]
            _host: host,
            session_id: launch.resume.filter(|_| !fork).map(str::to_owned),
            last_message: None,
            model: None,
            tool_names: HashMap::new(),
            agents: HashMap::new(),
            models: None,
            mid_line: false,
            held: Vec::new(),
            background: 0,
            context: 0,
            output: 0,
            usage: crate::usage::cli::Claude::new(launch.resume.is_some()),
            budget,
            pending_usage: Default::default(),
            reports: Vec::new(),
            steps: 0,
            answer: None,
            stop: None,
        })
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Background tasks currently running in the child.
    pub fn background(&self) -> usize {
        self.background
    }

    /// Context size (tokens) as of the latest model request.
    pub fn context(&self) -> u32 {
        self.context
    }

    /// Output tokens generated since the last call.
    pub fn take_output(&mut self) -> u64 {
        std::mem::take(&mut self.output)
    }

    /// Model requests claude made since the last call.
    pub fn take_steps(&mut self) -> u32 {
        std::mem::take(&mut self.steps)
    }

    /// The awaited turn's final answer, if it completed since the last call.
    pub fn take_answer(&mut self) -> Option<String> {
        self.answer.take()
    }

    /// Why claude said the awaited turn stopped — its `result`'s
    /// `stop_reason`, the model's own for the last answer — if a turn ended
    /// since the last call and claude said.
    pub fn take_stop(&mut self) -> Option<String> {
        self.stop.take()
    }

    /// Whether the child is still running.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.process.child.try_wait(), Ok(None))
    }

    /// Send one user turn (`content`: a string or an array of content blocks)
    /// and render the child's events until that turn completes.
    ///
    /// While waiting, `ui.interrupted()` is polled; when the user asks to
    /// stop, the turn is preempted (see the module docs) and this returns
    /// once claude has acknowledged the stop — without an error.
    pub fn turn(&mut self, content: Value, ui: &mut dyn Ui, host: &mut dyn ToolHost) -> Result<()> {
        let mut st = TurnState {
            awaiting: vec![new_uuid()],
            injected: HashMap::new(),
            tools: HashSet::new(),
            started: false,
            stopping: false,
            error: None,
            done: false,
        };
        self.send_user(content, &st.awaiting[0])?;
        while !st.done {
            self.check_budget(None)?;
            match self.process.incoming.recv_timeout(POLL) {
                Ok(inc) => self.receive(inc, ui, host, Some(&mut st))?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => unreachable!("the bridge holds no sender"),
            }
            if !st.done && !st.stopping && ui.interrupted() {
                self.stop(&mut st, ui)?;
            }
            if !st.done && !st.stopping && !st.tools.is_empty() {
                self.inject(&mut st, ui)?;
            }
        }
        ui.turn_end();
        self.line_ended(ui);
        match st.error {
            // claude's own step limit (`--max-turns`), reported the way
            // atelier's loop reports its own.
            Some(e) if e == MAX_TURNS_RESULT => Err(crate::agent::StepLimit.into()),
            Some(e) => bail!("claude: {e}"),
            None => Ok(()),
        }
    }

    /// Render whatever the child produced while no turn was running — claude
    /// reporting back on background work. Returns whether anything arrived.
    #[cfg_attr(not(tui), allow(dead_code))]
    pub fn pump(&mut self, ui: &mut dyn Ui, host: &mut dyn ToolHost) -> Result<bool> {
        let mut any = false;
        loop {
            if self.background > 0 {
                self.check_budget(None)?;
            }
            match self.process.incoming.try_recv() {
                Ok(inc) => {
                    any = true;
                    self.receive(inc, ui, host, None)?;
                }
                Err(TryRecvError::Empty) => return Ok(any),
                Err(TryRecvError::Disconnected) => unreachable!("the bridge holds no sender"),
            }
        }
    }

    /// Render output until no background task is running (and claude has
    /// finished reporting on them). For one-shot runs, which must not end —
    /// and take the child with them — while background work is in flight.
    pub fn wait_background(&mut self, ui: &mut dyn Ui, host: &mut dyn ToolHost) -> Result<()> {
        // Done once nothing is running and the stream has been quiet for a
        // moment: the report on a finished task is a turn of its own, and
        // that report can start more work (a subagent resumed by its own
        // finished monitor, say), so "count hit zero" alone isn't the end.
        let quiet = Duration::from_millis(1500);
        loop {
            if self.background > 0 {
                self.check_budget(None)?;
            }
            let wait = if self.background > 0 { POLL } else { quiet };
            match self.process.incoming.recv_timeout(wait) {
                Ok(inc) => self.receive(inc, ui, host, None)?,
                Err(RecvTimeoutError::Timeout) if self.background == 0 => return Ok(()),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => unreachable!("the bridge holds no sender"),
            }
        }
    }

    /// The models claude said it offers, if this process was asked
    /// ([`models`](Self::models)): known without asking again.
    pub fn listed_models(&self) -> Option<&[ModelChoice]> {
        self.models.as_deref()
    }

    /// The models claude offers (`/models`), from its answer to an
    /// `initialize` request — asked once per process; whatever else arrives
    /// meanwhile is rendered as [`pump`](Self::pump) would.
    pub fn models(&mut self, ui: &mut dyn Ui, host: &mut dyn ToolHost) -> Result<Vec<ModelChoice>> {
        if self.models.is_none() {
            self.process.write(&json!({
                "type": "control_request",
                "request_id": new_uuid(),
                "request": { "subtype": "initialize" },
            }))?;
            let deadline = std::time::Instant::now() + MODELS_TIMEOUT;
            while self.models.is_none() {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    bail!("claude did not list its models");
                }
                match self.process.incoming.recv_timeout(left.min(POLL)) {
                    Ok(inc) => self.receive(inc, ui, host, None)?,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        unreachable!("the bridge holds no sender")
                    }
                }
            }
        }
        Ok(self.models.clone().unwrap_or_default())
    }

    fn check_budget(&mut self, line: Option<&Value>) -> Result<()> {
        let Some(budget) = &self.budget else {
            return Ok(());
        };
        let model = self.model.as_deref().unwrap_or("unknown");
        let result = budget
            .check_running_cli("claude", model)
            .and_then(|()| match line {
                Some(v) => self.pending_usage.observe(v, model, budget),
                None => Ok(()),
            });
        if let Err(error) = result {
            // A normal UI interrupt can leave background agents running.
            // End this process so it cannot start additional paid turns.
            let _ = self.process.child.kill();
            let _ = self.process.child.wait();
            self.pending_usage.settle(model, budget);
            return Err(error.into());
        }
        Ok(())
    }

    /// Act on one incoming item; `turn` is the turn being waited on, if any.
    fn receive(
        &mut self,
        inc: Incoming,
        ui: &mut dyn Ui,
        host: &mut dyn ToolHost,
        mut turn: Option<&mut TurnState>,
    ) -> Result<()> {
        match inc {
            Incoming::Line(line) => {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    return Ok(());
                };
                self.check_budget(Some(&v))?;
                if v["parent_tool_use_id"].is_null() {
                    if v["type"] == "assistant" {
                        self.last_message = v["uuid"].as_str().map(str::to_owned);
                    } else if v["type"] == "result" {
                        self.reports.extend(self.usage.result(&v));
                    }
                }
                for ev in parse_event(&v) {
                    self.handle(ev, ui, host, turn.as_deref_mut())?;
                }
                Ok(())
            }
            Incoming::Closed => bail!("claude exited{}", self.process.stderr_note()),
            #[cfg(unixlike)]
            Incoming::Call(req) => {
                self.check_budget(None)?;
                // The call already shows as claude's tool use; this just runs it.
                let _ = req.reply.send(host.call(&req.name, req.arguments, ui));
                Ok(())
            }
        }
    }

    /// Act on one event; `turn` is the turn being waited on, if any.
    fn handle(
        &mut self,
        ev: Event,
        ui: &mut dyn Ui,
        host: &mut dyn ToolHost,
        turn: Option<&mut TurnState>,
    ) -> Result<()> {
        match ev {
            Event::Init { session_id, model } => {
                self.session_id = Some(session_id);
                if model.is_some() {
                    self.model = model;
                }
            }
            Event::Text(t) => self.stream(&t, ui, |ui, t| ui.content(t)),
            Event::Thinking(t) => self.stream(&t, ui, |ui, t| ui.reasoning(t)),
            Event::ToolUse { id, name, input } => {
                let name = display_name(name);
                ui.tool_start(&name, &input);
                self.line_ended(ui);
                if let Some(st) = turn {
                    st.tools.insert(id.clone());
                }
                self.note_agent(&id, &name, &input);
                self.tool_names.insert(id, name);
            }
            Event::ToolResult {
                id,
                content,
                is_error,
            } => {
                if let Some(st) = turn {
                    st.tools.remove(&id);
                }
                // A subagent in the foreground is done when its call
                // returns; one in the background has only just started.
                if self.agents.get(&id).is_some_and(|a| !a.background) {
                    self.agents.remove(&id);
                }
                let name = self.tool_names.remove(&id).unwrap_or_default();
                ui.tool_end(&name, &content, !is_error);
            }
            Event::Subagent { parent, event } => self.subagent(&parent, *event, ui),
            Event::TaskStarted {
                tool_use_id,
                background,
            } => {
                if let Some(a) = self.agents.get_mut(&tool_use_id) {
                    a.background = background;
                }
            }
            Event::TaskDone(tool_use_id) => {
                self.agents.remove(&tool_use_id);
            }
            Event::Models(models) => self.models = Some(models),
            Event::Context(n) => {
                self.context = n;
                self.steps += 1;
            }
            Event::Background(n) => self.background = n,
            Event::Permission(req) => {
                let answer = answer_permission(&req, ui, host);
                self.process.write(&answer)?;
            }
            Event::Lifecycle { uuid, state } => {
                if let Some(st) = turn
                    && st.awaiting.contains(&uuid)
                {
                    match state.as_str() {
                        "queued" => {}
                        "started" => {
                            st.started = true;
                            if let Some(text) = st.injected.remove(&uuid) {
                                ui.queued_delivered(&text);
                            }
                        }
                        // completed, cancelled, …
                        _ => {
                            st.awaiting.retain(|u| *u != uuid);
                            st.done = st.awaiting.is_empty();
                        }
                    }
                }
            }
            Event::Result {
                is_error,
                text,
                output_tokens,
                empty,
                stop,
            } => {
                self.output += output_tokens;
                match turn {
                    Some(st) if st.started => {
                        self.stop = stop;
                        if is_error {
                            st.error = Some(text.unwrap_or_else(|| "turn failed".into()));
                        } else {
                            self.answer = text;
                        }
                    }
                    // Another turn ended: one we preempted, or claude
                    // reporting on background work. Separate it visually;
                    // the bare summary claude emits when everything has
                    // settled (`num_turns: 0`) has nothing to separate.
                    _ if !empty => {
                        ui.turn_end();
                        self.line_ended(ui);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Stream text (answer or reasoning, by `out`). While it stops mid-line,
    /// subagent activity waits — a line of it would cut the text in two —
    /// and is shown as soon as the line is complete.
    fn stream(&mut self, text: &str, ui: &mut dyn Ui, out: fn(&mut dyn Ui, &str)) {
        let rest = match text.rfind('\n') {
            Some(end) if !self.held.is_empty() => {
                out(ui, &text[..=end]);
                self.line_ended(ui);
                &text[end + 1..]
            }
            _ => text,
        };
        if rest.is_empty() {
            return;
        }
        out(ui, rest);
        if rest.ends_with('\n') {
            self.line_ended(ui);
        } else {
            self.mid_line = true;
        }
    }

    /// The interface is at the start of a line (a tool call or the end of a
    /// turn closed the streamed text): show the activity held meanwhile.
    fn line_ended(&mut self, ui: &mut dyn Ui) {
        self.mid_line = false;
        for line in std::mem::take(&mut self.held) {
            ui.activity(&line);
        }
    }

    /// Show a line of subagent activity, or hold it until the streamed text
    /// reaches the end of its line.
    fn show_activity(&mut self, line: String, ui: &mut dyn Ui) {
        if self.mid_line {
            self.held.push(line);
        } else {
            ui.activity(&line);
        }
    }

    /// Ctrl-C: preempt the running turn with the stop message. The awaited
    /// turn becomes the stop message's, so `turn` returns once claude has
    /// stopped and acknowledged.
    fn stop(&mut self, st: &mut TurnState, ui: &mut dyn Ui) -> Result<()> {
        let id = new_uuid();
        self.send_user(Value::from(STOP_MESSAGE), &id)?;
        self.process.write(&json!({
            "type": "control_request",
            "request_id": new_uuid(),
            "request": { "subtype": "interrupt", "send_now": true, "message_uuid": id },
        }))?;
        // claude delivers the handed-over messages it hasn't started along
        // with the stop message, so they're still awaited; the rest of the
        // turn ends as cancelled.
        st.awaiting.retain(|u| st.injected.contains_key(u));
        st.awaiting.push(id);
        st.started = false;
        st.stopping = true;
        st.error = None;
        if self.background > 0 {
            ui.info(&format!(
                "{} background task(s) keep running",
                self.background
            ));
        }
        Ok(())
    }

    /// Hand the user's queued messages to claude, which delivers them at the
    /// turn's next step.
    fn inject(&mut self, st: &mut TurnState, ui: &mut dyn Ui) -> Result<()> {
        for text in ui.take_queued() {
            let id = new_uuid();
            self.send_user(Value::from(text.as_str()), &id)?;
            st.awaiting.push(id.clone());
            st.injected.insert(id, text);
        }
        Ok(())
    }

    /// Remember a call that starts a subagent, so what the subagent does can
    /// be attributed to it.
    fn note_agent(&mut self, id: &str, name: &str, input: &str) {
        if !AGENT_TOOLS.contains(&name) {
            return;
        }
        let args: Value = serde_json::from_str(input).unwrap_or(Value::Null);
        let label = ["description", "subagent_type"]
            .iter()
            .find_map(|k| args[*k].as_str().filter(|s| !s.trim().is_empty()))
            .unwrap_or(name);
        self.agents.insert(
            id.to_string(),
            Subagent {
                label: clip(label),
                background: false,
            },
        );
    }

    /// Show one event from inside the subagent `parent` started: its tool
    /// calls, and those of them that failed (see [the module
    /// docs](self#subagents)).
    fn subagent(&mut self, parent: &str, ev: Event, ui: &mut dyn Ui) {
        match ev {
            Event::ToolUse { id, name, input } => {
                let name = display_name(name);
                if !UNSHOWN_SUBAGENT_TOOLS.contains(&name.as_str()) {
                    let line = self.attributed(parent, &summarize(&name, &input));
                    self.show_activity(line, ui);
                }
                // A subagent's own subagent is attributed by its own label.
                self.note_agent(&id, &name, &input);
                self.tool_names.insert(id, name);
            }
            Event::ToolResult {
                id,
                content,
                is_error,
            } => {
                if self.agents.get(&id).is_some_and(|a| !a.background) {
                    self.agents.remove(&id);
                }
                let name = self.tool_names.remove(&id).unwrap_or_default();
                if is_error {
                    let first = content.lines().find(|l| !l.trim().is_empty());
                    let line = clip(&format!("✗ {name}: {}", first.unwrap_or("failed")));
                    let line = self.attributed(parent, &line);
                    self.show_activity(line, ui);
                }
            }
            _ => {}
        }
    }

    /// A subagent's activity line: indented under its call, and named when
    /// that call alone doesn't say whose it is — several subagents running,
    /// or one in the background, whose call is long gone from the screen.
    fn attributed(&self, parent: &str, text: &str) -> String {
        match self.agents.get(parent) {
            Some(a) if a.background || self.agents.len() > 1 => {
                format!("  ⤷ {} · {text}", a.label)
            }
            _ => format!("  ⤷ {text}"),
        }
    }

    fn send_user(&mut self, content: Value, uuid: &str) -> Result<()> {
        self.process.write(&json!({
            "type": "user",
            "uuid": uuid,
            "message": { "role": "user", "content": content },
            "parent_tool_use_id": null,
            "session_id": self.session_id.clone().unwrap_or_default(),
        }))
    }
}

/// How a claude tool is shown: atelier's own read as themselves, not
/// `mcp__atelier__…`.
fn display_name(name: String) -> String {
    #[cfg(unixlike)]
    if let Some(own) = name.strip_prefix(TOOL_PREFIX) {
        return own.to_string();
    }
    name
}

/// The models every recent claude takes by alias: what can be offered of
/// its models without asking it.
pub fn model_aliases() -> Vec<ModelChoice> {
    let choice = |&(value, description): &(&str, &str)| ModelChoice {
        value: value.to_string(),
        description: description.to_string(),
    };
    MODEL_ALIASES.iter().map(choice).collect()
}

/// What `/models` prints under the Claude backend: the models claude offers
/// (or, when it couldn't be asked, the aliases every version takes), the one
/// chosen marked `*` — `chosen` is what `--model` was given, `None` for
/// claude's default — and the model actually serving, when known.
pub fn model_listing(
    offered: &[ModelChoice],
    chosen: Option<&str>,
    serving: Option<&str>,
) -> Vec<String> {
    let fallback: Vec<ModelChoice>;
    let offered = if offered.is_empty() {
        fallback = model_aliases();
        &fallback[..]
    } else {
        offered
    };
    let chosen = chosen.unwrap_or("default");
    let width = offered.iter().map(|m| m.value.len()).max().unwrap_or(0);
    let mut out: Vec<String> = offered
        .iter()
        .map(|m| {
            let mark = if m.value == chosen { "*" } else { " " };
            format!("{mark} {:<width$}  {}", m.value, m.description)
                .trim_end()
                .to_string()
        })
        .collect();
    if !offered.iter().any(|m| m.value == chosen) {
        out.push(format!("* {chosen}"));
    }
    if let Some(model) = serving {
        out.push(format!("serving: {model}"));
    }
    out.push(
        "/model <name> switches: claude restarts with --model, resuming this conversation".into(),
    );
    out
}

/// Build the `--mcp-config` JSON for atelier's configured servers, or `None`
/// if there are none. A server with `enabled = false` is left out; the other
/// per-server options (tool filters, timeouts) are atelier's own client's and
/// have no counterpart in what claude takes here.
fn mcp_config(settings: &Settings) -> Option<Value> {
    let mut servers = serde_json::Map::new();
    for s in settings.mcp.iter().filter(|s| s.options.enabled) {
        servers.insert(
            s.name.clone(),
            json!({ "type": "stdio", "command": s.command, "args": s.args }),
        );
    }
    for s in settings.mcp_http.iter().filter(|s| s.options.enabled) {
        let headers: serde_json::Map<String, Value> = s
            .headers
            .iter()
            .filter_map(|h| h.split_once(':'))
            .map(|(k, v)| (k.trim().to_string(), Value::from(v.trim())))
            .collect();
        servers.insert(
            s.name.clone(),
            json!({ "type": "http", "url": s.url, "headers": headers }),
        );
    }
    if servers.is_empty() {
        None
    } else {
        Some(json!({ "mcpServers": servers }))
    }
}

/// The user-message content for a turn: plain text, or image blocks followed
/// by the text when `images` (data URLs, as staged by `/image`) are attached.
pub fn user_content(text: &str, images: &[String]) -> Value {
    if images.is_empty() {
        return Value::from(text);
    }
    let mut blocks: Vec<Value> = images
        .iter()
        .filter_map(|url| {
            let (mime, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
            Some(json!({
                "type": "image",
                "source": { "type": "base64", "media_type": mime, "data": data },
            }))
        })
        .collect();
    blocks.push(json!({ "type": "text", "text": text }));
    Value::Array(blocks)
}

/// claude's built-in tools as the permission rules know them: the atelier
/// tool that does the same thing, and whether it can modify something. The
/// arguments need no translation — claude's `command`, `url` and
/// `file_path`/`notebook_path` are read where atelier's own are (see
/// [`crate::tools::path_arg`]).
const BUILTIN_SUBJECTS: &[(&str, &str, bool)] = &[
    ("Bash", "bash", true),
    ("Edit", "edit", true),
    ("Write", "write", true),
    ("MultiEdit", "multiedit", true),
    ("NotebookEdit", "notebook_edit", true),
    ("Read", "read", false),
    ("NotebookRead", "read", false),
    ("Glob", "glob", false),
    ("Grep", "grep", false),
    ("LS", "ls", false),
    ("WebFetch", "web_fetch", false),
    ("WebSearch", "web_search", false),
    ("TodoWrite", "todo", false),
    ("BashOutput", "bash_output", false),
    ("KillBash", "bash_kill", false),
    ("KillShell", "bash_kill", false),
    ("AskUserQuestion", "ask", false),
];

/// The tool name a rule is matched against for claude's tool `name`, and
/// whether the tool can modify something. A built-in atelier has no
/// counterpart for (`Agent`, `Skill`, …) goes by its own name in lower case,
/// and an MCP tool by its name as it is (`mcp__server__tool`, the name
/// atelier's rules already use); both count as modifying, the safe answer
/// for a tool atelier knows nothing about.
fn rule_subject(name: &str) -> (String, bool) {
    if let Some((_, tool, mutates)) = BUILTIN_SUBJECTS.iter().find(|(n, ..)| *n == name) {
        (tool.to_string(), *mutates)
    } else if name.starts_with("mcp__") {
        (name.to_string(), true)
    } else {
        (name.to_ascii_lowercase(), true)
    }
}

/// Answer a `can_use_tool` request: the session's rules and mode decide,
/// and the user is asked only where they leave it open. claude asks because
/// its own rules want approval, so the call counts as one that needs it.
fn answer_permission(req: &PermissionRequest, ui: &mut dyn Ui, host: &mut dyn ToolHost) -> Value {
    let (tool, mutates) = rule_subject(&req.tool);
    let arguments = req.input.to_string();
    let verdict = host.permit(
        permissions::Request {
            tool: &tool,
            arguments: &arguments,
            needs_approval: true,
            mutates,
            hook_allowed: false,
            hooks: None,
        },
        ui,
    );
    permission_response(&req.request_id, verdict, &req.input)
}

/// The control response for a permission request: allow, or deny with the
/// reason (which claude shows its model).
fn permission_response(request_id: &str, verdict: Result<(), String>, input: &Value) -> Value {
    let response = match verdict {
        Ok(()) => json!({ "behavior": "allow", "updatedInput": input }),
        Err(reason) => json!({
            "behavior": "deny",
            // Tool results read `error: …`; here the denial is the frame.
            "message": reason.strip_prefix("error: ").unwrap_or(&reason),
        }),
    };
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id, "response": response },
    })
}

#[derive(Debug, PartialEq)]
struct PermissionRequest {
    request_id: String,
    tool: String,
    input: Value,
}

/// What one line of the CLI's stream-json output means to the frontend.
#[derive(Debug, PartialEq)]
enum Event {
    Init {
        session_id: String,
        model: Option<String>,
    },
    Text(String),
    Thinking(String),
    ToolUse {
        id: String,
        name: String,
        input: String,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// Context size (tokens) as of the latest model request.
    Context(u32),
    /// Number of background tasks now running.
    Background(usize),
    Permission(PermissionRequest),
    /// An event from inside a subagent: one of its tool calls or results
    /// (`event`), under the call that started it (`parent`).
    Subagent {
        parent: String,
        event: Box<Event>,
    },
    /// A task (a subagent, a shell) started for the call `tool_use_id`, in
    /// the background or not.
    TaskStarted {
        tool_use_id: String,
        background: bool,
    },
    /// The task started for the call `tool_use_id` is over.
    TaskDone(String),
    /// The models claude offers (its answer to `initialize`).
    Models(Vec<ModelChoice>),
    /// A user message's progress: `queued`, `started`, then a final state
    /// (`completed`, or another when it didn't run to completion).
    Lifecycle {
        uuid: String,
        state: String,
    },
    Result {
        is_error: bool,
        text: Option<String>,
        output_tokens: u64,
        /// claude's closing summary once all work has settled
        /// (`num_turns: 0`), rather than the end of an actual turn.
        empty: bool,
        /// Why the model stopped (`stop_reason`), when claude says.
        stop: Option<String>,
    },
}

/// Parse one output line. Unknown or irrelevant lines yield nothing.
///
/// Text is taken from the partial-message deltas; the complete `assistant`
/// message is used only for tool calls and usage, so nothing is printed
/// twice. Of the events from inside a subagent (`parent_tool_use_id` set)
/// only tool calls and results are surfaced, wrapped in
/// [`Event::Subagent`]: its text and usage are not the conversation's.
#[cfg(test)]
fn parse_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    parse_event(&v)
}

fn parse_event(v: &Value) -> Vec<Event> {
    let s = |v: &Value| v.as_str().map(str::to_owned);
    if let Some(parent) = s(&v["parent_tool_use_id"]) {
        let events = match v["type"].as_str() {
            Some("assistant") => tool_uses(&v["message"]),
            Some("user") => tool_results(&v["message"]),
            _ => Vec::new(),
        };
        return events
            .into_iter()
            .map(|e| Event::Subagent {
                parent: parent.clone(),
                event: Box::new(e),
            })
            .collect();
    }
    match v["type"].as_str() {
        Some("system") if v["subtype"] == "init" => s(&v["session_id"])
            .map(|session_id| Event::Init {
                session_id,
                model: s(&v["model"]),
            })
            .into_iter()
            .collect(),
        Some("system") if v["subtype"] == "background_tasks_changed" => v["tasks"]
            .as_array()
            .map(|t| Event::Background(t.len()))
            .into_iter()
            .collect(),
        Some("command_lifecycle") => match (s(&v["command_uuid"]), s(&v["state"])) {
            (Some(uuid), Some(state)) => vec![Event::Lifecycle { uuid, state }],
            _ => Vec::new(),
        },
        Some("stream_event") => {
            let delta = &v["event"]["delta"];
            if v["event"]["type"] != "content_block_delta" {
                return Vec::new();
            }
            match delta["type"].as_str() {
                Some("text_delta") => s(&delta["text"]).map(Event::Text).into_iter().collect(),
                Some("thinking_delta") => s(&delta["thinking"])
                    .map(Event::Thinking)
                    .into_iter()
                    .collect(),
                _ => Vec::new(),
            }
        }
        Some("system") if v["subtype"] == "task_started" => s(&v["tool_use_id"])
            .map(|tool_use_id| Event::TaskStarted {
                tool_use_id,
                background: v["is_backgrounded"].as_bool().unwrap_or(false),
            })
            .into_iter()
            .collect(),
        Some("system") if v["subtype"] == "task_notification" => s(&v["tool_use_id"])
            .map(Event::TaskDone)
            .into_iter()
            .collect(),
        Some("assistant") => {
            let msg = &v["message"];
            let mut out = tool_uses(msg);
            let u = &msg["usage"];
            let ctx = [
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            ]
            .iter()
            .filter_map(|k| u[*k].as_u64())
            .sum::<u64>();
            if ctx > 0 {
                out.push(Event::Context(u32::try_from(ctx).unwrap_or(u32::MAX)));
            }
            out
        }
        Some("user") => tool_results(&v["message"]),
        Some("control_response") => v["response"]["response"]["models"]
            .as_array()
            .map(|models| Event::Models(models.iter().filter_map(model_choice).collect()))
            .into_iter()
            .collect(),
        Some("control_request") if v["request"]["subtype"] == "can_use_tool" => {
            let r = &v["request"];
            let (Some(request_id), Some(tool)) = (s(&v["request_id"]), s(&r["tool_name"])) else {
                return Vec::new();
            };
            vec![Event::Permission(PermissionRequest {
                request_id,
                tool,
                input: r["input"].clone(),
            })]
        }
        Some("result") => vec![Event::Result {
            is_error: v["is_error"].as_bool().unwrap_or(false),
            text: s(&v["result"]).or_else(|| s(&v["subtype"])),
            output_tokens: v["usage"]["output_tokens"].as_u64().unwrap_or(0),
            empty: v["num_turns"].as_u64() == Some(0),
            stop: s(&v["stop_reason"]),
        }],
        _ => Vec::new(),
    }
}

fn blocks(content: &Value) -> impl Iterator<Item = &Value> {
    content.as_array().into_iter().flatten()
}

/// The tool calls in an `assistant` message.
fn tool_uses(msg: &Value) -> Vec<Event> {
    blocks(&msg["content"])
        .filter(|b| b["type"] == "tool_use")
        .filter_map(|b| {
            Some(Event::ToolUse {
                id: b["id"].as_str()?.to_owned(),
                name: b["name"].as_str()?.to_owned(),
                input: b["input"].to_string(),
            })
        })
        .collect()
}

/// The tool results in a `user` message.
fn tool_results(msg: &Value) -> Vec<Event> {
    blocks(&msg["content"])
        .filter(|b| b["type"] == "tool_result")
        .filter_map(|b| {
            Some(Event::ToolResult {
                id: b["tool_use_id"].as_str()?.to_owned(),
                content: result_text(&b["content"]),
                is_error: b["is_error"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

/// One entry of the `models` claude's `initialize` response lists. Its
/// description already names the model (`Opus 5.5 · …`); the display name
/// is added when it says something more (`Default (recommended)`).
fn model_choice(m: &Value) -> Option<ModelChoice> {
    let value = m["value"].as_str()?.to_owned();
    let description = m["description"].as_str().unwrap_or_default();
    let display = m["displayName"].as_str().unwrap_or_default();
    let first = display.split_whitespace().next().unwrap_or_default();
    let description = if description.is_empty() {
        display.to_owned()
    } else if first.is_empty() || description.contains(first) {
        description.to_owned()
    } else {
        format!("{display} · {description}")
    };
    Some(ModelChoice { value, description })
}

/// A tool result's content as text: either a plain string or an array of
/// content blocks, of which the text ones are joined (images are noted).
fn result_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    blocks(content)
        .map(|b| match b["type"].as_str() {
            Some("text") => b["text"].as_str().unwrap_or_default().to_string(),
            Some(other) => format!("[{other}]"),
            None => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{HttpServerConfig, McpOptions, McpServerConfig};

    #[test]
    fn parses_init() {
        let ev = parse_line(
            r#"{"type":"system","subtype":"init","session_id":"abc","model":"claude-haiku-5-5","tools":[]}"#,
        );
        assert_eq!(
            ev,
            vec![Event::Init {
                session_id: "abc".into(),
                model: Some("claude-haiku-5-5".into())
            }]
        );
    }

    #[test]
    fn parses_text_and_thinking_deltas() {
        let text = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}},"parent_tool_use_id":null}"#;
        assert_eq!(parse_line(text), vec![Event::Text("hi".into())]);
        let think = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}},"parent_tool_use_id":null}"#;
        assert_eq!(parse_line(think), vec![Event::Thinking("hmm".into())]);
        let json = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}},"parent_tool_use_id":null}"#;
        assert!(parse_line(json).is_empty());
    }

    #[test]
    fn subagent_events_are_only_its_tool_calls() {
        // Lines as Claude Code 2.1.326 sends them (trimmed).
        let text = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}},"parent_tool_use_id":"toolu_1"}"#;
        assert!(parse_line(text).is_empty());
        let prompt = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Do two things using the Bash tool"}]},"parent_tool_use_id":"toolu_1","agent_id":"a68e","session_id":"s","subagent_type":"general-purpose"}"#;
        assert!(parse_line(prompt).is_empty());
        let answer = r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","content":[{"type":"text","text":"The command ran."}],"usage":{"input_tokens":2,"cache_read_input_tokens":11663,"output_tokens":16}},"parent_tool_use_id":"toolu_1","agent_id":"a68e","session_id":"s"}"#;
        assert!(parse_line(answer).is_empty(), "no text, no context size");

        let call = r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","id":"msg_1","type":"message","role":"assistant","content":[{"type":"tool_use","id":"toolu_2","name":"Bash","input":{"command":"ls /","description":"List root directory contents"},"caller":{"type":"direct"}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":11663,"cache_read_input_tokens":0,"output_tokens":16}},"parent_tool_use_id":"toolu_1","agent_id":"a68e","session_id":"s"}"#;
        assert_eq!(
            parse_line(call),
            vec![Event::Subagent {
                parent: "toolu_1".into(),
                event: Box::new(Event::ToolUse {
                    id: "toolu_2".into(),
                    name: "Bash".into(),
                    input: r#"{"command":"ls /","description":"List root directory contents"}"#
                        .into(),
                }),
            }]
        );
        let failed = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"Exit code 1\ncat: /nonexistent_file_xyz: No such file or directory","is_error":true,"tool_use_id":"toolu_3"}]},"parent_tool_use_id":"toolu_1","agent_id":"a68e","session_id":"s","tool_use_result":"Error: Exit code 1"}"#;
        assert_eq!(
            parse_line(failed),
            vec![Event::Subagent {
                parent: "toolu_1".into(),
                event: Box::new(Event::ToolResult {
                    id: "toolu_3".into(),
                    content: "Exit code 1\ncat: /nonexistent_file_xyz: No such file or directory"
                        .into(),
                    is_error: true,
                }),
            }]
        );
    }

    #[test]
    fn parses_task_lifecycle() {
        let started = r#"{"type":"system","subtype":"task_started","task_id":"a6fa","run_id":"r","tool_use_id":"toolu_1","description":"alpha","subagent_type":"general-purpose","is_backgrounded":true,"spawn_depth":1,"task_type":"local_agent","prompt":"p","uuid":"u","session_id":"s"}"#;
        assert_eq!(
            parse_line(started),
            vec![Event::TaskStarted {
                tool_use_id: "toolu_1".into(),
                background: true,
            }]
        );
        let done = r#"{"type":"system","subtype":"task_notification","task_id":"a6fa","run_id":"r","tool_use_id":"toolu_1","status":"completed","output_file":"/tmp/x.output","summary":"A","uuid":"u","session_id":"s"}"#;
        assert_eq!(parse_line(done), vec![Event::TaskDone("toolu_1".into())]);
    }

    #[test]
    fn parses_the_models_claude_offers() {
        let line = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{"commands":[],"models":[{"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)","description":"Opus 5.5 · Best for everyday, complex tasks","supportsEffort":true},{"value":"claude-fable-5-2[1m]","resolvedModel":"claude-fable-5-2","displayName":"Fable","description":"Fable 5.2 · Most capable for your hardest and longest-running tasks"},{"value":"haiku","displayName":"Haiku","description":"Haiku 5.5 · Fastest for quick answers"}],"pid":1}}}"#;
        let choice = |value: &str, description: &str| ModelChoice {
            value: value.into(),
            description: description.into(),
        };
        assert_eq!(
            parse_line(line),
            vec![Event::Models(vec![
                choice(
                    "default",
                    "Default (recommended) · Opus 5.5 · Best for everyday, complex tasks"
                ),
                choice(
                    "claude-fable-5-2[1m]",
                    "Fable 5.2 · Most capable for your hardest and longest-running tasks"
                ),
                choice("haiku", "Haiku 5.5 · Fastest for quick answers"),
            ])]
        );
        // Other control responses (to a permission answer, say) are nothing.
        let other =
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"r2"}}"#;
        assert!(parse_line(other).is_empty());
    }

    #[test]
    fn model_listing_marks_the_chosen_model() {
        let offered = [
            ModelChoice {
                value: "default".into(),
                description: "Default (recommended) · Opus 5.5".into(),
            },
            ModelChoice {
                value: "haiku".into(),
                description: "Haiku 5.5 · Fastest".into(),
            },
        ];
        let lines = model_listing(&offered, Some("haiku"), Some("claude-haiku-5-5"));
        assert_eq!(
            lines[..3],
            [
                "  default  Default (recommended) · Opus 5.5",
                "* haiku    Haiku 5.5 · Fastest",
                "serving: claude-haiku-5-5",
            ]
        );
        assert!(lines[3].starts_with("/model <name>"), "{lines:?}");
        // No --model: claude's default. One it doesn't list is still shown.
        assert!(model_listing(&offered, None, None)[0].starts_with("* default"));
        let lines = model_listing(&offered, Some("claude-sonnet-5-5"), None);
        assert_eq!(lines[2], "* claude-sonnet-5-5");
        // claude couldn't be asked: the aliases.
        let lines = model_listing(&[], Some("opus"), None);
        let values: Vec<&str> = lines[..4]
            .iter()
            .map(|l| l[2..].split_whitespace().next().unwrap())
            .collect();
        assert_eq!(values, ["default", "opus", "sonnet", "haiku"]);
        assert!(lines[1].starts_with("* opus"));
    }

    #[test]
    fn assistant_message_yields_tool_uses_and_context_not_text() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"x"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":10,"cache_read_input_tokens":100,"output_tokens":5}},"parent_tool_use_id":null}"#;
        assert_eq!(
            parse_line(line),
            vec![
                Event::ToolUse {
                    id: "t1".into(),
                    name: "Bash".into(),
                    input: r#"{"command":"ls"}"#.into()
                },
                Event::Context(112),
            ]
        );
    }

    #[test]
    fn parses_tool_results_string_and_blocks() {
        let line = r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"t1","type":"tool_result","content":"ok","is_error":false},{"tool_use_id":"t2","type":"tool_result","content":[{"type":"text","text":"a"},{"type":"image"}],"is_error":true}]},"parent_tool_use_id":null}"#;
        assert_eq!(
            parse_line(line),
            vec![
                Event::ToolResult {
                    id: "t1".into(),
                    content: "ok".into(),
                    is_error: false
                },
                Event::ToolResult {
                    id: "t2".into(),
                    content: "a\n[image]".into(),
                    is_error: true
                },
            ]
        );
    }

    #[test]
    fn parses_permission_request() {
        let line = r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Write","input":{"file_path":"/x"},"permission_suggestions":[{"type":"setMode","mode":"acceptEdits","destination":"session"}],"tool_use_id":"t1"}}"#;
        let mut evs = parse_line(line);
        let (Some(Event::Permission(req)), None) = (evs.pop(), evs.pop()) else {
            panic!("expected one permission event");
        };
        assert_eq!(req.request_id, "r1");
        assert_eq!(req.tool, "Write");
        assert_eq!(req.input, json!({"file_path": "/x"}));
    }

    #[test]
    fn parses_result() {
        let ok = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","stop_reason":"end_turn","num_turns":2,"usage":{"output_tokens":42}}"#;
        assert_eq!(
            parse_line(ok),
            vec![Event::Result {
                is_error: false,
                text: Some("done".into()),
                output_tokens: 42,
                empty: false,
                stop: Some("end_turn".into()),
            }]
        );
        // Why the model stopped is carried as claude gives it.
        let cut = r#"{"type":"result","subtype":"success","is_error":false,"result":"half","stop_reason":"max_tokens","num_turns":1}"#;
        assert!(matches!(
            &parse_line(cut)[..],
            [Event::Result { stop: Some(why), .. }] if why == "max_tokens"
        ));
        let err = r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#;
        assert_eq!(
            parse_line(err),
            vec![Event::Result {
                is_error: true,
                text: Some("error_max_turns".into()),
                output_tokens: 0,
                empty: false,
                stop: None,
            }]
        );
        let settled = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":0}"#;
        assert!(matches!(
            parse_line(settled)[..],
            [Event::Result { empty: true, .. }]
        ));
    }

    #[test]
    fn parses_lifecycle_and_background() {
        let lc = r#"{"type":"command_lifecycle","command_uuid":"u1","state":"started","uuid":"x","session_id":"s"}"#;
        assert_eq!(
            parse_line(lc),
            vec![Event::Lifecycle {
                uuid: "u1".into(),
                state: "started".into()
            }]
        );
        let bg = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"a"},{"task_id":"b"}]}"#;
        assert_eq!(parse_line(bg), vec![Event::Background(2)]);
        let none = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#;
        assert_eq!(parse_line(none), vec![Event::Background(0)]);
    }

    #[test]
    fn uuids_are_v4_and_distinct() {
        let a = new_uuid();
        let b = new_uuid();
        assert_ne!(a, b);
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('4'));
        assert!(matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn ignores_garbage_and_unknown() {
        assert!(parse_line("not json").is_empty());
        assert!(parse_line(r#"{"type":"rate_limit_event"}"#).is_empty());
    }

    #[test]
    fn permission_responses() {
        let input = json!({"command": "ls"});
        let allow = permission_response("r1", Ok(()), &input);
        assert_eq!(allow["type"], "control_response");
        assert_eq!(allow["response"]["subtype"], "success");
        assert_eq!(allow["response"]["request_id"], "r1");
        assert_eq!(allow["response"]["response"]["behavior"], "allow");
        assert_eq!(allow["response"]["response"]["updatedInput"], input);

        let deny = permission_response("r1", Err("error: refused by x.".into()), &input);
        assert_eq!(deny["response"]["request_id"], "r1");
        assert_eq!(deny["response"]["response"]["behavior"], "deny");
        assert_eq!(deny["response"]["response"]["message"], "refused by x.");
        assert!(deny["response"]["response"].get("updatedInput").is_none());
    }

    #[test]
    fn builtin_tools_map_to_rule_subjects() {
        for (name, tool, mutates) in [
            ("Bash", "bash", true),
            ("Edit", "edit", true),
            ("Write", "write", true),
            ("MultiEdit", "multiedit", true),
            ("NotebookEdit", "notebook_edit", true),
            ("Read", "read", false),
            ("NotebookRead", "read", false),
            ("Glob", "glob", false),
            ("Grep", "grep", false),
            ("LS", "ls", false),
            ("WebFetch", "web_fetch", false),
            ("WebSearch", "web_search", false),
            ("TodoWrite", "todo", false),
            ("BashOutput", "bash_output", false),
            ("KillShell", "bash_kill", false),
            // No counterpart: its own name in lower case, and modifying.
            ("Agent", "agent", true),
            ("ExitPlanMode", "exitplanmode", true),
            ("SomethingNew", "somethingnew", true),
            // Names are exact: this is not claude's `Bash`.
            ("bash", "bash", true),
            ("BASH", "bash", true),
            // MCP tools keep the name atelier's rules use for them.
            (
                "mcp__GitHub__create_issue",
                "mcp__GitHub__create_issue",
                true,
            ),
        ] {
            assert_eq!(rule_subject(name), (tool.to_string(), mutates), "{name}");
        }
        // Every mapped name is a tool atelier has, and agrees with it on
        // whether the tool modifies — so a rule or a mode means the same
        // thing for claude's tool as for atelier's.
        let registry = crate::tools::builtin_registry();
        for (name, tool, mutates) in BUILTIN_SUBJECTS {
            let own = registry
                .get(tool)
                .unwrap_or_else(|| panic!("{name} maps to unknown tool {tool}"));
            let args = match *tool {
                "bash" => json!({"command": "ls"}),
                _ => json!({"file_path": "/x", "url": "https://x"}),
            };
            assert_eq!(own.mutates(&args), *mutates, "{name} -> {tool}");
        }
        // Everything atelier switches off by default is mapped (or, for
        // `Monitor`, deliberately left to the safe default).
        for name in REPLACED_BUILTINS {
            assert!(
                *name == "Monitor" || BUILTIN_SUBJECTS.iter().any(|(n, ..)| n == name),
                "{name} has no rule subject"
            );
        }
    }

    /// A [`Ui`] that gives one answer to every prompt and counts them.
    struct Asker {
        answer: fn() -> crate::agent::Approval,
        asked: Vec<String>,
    }

    impl Asker {
        fn new(answer: fn() -> crate::agent::Approval) -> Self {
            let asked = Vec::new();
            Self { answer, asked }
        }
    }

    impl Ui for Asker {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, _: &str) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, _: &str) {}
        fn ask_approval(&mut self, tool: &str, _: &str) -> crate::agent::Approval {
            self.asked.push(tool.to_string());
            (self.answer)()
        }
        fn notice(&mut self, _: &str) {}
    }

    /// A [`ToolHost`] that judges permission requests as a session does —
    /// the real decision, under rules and a mode given here instead of read
    /// from the user's files.
    struct RuleHost {
        policy: permissions::Policy,
        settings: Settings,
        dir: std::path::PathBuf,
        mode: permissions::Mode,
    }

    impl RuleHost {
        fn new(name: &str, mode: permissions::Mode, allow: &[&str], deny: &[&str]) -> Self {
            let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
            let rules = crate::settings::Permissions {
                allow: list(allow),
                ask: Vec::new(),
                deny: list(deny),
                reviewer: None,
            };
            let dir = crate::testdir::root()
                .join(format!("atelier-bridge-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                // `~` in a rule is /home/me here.
                policy: permissions::Policy::new(
                    &rules,
                    &Default::default(),
                    Some("/home/me".into()),
                ),
                settings: Settings::default(),
                dir,
                mode,
            }
        }

        /// The `behavior` (and denial message) claude gets for a request.
        fn answer(&mut self, tool: &str, input: Value, ui: &mut Asker) -> (String, String) {
            let req = PermissionRequest {
                request_id: "r1".into(),
                tool: tool.into(),
                input: input.clone(),
            };
            let v = answer_permission(&req, ui, self);
            let r = &v["response"]["response"];
            if r["behavior"] == "allow" {
                assert_eq!(r["updatedInput"], input);
            }
            let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
            (text(&r["behavior"]), text(&r["message"]))
        }
    }

    impl Drop for RuleHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl ToolHost for RuleHost {
        fn permit(&mut self, req: permissions::Request, ui: &mut dyn Ui) -> Result<(), String> {
            let (policy, dir) = (&self.policy, &self.dir);
            let trust = crate::trust::testing::open(dir);
            let settings = &mut self.settings;
            // As a session decides it: claude runs the call, and leaves
            // nothing out of a search.
            let runs = permissions::Runs::Elsewhere;
            permissions::approve_with_as(
                policy, settings, dir, self.mode, req, &trust, None, ui, runs,
            )
        }
        fn call(
            &mut self,
            name: &str,
            _: Value,
            _: &mut dyn Ui,
        ) -> (crate::tools::ToolOutput, bool) {
            panic!("unexpected tool call: {name}")
        }
    }

    use crate::agent::Approval;
    use permissions::Mode;

    #[test]
    fn deny_rules_stop_claudes_builtin_tools() {
        let deny = [
            "bash(rm *)",
            "read(~/.ssh/**)",
            "write(.github/**)",
            "agent",
        ];
        // Whatever the user would answer, and in every mode — yolo included.
        for mode in Mode::ALL {
            let mut host = RuleHost::new("deny", mode, &["bash"], &deny);
            let mut ui = Asker::new(|| Approval::Once);
            let workflow = host.dir.join(".github/workflows/ci.yml");
            for (tool, input) in [
                ("Bash", json!({"command": "rm -rf build"})),
                ("Bash", json!({"command": "ls && sudo rm x"})),
                ("Read", json!({"file_path": "/home/me/.ssh/id_rsa"})),
                ("Write", json!({"file_path": workflow, "content": "x"})),
                ("Agent", json!({"prompt": "do it"})),
            ] {
                let (behavior, message) = host.answer(tool, input, &mut ui);
                assert_eq!(behavior, "deny", "{tool} in {mode}");
                assert!(
                    message.starts_with("refused by the permission rule"),
                    "{tool} in {mode}: {message}"
                );
            }
            assert!(ui.asked.is_empty(), "{mode}: {:?}", ui.asked);
        }
    }

    /// A `read` deny rule says the model must not see a file. Each of
    /// claude's own tools that shows what a file holds is refused for one
    /// — pointed at it by any path, or at a directory the rule reaches
    /// into, since claude leaves nothing out of a search. The tools that
    /// show names, and `Write`, are not what the rule is about.
    #[test]
    fn a_read_deny_rule_holds_each_of_claudes_tools_that_shows_a_file() {
        let deny = ["read(secrets/**)", "read(.env*)"];
        for mode in Mode::ALL {
            let mut host = RuleHost::new("read-rules", mode, &[], &deny);
            let mut ui = Asker::new(|| Approval::Once);
            let dir = host.dir.clone();
            let at = |path: &str| dir.join(path).display().to_string();
            for (tool, input) in [
                ("Read", json!({"file_path": at("secrets/key.txt")})),
                ("Read", json!({"file_path": "secrets/key.txt"})),
                ("Read", json!({"file_path": at("src/../secrets/./key.txt")})),
                ("Read", json!({"file_path": at(".env")})),
                ("Read", json!({"file_path": at("deploy/.env.production")})),
                (
                    "NotebookRead",
                    json!({"notebook_path": at("secrets/nb.ipynb")}),
                ),
                // A search from the rule's directory, from the file, and
                // from above either.
                ("Grep", json!({"pattern": "x", "path": at("secrets")})),
                (
                    "Grep",
                    json!({"pattern": "x", "path": at("secrets/key.txt")}),
                ),
                ("Grep", json!({"pattern": "x", "path": at(".")})),
                ("Grep", json!({"pattern": "x"})),
                ("Grep", json!({"pattern": "x", "path": at("deploy")})),
                // An edit, whose result quotes the file around the change.
                (
                    "Edit",
                    json!({"file_path": at("secrets/key.txt"), "old_string": "a", "new_string": "b"}),
                ),
                ("MultiEdit", json!({"file_path": at(".env"), "edits": []})),
                (
                    "NotebookEdit",
                    json!({"notebook_path": at("secrets/nb.ipynb"), "new_source": "x"}),
                ),
            ] {
                let (behavior, message) = host.answer(tool, input.clone(), &mut ui);
                assert_eq!(behavior, "deny", "{tool} {input} in {mode}");
                assert!(
                    message.starts_with("refused by the permission rule `read("),
                    "{tool} {input} in {mode}: {message}"
                );
            }
            assert!(ui.asked.is_empty(), "{mode}: {:?}", ui.asked);
        }

        // Not refused by the rule: what shows names, a search that cannot
        // come to the files (a rule for a bare name, like `read(.env*)`
        // above, names files in every directory: no search is clear of
        // it), and a `Write`, which shows nothing of what it replaces.
        let deny = ["read(secrets/**)"];
        let mut host = RuleHost::new("read-rules-open", Mode::Yolo, &[], &deny);
        let mut ui = Asker::new(|| Approval::Once);
        let dir = host.dir.clone();
        let at = |path: &str| dir.join(path).display().to_string();
        for (tool, input) in [
            ("Glob", json!({"pattern": "**/*"})),
            ("Glob", json!({"pattern": "*", "path": at("secrets")})),
            ("LS", json!({"path": at("secrets")})),
            ("Grep", json!({"pattern": "x", "path": at("src")})),
            ("Read", json!({"file_path": at("src/lib.rs")})),
            (
                "Write",
                json!({"file_path": at("secrets/new.txt"), "content": "x"}),
            ),
        ] {
            let (behavior, message) = host.answer(tool, input.clone(), &mut ui);
            assert_eq!(behavior, "allow", "{tool} {input}: {message}");
        }
    }

    /// The same rule as `ask`: claude's tool is put to the user, by the
    /// name of the rule's tool.
    #[test]
    fn a_read_ask_rule_asks_for_each_of_claudes_tools_that_shows_a_file() {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        let mut host = RuleHost::new("read-asks", Mode::Yolo, &["read", "grep", "edit"], &[]);
        let rules = crate::settings::Permissions {
            allow: list(&["read", "grep", "edit"]),
            ask: list(&["read(secrets/**)"]),
            ..Default::default()
        };
        host.policy = permissions::Policy::new(&rules, &Default::default(), None);
        // Asked in every mode but `yolo`, where an ask rule is a yes.
        for (mode, asks) in [
            (Mode::AutoEdit, true),
            (Mode::AskEdits, true),
            (Mode::Yolo, false),
        ] {
            host.mode = mode;
            let dir = host.dir.clone();
            let at = |path: &str| dir.join(path).display().to_string();
            for (tool, input) in [
                ("Read", json!({"file_path": at("secrets/key.txt")})),
                ("Grep", json!({"pattern": "x"})),
                (
                    "Edit",
                    json!({"file_path": at("secrets/key.txt"), "old_string": "a", "new_string": "b"}),
                ),
            ] {
                let mut ui = Asker::new(|| Approval::Deny);
                let (behavior, _) = host.answer(tool, input.clone(), &mut ui);
                let expected = if asks { "deny" } else { "allow" };
                assert_eq!(behavior, expected, "{tool} {input} in {mode}");
                assert_eq!(ui.asked.len(), usize::from(asks), "{tool} in {mode}");
            }
        }
    }

    #[test]
    fn allow_rules_answer_for_claudes_builtin_tools_without_a_prompt() {
        let allow = ["bash(git diff *)", "web_fetch(domain:docs.rs)"];
        let mut host = RuleHost::new("allow", Mode::AutoEdit, &allow, &[]);
        let mut ui = Asker::new(|| Approval::Deny);
        let diff = json!({"command": "git diff --stat"});
        assert_eq!(host.answer("Bash", diff, &mut ui).0, "allow");
        let fetch = json!({"url": "https://docs.rs/serde", "prompt": "summarize"});
        assert_eq!(host.answer("WebFetch", fetch, &mut ui).0, "allow");
        assert!(ui.asked.is_empty());

        // What no rule covers is put to the user, under atelier's name for
        // the tool, and their no is passed on.
        let push = json!({"command": "git diff; git push"});
        let (behavior, message) = host.answer("Bash", push, &mut ui);
        assert_eq!(behavior, "deny");
        assert_eq!(message, "the user denied permission to run this tool.");
        let elsewhere = json!({"url": "https://example.com"});
        assert_eq!(host.answer("WebFetch", elsewhere, &mut ui).0, "deny");
        // claude asked, so even a tool atelier would run unasked is put to
        // the user rather than waved through.
        let read = json!({"file_path": "/etc/hosts"});
        assert_eq!(host.answer("Read", read, &mut ui).0, "deny");
        assert_eq!(ui.asked, ["bash", "web_fetch", "read"]);
    }

    #[test]
    fn always_on_a_builtin_tool_saves_an_atelier_rule() {
        let mut host = RuleHost::new("always", Mode::AutoEdit, &[], &[]);
        let mut ui = Asker::new(|| Approval::Always);
        let test = json!({"command": "cargo test --lib"});
        assert_eq!(host.answer("Bash", test, &mut ui).0, "allow");
        assert_eq!(host.settings.permissions.allow, ["bash(cargo test *)"]);
        let saved = Settings::load(&host.dir).unwrap();
        assert_eq!(saved.permissions.allow, ["bash(cargo test *)"]);
    }

    #[test]
    fn modes_govern_claudes_builtin_tools() {
        let edits = [
            ("Bash", json!({"command": "make install"})),
            (
                "Edit",
                json!({"file_path": "a.rs", "old_string": "a", "new_string": "b"}),
            ),
            ("Write", json!({"file_path": "a.rs", "content": "x"})),
            ("MultiEdit", json!({"file_path": "a.rs", "edits": []})),
            (
                "NotebookEdit",
                json!({"notebook_path": "a.ipynb", "new_source": "x"}),
            ),
            ("Agent", json!({"prompt": "do it"})),
            ("mcp__gh__create_issue", json!({"title": "x"})),
        ];
        let reads = [
            ("Read", json!({"file_path": "/etc/hosts"})),
            ("Grep", json!({"pattern": "x"})),
            ("WebFetch", json!({"url": "https://example.com"})),
            ("WebSearch", json!({"query": "x"})),
        ];

        // plan: what can modify is refused with the plan-mode message, a
        // whole-tool allow rule notwithstanding, and nobody is asked; what
        // only reads is put to the user as usual.
        let mut host = RuleHost::new(
            "plan",
            Mode::Plan,
            &["bash", "write", "bash(git log *)"],
            &[],
        );
        let mut ui = Asker::new(|| Approval::Once);
        for (tool, input) in edits.clone() {
            let (behavior, message) = host.answer(tool, input, &mut ui);
            assert_eq!(behavior, "deny", "{tool}");
            let subject = rule_subject(tool).0;
            assert!(
                message.starts_with(&format!("plan mode: {subject} is not available")),
                "{tool}: {message}"
            );
        }
        assert!(ui.asked.is_empty(), "{:?}", ui.asked);
        for (tool, input) in reads.clone() {
            assert_eq!(host.answer(tool, input, &mut ui).0, "allow", "{tool}");
        }
        assert_eq!(ui.asked.len(), reads.len());
        // …and `Bash` runs what a pattern allow rule names.
        let log = json!({"command": "git log -3"});
        assert_eq!(host.answer("Bash", log, &mut ui).0, "allow");
        assert_eq!(ui.asked.len(), reads.len());

        // ask-edits and auto-edit: claude asked, so the user is asked.
        for mode in [Mode::AskEdits, Mode::AutoEdit] {
            let mut host = RuleHost::new("ask", mode, &[], &[]);
            let mut ui = Asker::new(|| Approval::Deny);
            for (tool, input) in edits.iter().chain(&reads).cloned() {
                assert_eq!(
                    host.answer(tool, input, &mut ui).0,
                    "deny",
                    "{tool} in {mode}"
                );
            }
            assert_eq!(ui.asked.len(), edits.len() + reads.len(), "{mode}");
        }

        // yolo: everything is allowed, unasked.
        let mut host = RuleHost::new("yolo", Mode::Yolo, &[], &[]);
        let mut ui = Asker::new(|| Approval::Deny);
        for (tool, input) in edits.iter().chain(&reads).cloned() {
            assert_eq!(host.answer(tool, input, &mut ui).0, "allow", "{tool}");
        }
        assert!(ui.asked.is_empty());
    }

    #[test]
    fn user_content_with_and_without_images() {
        assert_eq!(user_content("hi", &[]), json!("hi"));
        let c = user_content("look", &["data:image/png;base64,AAAA".into()]);
        assert_eq!(
            c,
            json!([
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
                {"type": "text", "text": "look"},
            ])
        );
    }

    #[test]
    fn mcp_config_from_settings() {
        assert!(mcp_config(&Settings::default()).is_none());
        let mut s = Settings::default();
        s.mcp.push(McpServerConfig {
            name: "fs".into(),
            command: "srv".into(),
            args: vec!["-x".into()],
            options: McpOptions::default(),
        });
        s.mcp_http.push(HttpServerConfig {
            name: "web".into(),
            url: "https://e.x/mcp".into(),
            headers: vec!["Authorization: Bearer t".into()],
            client_id: None,
            options: McpOptions::default(),
        });
        // Configured but switched off: claude isn't told about it.
        s.mcp_http.push(HttpServerConfig {
            name: "off".into(),
            url: "https://e.x/off".into(),
            headers: Vec::new(),
            client_id: None,
            options: McpOptions {
                enabled: false,
                ..McpOptions::default()
            },
        });
        let c = mcp_config(&s).unwrap();
        assert!(c["mcpServers"]["off"].is_null());
        assert_eq!(
            c["mcpServers"]["fs"],
            json!({"type": "stdio", "command": "srv", "args": ["-x"]})
        );
        assert_eq!(
            c["mcpServers"]["web"],
            json!({"type": "http", "url": "https://e.x/mcp", "headers": {"Authorization": "Bearer t"}})
        );
    }

    /// Records what a turn rendered; asks to stop once enough answer text
    /// has streamed.
    #[derive(Default)]
    struct LiveUi {
        text: String,
        tools: Vec<String>,
        stop_after: Option<usize>,
        /// Typed "while the turn runs"; handed over on the bridge's ask.
        queued: Vec<String>,
        delivered: Vec<String>,
        /// Subagent activity lines, and how much text had streamed when
        /// each was shown.
        activity: Vec<String>,
        activity_at: Vec<usize>,
    }

    impl Ui for LiveUi {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, t: &str) {
            self.text.push_str(t);
        }
        fn tool_start(&mut self, name: &str, _: &str) {
            self.tools.push(name.to_string());
        }
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, _: &str) {}
        fn activity(&mut self, text: &str) {
            self.activity.push(text.to_string());
            self.activity_at.push(self.text.len());
        }
        fn ask_approval(&mut self, _: &str, _: &str) -> Approval {
            Approval::Once
        }
        fn notice(&mut self, _: &str) {}
        fn interrupted(&mut self) -> bool {
            self.stop_after.is_some_and(|n| self.text.len() > n)
        }
        fn take_queued(&mut self) -> Vec<String> {
            std::mem::take(&mut self.queued)
        }
        fn queued_delivered(&mut self, text: &str) {
            self.delivered.push(text.to_string());
        }
    }

    /// Allows every permission request, offers no tools.
    struct NoTools;

    impl ToolHost for NoTools {
        fn permit(&mut self, _: permissions::Request, _: &mut dyn Ui) -> Result<(), String> {
            Ok(())
        }
        fn call(
            &mut self,
            name: &str,
            _: Value,
            _: &mut dyn Ui,
        ) -> (crate::tools::ToolOutput, bool) {
            panic!("unexpected tool call: {name}")
        }
    }

    /// The property Ctrl-C exists for: stopping a turn leaves background
    /// agents running. (claude's own `interrupt` would kill them; it drops
    /// the background count to 0 before the interrupted turn's result.)
    #[test]
    #[ignore = "drives the real claude CLI on your account; run with --ignored"]
    fn live_stop_spares_background_agents() {
        let dir = crate::testdir::root().join(format!("atelier-live-{}", new_uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let launch = Launch {
            bin: "claude",
            model: Some("haiku"),
            resume: None,
            keep_builtins: false,
            max_turns: None,
        };
        let mut b = Bridge::spawn(&launch, &dir, &Settings::default(), Vec::new()).unwrap();
        let mut ui = LiveUi {
            stop_after: Some(300),
            ..LiveUi::default()
        };
        b.turn(
            json!(
                "Do these two things in order. 1) Launch a subagent with the Agent tool and \
                 run_in_background=true; its task: 'Use the Monitor tool to wait until 20 \
                 seconds have passed (until-loop on a timestamp), then report the word \
                 FINISHED.' 2) Then, without using any tools, write a detailed 1500-word \
                 essay about the history of lighthouses."
            ),
            &mut ui,
            &mut NoTools,
        )
        .unwrap();
        assert!(
            ui.tools.iter().any(|t| t == "Agent"),
            "tools: {:?}",
            ui.tools
        );
        // Stopped well short of 1500 words (the stop turn's reply included).
        assert!(ui.text.len() < 4000, "turn ran on: {} bytes", ui.text.len());
        assert!(
            b.background() > 0,
            "background agent did not survive the stop"
        );

        // The agent then finishes on its own, and the session keeps working.
        b.wait_background(&mut ui, &mut NoTools).unwrap();
        assert_eq!(b.background(), 0);
        let mut after = LiveUi::default();
        b.turn(json!("Reply with exactly: ok"), &mut after, &mut NoTools)
            .unwrap();
        assert!(after.text.to_lowercase().contains("ok"), "{:?}", after.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A message typed mid-turn reaches the running turn: claude delivers it
    /// after the tool results, and the turn ends once both are done.
    #[test]
    #[ignore = "drives the real claude CLI on your account; run with --ignored"]
    fn live_queued_message_joins_the_turn() {
        let dir = crate::testdir::root().join(format!("atelier-live-{}", new_uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let launch = Launch {
            bin: "claude",
            model: Some("haiku"),
            resume: None,
            keep_builtins: false,
            max_turns: None,
        };
        let mut b = Bridge::spawn(&launch, &dir, &Settings::default(), Vec::new()).unwrap();
        let mut ui = LiveUi {
            queued: vec!["Also: end your final reply with the word BANANA.".into()],
            ..LiveUi::default()
        };
        b.turn(
            json!("Run `sleep 5; echo first` with the Bash tool, then reply with its output."),
            &mut ui,
            &mut NoTools,
        )
        .unwrap();
        assert_eq!(ui.delivered.len(), 1, "{:?}", ui.delivered);
        assert!(ui.text.contains("BANANA"), "{:?}", ui.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in for `claude` that prints `lines` and then stays up (so
    /// what is written to it doesn't fail), in a fresh directory; the
    /// bridge ends it when dropped.
    #[cfg(unixlike)]
    fn replaying(lines: &[&str]) -> (Bridge, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::testdir::root().join(format!("atelier-replay-{}", new_uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stream.jsonl"), lines.join("\n") + "\n").unwrap();
        let bin = dir.join("claude");
        std::fs::write(&bin, "#!/bin/sh\ncat stream.jsonl\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let launch = Launch {
            bin: bin.to_str().unwrap(),
            model: None,
            resume: None,
            keep_builtins: false,
            max_turns: None,
        };
        // A test running in parallel may fork while the script is still
        // open for writing, and the child holds it open a moment: the
        // script is then busy ("Text file busy") until that child execs.
        let mut tries = 0;
        loop {
            match Bridge::spawn(&launch, &dir, &Settings::default(), Vec::new()) {
                Ok(b) => return (b, dir),
                Err(_) if tries < 100 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("{e:#}"),
            }
        }
    }

    /// Subagent activity is shown under its call, between turns too:
    /// background agents named, a lone one in the foreground not.
    #[cfg(unixlike)]
    #[test]
    fn subagent_activity_is_attributed_to_its_call() {
        // The shape of what Claude Code 2.1.326 sent for two background
        // agents and then one in the foreground (trimmed).
        let (mut b, dir) = replaying(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"A1","name":"Agent","input":{"description":"alpha","prompt":"p","run_in_background":true,"subagent_type":"general-purpose"}}]},"parent_tool_use_id":null}"#,
            r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"t1","task_type":"local_agent","description":"alpha"}]}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"A1","description":"alpha","is_backgrounded":true,"task_type":"local_agent"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"A1","type":"tool_result","content":[{"type":"text","text":"Async agent launched successfully."}]}]},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"A2","name":"Agent","input":{"description":"beta","prompt":"p","run_in_background":true,"subagent_type":"general-purpose"}}]},"parent_tool_use_id":null}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"t2","tool_use_id":"A2","description":"beta","is_backgrounded":true,"task_type":"local_agent"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"A2","type":"tool_result","content":[{"type":"text","text":"Async agent launched successfully."}]}]},"parent_tool_use_id":null}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Launched.","num_turns":3,"usage":{"output_tokens":9}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"B1","name":"Bash","input":{"command":"sleep 3; echo A","description":"Sleep"}}],"usage":{"input_tokens":2,"cache_read_input_tokens":9000}},"parent_tool_use_id":"A1","agent_id":"t1"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"B2","name":"Bash","input":{"command":"cat /nope_xyz","description":"Print"}}]},"parent_tool_use_id":"A2","agent_id":"t2"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"Exit code 1\ncat: /nope_xyz: No such file or directory","is_error":true,"tool_use_id":"B2"}]},"parent_tool_use_id":"A2","agent_id":"t2"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"The command failed."}]},"parent_tool_use_id":"A2","agent_id":"t2"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"t2","tool_use_id":"A2","status":"completed","summary":"failed"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"B1","type":"tool_result","content":"A","is_error":false}]},"parent_tool_use_id":"A1","agent_id":"t1"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"t1","tool_use_id":"A1","status":"completed","summary":"A"}"#,
            r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"F1","name":"Agent","input":{"description":"look around","prompt":"p","subagent_type":"Explore"}}]},"parent_tool_use_id":null}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"t3","tool_use_id":"F1","description":"look around","is_backgrounded":false,"task_type":"local_agent"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"R1","name":"mcp__atelier__read","input":{"path":"src/main.rs"}}]},"parent_tool_use_id":"F1","agent_id":"t3"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"fn main() {}","is_error":false,"tool_use_id":"R1"}]},"parent_tool_use_id":"F1","agent_id":"t3"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"t3","tool_use_id":"F1","status":"completed","summary":"ok"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"F1","type":"tool_result","content":[{"type":"text","text":"report"}]}]},"parent_tool_use_id":null}"#,
        ]);
        let mut ui = LiveUi::default();
        // No turn is running: what arrives is rendered as between turns.
        b.wait_background(&mut ui, &mut NoTools).unwrap();
        assert_eq!(
            ui.activity,
            [
                "  ⤷ alpha · Bash sleep 3; echo A",
                "  ⤷ beta · Bash cat /nope_xyz",
                "  ⤷ beta · ✗ Bash: Exit code 1",
                "  ⤷ read src/main.rs",
            ]
        );
        assert_eq!(ui.tools, ["Agent", "Agent", "Agent"]);
        assert!(ui.text.is_empty(), "{:?}", ui.text);
        // The subagent's request is not the conversation's context size.
        assert_eq!(b.context(), 0);
        assert!(b.agents.is_empty());
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A background subagent reporting while the answer streams waits for
    /// the end of the line, rather than cutting it in two.
    #[cfg(unixlike)]
    #[test]
    fn subagent_activity_waits_for_the_end_of_a_line() {
        let delta = |t: &str| {
            json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": t}}, "parent_tool_use_id": null})
            .to_string()
        };
        let lines = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"A1","name":"Agent","input":{"description":"later","prompt":"p","run_in_background":true}}]},"parent_tool_use_id":null}"#.to_string(),
            r#"{"type":"system","subtype":"task_started","tool_use_id":"A1","is_backgrounded":true}"#.to_string(),
            delta("Launched it; "),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"B1","name":"Bash","input":{"command":"sleep 2"}}]},"parent_tool_use_id":"A1"}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"H1","name":"SubagentHandback","input":{}}]},"parent_tool_use_id":"A1"}"#.to_string(),
            delta("it reports later.\nMeanwhile"),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"B2","name":"Bash","input":{"command":"echo two"}}]},"parent_tool_use_id":"A1"}"#.to_string(),
            delta(" nothing."),
            r#"{"type":"result","subtype":"success","is_error":false,"result":"x","num_turns":1}"#.to_string(),
        ];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (mut b, dir) = replaying(&lines);
        let mut ui = LiveUi::default();
        b.wait_background(&mut ui, &mut NoTools).unwrap();
        assert_eq!(
            ui.activity,
            ["  ⤷ later · Bash sleep 2", "  ⤷ later · Bash echo two"]
        );
        let first_line = "Launched it; it reports later.\n".len();
        assert_eq!(ui.activity_at, [first_line, ui.text.len()]);
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/models` asks claude (`initialize`) once, and keeps the answer.
    #[cfg(unixlike)]
    #[test]
    fn models_come_from_claudes_answer() {
        let (mut b, dir) = replaying(&[
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{"models":[{"value":"opus","displayName":"Opus","description":"Opus 5.5 · Best for everyday, complex tasks"}]}}}"#,
        ]);
        let mut ui = LiveUi::default();
        let models = b.models(&mut ui, &mut NoTools).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].value, "opus");
        assert_eq!(b.models(&mut ui, &mut NoTools).unwrap(), models);
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What subagents do shows up — in the turn, and between turns from one
    /// in the background — and `/models` lists what claude offers.
    #[test]
    #[ignore = "drives the real claude CLI on your account; run with --ignored"]
    fn live_subagent_activity_and_models() {
        let dir = crate::testdir::root().join(format!("atelier-live-{}", new_uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let launch = Launch {
            bin: "claude",
            model: Some("haiku"),
            resume: None,
            keep_builtins: false,
            max_turns: None,
        };
        let mut b = Bridge::spawn(&launch, &dir, &Settings::default(), Vec::new()).unwrap();
        let mut ui = LiveUi::default();
        let models = b.models(&mut ui, &mut NoTools).unwrap();
        let values: Vec<&str> = models.iter().map(|m| m.value.as_str()).collect();
        assert!(
            ["opus", "sonnet", "haiku"]
                .iter()
                .all(|v| values.contains(v)),
            "{values:?}"
        );

        b.turn(
            json!(
                "Use the Agent tool once, in the foreground (run_in_background false), \
                 subagent_type general-purpose, description 'probe'. Its task: run \
                 `echo one` with the Bash tool, then `cat /nonexistent_atelier_file` \
                 with the Bash tool, then report both outputs. Then launch a second \
                 Agent with run_in_background true, description 'later', whose task \
                 is to run `sleep 2; echo two` with the Bash tool and report. Do not \
                 wait for the second one: end your turn with one short line."
            ),
            &mut ui,
            &mut NoTools,
        )
        .unwrap();
        b.wait_background(&mut ui, &mut NoTools).unwrap();
        let shown = ui.activity.join("\n");
        // The foreground one is named only if the model ran both at once.
        assert!(shown.contains("Bash echo one"), "{shown}");
        assert!(shown.contains("✗ Bash"), "{shown}");
        assert!(shown.contains("⤷ later · Bash sleep 2"), "{shown}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
