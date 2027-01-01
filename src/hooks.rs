//! Hooks: user-configured commands that run on lifecycle events.
//!
//! A hook is one `[[hooks]]` table in `atelier.toml` — the project's, or the
//! user's own (`$XDG_CONFIG_HOME/atelier/atelier.toml`): an event name, an
//! optional regex on the tool name (for a subagent's events: on its agent's
//! name), and a shell command. When the event
//! happens the command runs (`sh -c`, in the project root) with a JSON
//! description of the event on stdin, and answers through its exit status
//! and stdout:
//!
//! - exit 0 with nothing on stdout: carry on;
//! - exit 0 with a JSON object on stdout: a decision (`decision`, `reason`,
//!   `context`, `arguments` — which of them an event honors is in
//!   `docs/hooks.md`);
//! - exit 0 with other text on stdout: context, for the events that take
//!   context; ignored by the others;
//! - exit 2: block, with stderr as the reason;
//! - anything else — another exit status, a timeout, stdout that starts
//!   like JSON but doesn't parse — is a failure of the hook, not a decision:
//!   one notice line for the user, and the run continues as if the hook
//!   were not there. A broken hook must not be able to wedge a session, and
//!   a hook that means to block says so with exit 2.
//!
//! Several hooks on one event run in order (the user's first, then the
//! project's). A block or deny ends the chain; contexts add up; a `pre_tool`
//! hook that rewrites the arguments hands the rewritten ones to the next.
//!
//! **Trust.** A project's `atelier.toml` may arrive with a cloned
//! repository, and hooks are arbitrary commands, so project hooks run only
//! in a project the user has trusted — the same decision that covers the
//! file's MCP servers, checkers and allow rules (see [`crate::trust`], which
//! keeps it and is told about every change to the set). The user's own
//! hooks need no approval.
//!
//! The engine knows nothing of the agent loop: [`Hooks`] has one method per
//! event, each taking the event's fields and returning what the hooks
//! decided, with notices handed to a callback. The call sites are in
//! `agent`. One event is fired off the session's thread — `subagent_stop`,
//! by the thread a subagent ran on, at the moment it ends — and for that
//! the session hands out a copy of that event's hooks ([`Hooks::only`]). The one location the engine reads outside the project — the
//! user's settings file — is a parameter, so tests never touch the real
//! home.

use std::io::{Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::sandbox::project;
use crate::settings::{FILE_NAME, HookConfig};
use crate::trust::State;

/// A hook that sets no `timeout_secs` gets this long.
const DEFAULT_TIMEOUT_SECS: u64 = 60;
/// Cap on a tool's output as given to `post_tool` hooks, and on the context
/// a hook hands back: both end up in front of a model or a small script.
const MAX_TEXT_BYTES: usize = 16 * 1024;
/// Cap on what is kept of a hook's stdout or stderr at all.
pub(crate) const MAX_CAPTURE_BYTES: usize = 1 << 20;
/// How often a running hook is polled for exit.
const POLL: Duration = Duration::from_millis(10);
/// How long to wait for a hook's output pipes to close once it has exited.
/// They stay open if it left something running in the background (a
/// notifier, say), which must not hold up the session.
const PIPE_GRACE: Duration = Duration::from_millis(250);
/// The most times in a row `turn_end` hooks may send the agent back to work
/// for one user prompt; a hook that never becomes satisfied would otherwise
/// loop forever.
pub const MAX_CONTINUES: u32 = 3;

/// The lifecycle events a hook can be attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    SessionStart,
    SessionEnd,
    UserPrompt,
    PreTool,
    PostTool,
    PermissionRequest,
    PreCompact,
    PostCompact,
    TurnEnd,
    /// A `task` call is about to start its subagent.
    SubagentStart,
    /// A subagent ended, however it did.
    SubagentStop,
}

impl Event {
    const ALL: [(Event, &'static str); 11] = [
        (Event::SessionStart, "session_start"),
        (Event::SessionEnd, "session_end"),
        (Event::UserPrompt, "user_prompt"),
        (Event::PreTool, "pre_tool"),
        (Event::PostTool, "post_tool"),
        (Event::PermissionRequest, "permission_request"),
        (Event::PreCompact, "pre_compact"),
        (Event::PostCompact, "post_compact"),
        (Event::TurnEnd, "turn_end"),
        (Event::SubagentStart, "subagent_start"),
        (Event::SubagentStop, "subagent_stop"),
    ];

    pub fn parse(name: &str) -> Option<Event> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(e, _)| *e)
    }

    pub fn as_str(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(e, _)| *e == self)
            .map_or("", |(_, n)| n)
    }

    /// Whether the event is about a tool call, so `match` applies — to the
    /// tool's name.
    fn has_tool(self) -> bool {
        matches!(
            self,
            Event::PreTool | Event::PostTool | Event::PermissionRequest
        )
    }

    /// Whether the event is about a subagent, so `match` applies — to its
    /// agent's name.
    fn has_agent(self) -> bool {
        matches!(self, Event::SubagentStart | Event::SubagentStop)
    }

    /// The variable a hook finds the event's subject in — what `match` is
    /// tried on — for the events that have one.
    fn subject_variable(self) -> Option<&'static str> {
        match () {
            _ if self.has_tool() => Some("ATELIER_TOOL"),
            _ if self.has_agent() => Some("ATELIER_AGENT"),
            _ => None,
        }
    }
}

/// Which file a hook was configured in.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    User,
    Plugin(PathBuf),
    Project,
}

/// The user's own settings file, read for its `[[hooks]]`:
/// `$XDG_CONFIG_HOME/atelier/atelier.toml`, else under `~/.config`.
pub fn user_config() -> Option<PathBuf> {
    Some(
        crate::commands::config_home()?
            .join("atelier")
            .join(FILE_NAME),
    )
}

/// One configured hook, checked and ready to run.
#[derive(Clone)]
struct Hook {
    event: Event,
    /// The `match` regex, anchored to the whole of the event's subject: the
    /// tool's name, or the agent's.
    matcher: Option<Regex>,
    /// `match` as written, for display.
    pattern: Option<String>,
    command: String,
    timeout: Duration,
    source: Source,
}

/// What `pre_tool` hooks decided about a call.
pub struct PreTool {
    /// The call is refused; this is the tool result the model gets.
    pub deny: Option<String>,
    /// Run it without asking the user.
    pub allow: bool,
    /// The arguments to run with (the original ones unless a hook rewrote
    /// them), as a JSON string.
    pub arguments: String,
}

/// The subagent a `subagent_start` or `subagent_stop` event is about, as
/// the `task` call that started it described it.
pub struct Subagent<'a> {
    /// The agent's name.
    pub agent: &'a str,
    /// The task's description: the few words the transcript shows.
    pub description: &'a str,
    /// The task itself, as the model wrote it.
    pub prompt: &'a str,
    /// Started in the background, not waited for.
    pub background: bool,
    /// Its id (`agent-1`), which only a background agent has.
    pub id: Option<&'a str>,
    /// It works in a git worktree of its own.
    pub worktree: bool,
    /// It runs as a process of its own.
    pub process: bool,
}

impl Subagent<'_> {
    fn fields(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("agent".into(), self.agent.into());
        fields.insert("description".into(), self.description.into());
        fields.insert("prompt".into(), cap(self.prompt).into());
        fields.insert("background".into(), self.background.into());
        if let Some(id) = self.id {
            fields.insert("id".into(), id.into());
        }
        let isolation = if self.worktree { "worktree" } else { "none" };
        fields.insert("isolation".into(), isolation.into());
        fields.insert("process".into(), self.process.into());
        fields
    }
}

/// How a subagent ended, for `subagent_stop`.
pub struct SubagentEnd<'a> {
    /// `done`, `wrapped-up`, `failed` or `stopped`.
    pub status: &'a str,
    /// Model requests it made.
    pub steps: u32,
    /// What the session that started it is given: its report, or what went
    /// wrong.
    pub report: &'a str,
    /// Its worktree, when it had one and left changes in it.
    pub worktree: Option<&'a Path>,
}

/// The hooks of a session and whether the project's may run.
#[derive(Clone)]
pub struct Hooks {
    root: PathBuf,
    /// The user's hooks, then the project's.
    hooks: Vec<Hook>,
    /// Configuration entries that were left out, and why.
    problems: Vec<String>,
    /// Where the project's hooks stand (see [`crate::trust`]).
    trust: State,
    /// The `session` object every hook gets.
    session: Value,
}

