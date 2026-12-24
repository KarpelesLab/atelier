//! Drive the user's Codex CLI over the app-server v2 stdio protocol.
//! Each line is a JSON-RPC message without the jsonrpc field. Requests can
//! travel both ways, with independent id spaces. The CLI owns login, the
//! agent loop and thread storage. See docs/codex.md.

mod events;

use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::agent::Ui;
#[cfg(unixlike)]
use crate::cli_bridge::host;
use crate::cli_bridge::{Incoming, Process, ToolHost};
use crate::permissions::Mode;
use crate::provider::ToolSpec;

const POLL: Duration = Duration::from_millis(50);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

enum Event {
    Message(Value),
    #[cfg(unixlike)]
    Tool(host::ToolRequest),
}

/// One app-server per conversation. The server returns the thread id before
/// the first turn, so even a failed turn can be continued.
pub(crate) struct Bridge {
    process: Process,
    next_id: u64,
    pending: VecDeque<Event>,
    #[cfg(unixlike)]
    relay: Option<host::Host>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.process.close();
    }
}

fn input(text: &str, images: &[String]) -> Value {
    let mut parts: Vec<_> = images
        .iter()
        .map(|url| json!({"type":"image", "url":url}))
        .collect();
    parts.push(json!({"type":"text", "text":text}));
    Value::Array(parts)
}

fn policy(mode: Mode) -> (&'static str, &'static str) {
    match mode {
        Mode::Plan | Mode::Delegate => RELAY_ONLY,
        Mode::AskEdits => ("read-only", "untrusted"),
        Mode::AutoEdit | Mode::Yolo => ("workspace-write", "untrusted"),
    }
}

/// The sandbox and the approval policy that leave Codex nothing of its own
/// to do: it may write nowhere, and what the sandbox refuses is refused —
/// it cannot ask for more.
const RELAY_ONLY: (&str, &str) = ("read-only", "never");

/// The features switched off when the app-server is started for a session
/// that works with atelier's relay alone: the native shell, and what
/// brings in tools and commands from elsewhere. `--disable` rejects a name
/// the installed Codex does not know, so these are the ones every
/// supported version has.
const RELAY_ONLY_FLAGS: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "hooks",
    "plugins",
    "apps",
    "multi_agent",
    "code_mode",
    "skill_mcp_dependency_install",
];

/// The features a thread with a role is opened without: every feature that
/// gives the model a tool of Codex's own or runs something for it. A
/// `features` table in a thread's configuration replaces what `--disable`
/// said when the app-server started, so [`RELAY_ONLY_FLAGS`] are named
/// again; a name the installed Codex does not know is ignored here, so the
/// list can follow Codex as it grows. (Web search is a setting of its own;
/// see [`Bridge::open`].)
const ROLE_FEATURES_OFF: &[&str] = &[
    // What reads a file without a command.
    "view_image",
    // Agents and work of Codex's own.
    "multi_agent_v2",
    "goals",
    "sleep_tool",
    // What reaches outside the conversation.
    "image_generation",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "tool_suggest",
];

/// What a thread with a role is opened without that no feature switches
/// off: settings of their own in the thread's configuration, each a path
/// and the value that turns it off.
///
/// - `tools.experimental_request_user_input`: Codex's question to the user
///   (the `message_user` namespace, `request_user_input` and its `_async`
///   form). The session has atelier's `ask`.
/// - `agents.enabled`: Codex's own agents (`collaboration.*`,
///   `list_agent_models`, and what it tells the model about being one),
///   which a model's entry in Codex's catalog brings in whatever the
///   `multi_agent` features say.
/// - `skills.include_instructions`: the list of Codex's skills, which are
///   instructions for a shell this session does not have.
///
/// A Codex that refuses one of them is asked again without them
/// ([`settings_refused`]).
///
/// Two things are not here, because Codex 0.179.0 has no setting for them:
///
/// - Its tools for the resources of MCP servers (`list_mcp_resources`,
///   `list_mcp_resource_templates`, `read_mcp_resource`), which it offers
///   to every thread that has an MCP server — this one has atelier's
///   relay — and to a model of its catalog even without one. They reach
///   the servers of the thread, which is the relay alone, and the relay
///   has no resources.
/// - What a model's entry in Codex's catalog alone decides: its code mode
///   (`exec`, `wait`), `apply_patch`, `send_message_to_user_async`,
///   `tool_search`. Only another catalog (`model_catalog_json`) takes
///   those away. What they would change, the read-only sandbox refuses.
///
/// See docs/codex.md for what was tried.
const ROLE_SETTINGS_OFF: &[(&[&str], bool)] = &[
    (
        &["tools", "experimental_request_user_input", "enabled"],
        false,
    ),
    (&["agents", "enabled"], false),
    (&["skills", "include_instructions"], false),
];

