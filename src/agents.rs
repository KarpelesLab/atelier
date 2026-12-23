//! Agent definitions: what a subagent is, before it runs.
//!
//! The `task` tool (see [`crate::tools::task`]) runs a *named agent* on a
//! prompt in a fresh conversation and hands its final report back. This
//! module only says which agents exist and what each may do; running one is
//! the agent loop's business (`agent::subagent`).
//!
//! An agent is a system prompt plus limits: which tools it gets, how many
//! steps it may take, optionally which model serves it.
//!
//! # Where they come from
//!
//! By name, the first found wins:
//!
//! 1. `<project>/.atelier/agents/<name>.md`
//! 2. `<project>/.claude/agents/<name>.md` — Claude Code's agent files, read
//!    as they are (see below for what is and is not understood)
//! 3. the user-global directory ([`global_dir`]):
//!    `$XDG_CONFIG_HOME/atelier/agents`, else `~/.config/atelier/agents`
//! 4. the built-ins: `explore` (read-only search) and `general`
//! 5. installed native plugins, sorted by plugin ID
//!
//! So a project can replace `explore` with its own by defining an agent of
//! that name. Nothing is cached: the directories are re-read whenever agents
//! are listed or one is run, so an edited file applies at once.
//!
//! # The file
//!
//! Front matter (see [`crate::commands::front_matter`] — `key: value` lines,
//! not YAML) and a body, which is the agent's system prompt:
//!
//! - `name` — defaults to the file's stem
//! - `description` — required; it is what the calling model chooses by
//! - `model` — optional; the model that serves this agent's requests
//! - `effort` — optional; the reasoning effort of those requests, as
//!   `/effort` takes it: `off`, or the name of a variant (see [`Effort`])
//! - `tools` — optional; tool names, `*` wildcards allowed, as a comma list
//!   (`read, grep, mcp__docs__*`), a bracketed one, or `- item` lines.
//!   Default: every tool the session has
//! - `max_steps` — optional; model requests the agent may make before it is
//!   told to wrap up (default [`DEFAULT_MAX_STEPS`])
//! - `isolation` — optional; `worktree` has every run of the agent work in
//!   a git worktree of its own instead of the project directory (see
//!   [`Isolation`])
//! - `process` — optional; `true` has every run of the agent be an atelier
//!   process of its own, an instance on the coordinator (see
//!   `agent::subagent`'s `process` module)
//! - `allow`, `ask`, `deny` — optional; permission rules of the agent's own,
//!   in the syntax of `[permissions]`, added to the session's for the calls
//!   this agent makes (see [`Rules`])
//!
//! No agent ever gets the `task` tool, whatever `tools` says: subagents do
//! not start subagents.
//!
//! Files under `.claude/agents` name Claude Code's tools (`Read`, `WebFetch`)
//! and Claude models (`sonnet`, `inherit`). The tool names are matched to
//! atelier's ignoring case and underscores; `model` and `effort` are ignored
//! there, since they name a model and a level of Claude's, not of atelier's
//! endpoint.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::commands::{config_home, front_matter};
use crate::permissions::{Rule, wild};

/// The name of the tool that runs an agent — which no agent is given.
pub const TASK_TOOL: &str = "task";

/// Model requests an agent may make when its definition does not say.
pub const DEFAULT_MAX_STEPS: u32 = 40;

/// Where an agent works.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Isolation {
    /// In the project directory, with its parent.
    #[default]
    Shared,
    /// In a fresh git worktree of the repository, so that what it changes
    /// cannot collide with what its parent changes (see
    /// `agent::subagent`'s `worktree` module).
    Worktree,
}

impl Isolation {
    /// Read the value of an `isolation` key — an agent file's, or a `task`
    /// call's.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "worktree" => Ok(Isolation::Worktree),
            "none" => Ok(Isolation::Shared),
            other => Err(format!(
                "`isolation` must be \"worktree\" (or \"none\"), not {other:?}"
            )),
        }
    }
}

/// The reasoning effort an agent's definition asks for: what `/effort`
/// takes in a session.
#[derive(Debug, Clone, PartialEq)]
pub enum Effort {
    /// `off` (or `none`): the agent's model is addressed without a variant.
    Off,
    /// A variant by name: `low`, `medium`, `high`, or a `[variant.<name>]`
    /// of the configuration. Whether the name is one is the configuration's
    /// to say (see [`Found::check_efforts`]).
    Variant(String),
}