impl Hooks {
    /// Assemble the hooks of a project rooted at `root`: the user's (read
    /// from `user_config`) and `project`'s, the `[[hooks]]` of its
    /// `atelier.toml`, which run only while `trust` is an active state.
    /// Entries that can't be used (unknown event, bad regex) are left out
    /// and reported by [`Hooks::problems`], not fatal.
    pub fn load(
        root: &Path,
        project: &[HookConfig],
        user_config: Option<&Path>,
        trust: State,
    ) -> Hooks {
        let mut hooks = Vec::new();
        let mut problems = Vec::new();
        if let Some(file) = user_config.filter(|f| f.exists()) {
            match read_user_hooks(file) {
                Ok(list) => compile(&list, Source::User, &mut hooks, &mut problems),
                Err(e) => problems.push(format!("{e:#}")),
            }
        }
        if let Some(user) = user_config.and_then(Path::parent) {
            for (path, list) in crate::plugins::plugin_hooks(user) {
                compile(&list, Source::Plugin(path), &mut hooks, &mut problems);
            }
        }
        compile(project, Source::Project, &mut hooks, &mut problems);
        Hooks {
            root: root.to_path_buf(),
            hooks,
            problems,
            trust,
            session: json!({}),
        }
    }

    /// Describe the session to the hooks (the `session` object on stdin).
    pub fn set_session(&mut self, backend: &str, model: &str) {
        self.session = json!({ "backend": backend, "model": model });
    }

    /// The project was trusted, or no longer is (`/trust`).
    pub fn set_trust(&mut self, trust: State) {
        self.trust = trust;
    }

    /// How many usable hooks are the user's and how many the project's.
    pub fn counts(&self) -> (usize, usize) {
        let project = self
            .hooks
            .iter()
            .filter(|h| h.source == Source::Project)
            .count();
        (self.hooks.len() - project, project)
    }

    /// Whether the project's hooks may run.
    pub fn trust_state(&self) -> State {
        self.trust
    }

    fn project_runs(&self) -> bool {
        self.trust.active()
    }

    /// What was wrong with the configuration, to tell the user as the
    /// session starts. (That the project's hooks are waiting to be trusted
    /// is said by [`crate::trust`], with the rest of what is.)
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// The `/hooks` listing: every hook with where it comes from and
    /// whether it runs.
    pub fn list(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.hooks.is_empty() {
            out.push("no hooks configured (see docs/hooks.md)".to_string());
        }
        let project = match self.trust {
            State::Trusted | State::NotNeeded => "project, trusted",
            State::Env => "project, trusted for this run by the environment",
            State::Untrusted => "project, NOT trusted",
            State::Changed => "project, NOT trusted (changed)",
        };
        for h in &self.hooks {
            let source = match &h.source {
                Source::User => "user",
                Source::Plugin(path) => path.to_str().unwrap_or("plugin"),
                Source::Project => project,
            };
            out.push(format!("[{source}] {}", h.describe()));
        }
        out.extend(self.problems.iter().cloned());
        let waiting = |h: &Hook| h.source == Source::Project && !self.project_runs();
        if self.hooks.iter().any(waiting) {
            out.push("project hooks do not run until you trust the project: /trust".into());
        }
        if self.hooks.iter().any(|h| h.source == Source::Project) {
            match crate::sandbox::state(&self.root) {
                crate::sandbox::State::Off => {}
                crate::sandbox::State::Ready(_) => {
                    out.push("the sandbox is on: project hooks run in it, yours on the host".into())
                }
                crate::sandbox::State::Unavailable(why) => out.push(format!(
                    "the sandbox is on but unavailable ({why}): project hooks do not run"
                )),
            }
        }
        out
    }

    /// `session_start`: the context hooks want in front of the first turn.
    pub fn session_start(&self, notify: &mut dyn FnMut(&str)) -> Option<String> {
        let mut context = Vec::new();
        self.fire(Event::SessionStart, None, json!({}), notify, |_, reply| {
            context.extend(reply.context);
            ControlFlow::Continue(())
        });
        join(context)
    }

    /// An event hooks can only watch (`session_end`, `pre_compact`,
    /// `post_compact`): whatever they answer is ignored.
    pub fn observe(&self, event: Event, fields: Value, notify: &mut dyn FnMut(&str)) {
        self.fire(
            event,
            None,
            fields,
            notify,
            |_, _| ControlFlow::Continue(()),
        );
    }

    /// `user_prompt`: `Err(reason)` if a hook blocks the prompt, else the
    /// context hooks add to this turn.
    pub fn user_prompt(
        &self,
        prompt: &str,
        notify: &mut dyn FnMut(&str),
    ) -> Result<Option<String>, String> {
        let mut context = Vec::new();
        let mut blocked = None;
        let fields = json!({ "prompt": prompt });
        self.fire(Event::UserPrompt, None, fields, notify, |_, reply| {
            if reply.verdict == Some(Verdict::Deny) {
                blocked = Some(reply.reason.unwrap_or_else(|| "no reason given".into()));
                return ControlFlow::Break(());
            }
            context.extend(reply.context);
            ControlFlow::Continue(())
        });
        match blocked {
            Some(reason) => Err(reason),
            None => Ok(join(context)),
        }
    }

    /// `pre_tool`: whether the call may run, with which arguments, and
    /// whether the approval prompt is skipped. `arguments` is the call's
    /// JSON string as the model sent it.
    pub fn pre_tool(&self, tool: &str, arguments: &str, notify: &mut dyn FnMut(&str)) -> PreTool {
        let mut pre = PreTool {
            deny: None,
            allow: false,
            arguments: arguments.to_string(),
        };
        if !self.any(Event::PreTool, tool) {
            return pre;
        }
        let fields = json!({ "tool": tool, "arguments": parse_arguments(arguments) });
        self.fire(
            Event::PreTool,
            Some(tool),
            fields,
            notify,
            |payload, reply| {
                match reply.verdict {
                    Some(Verdict::Deny) => {
                        let reason = reply.reason.unwrap_or_else(|| "no reason given".into());
                        pre.deny = Some(format!("error: blocked by a pre_tool hook: {reason}"));
                        return ControlFlow::Break(());
                    }
                    Some(Verdict::Allow) => pre.allow = true,
                    _ => {}
                }
                // Tools take an object; anything else can't be a rewrite.
                if let Some(new) = reply.arguments.filter(Value::is_object) {
                    pre.arguments = new.to_string();
                    // The next hook judges what will actually run.
                    payload.insert("arguments".into(), new);
                }
                ControlFlow::Continue(())
            },
        );
        pre
    }

    /// `post_tool`: what hooks have to say about a finished call (a
    /// formatter's or linter's report), to append to the result the model
    /// sees. A hook can't undo the call, so a "block" is just its reason
    /// reported the same way.
    pub fn post_tool(
        &self,
        tool: &str,
        arguments: &str,
        ok: bool,
        output: &str,
        notify: &mut dyn FnMut(&str),
    ) -> Option<String> {
        if !self.any(Event::PostTool, tool) {
            return None;
        }
        let fields = json!({
            "tool": tool,
            "arguments": parse_arguments(arguments),
            "ok": ok,
            "output": cap(output),
        });
        let mut context = Vec::new();
        self.fire(Event::PostTool, Some(tool), fields, notify, |_, reply| {
            if reply.verdict == Some(Verdict::Deny) {
                context.extend(reply.reason);
            }
            context.extend(reply.context);
            ControlFlow::Continue(())
        });
        join(context)
    }

    /// `permission_request`: a hook's answer to an approval prompt, or
    /// `None` to ask the user as usual. A denial's reason goes to `notify`.
    pub fn permission_request(
        &self,
        tool: &str,
        arguments: &Value,
        notify: &mut dyn FnMut(&str),
    ) -> Option<bool> {
        if !self.any(Event::PermissionRequest, tool) {
            return None;
        }
        let fields = json!({ "tool": tool, "arguments": arguments });
        let mut answer = None;
        let mut why = None;
        self.fire(
            Event::PermissionRequest,
            Some(tool),
            fields,
            notify,
            |_, reply| match reply.verdict {
                Some(Verdict::Deny) => {
                    answer = Some(false);
                    why = reply.reason;
                    ControlFlow::Break(())
                }
                Some(Verdict::Allow) => {
                    answer = Some(true);
                    ControlFlow::Continue(())
                }
                _ => ControlFlow::Continue(()),
            },
        );
        if answer == Some(false) {
            let why = why.unwrap_or_else(|| "no reason given".into());
            notify(&format!("a permission_request hook denied {tool}: {why}"));
        }
        answer
    }