/// Whether Codex refused to open a thread because of its configuration,
/// from the error it answered with (`failed to load configuration: …`).
/// A Codex from before `agents.enabled` does, for one: it reads every key
/// of `agents` as the name of an agent role, and `enabled = false` is not
/// one (`invalid type: boolean `false`, expected struct AgentRoleToml in
/// `agents``).
fn settings_refused(error: &str) -> bool {
    error.contains("configuration")
}

/// A session Codex is opened for that is no coding session: it speaks from
/// instructions of its own, and works with the tools atelier relays and
/// none of Codex's.
#[derive(Clone, Copy)]
pub(crate) enum Own<'a> {
    /// A standalone, read-only review, which leaves no thread behind.
    Review(&'a str),
    /// A session with a role (see `agent::role`): a conversation like any
    /// other, kept and resumed, in any mode — Codex's own sandbox and
    /// approval policy are at their most restrictive whatever the mode,
    /// which is about what atelier's tools may do.
    Role(&'a str),
}

impl<'a> Own<'a> {
    /// What a session is, given the system prompt of its review or of its
    /// role, if it has one.
    pub(crate) fn of(review: Option<&'a str>, role: Option<&'a str>) -> Option<Self> {
        review.map(Own::Review).or(role.map(Own::Role))
    }

    fn instructions(self) -> &'a str {
        match self {
            Own::Review(system) | Own::Role(system) => system,
        }
    }

    /// What it is, in an error.
    fn name(self) -> &'static str {
        match self {
            Own::Review(_) => "a read-only review",
            Own::Role(_) => "a session with a role of its own",
        }
    }
}

impl Bridge {
    pub(crate) fn spawn(
        bin: &str,
        root: &Path,
        tools: Vec<ToolSpec>,
        relay_only: bool,
    ) -> Result<Self> {
        let (tx, incoming) = mpsc::channel();
        #[cfg(unixlike)]
        let relay = if tools.is_empty() {
            None
        } else {
            Some(host::Host::start(tools, tx.clone())?)
        };
        #[cfg(not(unixlike))]
        let _ = tools;
        let mut cmd = Command::new(bin);
        cmd.arg("app-server");
        // Apply before initialization as well as requesting a read-only
        // thread. No native shell or plugin hooks on a standalone review,
        // nor in a session with a role.
        if relay_only {
            for feature in RELAY_ONLY_FLAGS {
                cmd.args(["--disable", feature]);
            }
        }
        let process = Process::spawn(
            cmd.current_dir(root),
            "codex",
            tx,
            incoming,
        )
        .with_context(|| {
            format!(
                "launching '{bin} app-server' (install Codex or set ATELIER_CODEX_BIN to its path)"
            )
        })?;
        let mut bridge = Self {
            process,
            next_id: 0,
            pending: VecDeque::new(),
            #[cfg(unixlike)]
            relay,
        };
        bridge.request("initialize", json!({
            "clientInfo":{"name":"atelier","title":"atelier","version":env!("CARGO_PKG_VERSION")}
        }))?;
        bridge
            .process
            .write(&json!({"method":"initialized","params":{}}))?;
        Ok(bridge)
    }