impl Effort {
    /// Read the value of an `effort` key.
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "off" | "none" => Ok(Effort::Off),
            // What no variant can be called (see `Config::apply_settings`).
            v if v.contains(['/', '#']) || v.chars().any(char::is_whitespace) => Err(format!(
                "`effort` must be off or the name of a variant (low, medium, high, or a \
                 [variant.<name>] of yours), not {v:?}"
            )),
            v => Ok(Effort::Variant(v.to_string())),
        }
    }

    /// The variant to address the agent's model with; `None` for none.
    pub fn variant(&self) -> Option<&str> {
        match self {
            Effort::Off => None,
            Effort::Variant(name) => Some(name),
        }
    }

    /// As the front matter spells it.
    pub fn name(&self) -> &str {
        self.variant().unwrap_or("off")
    }
}

/// Permission rules of an agent's own: the `allow`, `ask` and `deny` lists
/// of its front matter, each rule as `[permissions]` writes it. They are
/// added to the session's rules for the calls this agent makes, so the
/// usual order holds across both: a deny from either refuses, then an ask
/// from either prompts, then an allow from either runs the call.
///
/// `deny` and `ask` only narrow the agent and always apply. `allow` hands
/// out authority, so whether it counts depends on whose file this is — the
/// user's own, or a project's, which has to be trusted first (see
/// `agent::subagent`'s `rules` module and [`crate::trust`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rules {
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
}

impl Rules {
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.ask.is_empty() && self.deny.is_empty()
    }

    /// "1 allow, 2 deny", for `/agents`.
    fn summary(&self) -> String {
        let counted = [
            (self.allow.len(), "allow"),
            (self.ask.len(), "ask"),
            (self.deny.len(), "deny"),
        ];
        let parts: Vec<String> = counted
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, list)| format!("{n} {list}"))
            .collect();
        parts.join(", ")
    }
}

/// Longest agent name accepted.
const MAX_NAME_CHARS: usize = 64;

/// What the built-in `explore` agent may call: tools that only look.
const EXPLORE_TOOLS: &[&str] = &[
    "read",
    "grep",
    "glob",
    "ls",
    "tree",
    "symbols",
    "web_fetch",
    "web_search",
];

/// Whether `tool` is one that only looks: the built-in `explore` agent's
/// set. Also what a run that must not change anything is given (`atelier
/// review`), so the two cannot drift apart.
pub fn read_only(tool: &str) -> bool {
    EXPLORE_TOOLS.contains(&tool)
}

const EXPLORE_PROMPT: &str = "\
You are a read-only exploration agent working inside a project directory. \
Your job is to find things — where something is defined, how a piece of code \
works, which files are involved in a behaviour — and report back.

Search broadly first (grep, glob, tree), then read only the parts of files \
that matter. Do not modify anything: you have no tools for it, and you must \
not suggest that you changed something.

Finish with a report that stands on its own: answer the question asked, and \
back every claim with file:line references so the reader can go straight \
there. Say plainly what you looked for and did not find.";

const GENERAL_PROMPT: &str = "\
You are a general-purpose agent working inside a project directory. You have \
tools to read and modify files and run commands; use them to carry out the \
task you were given rather than guessing. Do what was asked — no more — and \
verify your work where you can.

Finish with a report that stands on its own: what you did (files changed, \
commands run and their outcome), what you found, and anything left undone or \
uncertain.";

/// Where an agent's definition was found.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Builtin,
    /// A file in the user-global directory.
    Global(PathBuf),
    /// A file of an installed native plugin.
    Plugin(PathBuf),
    /// A file in the project.
    Project(PathBuf),
}

impl Source {
    /// The file the definition was read from; `None` for a built-in.
    pub fn file(&self) -> Option<&Path> {
        match self {
            Source::Builtin => None,
            Source::Global(p) | Source::Plugin(p) | Source::Project(p) => Some(p),
        }
    }
}

/// One agent definition.
#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    pub name: String,
    /// When to use it — shown to the calling model and in `/agents`.
    pub description: String,
    /// The model for its requests; `None` means the session's.
    pub model: Option<String>,
    /// The reasoning effort of its requests; `None` means as its model is
    /// addressed.
    pub effort: Option<Effort>,
    /// Tool-name patterns it may call; `None` means every tool (but `task`).
    pub tools: Option<Vec<String>>,
    /// Permission rules of its own, on top of the session's.
    pub rules: Rules,
    /// Model requests it may make before tools are withdrawn.
    pub max_steps: u32,
    /// Where it works, unless the call that runs it asks for a worktree.
    pub isolation: Isolation,
    /// Whether it runs as an atelier process of its own — an instance on
    /// the coordinator — also when the call that runs it does not ask.
    pub process: bool,
    /// Its system prompt.
    pub prompt: String,
    pub source: Source,
}