    /// `turn_end`: `Some(reason)` if a hook wants the agent to keep working
    /// (a `continue` decision, or exit 2). `continues` is how many times
    /// that already happened for this prompt; the caller enforces
    /// [`MAX_CONTINUES`], the hooks are told so they can relent themselves.
    pub fn turn_end(
        &self,
        answer: &str,
        continues: u32,
        notify: &mut dyn FnMut(&str),
    ) -> Option<String> {
        let fields = json!({ "answer": cap(answer), "continues": continues });
        let mut again = None;
        self.fire(Event::TurnEnd, None, fields, notify, |_, reply| {
            if matches!(reply.verdict, Some(Verdict::Continue | Verdict::Deny)) {
                again = Some(
                    reply
                        .reason
                        .unwrap_or_else(|| "a turn_end hook asked for more work".into()),
                );
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        again
    }

    /// `subagent_start`: `Err(reason)` if a hook refuses to let the
    /// subagent start, else the context hooks add to its task.
    pub fn subagent_start(
        &self,
        subagent: &Subagent,
        notify: &mut dyn FnMut(&str),
    ) -> Result<Option<String>, String> {
        let mut context = Vec::new();
        let mut blocked = None;
        let fields = Value::Object(subagent.fields());
        let agent = Some(subagent.agent);
        self.fire(Event::SubagentStart, agent, fields, notify, |_, reply| {
            if reply.verdict == Some(Verdict::Deny) {
                blocked = Some(reply.reason.unwrap_or_else(|| "no reason given".into()));
                return ControlFlow::Break(());
            }
            context.extend(reply.context);
            ControlFlow::Continue(())
        });
        match blocked {
            Some(reason) => Err(reason),
            None => Ok(join(context)),
        }
    }

    /// `subagent_stop`: what hooks have to say about a subagent that ended,
    /// to append to the report its parent gets. Like a finished tool call,
    /// it cannot be undone — nor is the subagent there any more to be sent
    /// back to work — so a "block" is just its reason, reported the same
    /// way.
    pub fn subagent_stop(
        &self,
        subagent: &Subagent,
        end: &SubagentEnd,
        notify: &mut dyn FnMut(&str),
    ) -> Option<String> {
        let mut fields = subagent.fields();
        fields.insert("status".into(), end.status.into());
        fields.insert("steps".into(), end.steps.into());
        fields.insert("report".into(), cap(end.report).into());
        if let Some(dir) = end.worktree {
            fields.insert("worktree".into(), dir.display().to_string().into());
        }
        let mut context = Vec::new();
        let (fields, agent) = (Value::Object(fields), Some(subagent.agent));
        self.fire(Event::SubagentStop, agent, fields, notify, |_, reply| {
            if matches!(reply.verdict, Some(Verdict::Deny | Verdict::Continue)) {
                context.extend(reply.reason);
            }
            context.extend(reply.context);
            ControlFlow::Continue(())
        });
        join(context)
    }

    /// The hooks of `event` alone, for whoever fires it from another thread
    /// than the session's; `None` when none is configured — whether or not
    /// the project's may run, which the copy is told like the original
    /// ([`Hooks::set_trust`]).
    pub fn only(&self, event: Event) -> Option<Hooks> {
        let hooks: Vec<Hook> = (self.hooks.iter())
            .filter(|h| h.event == event)
            .cloned()
            .collect();
        (!hooks.is_empty()).then(|| Hooks {
            hooks,
            problems: Vec::new(),
            ..self.clone()
        })
    }

    /// The hooks that run for `event` — on `subject`, for an event that is
    /// about a tool or an agent.
    fn matching<'a>(
        &'a self,
        event: Event,
        subject: Option<&'a str>,
    ) -> impl Iterator<Item = &'a Hook> {
        let project_runs = self.project_runs();
        self.hooks.iter().filter(move |h| {
            h.event == event
                && (h.source != Source::Project || project_runs)
                && match (&h.matcher, subject) {
                    (Some(re), Some(subject)) => re.is_match(subject),
                    _ => true,
                }
        })
    }

    /// Whether any hook runs for a tool event — checked first so a session
    /// without hooks doesn't parse every call's arguments for nothing.
    fn any(&self, event: Event, tool: &str) -> bool {
        self.matching(event, Some(tool)).next().is_some()
    }

    /// Run the hooks of `event` in order, handing each one's reply to
    /// `each` together with the payload the next hook will get (so a reply
    /// can change it). `each` breaks to end the chain. Hooks that fail are
    /// reported to `notify` and otherwise skipped. `subject` is the tool or
    /// the agent the event is about, for the events about one.
    fn fire(
        &self,
        event: Event,
        subject: Option<&str>,
        fields: Value,
        notify: &mut dyn FnMut(&str),
        mut each: impl FnMut(&mut Map<String, Value>, Reply) -> ControlFlow<()>,
    ) {
        let mut hooks = self.matching(event, subject).peekable();
        if hooks.peek().is_none() {
            return;
        }
        // Asked once per event, and only if a project hook is to run.
        let mut sandbox: Option<crate::sandbox::State> = None;
        let mut payload = Map::new();
        payload.insert("event".into(), event.as_str().into());
        payload.insert("cwd".into(), self.root.display().to_string().into());
        payload.insert("session".into(), self.session.clone());
        if let Value::Object(fields) = fields {
            payload.extend(fields);
        }
        for hook in hooks {
            let mut env = vec![
                ("ATELIER_EVENT", event.as_str().to_string()),
                ("ATELIER_PROJECT", self.root.display().to_string()),
            ];
            if let (Some(variable), Some(subject)) = (event.subject_variable(), subject) {
                env.push((variable, subject.to_string()));
            }
            if let Some(file) = named_file(&self.root, payload.get("arguments")) {
                env.push(("ATELIER_FILE", file));
            }
            let input = Value::Object(payload.clone()).to_string().into_bytes();
            // The user's hooks are the user's commands, on the user's
            // machine. The project's run what is in the project, which a
            // sandboxed `bash` may have rewritten unasked: with the sandbox
            // on they run where `bash` does, or not at all.
            let place = match &hook.source {
                Source::User => &crate::sandbox::State::Off,
                Source::Plugin(path) => {
                    env.push(("ATELIER_PLUGIN_ROOT", path.display().to_string()));
                    &crate::sandbox::State::Off
                }
                Source::Project => sandbox.get_or_insert_with(|| crate::sandbox::state(&self.root)),
            };
            let ran = match place {
                crate::sandbox::State::Off => {
                    run_command(&hook.command, &self.root, &env, input, hook.timeout)
                }
                crate::sandbox::State::Ready(setup) => {
                    run_in_guest(&hook.command, &self.root, setup, &env, &input, hook.timeout)
                }
                crate::sandbox::State::Unavailable(why) => {
                    Err(project::unavailable("the project's hooks", why))
                }
            };
            let outcome = ran.and_then(interpret);
            match outcome {
                Ok(reply) => {
                    if each(&mut payload, reply).is_break() {
                        return;
                    }
                }
                Err(why) => notify(&format!(
                    "hook {} ({}) failed: {why}",
                    event.as_str(),
                    shorten(&hook.command)
                )),
            }
        }
    }
}

impl Hook {
    fn describe(&self) -> String {
        let on = match &self.pattern {
            Some(p) => format!("{} [{p}]", self.event.as_str()),
            None => self.event.as_str().to_string(),
        };
        format!(
            "{on}: {} (timeout {}s)",
            self.command,
            self.timeout.as_secs()
        )
    }
}

/// How a block of hook-supplied context is shown to the model: marked, so
/// it isn't taken for the user's words or the tool's own output.
pub fn context_block(text: &str) -> String {
    format!("<hook-context>\n{text}\n</hook-context>")
}

/// Check configured hooks into runnable ones, noting those left out.
fn compile(list: &[HookConfig], source: Source, hooks: &mut Vec<Hook>, problems: &mut Vec<String>) {
    for cfg in list {
        let skip = |why: String| format!("hooks: ignoring hook `{}`: {why}", shorten(&cfg.command));
        let Some(event) = Event::parse(&cfg.event) else {
            problems.push(skip(format!("unknown event \"{}\"", cfg.event)));
            continue;
        };
        if cfg.command.trim().is_empty() {
            problems.push(format!(
                "hooks: ignoring a {} hook with no command",
                cfg.event
            ));
            continue;
        }
        // `match` only means something where there is a tool or an agent
        // to name; elsewhere it is ignored rather than refused.
        let named = event.has_tool() || event.has_agent();
        let pattern = cfg.matcher.clone().filter(|_| named);
        // Anchored: `edit` must not also catch `multiedit`.
        let matcher = match pattern
            .as_deref()
            .map(|p| Regex::new(&format!("^(?:{p})$")))
        {
            Some(Err(e)) => {
                problems.push(skip(format!("bad `match` regex: {e}")));
                continue;
            }
            Some(Ok(re)) => Some(re),
            None => None,
        };
        hooks.push(Hook {
            event,
            matcher,
            pattern,
            command: cfg.command.clone(),
            timeout: Duration::from_secs(cfg.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS).max(1)),
            source: source.clone(),
        });
    }
}