    fn model_list(&mut self) -> Result<Vec<Value>> {
        let mut models = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let mut page = self.request("model/list", json!({"cursor":cursor}))?;
            models.append(
                page["data"]
                    .as_array_mut()
                    .context("missing model/list data")?,
            );
            if !page["nextCursor"].is_string() || cursor == page["nextCursor"] {
                return Ok(models);
            }
            cursor = page["nextCursor"].clone();
        }
    }

    pub(crate) fn models(&mut self, chosen: Option<&str>) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        for entry in self.model_list()? {
            let Some(name) = entry["model"].as_str().or(entry["id"].as_str()) else {
                continue;
            };
            let current = chosen.map_or(entry["isDefault"] == true, |c| c == name);
            let mark = if current { "*" } else { " " };
            let description = entry["description"].as_str().unwrap_or_default();
            let mut line = format!("{mark} {name}  {description}")
                .trim_end()
                .to_string();
            if let Some(levels) = entry["supportedReasoningEfforts"].as_array() {
                let levels = levels
                    .iter()
                    .filter_map(|v| v["reasoningEffort"].as_str())
                    .collect::<Vec<_>>();
                if !levels.is_empty() {
                    line.push_str(&format!("  (effort: {})", levels.join(", ")));
                }
            }
            lines.push(line);
        }
        Ok(lines)
    }

    pub(crate) fn set_effort(
        &mut self,
        turn: &mut Turn,
        root: &Path,
        model: &str,
        level: &str,
    ) -> Result<()> {
        // A null or omitted turn/start effort retains the thread's previous
        // value, even on resume. An explicit reset must send a real level.
        turn.params["effort"] = if level == "off" {
            let config = self.request("config/read", json!({"cwd":root}))?;
            match config["config"]["model_reasoning_effort"].as_str() {
                Some(value) => value.into(),
                None => self.model_list()?.into_iter()
                    .find(|entry| entry["model"] == model || entry["id"] == model)
                    .and_then(|entry| entry["defaultReasoningEffort"].as_str().map(Value::from))
                    .with_context(|| format!("Codex reports no default effort for {model}. Choose a level with /effort."))?,
            }
        } else {
            level.into()
        };
        Ok(())
    }

    pub(crate) fn open(
        &mut self,
        root: &Path,
        resume: Option<(&str, bool, Option<&str>)>,
        model: Option<&str>,
        mode: Mode,
        own: Option<Own<'_>>,
    ) -> Result<(String, Option<String>)> {
        let (sandbox, approval) = match own {
            Some(Own::Role(_)) => RELAY_ONLY,
            _ => policy(mode),
        };
        let mut params = json!({
            "cwd":root, "sandbox":sandbox, "approvalPolicy":approval, "approvalsReviewer":"user",
            "developerInstructions":"The user is talking to you through atelier. A leading <atelier-context> block contains automatically gathered project context. Prefer atelier's MCP tools when available. They use paths relative to the project root and enforce the user's atelier permissions."
        });
        if let Some(model) = model {
            params["model"] = model.into();
        }
        if let Some(own) = own {
            // Config overlays are merged. Each external MCP server has to
            // be disabled explicitly, including servers from project files.
            let config = self.request("config/read", json!({"cwd":root}))?;
            let servers = config["config"]["mcp_servers"]
                .as_object()
                .with_context(|| {
                    format!(
                        "Codex did not report its MCP servers. Cannot start {}.",
                        own.name()
                    )
                })?;
            params["developerInstructions"] = own.instructions().into();
            params["config"] = json!({"mcp_servers":{}, "web_search":"disabled"});
            match own {
                Own::Review(_) => params["ephemeral"] = true.into(),
                Own::Role(_) => {
                    for feature in RELAY_ONLY_FLAGS.iter().chain(ROLE_FEATURES_OFF) {
                        params["config"]["features"][feature] = false.into();
                    }
                    for (path, value) in ROLE_SETTINGS_OFF {
                        let mut at = &mut params["config"];
                        for key in *path {
                            at = &mut at[*key];
                        }
                        *at = (*value).into();
                    }
                }
            }
            for name in servers.keys() {
                if name == "atelier" {
                    bail!(
                        "Codex MCP server 'atelier' conflicts with the relay of {}. Rename it in your Codex configuration.",
                        own.name()
                    );
                }
                params["config"]["mcp_servers"][name] = json!({"enabled":false});
            }
        }
        #[cfg(unixlike)]
        if let Some(relay) = &self.relay {
            let mut entry = relay.mcp_entry()?;
            // Codex infers stdio from the command.
            entry.as_object_mut().unwrap().remove("type");
            entry["required"] = true.into();
            // With approvalPolicy=never Codex cannot even ask to use
            // the relay. Delegate approvals on this one server to the
            // live Atelier session, which checks every call and argument.
            if approval == "never" {
                entry["default_tools_approval_mode"] = "approve".into();
            }
            params["config"]["mcp_servers"][host::SERVER_NAME] = entry;
        }
        let method = if let Some((id, fork, through)) = resume {
            params["threadId"] = id.into();
            params["excludeTurns"] = true.into();
            if fork {
                if let Some(through) = through {
                    params["lastTurnId"] = through.into();
                }
                "thread/fork"
            } else {
                "thread/resume"
            }
        } else {
            "thread/start"
        };
        let reply = match self.request(method, params.clone()) {
            // A Codex that does not take [`ROLE_SETTINGS_OFF`] is asked
            // again without them, as it was opened before they were
            // known. What must hold is checked below either way.
            Err(e) if matches!(own, Some(Own::Role(_))) && settings_refused(&format!("{e:#}")) => {
                if let Some(config) = params["config"].as_object_mut() {
                    for (path, _) in ROLE_SETTINGS_OFF {
                        config.remove(path[0]);
                    }
                }
                self.request(method, params)?
            }
            reply => reply?,
        };
        let restricted = reply["sandbox"]["type"] == "readOnly"
            && reply["sandbox"]["networkAccess"] == false
            && reply["approvalPolicy"] == "never";
        match own {
            Some(Own::Review(_)) if !restricted || reply["thread"]["ephemeral"] != true => bail!(
                "Codex did not confirm an ephemeral, read-only sandbox with no network access or escalations. Review stopped before sending the diff."
            ),
            // Its configuration may hold Codex to something else (a
            // managed requirement, say): then it is not a CLI this session
            // can be left to.
            Some(Own::Role(_)) if !restricted => bail!(
                "Codex did not confirm a read-only sandbox with no network access or escalations. A session with a role of its own works with atelier's tools alone, and is not started on a Codex that may use its own."
            ),
            _ => {}
        }
        let id = reply["thread"]["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("codex: missing thread id")?;
        if let Some((parent, true, _)) = resume
            && parent == id
        {
            bail!("Codex returned the original thread instead of a fork");
        }
        let model = reply["model"]
            .as_str()
            .or(reply["thread"]["model"].as_str());
        Ok((id.to_owned(), model.map(str::to_owned)))
    }

    fn send(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id += 1;
        self.process
            .write(&json!({"id":self.next_id,"method":method,"params":params}))?;
        Ok(self.next_id)
    }

    fn read(&self) -> Result<Option<Event>> {
        match self.process.incoming.recv_timeout(POLL) {
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => {
                bail!("codex app-server exited{}", self.process.stderr_note())
            }
            #[cfg(unixlike)]
            Ok(Incoming::Call(req)) => Ok(Some(Event::Tool(req))),
            Ok(Incoming::Line(line)) => {
                let msg = serde_json::from_str(&line).context("invalid JSON from codex")?;
                Ok(Some(Event::Message(msg)))
            }
        }
    }

    /// Acknowledgements are bounded independently of the model's run time.
    /// Turn events (including approvals and MCP calls) can race the reply.
    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send(method, params)?;
        let deadline = Instant::now() + RPC_TIMEOUT;
        while Instant::now() < deadline {
            let Some(event) = self.read()? else { continue };
            match event {
                Event::Message(mut msg) if msg["method"].is_null() && msg["id"] == id => {
                    if let Some(error) = msg.get("error") {
                        let reason = error["message"].as_str().unwrap_or("request failed");
                        bail!("codex {method}: {reason}");
                    }
                    return Ok(msg
                        .get_mut("result")
                        .context("missing codex result")?
                        .take());
                }
                event if matches!(method, "turn/start" | "turn/steer") => {
                    self.pending.push_back(event)
                }
                Event::Message(msg) if !msg["id"].is_null() => self.unavailable(&msg["id"])?,
                _ => {}
            }
        }
        bail!("codex {method} timed out{}", self.process.stderr_note())
    }

    fn unavailable(&mut self, id: &Value) -> Result<()> {
        self.process.write(&json!({"id":id, "error":{"code":-32601, "message":"request not supported by atelier"}}))
    }

    pub(crate) fn turn(
        &mut self,
        turn: &mut events::Turn,
        ui: &mut dyn Ui,
        host: &mut dyn ToolHost,
    ) -> Result<()> {
        let mut limit = None;
        let result = self.drive(turn, ui, host, &mut limit);
        // Preserve the reason for stopping even if the server rejects the
        // interrupt, closes the pipe, or races it with a late completion.
        if let Some(reason) = limit {
            ui.turn_end();
            return Err(reason);
        }
        result
    }

    fn drive(
        &mut self,
        turn: &mut events::Turn,
        ui: &mut dyn Ui,
        host: &mut dyn ToolHost,
        limit: &mut Option<anyhow::Error>,
    ) -> Result<()> {
        #[cfg(unixlike)]
        let relay = self.relay.is_some();
        #[cfg(not(unixlike))]
        let relay = false;
        let reply = self.request("turn/start", turn.params.take())?;
        let id = reply["turn"]["id"]
            .as_str()
            .context("codex: missing turn id")?;
        turn.id = Some(id.to_owned());
        let mut interrupt = None;
        let mut grace = None;
        loop {
            // A final usage update normally precedes turn/completed. Give
            // it one poll to arrive without permitting any further work.
            let mut boundary = if interrupt.is_none() && limit.is_none() {
                turn.limit_error()
            } else {
                None
            };
            if boundary.is_some()
                && (turn.over_limit()
                    || turn.working()
                    || Instant::now() >= *grace.get_or_insert_with(|| Instant::now() + POLL))
            {
                *limit = boundary.take();
            }
            if let Some((_, deadline)) = interrupt {
                if Instant::now() > deadline {
                    bail!("codex did not stop after turn/interrupt");
                }
            } else if limit.is_some() || ui.interrupted() {
                let request = self.send(
                    "turn/interrupt",
                    json!({"threadId":turn.thread,"turnId":id}),
                )?;
                interrupt = Some((request, Instant::now() + Duration::from_secs(10)));
            } else if boundary.is_none() && self.pending.is_empty() && turn.working() {
                let queued = ui.take_queued();
                if !queued.is_empty() {
                    let params = json!({"threadId":turn.thread, "expectedTurnId":id, "input":input(&queued.join("\n\n"), &[])});
                    match self.request("turn/steer", params) {
                        Ok(_) => {
                            for text in queued {
                                ui.queued_delivered(&text);
                            }
                        }
                        Err(e) => {
                            ui.notice(&format!("codex did not receive the queued message: {e:#}"))
                        }
                    }
                }
            }

            let event = match self.pending.pop_front() {
                Some(event) => event,
                None => match self.read()? {
                    None => continue,
                    Some(event) => event,
                },
            };
            let msg = match event {
                Event::Message(msg) => msg,
                #[cfg(unixlike)]
                Event::Tool(req) => {
                    if interrupt.is_none() {
                        *limit = turn.limit_error().or_else(|| turn.begin_tool(false).err());
                        if limit.is_none() {
                            let _ = req.reply.send(host.call(&req.name, req.arguments, ui));
                        }
                    }
                    continue;
                }
            };
            let Some(method) = msg["method"].as_str() else {
                if let Some((request, _)) = interrupt
                    && msg["id"] == request
                    && let Some(error) = msg.get("error")
                {
                    bail!("codex turn/interrupt: {error}");
                }
                continue;
            };
            let p = &msg["params"];
            let current =
                p["threadId"] == turn.thread && p["turnId"].as_str().is_none_or(|t| t == id);
            if current && interrupt.is_none() {
                if starts_tool(method, p) || method == "item/tool/requestUserInput" {
                    *limit = turn.limit_error().or_else(|| turn.begin_tool(false).err());
                } else if !msg["id"].is_null() {
                    *limit = turn.limit_error().or_else(|| turn.begin_tool(true).err());
                }
            }
            if !msg["id"].is_null() {
                // A server request can have the same id as one of ours.
                if current
                    && interrupt.is_none()
                    && limit.is_none()
                    && let Some(result) = turn.respond(method, p, relay, host, ui)
                {
                    self.process
                        .write(&json!({"id":msg["id"],"result":result}))?;
                } else {
                    self.unavailable(&msg["id"])?;
                }
            } else if current {
                if method == "turn/completed" && p["turn"]["id"] == id {
                    if limit.is_none() {
                        ui.turn_end();
                    }
                    return turn.finish(&p["turn"], interrupt.is_some());
                }
                if limit.is_none() || method == "thread/tokenUsage/updated" {
                    turn.event(method, p, ui);
                }
            }
        }
    }
}