impl Agent {
    /// Whether this agent may be given the tool called `tool`.
    pub fn allows(&self, tool: &str) -> bool {
        // Depth limit: an agent cannot start agents.
        if tool == TASK_TOOL {
            return false;
        }
        let Some(patterns) = &self.tools else {
            return true;
        };
        patterns.iter().any(|p| {
            wild(p, tool)
                // Claude Code's spelling of a tool (`WebFetch` for
                // `web_fetch`). Only for plain CamelCase names: folding a
                // pattern or an `mcp__server__tool` name could match more
                // than was written.
                || (!p.contains(['*', '_'])
                    && p.to_lowercase() == tool.replace('_', "").to_lowercase())
        })
    }
}

/// What a scan for agents found.
#[derive(Debug, Default)]
pub struct Found {
    /// Usable agents, sorted by name; one per name.
    pub agents: Vec<Agent>,
    /// One line per agent file that was skipped, saying why.
    pub invalid: Vec<String>,
    /// The agents among the skipped whose name is known, with the line
    /// that says why: a call that names one can be told.
    unusable: Vec<(String, String)>,
}

impl Found {
    pub fn get(&self, name: &str) -> Option<&Agent> {
        self.agents.iter().find(|a| a.name == name)
    }

    /// Why the agent called `name` was skipped, if it was for a reason
    /// found after its file had been read (see
    /// [`check_efforts`](Self::check_efforts)).
    pub fn skipped(&self, name: &str) -> Option<&str> {
        let found = self.unusable.iter().find(|(agent, _)| agent == name);
        found.map(|(_, why)| why.as_str())
    }

    /// Skip the agents whose `effort` names no variant among `known` — the
    /// configuration's variants, which a scan does not know. They are
    /// reported like any other file that cannot be used, and a session
    /// applies this wherever it lists or runs agents.
    pub fn check_efforts(&mut self, known: &[&str]) {
        let unknown = |agent: &Agent| match &agent.effort {
            Some(Effort::Variant(name)) => !known.contains(&name.as_str()),
            Some(Effort::Off) | None => false,
        };
        let (bad, good) = std::mem::take(&mut self.agents)
            .into_iter()
            .partition(unknown);
        self.agents = good;
        for agent in bad {
            let effort = agent.effort.as_ref().map_or("", Effort::name);
            let file = match agent.source.file() {
                Some(file) => file.display().to_string(),
                None => agent.name.clone(),
            };
            let line = format!(
                "{file}: `effort` names no variant: {effort:?} — use off, {}",
                known.join(", ")
            );
            self.invalid.push(line.clone());
            self.unusable.push((agent.name, line));
        }
    }
}

/// The user-global agents directory from the environment, or `None` when no
/// home directory is known.
pub fn global_dir() -> Option<PathBuf> {
    Some(config_home()?.join("atelier").join("agents"))
}