/// Reuse the same validators when staging a native plugin, before an
/// invalid hook can replace an installed version.
pub(crate) fn validate_plugin(list: &[HookConfig]) -> Result<()> {
    let mut problems = Vec::new();
    compile(list, Source::User, &mut Vec::new(), &mut problems);
    anyhow::ensure!(problems.is_empty(), "{}", problems.join(", "));
    Ok(())
}

/// The `[[hooks]]` of the user's own settings file. Only that table is
/// read: the rest of `atelier.toml` is per-project.
fn read_user_hooks(file: &Path) -> Result<Vec<HookConfig>> {
    #[derive(Deserialize)]
    struct UserFile {
        #[serde(default)]
        hooks: Vec<HookConfig>,
    }
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let parsed: UserFile =
        tomlproc::serde::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
    Ok(parsed.hooks)
}

/// What a hook's exit status and stdout amount to.
#[derive(Debug, Default, PartialEq)]
struct Reply {
    verdict: Option<Verdict>,
    reason: Option<String>,
    context: Option<String>,
    arguments: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Allow,
    /// `deny` and `block` (and exit 2) are the same thing.
    Deny,
    Continue,
}

/// A hook that ran to its end.
struct Finished {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// For a hook that ran in the sandbox and failed: what of that looks
    /// like the sandbox's doing ([`crate::sandbox::diagnose`]).
    sandbox: Option<String>,
}

/// Read a finished hook as a reply (see the module docs for the contract);
/// `Err` is a failure to report, not a decision.
fn interpret(done: Finished) -> Result<Reply, String> {
    let nonempty = |s: &str| Some(cap(s.trim())).filter(|s| !s.is_empty());
    match done.code {
        Some(0) => {
            let out = done.stdout.trim();
            if !out.starts_with('{') {
                return Ok(Reply {
                    context: nonempty(out),
                    ..Reply::default()
                });
            }
            // Output that set out to be a decision and isn't one is an
            // error to show, not text to hand the model.
            let v: Value = serde_json::from_str(out)
                .map_err(|e| format!("its stdout looks like JSON but does not parse: {e}"))?;
            let verdict = match v.get("decision").and_then(Value::as_str) {
                None => None,
                Some("allow") => Some(Verdict::Allow),
                Some("deny" | "block") => Some(Verdict::Deny),
                Some("continue") => Some(Verdict::Continue),
                Some(other) => return Err(format!("unknown decision \"{other}\"")),
            };
            let text = |key: &str| v.get(key).and_then(Value::as_str).and_then(nonempty);
            Ok(Reply {
                verdict,
                reason: text("reason"),
                context: text("context"),
                arguments: v.get("arguments").cloned(),
            })
        }
        Some(2) => Ok(Reply {
            verdict: Some(Verdict::Deny),
            reason: nonempty(&done.stderr),
            ..Reply::default()
        }),
        code => {
            let status = code.map_or("killed by a signal".to_string(), |c| format!("exit {c}"));
            let mut why = match done.stderr.trim().lines().next() {
                Some(line) => format!("{status}: {}", shorten(line)),
                None => status,
            };
            if let Some(blame) = done.sandbox {
                why.push_str(&format!(" [sandbox: {blame}]"));
            }
            Err(why)
        }
    }
}

/// Run `command` through `sh -c` in `cwd`, feeding it `input`, and collect
/// its output — or kill it, with everything it started, once `timeout` has
/// passed.
fn run_command(
    command: &str,
    cwd: &Path,
    env: &[(&str, String)],
    input: Vec<u8>,
    timeout: Duration,
) -> Result<Finished, String> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())));
    let (code, stdout, stderr) = run_process(cmd, input, timeout)?;
    Ok(Finished {
        code,
        stdout,
        stderr,
        sandbox: None,
    })
}

/// Bounded capture for hooks and for non-interactive Git operations. The
/// caller supplies the executable and arguments, without an implicit shell.
pub(crate) fn run_process(
    mut cmd: Command,
    input: Vec<u8>,
    timeout: Duration,
) -> Result<(Option<i32>, String, String), String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group, so a timeout reaches whatever it spawned.
    #[cfg(unixlike)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| format!("could not start: {e}"))?;

    // Fed from a thread: a hook that never reads its stdin must not block
    // us on a full pipe (a `write` call's content can be large).
    if let Some(mut pipe) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let (done_tx, done_rx) = mpsc::channel();
    let stdout = capture(child.stdout.take(), done_tx.clone());
    let stderr = capture(child.stderr.take(), done_tx);

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= timeout => {
                kill_group(&mut child);
                return Err(format!(
                    "timed out after {}s and was killed",
                    timeout.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(POLL),
            Err(e) => return Err(format!("waiting for it failed: {e}")),
        }
    };
    // Normally both pipes are at EOF by now; see PIPE_GRACE for when not.
    let deadline = Instant::now() + PIPE_GRACE;
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }
    let text = |buf: &Mutex<Vec<u8>>| {
        String::from_utf8_lossy(&buf.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    };
    Ok((status.code(), text(&stdout), text(&stderr)))
}

/// [`run_command`] in the sandbox's guest, for a project hook while the
/// sandbox is on: the same command, environment and input, in the project
/// as the guest sees it — its userland, not the host's; no network beyond
/// `[sandbox] network`. A hook that fails there for want of the host says
/// so; it is never run on the host instead.
fn run_in_guest(
    command: &str,
    cwd: &Path,
    setup: &crate::sandbox::Setup,
    env: &[(&str, String)],
    input: &[u8],
    timeout: Duration,
) -> Result<Finished, String> {
    use crate::sandbox::Outcome;
    let out = project::run_with_input(command, env, input, cwd, setup, timeout)
        .map_err(|e| format!("could not start in the sandbox: {e:#}"))?;
    let blame = crate::sandbox::diagnose(&out);
    let text = |bytes: &[u8]| {
        String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_CAPTURE_BYTES)]).into_owned()
    };
    match &out.outcome {
        Outcome::Exited(code) => Ok(Finished {
            code: Some(*code),
            stdout: text(&out.stdout),
            stderr: text(&out.stderr),
            sandbox: blame,
        }),
        Outcome::TimedOut => Err(format!(
            "timed out after {}s in the sandbox and was killed{}",
            timeout.as_secs(),
            blame.map_or_else(String::new, |b| format!(" [sandbox: {b}]"))
        )),
        Outcome::Failed(why) => Err(format!("not run: the sandbox failed ({why})")),
    }
}

/// Collect a pipe into a shared buffer on its own thread (so a chatty hook
/// can't fill it and stall), signalling `done` at EOF.
fn capture<R: Read + Send + 'static>(
    mut pipe: Option<R>,
    done: mpsc::Sender<()>,
) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&buf);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Some(pipe) = pipe.as_mut()
            && let Ok(n) = pipe.read(&mut chunk)
            && n > 0
        {
            let mut sink = sink.lock().unwrap_or_else(|e| e.into_inner());
            // Past the cap the pipe is still drained, just not kept.
            let room = MAX_CAPTURE_BYTES.saturating_sub(sink.len());
            sink.extend_from_slice(&chunk[..n.min(room)]);
        }
        let _ = done.send(());
    });
    buf
}