fn starts_tool(method: &str, params: &Value) -> bool {
    method == "item/started"
        && matches!(
            params["item"]["type"].as_str(),
            Some(
                "commandExecution"
                    | "fileChange"
                    | "mcpToolCall"
                    | "dynamicToolCall"
                    | "collabAgentToolCall"
                    | "imageView"
                    | "sleep"
            )
        )
}

pub(crate) use events::Turn;

#[cfg(test)]
mod tests {
    use super::*;

    /// A session with a role asks Codex for the same sandbox and approval
    /// policy in every mode, turn by turn: the ones a `plan` session has.
    #[test]
    fn a_turn_of_a_session_with_a_role_is_read_only_in_every_mode() {
        for mode in [Mode::Plan, Mode::AskEdits, Mode::AutoEdit, Mode::Yolo] {
            let mut turn = Turn::new("t", None, mode, "hello", &[]);
            turn.relay_only();
            assert_eq!(
                turn.params["sandboxPolicy"],
                json!({"type":"readOnly","networkAccess":false}),
                "{mode:?}"
            );
            assert_eq!(turn.params["approvalPolicy"], "never", "{mode:?}");
        }
        assert_eq!(policy(Mode::Plan), RELAY_ONLY);
    }

    /// A review is a review whatever else the session is, and every feature
    /// switched off at startup is switched off again for a thread with a
    /// role, whose `features` table replaces what the flags said.
    #[test]
    fn what_a_session_is_to_codex() {
        assert!(Own::of(None, None).is_none());
        assert!(matches!(
            Own::of(Some("r"), Some("m")),
            Some(Own::Review("r"))
        ));
        let role = Own::of(None, Some("m")).unwrap();
        assert!(matches!(role, Own::Role("m")));
        assert_eq!(role.instructions(), "m");
        assert!(
            RELAY_ONLY_FLAGS
                .iter()
                .all(|flag| !ROLE_FEATURES_OFF.contains(flag))
        );
        // What no feature switches off is a setting, each in a table that
        // holds nothing else of the thread's, so that a Codex that refuses
        // one can be asked again without the tables.
        for (path, off) in ROLE_SETTINGS_OFF {
            assert!(!off && path.len() >= 2, "{path:?}");
            assert!(!["mcp_servers", "features", "web_search"].contains(&path[0]));
        }
        assert!(settings_refused(
            "codex thread/start: failed to load configuration: invalid type: boolean `false`, \
             expected struct AgentRoleToml\nin `agents`\n"
        ));
        assert!(!settings_refused("codex thread/start timed out"));
    }
}