/// Every agent available to the project at `root`. `global` is the
/// user-global directory — [`global_dir`] in production, a temp directory
/// (or `None`) in tests, which is why it is passed in.
pub fn discover(root: &Path, global: Option<&Path>) -> Found {
    let mut found = Found::default();
    let atelier = root.join(".atelier").join("agents");
    let claude = root.join(".claude").join("agents");
    scan(&atelier, Source::Project, false, &mut found);
    scan(&claude, Source::Project, true, &mut found);
    if let Some(dir) = global {
        scan(dir, Source::Global, false, &mut found);
    }
    for agent in builtins() {
        if found.get(&agent.name).is_none() {
            found.agents.push(agent);
        }
    }
    if let Some(dir) = global {
        for path in crate::plugins::agent_dirs(dir) {
            scan(&path, Source::Plugin, false, &mut found);
        }
    }
    found.agents.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// The agents that exist without any file.
fn builtins() -> Vec<Agent> {
    vec![
        Agent {
            name: "explore".to_string(),
            description: "Read-only search of the project (and the web): finds where things \
                are and how they work, and reports with file:line references. Cannot modify \
                anything. Use it for questions that would take many file reads to answer."
                .to_string(),
            model: None,
            effort: None,
            tools: Some(EXPLORE_TOOLS.iter().map(|t| t.to_string()).collect()),
            rules: Rules::default(),
            max_steps: DEFAULT_MAX_STEPS,
            isolation: Isolation::Shared,
            process: false,
            prompt: EXPLORE_PROMPT.to_string(),
            source: Source::Builtin,
        },
        Agent {
            name: "general".to_string(),
            description: "General-purpose agent with every tool you have: carries out a \
                self-contained, multi-step task (research, an isolated change, running and \
                fixing something) and reports what it did."
                .to_string(),
            model: None,
            effort: None,
            tools: None,
            rules: Rules::default(),
            max_steps: DEFAULT_MAX_STEPS,
            isolation: Isolation::Shared,
            process: false,
            prompt: GENERAL_PROMPT.to_string(),
            source: Source::Builtin,
        },
    ]
}

/// Add the agents defined by the `*.md` files directly in `dir` to `found`,
/// skipping names an earlier directory already defined. `claude_compat`
/// marks Claude Code's own directory (see the module docs).
pub(crate) fn scan(
    dir: &Path,
    source: fn(PathBuf) -> Source,
    claude_compat: bool,
    found: &mut Found,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md") && p.is_file())
        .collect();
    // Directory order is arbitrary; make "first found" mean something.
    files.sort();
    for file in files {
        match load(&file, claude_compat) {
            Ok(agent) if found.get(&agent.name).is_some() => {}
            Ok(mut agent) => {
                agent.source = source(file);
                found.agents.push(agent);
            }
            Err(e) => found.invalid.push(format!("{}: {e:#}", file.display())),
        }
    }
}

/// Read one agent file. The source is filled in by the caller.
fn load(file: &Path, claude_compat: bool) -> Result<Agent> {
    let text = std::fs::read_to_string(file).context("reading the file")?;
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    parse(stem, &text, claude_compat)
}

/// Parse an agent file's `text`; `stem` names the agent unless the front
/// matter does.
fn parse(stem: &str, text: &str, claude_compat: bool) -> Result<Agent> {
    let (fields, body) = front_matter(text);
    let field = |key: &str| {
        fields
            .iter()
            .find(|(k, v)| *k == key && !v.is_empty())
            .map(|(_, v)| v.as_str())
    };
    let name = field("name").unwrap_or(stem);
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_whitespace)
    {
        bail!("`name` must be one word of at most {MAX_NAME_CHARS} characters");
    }
    let description = field("description").context("no `description` in the front matter")?;
    let prompt = body.trim();
    if prompt.is_empty() {
        bail!("no system prompt (the text after the front matter)");
    }
    let max_steps = match field("max_steps").or_else(|| field("max-steps")) {
        None => DEFAULT_MAX_STEPS,
        Some(v) => v
            .parse::<u32>()
            .ok()
            .filter(|&n| n > 0)
            .with_context(|| format!("`max_steps` must be a positive number, not {v:?}"))?,
    };
    let isolation = match field("isolation") {
        None => Isolation::Shared,
        Some(value) => Isolation::parse(value).map_err(anyhow::Error::msg)?,
    };
    let process = match field("process") {
        None | Some("false") => false,
        Some("true") => true,
        Some(other) => bail!("`process` must be true or false, not {other:?}"),
    };
    // `inherit` is how other harnesses spell "the session's model".
    let model = field("model")
        .filter(|m| !claude_compat && *m != "inherit")
        .map(str::to_string);
    // Claude Code's levels are Claude's, like its model names.
    let effort = match field("effort").filter(|_| !claude_compat) {
        None => None,
        Some(value) => Some(Effort::parse(value).map_err(anyhow::Error::msg)?),
    };
    let rules = |key: &str| match field(key) {
        None => Ok(Vec::new()),
        Some(value) => rule_list(key, value),
    };
    let rules = Rules {
        allow: rules("allow")?,
        ask: rules("ask")?,
        deny: rules("deny")?,
    };
    Ok(Agent {
        name: name.to_string(),
        description: description.to_string(),
        model,
        effort,
        tools: field("tools").map(tool_list),
        rules,
        max_steps,
        isolation,
        process,
        prompt: prompt.to_string(),
        // Replaced by `scan`, which knows the path.
        source: Source::Builtin,
    })
}