/// Kill a hook and its process group (the same way `bash` stops its jobs:
/// through `kill`, there being no libc here to call).
fn kill_group(child: &mut Child) {
    #[cfg(unixlike)]
    {
        let group = format!("-{}", child.id());
        let _ = Command::new("kill")
            .args(["-KILL", "--", &group])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// A call's arguments as hooks see them: the parsed JSON, or — when the
/// model sent something that doesn't parse — the raw text as a string.
fn parse_arguments(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return Value::Null;
    }
    serde_json::from_str(arguments).unwrap_or_else(|_| Value::from(arguments))
}

/// The file a tool call names (`ATELIER_FILE`), absolute. The file tools
/// call it `path`; the aliases are the ones they accept.
fn named_file(root: &Path, arguments: Option<&Value>) -> Option<String> {
    let arguments = arguments?;
    let path = ["path", "file_path", "notebook_path"]
        .iter()
        .find_map(|k| arguments.get(*k).and_then(Value::as_str))
        .filter(|p| !p.is_empty())?;
    // `.` and `..` are resolved (as text: the file needn't exist yet), so a
    // hook guarding `migrations/*` isn't dodged by `src/../migrations/x`.
    let mut file = PathBuf::new();
    for part in root.join(path).components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                file.pop();
            }
            other => file.push(other),
        }
    }
    Some(file.display().to_string())
}