/// The patterns of a `tools` value: comma-separated, optionally bracketed,
/// each optionally quoted.
fn tool_list(value: &str) -> Vec<String> {
    let value = value.trim();
    let value = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(value);
    value
        .split(',')
        .map(|t| t.trim().trim_matches(['"', '\'']))
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// The rules of an `allow`, `ask` or `deny` value: a list as `tools` takes
/// it, except that a comma inside a rule's parentheses is part of its
/// pattern (`mcp__x__y({"a":1,"b":*})`). Every rule must be one
/// `[permissions]` would accept: a file with a rule that does not parse is
/// not used at all, since leaving a `deny` out would widen the agent.
fn rule_list(key: &str, value: &str) -> Result<Vec<String>> {
    let value = value.trim();
    let value = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(value);
    let mut items = vec![String::new()];
    let mut depth = 0usize;
    for c in value.chars() {
        match c {
            ',' if depth == 0 => items.push(String::new()),
            _ => {
                match c {
                    '(' => depth += 1,
                    ')' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                items.last_mut().expect("never empty").push(c);
            }
        }
    }
    // Where one rule ends would be a guess: `bash(echo "(" *), read(x)`
    // must not be read as a single rule that drops the second.
    if depth != 0 {
        bail!(
            "`{key}`: the parentheses do not balance, so the rules cannot be told apart — a \
             pattern here must balance its own"
        );
    }
    let mut rules = Vec::new();
    for item in &items {
        // Quotes around a rule; none can be part of one at either end.
        let text = item.trim().trim_matches(['"', '\'']);
        if text.is_empty() {
            continue;
        }
        Rule::parse(text).map_err(|e| anyhow::anyhow!("`{key}` rule `{text}`: {e}"))?;
        rules.push(text.to_string());
    }
    Ok(rules)
}

/// `/agents`: the agents in `found`, where each comes from and what it may
/// do. `root` is the project's, which its own agents' files are shown
/// relative to. `note` is what the session has to add about an agent — a
/// line of its own under it — which a scan cannot know (whether its allow
/// rules count).
pub fn command(found: &Found, root: &Path, note: &dyn Fn(&Agent) -> Option<String>) -> Vec<String> {
    let mut out = vec![format!("{} agent(s):", found.agents.len())];
    for a in &found.agents {
        out.push(format!("  {} — {}", a.name, a.description));
        let source = match &a.source {
            Source::Builtin => "built-in".to_string(),
            // Project agents by their path in the project, global ones in full.
            Source::Project(p) => p.strip_prefix(root).unwrap_or(p).display().to_string(),
            Source::Global(p) | Source::Plugin(p) => p.display().to_string(),
        };
        let tools = match &a.tools {
            None => "all".to_string(),
            Some(t) => t.join(", "),
        };
        let model = a
            .model
            .as_ref()
            .map(|m| format!(" · model: {m}"))
            .unwrap_or_default();
        let effort = a
            .effort
            .as_ref()
            .map(|e| format!(" · effort: {}", e.name()))
            .unwrap_or_default();
        let isolation = match a.isolation {
            Isolation::Shared => "",
            Isolation::Worktree => " · isolation: worktree",
        };
        let process = if a.process { " · process" } else { "" };
        let rules = match a.rules.is_empty() {
            true => String::new(),
            false => format!(" · rules: {}", a.rules.summary()),
        };
        out.push(format!(
            "      {source} · tools: {tools} · max {} steps{model}{effort}{isolation}{process}{rules}",
            a.max_steps
        ));
        if let Some(note) = note(a) {
            out.push(format!("      ! {note}"));
        }
    }
    if !found.invalid.is_empty() {
        out.push("skipped:".to_string());
        out.extend(found.invalid.iter().map(|l| format!("  {l}")));
    }
    out.push(
        "  define one in .atelier/agents/<name>.md (front matter: description, tools, model, \
         effort, max_steps, isolation, process, allow, ask, deny; the body is its system prompt)"
            .to_string(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removes a test's directory when the test ends, passed or not.
    struct Cleared(PathBuf);

    impl Drop for Cleared {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A fresh project root and global agents directory under the system
    /// temp dir — never the real home — and what removes them.
    fn dirs(name: &str) -> (PathBuf, PathBuf, Cleared) {
        let base = crate::testdir::root()
            .join(format!("atelier-agents-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, global) = (base.join("project"), base.join("global"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        (root, global, Cleared(base))
    }

    fn write(path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn builtins_exist_and_never_get_task() {
        let (root, global, _cleared) = dirs("builtins");
        let found = discover(&root, Some(&global));
        let names: Vec<&str> = found.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["explore", "general"]);

        let explore = found.get("explore").unwrap();
        assert!(explore.allows("read") && explore.allows("grep") && explore.allows("web_fetch"));
        assert!(!explore.allows("write") && !explore.allows("bash") && !explore.allows("task"));

        let general = found.get("general").unwrap();
        assert!(general.allows("bash") && general.allows("mcp__x__y"));
        assert!(!general.allows("task"));
    }

    #[test]
    fn a_file_is_parsed_in_full() {
        let agent = parse(
            "reviewer",
            "---\ndescription: Reviews a diff\nmodel: big-model\ntools: read, grep, mcp__docs__*\n\
             max_steps: 12\n---\n\nYou review diffs.\n",
            false,
        )
        .unwrap();
        assert_eq!(agent.name, "reviewer");
        assert_eq!(agent.description, "Reviews a diff");
        assert_eq!(agent.model.as_deref(), Some("big-model"));
        assert_eq!(agent.max_steps, 12);
        assert_eq!(agent.isolation, Isolation::Shared);
        assert_eq!(agent.prompt, "You review diffs.");
        assert!(agent.allows("read") && agent.allows("mcp__docs__search"));
        assert!(!agent.allows("write") && !agent.allows("mcp__other__search"));

        // Defaults: the stem names it, every tool but `task`, 40 steps.
        let plain = parse("helper", "---\ndescription: d\n---\nBody", false).unwrap();
        assert_eq!(plain.name, "helper");
        assert_eq!((&plain.model, plain.max_steps), (&None, DEFAULT_MAX_STEPS));
        assert!(plain.allows("bash") && !plain.allows("task"));
        // Even when the file asks for it.
        let greedy = parse("g", "---\ndescription: d\ntools: \"*\"\n---\nBody", false).unwrap();
        assert!(greedy.allows("bash") && !greedy.allows("task"));
    }

    #[test]
    fn isolation_is_worktree_or_nothing() {
        let with = |value: &str| {
            let text = format!("---\ndescription: d\nisolation: {value}\n---\nBody");
            parse("writer", &text, false)
        };
        assert_eq!(with("worktree").unwrap().isolation, Isolation::Worktree);
        assert_eq!(with("none").unwrap().isolation, Isolation::Shared);
        // A value that names no isolation must not quietly mean "none".
        let err = with("sandbox").unwrap_err().to_string();
        assert!(err.contains("`isolation` must be \"worktree\""), "{err}");

        let (root, global, _cleared) = dirs("isolation");
        write(
            root.join(".atelier/agents/writer.md"),
            "---\ndescription: d\nisolation: worktree\n---\nBody",
        );
        let listing = command(&discover(&root, Some(&global)), &root, &|_| None).join("\n");
        assert!(
            listing.contains(
                ".atelier/agents/writer.md · tools: all · max 40 steps · isolation: worktree"
            ),
            "{listing}"
        );
    }

    #[test]
    fn process_is_true_or_false() {
        let with = |value: &str| {
            let text = format!("---\ndescription: d\nprocess: {value}\n---\nBody");
            parse("talker", &text, false)
        };
        assert!(with("true").unwrap().process);
        assert!(!with("false").unwrap().process);
        assert!(
            !parse("p", "---\ndescription: d\n---\nBody", false)
                .unwrap()
                .process
        );
        let err = with("yes").unwrap_err().to_string();
        assert!(err.contains("`process` must be true or false"), "{err}");

        let (root, global, _cleared) = dirs("process");
        write(
            root.join(".atelier/agents/talker.md"),
            "---\ndescription: d\nprocess: true\n---\nBody",
        );
        let listing = command(&discover(&root, Some(&global)), &root, &|_| None).join("\n");
        assert!(
            listing.contains(".atelier/agents/talker.md · tools: all · max 40 steps · process"),
            "{listing}"
        );
    }

    #[test]
    fn effort_is_off_or_a_variants_name() {
        let with = |value: &str, claude: bool| {
            let text = format!("---\ndescription: d\neffort: {value}\n---\nBody");
            parse("thinker", &text, claude)
        };
        let effort = |value: &str| with(value, false).unwrap().effort;
        assert_eq!(effort("high"), Some(Effort::Variant("high".into())));
        assert_eq!(effort("careful"), Some(Effort::Variant("careful".into())));
        assert_eq!(effort("off"), Some(Effort::Off));
        assert_eq!(effort("none"), Some(Effort::Off));
        let plain = parse("p", "---\ndescription: d\n---\nBody", false).unwrap();
        assert_eq!(plain.effort, None);
        // What cannot name a variant is an error of the file.
        for bad in ["very high", "m#high", "a/b"] {
            let err = with(bad, false).unwrap_err().to_string();
            assert!(err.contains("`effort` must be off or the name"), "{err}");
        }
        // Claude Code's levels are not atelier's variants.
        assert_eq!(with("max", true).unwrap().effort, None);

        // Whether a name is a variant is the configuration's to say: the
        // session's check skips the file and says why, like any other.
        let (root, global, _cleared) = dirs("effort");
        let file = |effort: &str| format!("---\ndescription: d\neffort: {effort}\n---\nBody");
        write(root.join(".atelier/agents/deep.md"), &file("high"));
        write(root.join(".atelier/agents/mine.md"), &file("careful"));
        write(root.join(".atelier/agents/typo.md"), &file("hihg"));
        let mut found = discover(&root, Some(&global));
        assert_eq!(found.agents.len(), 5);
        found.check_efforts(&["careful", "high", "low", "medium"]);
        let names: Vec<&str> = found.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["deep", "explore", "general", "mine"]);
        assert_eq!(found.invalid.len(), 1, "{:?}", found.invalid);
        assert!(
            found.invalid[0].ends_with(
                "typo.md: `effort` names no variant: \"hihg\" — use off, careful, high, low, medium"
            ),
            "{}",
            found.invalid[0]
        );
        assert_eq!(found.skipped("typo"), Some(found.invalid[0].as_str()));
        assert_eq!(found.skipped("deep"), None);
        let listing = command(&found, &root, &|_| None).join("\n");
        assert!(
            listing.contains(".atelier/agents/deep.md · tools: all · max 40 steps · effort: high"),
            "{listing}"
        );
        assert!(listing.contains("skipped:\n  ") && listing.contains("typo.md"));
    }

    #[test]
    fn rules_are_lists_of_permission_rules() {
        let agent = parse(
            "fixer",
            "---\ndescription: d\nallow: bash(cargo test *), \"web_fetch(domain:docs.rs)\"\n\
             ask:\n  - bash(git push *)\n  - mcp__db__query({\"sql\":\"*\",\"db\":\"prod\"})\n\
             deny: [bash(rm *), 'read(~/.ssh/**)', write(.github/**)]\n---\nBody",
            false,
        )
        .unwrap();
        assert_eq!(
            agent.rules.allow,
            ["bash(cargo test *)", "web_fetch(domain:docs.rs)"]
        );
        // A comma inside the parentheses is the pattern's.
        assert_eq!(
            agent.rules.ask,
            [
                "bash(git push *)",
                "mcp__db__query({\"sql\":\"*\",\"db\":\"prod\"})"
            ]
        );
        assert_eq!(
            agent.rules.deny,
            ["bash(rm *)", "read(~/.ssh/**)", "write(.github/**)"]
        );
        assert_eq!(agent.rules.summary(), "2 allow, 2 ask, 3 deny");

        let plain = parse("p", "---\ndescription: d\n---\nBody", false).unwrap();
        assert!(plain.rules.is_empty());
        // Claude Code's directory is read the same way.
        let claude = parse(
            "c",
            "---\ndescription: d\ndeny: bash(rm *)\n---\nBody",
            true,
        );
        assert_eq!(claude.unwrap().rules.deny, ["bash(rm *)"]);

        // A rule that does not parse must not be dropped quietly — least of
        // all a deny: the file is not used.
        let broken = |line: &str| {
            let text = format!("---\ndescription: d\n{line}\n---\nBody");
            parse("b", &text, false).unwrap_err().to_string()
        };
        let err = broken("deny: bash()");
        assert!(
            err.contains("`deny` rule `bash()`: the pattern is empty"),
            "{err}"
        );
        let err = broken("allow: read(src/[)");
        assert!(
            err.contains("`allow` rule") && err.contains("path glob"),
            "{err}"
        );
        // Nor two rules read as one.
        let err = broken("deny: bash(echo \"(\" *), read(.env)");
        assert!(
            err.contains("`deny`: the parentheses do not balance"),
            "{err}"
        );

        let (root, global, _cleared) = dirs("rules");
        write(
            root.join(".atelier/agents/fixer.md"),
            "---\ndescription: d\nallow: bash(cargo test *)\ndeny: bash(rm *), write(.github/**)\n---\nBody",
        );
        let listing = command(&discover(&root, Some(&global)), &root, &|_| None).join("\n");
        assert!(
            listing.contains(
                ".atelier/agents/fixer.md · tools: all · max 40 steps · rules: 1 allow, 2 deny"
            ),
            "{listing}"
        );
        // What the session has to say about an agent goes under its lines.
        let note = |a: &Agent| (a.name == "fixer").then(|| "its allow rule waits".to_string());
        let listing = command(&discover(&root, Some(&global)), &root, &note);
        let at = listing.iter().position(|l| l.contains("fixer.md")).unwrap();
        assert_eq!(listing[at + 1], "      ! its allow rule waits");
        assert_eq!(listing.iter().filter(|l| l.contains("! ")).count(), 1);
    }

    #[test]
    fn tools_may_be_written_as_a_list() {
        for tools in ["tools: [read, \"grep\"]", "tools:\n  - read\n  - grep"] {
            let text = format!("---\ndescription: d\n{tools}\n---\nBody");
            let agent = parse("a", &text, false).unwrap();
            assert_eq!(agent.tools, Some(vec!["read".into(), "grep".into()]));
        }
    }

    #[test]
    fn claude_files_are_read_as_they_are() {
        let agent = parse(
            "a",
            "---\nname: code-finder\ndescription: d\ntools: Read, WebFetch, NotebookEdit\n\
             model: sonnet\n---\nBody",
            true,
        )
        .unwrap();
        assert_eq!(agent.name, "code-finder");
        assert!(agent.allows("read") && agent.allows("web_fetch") && agent.allows("notebook_edit"));
        assert!(!agent.allows("write"));
        // A Claude model name means nothing to atelier's endpoint.
        assert_eq!(agent.model, None);
        let inherit = parse("a", "---\ndescription: d\nmodel: inherit\n---\nBody", false);
        assert_eq!(inherit.unwrap().model, None);
    }

    #[test]
    fn broken_files_are_reported_not_used() {
        assert!(parse("a", "Just a prompt", false).is_err());
        assert!(parse("a", "---\ndescription: d\n---\n", false).is_err());
        assert!(parse("a", "---\ndescription: d\nmax_steps: 0\n---\nBody", false).is_err());
        assert!(
            parse(
                "a",
                "---\ndescription: d\nname: two words\n---\nBody",
                false
            )
            .is_err()
        );

        let (root, global, _cleared) = dirs("broken");
        write(root.join(".atelier/agents/bad.md"), "no front matter");
        write(root.join(".atelier/agents/notes.txt"), "not an agent");
        let found = discover(&root, Some(&global));
        assert_eq!(found.agents.len(), 2);
        assert_eq!(found.invalid.len(), 1);
        assert!(found.invalid[0].contains("bad.md") && found.invalid[0].contains("description"));
    }

    #[test]
    fn project_beats_global_beats_builtin() {
        let (root, global, _cleared) = dirs("precedence");
        let file = |d: &str| format!("---\ndescription: {d}\n---\nPrompt of {d}");
        write(global.join("explore.md"), &file("global explore"));
        write(global.join("helper.md"), &file("global helper"));
        write(
            root.join(".claude/agents/helper.md"),
            &file("claude helper"),
        );
        write(root.join(".claude/agents/other.md"), &file("claude other"));
        write(
            root.join(".atelier/agents/other.md"),
            &file("atelier other"),
        );

        let found = discover(&root, Some(&global));
        let got: Vec<(&str, &str)> = found
            .agents
            .iter()
            .map(|a| (a.name.as_str(), a.description.as_str()))
            .collect();
        assert_eq!(got[0], ("explore", "global explore"));
        assert_eq!(got[1].0, "general");
        assert_eq!(got[2], ("helper", "claude helper"));
        assert_eq!(got[3], ("other", "atelier other"));
        assert!(matches!(
            found.get("explore").unwrap().source,
            Source::Global(_)
        ));
        assert!(matches!(
            found.get("general").unwrap().source,
            Source::Builtin
        ));

        let listing = command(&discover(&root, Some(&global)), &root, &|_| None).join("\n");
        assert!(listing.contains("4 agent(s):"), "{listing}");
        assert!(listing.contains(".atelier/agents/other.md · tools: all · max 40 steps"));
        assert!(listing.contains("built-in · tools: all"));
    }
}