fn join(parts: Vec<String>) -> Option<String> {
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// `text` cut to [`MAX_TEXT_BYTES`], saying so.
fn cap(text: &str) -> String {
    if text.len() <= MAX_TEXT_BYTES {
        return text.to_string();
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated]", &text[..end])
}

/// One line of at most 60 characters, for notices.
fn shorten(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    if line.chars().count() <= 60 {
        return line.to_string();
    }
    let head: String = line.chars().take(59).collect();
    format!("{head}…")
}

#[cfg(all(test, unixlike))]
mod tests {
    use super::*;

    /// A fresh temp directory to serve as a project root.
    fn project(name: &str) -> PathBuf {
        let dir = crate::testdir::root().join(format!("atl-hooks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn hook(event: &str, matcher: Option<&str>, command: &str) -> HookConfig {
        HookConfig {
            event: event.into(),
            matcher: matcher.map(str::to_string),
            command: command.into(),
            timeout_secs: None,
        }
    }

    /// Project hooks in a trusted project.
    fn trusted(root: &Path, hooks: &[HookConfig]) -> Hooks {
        Hooks::load(root, hooks, None, State::Trusted)
    }

    /// Collects notices.
    #[derive(Default)]
    struct Notes(Vec<String>);
    impl Notes {
        fn sink(&mut self) -> impl FnMut(&str) + '_ {
            |m| self.0.push(m.to_string())
        }
    }

    #[test]
    fn event_names_round_trip() {
        for (event, name) in Event::ALL {
            assert_eq!(Event::parse(name), Some(event));
            assert_eq!(event.as_str(), name);
        }
        assert_eq!(Event::parse("stop"), None);
    }

    #[test]
    fn pre_tool_denies_by_exit_2_or_by_json() {
        let root = project("deny");
        let mut notes = Notes::default();
        let hooks = trusted(
            &root,
            &[hook(
                "pre_tool",
                Some("bash"),
                "echo 'not on fridays' >&2; exit 2",
            )],
        );
        let pre = hooks.pre_tool("bash", r#"{"command":"ls"}"#, &mut notes.sink());
        assert_eq!(
            pre.deny.as_deref(),
            Some("error: blocked by a pre_tool hook: not on fridays")
        );
        // The matcher is anchored to the whole name.
        let other = hooks.pre_tool("bash_output", "{}", &mut notes.sink());
        assert!(other.deny.is_none());

        let json = r#"echo '{"decision":"deny","reason":"protected"}'"#;
        let hooks = trusted(&root, &[hook("pre_tool", None, json)]);
        let pre = hooks.pre_tool("write", "{}", &mut notes.sink());
        assert_eq!(
            pre.deny.as_deref(),
            Some("error: blocked by a pre_tool hook: protected")
        );
        assert!(notes.0.is_empty(), "{:?}", notes.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pre_tool_rewrites_arguments_and_chains_them() {
        let root = project("rewrite");
        let mut notes = Notes::default();
        let hooks = trusted(
            &root,
            &[
                hook(
                    "pre_tool",
                    None,
                    r#"echo '{"arguments":{"command":"ls -la"},"decision":"allow"}'"#,
                ),
                // Sees what the first one rewrote.
                hook("pre_tool", None, "cat > seen.json"),
                // Not an object: not a rewrite.
                hook("pre_tool", None, r#"echo '{"arguments":"rm -rf /"}'"#),
            ],
        );
        let pre = hooks.pre_tool("bash", r#"{"command":"ls"}"#, &mut notes.sink());
        assert!(pre.deny.is_none());
        assert!(pre.allow);
        assert_eq!(pre.arguments, r#"{"command":"ls -la"}"#);
        let seen: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("seen.json")).unwrap())
                .unwrap();
        assert_eq!(seen["arguments"]["command"], "ls -la");
        assert_eq!(seen["event"], "pre_tool");
        assert_eq!(seen["tool"], "bash");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stdin_and_environment_describe_the_event() {
        let root = project("env");
        let mut notes = Notes::default();
        let mut hooks = trusted(
            &root,
            &[hook(
                "post_tool",
                Some("edit|write"),
                "cat > in.json; echo \"$ATELIER_EVENT $ATELIER_TOOL $ATELIER_FILE $ATELIER_PROJECT\" > env.txt",
            )],
        );
        hooks.set_session("openai", "mock");
        // The path reaches the hook absolute and without `..`.
        let args = r#"{"path":"lib/../src/./a.rs","content":"x"}"#;
        let note = hooks.post_tool("write", args, true, "wrote 1 byte", &mut notes.sink());
        assert_eq!(note, None);
        let input: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("in.json")).unwrap()).unwrap();
        assert_eq!(input["event"], "post_tool");
        assert_eq!(input["cwd"], root.display().to_string());
        assert_eq!(input["session"]["model"], "mock");
        assert_eq!(input["tool"], "write");
        assert_eq!(input["arguments"]["path"], "lib/../src/./a.rs");
        assert_eq!(input["ok"], true);
        assert_eq!(input["output"], "wrote 1 byte");
        let env = std::fs::read_to_string(root.join("env.txt")).unwrap();
        let root_s = root.display().to_string();
        assert_eq!(
            env.trim(),
            format!("post_tool write {root_s}/src/a.rs {root_s}")
        );
        assert!(notes.0.is_empty(), "{:?}", notes.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn context_comes_as_json_or_as_plain_text() {
        let root = project("context");
        let mut notes = Notes::default();
        let hooks = trusted(
            &root,
            &[
                hook("post_tool", None, r#"echo '{"context":"2 lint warnings"}'"#),
                hook("post_tool", None, "echo formatted"),
                // Can't block what already ran: the reason is reported.
                hook("post_tool", None, "echo 'tests fail' >&2; exit 2"),
                hook("session_start", None, "echo 'branch: main'"),
                hook(
                    "user_prompt",
                    None,
                    r#"echo '{"context":"today is friday"}'"#,
                ),
            ],
        );
        assert_eq!(
            hooks.post_tool("edit", "{}", true, "", &mut notes.sink()),
            Some("2 lint warnings\n\nformatted\n\ntests fail".to_string())
        );
        assert_eq!(
            hooks.session_start(&mut notes.sink()),
            Some("branch: main".to_string())
        );
        assert_eq!(
            hooks.user_prompt("hi", &mut notes.sink()),
            Ok(Some("today is friday".to_string()))
        );
        // Plain text where no context is taken is ignored.
        let hooks = trusted(&root, &[hook("pre_tool", None, "echo hello")]);
        let pre = hooks.pre_tool("bash", "{}", &mut notes.sink());
        assert!(pre.deny.is_none() && !pre.allow && pre.arguments == "{}");
        assert!(notes.0.is_empty(), "{:?}", notes.0);
        assert_eq!(context_block("x"), "<hook-context>\nx\n</hook-context>");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn user_prompt_can_be_blocked() {
        let root = project("prompt");
        let mut notes = Notes::default();
        let hooks = trusted(
            &root,
            &[hook(
                "user_prompt",
                None,
                "grep -q sekret && { echo 'contains a secret' >&2; exit 2; }; exit 0",
            )],
        );
        assert_eq!(
            hooks.user_prompt("the sekret is 42", &mut notes.sink()),
            Err("contains a secret".to_string())
        );
        assert_eq!(hooks.user_prompt("hello", &mut notes.sink()), Ok(None));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failures_are_notices_and_never_decisions() {
        let root = project("fail");
        let mut notes = Notes::default();
        let hooks = trusted(
            &root,
            &[
                hook("pre_tool", None, "echo 'boom' >&2; exit 1"),
                // Meant as a decision, malformed: reported, not obeyed.
                hook("pre_tool", None, r#"echo '{"decision":"deny"'"#),
                hook("pre_tool", None, r#"echo '{"decision":"maybe"}'"#),
            ],
        );
        let pre = hooks.pre_tool("bash", "{}", &mut notes.sink());
        assert!(pre.deny.is_none() && !pre.allow);
        assert_eq!(notes.0.len(), 3, "{:?}", notes.0);
        assert!(notes.0[0].contains("hook pre_tool") && notes.0[0].contains("exit 1: boom"));
        assert!(notes.0[1].contains("does not parse"), "{}", notes.0[1]);
        assert!(notes.0[2].contains("unknown decision"), "{}", notes.0[2]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_timeout_kills_the_hook_and_what_it_started() {
        let root = project("timeout");
        let mut notes = Notes::default();
        let mut slow = hook("pre_tool", None, "sleep 30 & echo $! > child.pid; wait");
        slow.timeout_secs = Some(1);
        let hooks = trusted(&root, &[slow]);
        let started = Instant::now();
        let pre = hooks.pre_tool("bash", "{}", &mut notes.sink());
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(pre.deny.is_none());
        assert_eq!(notes.0.len(), 1);
        assert!(notes.0[0].contains("timed out after 1s"), "{}", notes.0[0]);
        // The `sleep` it left in the background went with it.
        let pid = std::fs::read_to_string(root.join("child.pid")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let alive = || {
            Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        while alive() {
            assert!(Instant::now() < deadline, "the hook's child survived");
            std::thread::sleep(POLL);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_background_process_holding_the_pipes_does_not_stall() {
        let root = project("background");
        let mut notes = Notes::default();
        let hooks = trusted(&root, &[hook("turn_end", None, "sleep 5 & echo ok")]);
        let started = Instant::now();
        assert_eq!(hooks.turn_end("done", 0, &mut notes.sink()), None);
        assert!(started.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn permission_request_answers_or_stays_out_of_it() {
        let root = project("permission");
        let mut notes = Notes::default();
        let args = json!({"command": "cargo test"});
        let allow = trusted(
            &root,
            &[hook(
                "permission_request",
                Some("bash"),
                r#"echo '{"decision":"allow"}'"#,
            )],
        );
        assert_eq!(
            allow.permission_request("bash", &args, &mut notes.sink()),
            Some(true)
        );
        assert_eq!(
            allow.permission_request("web_fetch", &args, &mut notes.sink()),
            None
        );
        assert!(notes.0.is_empty());
        let deny = trusted(
            &root,
            &[hook("permission_request", None, "echo nope >&2; exit 2")],
        );
        assert_eq!(
            deny.permission_request("bash", &args, &mut notes.sink()),
            Some(false)
        );
        assert_eq!(notes.0, ["a permission_request hook denied bash: nope"]);
        let silent = trusted(&root, &[hook("permission_request", None, "true")]);
        assert_eq!(
            silent.permission_request("bash", &args, &mut notes.sink()),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn turn_end_can_ask_for_more_work() {
        let root = project("turnend");
        let mut notes = Notes::default();
        let hooks = trusted(
            &root,
            &[hook(
                "turn_end",
                None,
                r#"cat > in.json; echo '{"decision":"continue","reason":"tests are failing"}'"#,
            )],
        );
        assert_eq!(
            hooks.turn_end("all done", 2, &mut notes.sink()),
            Some("tests are failing".to_string())
        );
        let input: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("in.json")).unwrap()).unwrap();
        assert_eq!(input["answer"], "all done");
        assert_eq!(input["continues"], 2);
        let quiet = trusted(&root, &[hook("turn_end", None, "true")]);
        assert_eq!(quiet.turn_end("all done", 0, &mut notes.sink()), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bad_entries_are_left_out_and_reported() {
        let root = project("bad");
        let hooks = trusted(
            &root,
            &[
                hook("on_save", None, "true"),
                hook("pre_tool", Some("("), "true"),
                hook("pre_tool", None, "  "),
                hook("subagent_start", Some("("), "true"),
                hook("subagent_start", Some("explore"), "true"),
            ],
        );
        assert_eq!(hooks.problems.len(), 4, "{:?}", hooks.problems);
        assert!(hooks.problems[0].contains("unknown event \"on_save\""));
        assert!(hooks.problems[1].contains("bad `match` regex"));
        // A subagent's events take a `match` too, checked the same way.
        assert!(hooks.problems[3].contains("bad `match` regex"));
        // The one that is left is listed like any other.
        let list = hooks.list();
        assert_eq!(
            list[0],
            "[project, trusted] subagent_start [explore]: true (timeout 60s)"
        );
        assert_eq!(hooks.problems().len(), 4);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A subagent for the tests: `explore`, asked to "map the parser".
    fn subagent<'a>(agent: &'a str, id: Option<&'a str>) -> Subagent<'a> {
        Subagent {
            agent,
            description: "map the parser",
            prompt: "Find where the parser is and how it is called.",
            background: id.is_some(),
            id,
            worktree: false,
            process: false,
        }
    }

    fn read_json(file: PathBuf) -> Value {
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    }

    #[test]
    fn subagent_start_describes_the_task_and_may_refuse_it_or_add_to_it() {
        let root = project("subagent-start");
        let mut notes = Notes::default();
        let hooks = trusted(
            &root,
            &[
                hook(
                    "subagent_start",
                    None,
                    "cat > start.json; echo \"$ATELIER_EVENT $ATELIER_AGENT [$ATELIER_TOOL]\" > env.txt",
                ),
                // `match` is tried on the agent's name, whole.
                hook(
                    "subagent_start",
                    Some("general"),
                    "echo no general >&2; exit 2",
                ),
                hook(
                    "subagent_start",
                    Some("expl.*"),
                    "echo 'The parser moved to src/syntax.'",
                ),
                hook(
                    "subagent_start",
                    Some("explore"),
                    r#"echo '{"context":"Cite file:line."}'"#,
                ),
                // An approval means nothing here: the call was approved.
                hook(
                    "subagent_start",
                    Some("explore"),
                    r#"echo '{"decision":"allow"}'"#,
                ),
            ],
        );
        let added = hooks.subagent_start(&subagent("explore", None), &mut notes.sink());
        assert_eq!(
            added,
            Ok(Some(
                "The parser moved to src/syntax.\n\nCite file:line.".to_string()
            ))
        );
        let input = read_json(root.join("start.json"));
        assert_eq!(input["event"], "subagent_start");
        assert_eq!(input["cwd"], root.display().to_string());
        assert_eq!(input["agent"], "explore");
        assert_eq!(input["description"], "map the parser");
        assert_eq!(
            input["prompt"],
            "Find where the parser is and how it is called."
        );
        assert_eq!(input["background"], false);
        assert_eq!(input["isolation"], "none");
        assert_eq!(input["process"], false);
        // Only a background agent has an id.
        assert!(input.get("id").is_none(), "{input}");
        let env = std::fs::read_to_string(root.join("env.txt")).unwrap();
        assert_eq!(env.trim(), "subagent_start explore []");

        // Exit 2 (or `deny`) keeps the subagent from starting.
        let refused = hooks.subagent_start(&subagent("general", None), &mut notes.sink());
        assert_eq!(refused, Err("no general".to_string()));
        // In the background, isolated, as a process: all said.
        let task = Subagent {
            worktree: true,
            process: true,
            ..subagent("explore", Some("agent-3"))
        };
        hooks.subagent_start(&task, &mut notes.sink()).unwrap();
        let input = read_json(root.join("start.json"));
        assert_eq!(input["background"], true);
        assert_eq!(input["id"], "agent-3");
        assert_eq!(input["isolation"], "worktree");
        assert_eq!(input["process"], true);
        assert!(notes.0.is_empty(), "{:?}", notes.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn subagent_stop_describes_the_outcome_and_adds_to_the_report() {
        let root = project("subagent-stop");
        let mut notes = Notes::default();
        let hooks = trusted(
            &root,
            &[
                hook(
                    "subagent_stop",
                    None,
                    "cat > stop.json; echo \"$ATELIER_AGENT\" > env.txt",
                ),
                hook(
                    "subagent_stop",
                    Some("explore"),
                    "echo 'Checked: the cited lines exist.'",
                ),
                // It ended: a block cannot undo that, nor send it back to
                // work. Its reason is reported like context.
                hook(
                    "subagent_stop",
                    None,
                    "echo 'the report cites no file' >&2; exit 2",
                ),
                hook(
                    "subagent_stop",
                    None,
                    r#"echo '{"decision":"continue","reason":"go on"}'"#,
                ),
                hook("subagent_stop", Some("general"), "echo never"),
                hook("subagent_start", None, "echo not-this-event"),
            ],
        );
        let end = SubagentEnd {
            status: "wrapped-up",
            steps: 7,
            report: "The parser is in src/syntax.rs.",
            worktree: Some(Path::new("/state/worktrees/agent-2")),
        };
        let task = subagent("explore", Some("agent-2"));
        let said = hooks.subagent_stop(&task, &end, &mut notes.sink());
        assert_eq!(
            said.as_deref(),
            Some("Checked: the cited lines exist.\n\nthe report cites no file\n\ngo on")
        );
        let input = read_json(root.join("stop.json"));
        assert_eq!(input["event"], "subagent_stop");
        assert_eq!(input["agent"], "explore");
        assert_eq!(input["description"], "map the parser");
        assert_eq!(input["background"], true);
        assert_eq!(input["id"], "agent-2");
        assert_eq!(input["status"], "wrapped-up");
        assert_eq!(input["steps"], 7);
        assert_eq!(input["report"], "The parser is in src/syntax.rs.");
        assert_eq!(input["worktree"], "/state/worktrees/agent-2");
        let env = std::fs::read_to_string(root.join("env.txt")).unwrap();
        assert_eq!(env.trim(), "explore");

        // A long report is cut like a tool's output; no worktree, no field.
        let long = "r".repeat(MAX_TEXT_BYTES + 100);
        let end = SubagentEnd {
            status: "done",
            steps: 1,
            report: &long,
            worktree: None,
        };
        hooks.subagent_stop(&task, &end, &mut notes.sink());
        let input = read_json(root.join("stop.json"));
        assert!(input["report"].as_str().unwrap().ends_with("\n[truncated]"));
        assert!(input.get("worktree").is_none());
        assert!(notes.0.is_empty(), "{:?}", notes.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The copy a subagent's thread fires `subagent_stop` from holds that
    /// event's hooks and nothing else, and runs the project's only while
    /// it is told the project is trusted.
    #[test]
    fn the_hooks_of_one_event_can_be_handed_to_another_thread() {
        let root = project("only");
        let mut hooks = trusted(
            &root,
            &[
                hook("subagent_stop", None, "echo stopped"),
                hook("pre_tool", None, "exit 2"),
            ],
        );
        hooks.set_session("openai", "mock");
        assert!(hooks.only(Event::SubagentStart).is_none());
        let mut copy = hooks.only(Event::SubagentStop).expect("one hook");
        assert_eq!(copy.counts(), (0, 1));
        assert_eq!(copy.session, hooks.session);
        let end = SubagentEnd {
            status: "done",
            steps: 1,
            report: "r",
            worktree: None,
        };
        let task = subagent("explore", None);
        let fired = std::thread::scope(|scope| {
            let on_its_own = scope.spawn(|| copy.subagent_stop(&task, &end, &mut |_| {}));
            on_its_own.join().unwrap()
        });
        assert_eq!(fired.as_deref(), Some("stopped"));
        // Not `pre_tool`'s: it was left behind.
        assert!(copy.pre_tool("bash", "{}", &mut |_| {}).deny.is_none());
        copy.set_trust(State::Untrusted);
        assert_eq!(copy.subagent_stop(&task, &end, &mut |_| {}), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project_hooks_run_only_in_a_trusted_project() {
        let root = project("trust");
        let mut notes = Notes::default();
        let set = [hook("pre_tool", None, "exit 2")];
        let denies = |hooks: &Hooks, notes: &mut Notes| {
            hooks
                .pre_tool("bash", "{}", &mut notes.sink())
                .deny
                .is_some()
        };

        for state in [State::Untrusted, State::Changed] {
            let hooks = Hooks::load(&root, &set, None, state);
            assert!(!denies(&hooks, &mut notes), "{state:?}");
            let list = hooks.list();
            assert!(list[0].contains("NOT trusted"), "{list:?}");
            assert!(list.last().unwrap().contains("/trust"), "{list:?}");
        }
        for state in [State::Trusted, State::Env, State::NotNeeded] {
            let hooks = Hooks::load(&root, &set, None, state);
            assert!(denies(&hooks, &mut notes), "{state:?}");
            assert!(!hooks.list().iter().any(|l| l.contains("/trust")));
        }

        // `/trust` and `/trust revoke` reach a loaded set.
        let mut hooks = Hooks::load(&root, &set, None, State::Untrusted);
        hooks.set_trust(State::Trusted);
        assert!(denies(&hooks, &mut notes));
        hooks.set_trust(State::Untrusted);
        assert!(!denies(&hooks, &mut notes));
        assert!(notes.0.is_empty(), "{:?}", notes.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn user_hooks_are_loaded_from_their_file_and_always_run() {
        let root = project("user");
        let config = project("user-config");
        let file = config.join("atelier.toml");
        std::fs::write(
            &file,
            "[defaults]\nmodel = \"x\"\n\n[[hooks]]\nevent = \"pre_tool\"\nmatch = \"bash\"\n\
             command = \"echo from-user >&2; exit 2\"\ntimeout_secs = 5\n",
        )
        .unwrap();
        let mut notes = Notes::default();
        // An unapproved project hook next to it: only the user's runs.
        let set = [hook("pre_tool", None, "echo from-project >&2; exit 2")];
        let hooks = Hooks::load(&root, &set, Some(&file), State::Untrusted);
        let pre = hooks.pre_tool("bash", "{}", &mut notes.sink());
        assert!(pre.deny.unwrap().ends_with("from-user"));
        assert!(
            hooks
                .pre_tool("write", "{}", &mut notes.sink())
                .deny
                .is_none()
        );
        let list = hooks.list();
        assert!(list[0].starts_with("[user] pre_tool [bash]:"), "{list:?}");
        assert!(list[0].ends_with("(timeout 5s)"), "{list:?}");
        assert!(
            list[1].starts_with("[project, NOT trusted] pre_tool:"),
            "{list:?}"
        );

        // A file that doesn't parse is a reported problem, not a crash.
        std::fs::write(&file, "[[hooks]\n").unwrap();
        let broken = Hooks::load(&root, &[], Some(&file), State::NotNeeded);
        assert_eq!(broken.problems.len(), 1);
        assert!(
            broken.problems[0].contains("parsing"),
            "{:?}",
            broken.problems
        );
        for dir in [root, config] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Commands like `/mcp add` rewrite `atelier.toml` from the parsed
    /// settings; that must not drop the hooks. (That it does not un-trust
    /// them either is `trust`'s test.)
    #[test]
    fn rewriting_the_settings_file_keeps_the_hooks() {
        use crate::settings::Settings;
        let text = "[[hooks]]\nevent = \"post_tool\"\nmatch = \"edit|write\"\n\
                    command = \"rustfmt \\\"$ATELIER_FILE\\\"\"\ntimeout_secs = 30\n\n\
                    [[hooks]]\nevent = \"turn_end\"\ncommand = 'notify-send \"done\"'\n";
        let first: Settings = tomlproc::serde::from_str(text).unwrap();
        assert_eq!(first.hooks.len(), 2);
        assert_eq!(first.hooks[0].matcher.as_deref(), Some("edit|write"));
        assert_eq!(first.hooks[0].command, "rustfmt \"$ATELIER_FILE\"");
        assert_eq!(first.hooks[1].timeout_secs, None);
        let written = tomlproc::serde::to_string_pretty(&first).unwrap();
        let second: Settings = tomlproc::serde::from_str(&written).unwrap();
        assert_eq!(second.hooks.len(), 2, "{written}");
        assert_eq!(second.hooks[0].command, first.hooks[0].command);
        assert_eq!(second.hooks[1].command, first.hooks[1].command);
        // And a file without hooks doesn't grow an empty table.
        let none = tomlproc::serde::to_string_pretty(&Settings::default()).unwrap();
        assert!(!none.contains("hooks"), "{none}");
    }

    #[test]
    fn long_text_is_capped() {
        let long = "é".repeat(MAX_TEXT_BYTES);
        let cut = cap(&long);
        assert!(cut.len() <= MAX_TEXT_BYTES + "\n[truncated]".len());
        assert!(cut.ends_with("[truncated]"));
        assert_eq!(cap("short"), "short");
        assert_eq!(shorten(&"x".repeat(100)).chars().count(), 60);
    }

    /// The user's file with one `pre_tool` hook that leaves a mark.
    fn user_file(config: &Path) -> PathBuf {
        let file = config.join("atelier.toml");
        std::fs::write(
            &file,
            "[[hooks]]\nevent = \"pre_tool\"\ncommand = \"echo user > user.txt\"\n",
        )
        .unwrap();
        file
    }

    /// With the sandbox on and unable to run, the project's hooks are not
    /// run on the host instead — and the user's, which never were the
    /// sandbox's, still run.
    #[test]
    fn a_sandbox_that_cannot_run_keeps_project_hooks_off_the_host() {
        use crate::sandbox;
        let root = project("sbx-off-host");
        let config = project("sbx-off-host-config");
        let set = [hook("pre_tool", None, "echo project > project.txt; exit 2")];
        let hooks = Hooks::load(&root, &set, Some(&user_file(&config)), State::Trusted);

        // Unavailable: no root filesystem, a build without the feature.
        {
            let _reset = sandbox::testing::set(sandbox::State::Unavailable("no root".into()));
            let mut notes = Notes::default();
            let pre = hooks.pre_tool("bash", "{}", &mut notes.sink());
            assert!(
                pre.deny.is_none(),
                "a hook that did not run decides nothing"
            );
            assert_eq!(notes.0.len(), 1, "{:?}", notes.0);
            assert!(
                notes.0[0].contains("the project's hooks run in it")
                    && notes.0[0].contains("unavailable here (no root)")
                    && notes.0[0].contains("Nothing was run on the host"),
                "{:?}",
                notes.0
            );
            assert!(hooks.list().iter().any(|l| l.contains("unavailable")));
        }
        assert!(root.join("user.txt").exists());
        assert!(!root.join("project.txt").exists());
        std::fs::remove_file(root.join("user.txt")).unwrap();

        // Ready, but the guest cannot be started.
        {
            let _reset = sandbox::testing::set(sandbox::State::Ready(sandbox::Setup {
                rootfs: PathBuf::from("/nonexistent/rootfs"),
                image: false,
                memory_mb: 64,
                interp: false,
                network: Vec::new(),
                helper: Some(PathBuf::from("/nonexistent/atelier")),
                notes: Vec::new(),
            }));
            let mut notes = Notes::default();
            let pre = hooks.pre_tool("bash", "{}", &mut notes.sink());
            assert!(pre.deny.is_none());
            assert_eq!(notes.0.len(), 1, "{:?}", notes.0);
            assert!(notes.0[0].contains("sandbox"), "{:?}", notes.0);
            assert!(hooks.list().iter().any(|l| l.contains("run in it")));
        }
        assert!(root.join("user.txt").exists());
        assert!(!root.join("project.txt").exists());

        // Off: on the host, as ever, and `/hooks` has nothing to add.
        let pre = hooks.pre_tool("bash", "{}", &mut |_| {});
        assert!(pre.deny.is_some());
        assert!(root.join("project.txt").exists());
        assert!(!hooks.list().iter().any(|l| l.contains("sandbox")));
        for dir in [root, config] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Through a real guest (see `sandbox::testing::live_setup`): a project
    /// hook is told about the event and answers as on the host — from the
    /// guest; the user's hook beside it runs on the host.
    #[test]
    fn project_hooks_run_in_the_guest_and_the_users_on_the_host() {
        use crate::sandbox;
        let Some(setup) = sandbox::testing::live_setup() else {
            return;
        };
        let root = std::fs::canonicalize(project("sbx-live")).unwrap();
        let config = project("sbx-live-config");
        let file = config.join("atelier.toml");
        std::fs::write(
            &file,
            "[[hooks]]\nevent = \"post_tool\"\ncommand = \"uname -n > user-where.txt\"\n",
        )
        .unwrap();
        let set = [
            hook(
                "post_tool",
                Some("write"),
                "uname -n > where.txt; cat > in.json; \
                 echo \"$ATELIER_EVENT $ATELIER_TOOL $ATELIER_FILE $ATELIER_PROJECT\" > env.txt; \
                 ls /home | wc -l > home.txt",
            ),
            hook(
                "pre_tool",
                Some("write"),
                r#"echo '{"arguments": {"path": "b.rs", "content": "it'"'"'s"}}'"#,
            ),
            hook("pre_tool", Some("edit"), "echo frozen >&2; exit 2"),
            hook("pre_tool", Some("bash"), "no-such-formatter --check"),
            HookConfig {
                timeout_secs: Some(1),
                ..hook("pre_tool", Some("read"), "sleep 30")
            },
        ];
        let _reset = sandbox::testing::set(sandbox::State::Ready(setup));
        let hooks = Hooks::load(&root, &set, Some(&file), State::Trusted);
        let mut notes = Notes::default();

        // What the event was reaches the guest: stdin and environment.
        let args = r#"{"path":"src/a.rs","content":"it's"}"#;
        hooks.post_tool("write", args, true, "wrote", &mut notes.sink());
        assert!(notes.0.is_empty(), "{:?}", notes.0);
        let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
        assert_eq!(read("where.txt"), "nixvm\n");
        assert_ne!(read("user-where.txt"), "nixvm\n");
        // The guest's /home is empty, whatever the host's holds.
        assert_eq!(read("home.txt").trim(), "0");
        let input: Value = serde_json::from_str(&read("in.json")).unwrap();
        assert_eq!(input["event"], "post_tool");
        assert_eq!(input["arguments"]["content"], "it's");
        let root_s = root.display().to_string();
        assert_eq!(
            read("env.txt").trim(),
            format!("post_tool write {root_s}/src/a.rs {root_s}")
        );

        // Its answers are read as a host hook's: a rewrite, a block.
        let pre = hooks.pre_tool("write", args, &mut notes.sink());
        assert!(pre.deny.is_none());
        let rewritten: Value = serde_json::from_str(&pre.arguments).unwrap();
        assert_eq!(rewritten, json!({"path": "b.rs", "content": "it's"}));
        let pre = hooks.pre_tool("edit", "{}", &mut notes.sink());
        assert!(pre.deny.unwrap().ends_with("frozen"));
        assert!(notes.0.is_empty(), "{:?}", notes.0);

        // A program the image has not: a failure that names the sandbox,
        // and no decision.
        let pre = hooks.pre_tool("bash", "{}", &mut notes.sink());
        assert!(pre.deny.is_none());
        assert_eq!(notes.0.len(), 1, "{:?}", notes.0);
        assert!(
            notes.0[0].contains("exit 127")
                && notes.0[0]
                    .contains("[sandbox: a program it needs is not in the sandbox's image"),
            "{:?}",
            notes.0
        );

        // Its timeout holds in the guest too.
        let started = Instant::now();
        let pre = hooks.pre_tool("read", "{}", &mut notes.sink());
        assert!(pre.deny.is_none());
        assert!(notes.0[1].contains("timed out after 1s"), "{:?}", notes.0);
        assert!(started.elapsed() < Duration::from_secs(20));
        for dir in [root, config] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
