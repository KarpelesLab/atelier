//! An agent's own permission rules, as they bear on one run of it: the
//! `allow`, `ask` and `deny` lists of its file's front matter (see
//! [`crate::agents::Rules`]).
//!
//! # The layering
//!
//! The session's rules stay what they are — the user's, and the project's
//! as far as the project is trusted. The agent's are **added** to them for
//! the calls this agent makes, the way the project's are added to the
//! user's: the lists are unions. So the usual order holds across all of
//! them, and the mode is judged as ever ([`crate::permissions::judge`]):
//!
//! 1. a `deny` — the session's or the agent's — refuses the call, in every
//!    mode;
//! 2. plan and delegate mode refuse what they refuse;
//! 3. an `ask` — the session's or the agent's — prompts (and in `yolo`
//!    runs). Where nobody can be prompted, in the background, that is a
//!    refusal, or the approval reviewer's call;
//! 4. an `allow` — the session's or the agent's — runs the call;
//! 5. otherwise the mode's default applies.
//!
//! An agent's `deny` and `ask` therefore narrow it below what its parent
//! may do. Its `allow` spares the prompt for a call the session would have
//! asked about — which is what lets an agent run its one command in the
//! background — and nothing more: it lifts neither a `deny` nor an `ask` of
//! the session, and not the mode.
//!
//! # Whose `allow` counts
//!
//! An `allow` hands out authority, so it counts only from somebody who has
//! it to give:
//!
//! - **the user's own agent files** (the user-global directory): always,
//!   like the allow rules of the user's own `atelier.toml`;
//! - **a project's agent files**: as far as the project is trusted *with
//!   them* — they are gated settings, accepted with the rest of the
//!   project and fixed at that moment ([`Trust::agent_allow`]). A file is
//!   re-read at every run and the agent can write it, so a rule that
//!   appeared since grants nothing: no agent can allow itself a call;
//! - **a plugin's agent files**: never. Installing a plugin makes its
//!   agents available; it does not let them approve their own calls.
//!
//! `deny` and `ask` always apply, whoever wrote them: they only restrict.
//!
//! The agent's deny rules are also judged on their own, ahead of the rest
//! ([`Own::refusal`]), so that the refusal names the agent's file rather
//! than the project's.
//!
//! # In a worktree
//!
//! A child with a worktree of its own works in a checkout of the project
//! that is somewhere else, and the rules were written for the project:
//! `write(.github/**)` is a path in it, `read(/home/me/proj/secrets/**)`
//! names it outright. Such a child's call is therefore read **twice**
//! ([`Place`]): as it was made, against the worktree, and as the same call
//! reads in the project — every path under the worktree being the same
//! path under the project ([`transposed`]). A rule holds where it matches
//! either reading, and the order holds across both: a `deny` under either
//! refuses, else an `ask` under either asks, else an `allow` under either
//! runs the call. So a rule keeps the agent off a file where it works and
//! off the parent's copy alike, however the agent spells the path, and
//! whether the rule's pattern is relative or names the project in full.
//!
//! The approval goes by **one** of the readings ([`Call::judged`]): the
//! stricter, and of two that say the same the call as it was made — which
//! is then what the hooks and the approval reviewer are shown, and always
//! what the user is. Two things are in the project's terms regardless: a
//! refusal by a deny rule, which names the file the rule is written in,
//! and the rule an "always" saves, which would otherwise name a file in a
//! directory that is gone when the agent is.
//!
//! The tool's own default — `read` asks outside the root, `bash` when it
//! is not confined — is that of the directory the child works in.
//!
//! # A search
//!
//! `grep`, `glob`, `ls` and `tree` come to paths below the one they start
//! from, and a rule that names some of those does not refuse the call: it
//! runs without them ([`crate::permissions::screen`]). The child runs the
//! call and its parent decides it, so the parent makes the screen — of the
//! very rules it decided by, the agent's own included and named as its
//! file's, under every reading of the call — and hands it over with its
//! yes ([`Call::screen`], [`Own::screen`]). The child's search then leaves
//! out what the session's own would, and says so the same way.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use crate::agent::{Approval, ToolRunner, Ui};
use crate::agents::{Agent, Source};
use crate::permissions::screen::Screen;
use crate::permissions::{self, Decision, Mode, Policy, Runs};
use crate::settings::Permissions;
use crate::tools;
use crate::trust::Trust;

/// Where a child's calls are judged: the project its parent works in, and
/// the worktree the child works in, when it was given one.
pub(super) struct Place {
    project: PathBuf,
    worktree: Option<PathBuf>,
}

impl Place {
    /// The place of a child of the session rooted at `project`, which works
    /// in `worktree` or else there too.
    pub(super) fn new(project: &Path, worktree: Option<&Path>) -> Self {
        Self {
            project: project.to_path_buf(),
            worktree: worktree.map(Path::to_path_buf),
        }
    }

    /// The directory the child works in: what its tools are confined to.
    pub(super) fn root(&self) -> &Path {
        self.worktree.as_deref().unwrap_or(&self.project)
    }

    /// The child's call of `tool`, as the rules are to read it.
    pub(super) fn call<'a>(&'a self, tool: &'a str, arguments: &'a str) -> Call<'a> {
        let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
        let project = self.worktree.as_deref().map(|worktree| {
            let there = transposed(&args, worktree, &self.project);
            Reading {
                // Word for word what the model sent, where nothing moved.
                arguments: match there == args {
                    true => Cow::Borrowed(arguments),
                    false => Cow::Owned(there.to_string()),
                },
                args: there,
                root: &self.project,
            }
        });
        Call {
            tool,
            made: Reading {
                arguments: Cow::Borrowed(arguments),
                args,
                root: self.root(),
            },
            project,
        }
    }
}

/// One way to read a call: its arguments, and the directory its paths and
/// the rules' patterns are resolved against.
pub(super) struct Reading<'a> {
    /// The arguments as JSON text.
    pub(super) arguments: Cow<'a, str>,
    pub(super) args: Value,
    pub(super) root: &'a Path,
}

/// A child's call as the rules read it (see the module docs).
pub(super) struct Call<'a> {
    tool: &'a str,
    /// As the child made it, in the directory it works in.
    pub(super) made: Reading<'a>,
    /// As the same call reads in the project, for a child in a worktree.
    project: Option<Reading<'a>>,
}

impl<'a> Call<'a> {
    /// Every reading of the call.
    fn readings(&self) -> impl Iterator<Item = &Reading<'a>> {
        std::iter::once(&self.made).chain(&self.project)
    }

    /// The reading the approval under `policy` goes by: the one the rules
    /// are stricter about, and the call as it was made when they say the
    /// same of both — but for a deny, where the project's reading names
    /// the file the rule is written in. With it, the reading an "always"
    /// is to be saved under when that is not the one returned.
    pub(super) fn judged(&self, policy: &Policy) -> (&Reading<'a>, Option<&Reading<'a>>) {
        let Some(project) = &self.project else {
            return (&self.made, None);
        };
        let rank = |decision| match decision {
            Decision::Deny => 3,
            Decision::Ask => 2,
            Decision::Allow => 1,
            Decision::Default => 0,
        };
        // The child runs the call under the screen of these rules (see
        // `screen`), so one that names something below a search's start
        // does not refuse it.
        let decide = |reading: &Reading| {
            let verdict = policy.decide_as(self.tool, &reading.args, reading.root, Runs::Here);
            rank(verdict.decision)
        };
        let (made, there) = (decide(&self.made), decide(project));
        if there == rank(Decision::Deny) || there > made {
            return (project, None);
        }
        // No rule is about the call, so the tool's default or the mode may
        // put it to the user, whose "always" saves a rule: the project's,
        // where the two readings would save different ones.
        let propose = |reading: &Reading| policy.propose(self.tool, &reading.args, reading.root);
        let saves = made == rank(Decision::Default) && propose(&self.made) != propose(project);
        (&self.made, saves.then_some(project))
    }
}

impl Call<'_> {
    /// What the rules of `policy` keep out of this call when the child
    /// runs it in `mode` (see the module docs): what they name below its
    /// start, as the call was made and — for a child in a worktree — as it
    /// reads in the project, where a path of the worktree is the same path
    /// of the project. `None` for a call that is no search, and where no
    /// rule names a path.
    pub(super) fn screen(&self, policy: &Policy, mode: Mode) -> Option<Screen> {
        let made = policy.screen(self.tool, &self.made.args, self.made.root, mode);
        let there = self.project.as_ref().and_then(|project| {
            let screen = policy.screen(self.tool, &project.args, project.root, mode)?;
            Some(screen.moved(self.made.root, project.root))
        });
        // The project's reading first: what both name is then said to be
        // left out by the rule of the project's file, where it is written,
        // and not of the copy in the worktree.
        Screen::and(there, made)
    }
}

/// The argument names a tool's one path goes by (see [`tools::path_arg`]).
const PATH_KEYS: &[&str] = &["path", "file_path", "notebook_path"];

/// The arguments `args` of a call made in `worktree` as the same call reads
/// in `project`, which the worktree is a checkout of: a path under the
/// worktree is the same path under the project. A path argument given
/// relative to the root says that already, in either place; one that leaves
/// the worktree is spelled out, so that it leads to the same file from
/// both. Elsewhere — a patch, a command — the worktree's own path is what
/// can be recognized, and is replaced.
fn transposed(args: &Value, worktree: &Path, project: &Path) -> Value {
    let (from, to) = (worktree.to_string_lossy(), project.to_string_lossy());
    let mut there = args.clone();
    match &mut there {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(path) if PATH_KEYS.contains(&key.as_str()) => {
                        *path = moved_path(path, worktree, project);
                    }
                    other => respell(other, &from, &to),
                }
            }
        }
        other => respell(other, &from, &to),
    }
    there
}

/// One path argument of a call made in `worktree`, for the project's
/// reading of it.
fn moved_path(path: &str, worktree: &Path, project: &Path) -> String {
    let at = tools::normalize(&worktree.join(path));
    match at.strip_prefix(worktree) {
        Ok(_) if Path::new(path).is_relative() => path.to_string(),
        Ok(inside) if inside.as_os_str().is_empty() => project.display().to_string(),
        Ok(inside) => project.join(inside).display().to_string(),
        Err(_) => at.display().to_string(),
    }
}

/// Every string in `value` with the directory `from` made `to`.
fn respell(value: &mut Value, from: &str, to: &str) {
    match value {
        Value::String(text) => {
            if let Some(moved) = moved_text(text, from, to) {
                *text = moved;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| respell(item, from, to)),
        Value::Object(map) => map.values_mut().for_each(|item| respell(item, from, to)),
        _ => {}
    }
}

/// `text` with every mention of the directory `from` — itself, or at the
/// start of a path into it — made one of `to`; `None` when it has none. A
/// longer path that only contains `from`, or a directory whose name merely
/// starts like its, is another directory and stays.
fn moved_text(text: &str, from: &str, to: &str) -> Option<String> {
    let names = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut out = String::new();
    let (mut copied, mut search) = (0, 0);
    while let Some(found) = text[search..].find(from) {
        let (at, end) = (search + found, search + found + from.len());
        let opens = !text[..at].ends_with(|c: char| names(c) || c == '/');
        let whole = !text[end..].starts_with(names);
        if opens && whole {
            out.push_str(&text[copied..at]);
            out.push_str(to);
            copied = end;
        }
        search = end;
    }
    (copied > 0).then(|| out + &text[copied..])
}

/// The rules of an agent's own, for one run of it.
pub(super) struct Own {
    /// The agent, and where its rules are written, for a refusal.
    agent: String,
    file: String,
    /// What is in force: every `deny` and `ask` of the file, and the
    /// `allow` rules that count.
    rules: Permissions,
    /// The deny rules alone, ready to judge a call.
    deny: Policy,
    /// The deny and ask rules: what a search of the agent's leaves out for
    /// them is said to be left out by its file's rules.
    narrows: Policy,
    /// Why some of the file's allow rules are not in force, if so.
    withheld: Option<String>,
}

impl Own {
    /// The rules `agent` brings to a run in a session whose project stands
    /// as `trust` says, rooted at `root`; `None` when its definition has
    /// none.
    pub(super) fn of(agent: &Agent, trust: &Trust, root: &Path) -> Option<Own> {
        if agent.rules.is_empty() {
            return None;
        }
        let written = &agent.rules.allow;
        let allow = match &agent.source {
            Source::Global(_) => written.clone(),
            Source::Project(_) => trust.agent_allow(&agent.name, written),
            Source::Plugin(_) | Source::Builtin => Vec::new(),
        };
        let left_out = written.len() - allow.len();
        let withheld = (left_out > 0).then(|| {
            let why = match &agent.source {
                Source::Project(_) if !trust.active() => "this project is not trusted — /trust",
                Source::Project(_) => {
                    "the file gained them after this session started, and they wait for /trust"
                }
                _ => "a plugin's agent file grants nothing",
            };
            let rules = match left_out {
                1 => "1 allow rule of its file is".to_string(),
                n => format!("{n} allow rules of its file are"),
            };
            format!("{rules} not in effect: {why}")
        });
        let file = match agent.source.file() {
            Some(file) => file
                .strip_prefix(root)
                .unwrap_or(file)
                .display()
                .to_string(),
            None => "built-in".to_string(),
        };
        let deny = Permissions {
            deny: agent.rules.deny.clone(),
            ..Permissions::default()
        };
        // `~/` in a path pattern is the user's home, as in the session's.
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let narrows = Permissions {
            ask: agent.rules.ask.clone(),
            ..deny.clone()
        };
        Some(Own {
            agent: agent.name.clone(),
            file,
            rules: Permissions {
                allow,
                ask: agent.rules.ask.clone(),
                deny: agent.rules.deny.clone(),
                reviewer: None,
            },
            narrows: Policy::new(&narrows, &Permissions::default(), home.clone()),
            deny: Policy::new(&deny, &Permissions::default(), home),
            withheld,
        })
    }

    /// The tool result for a call one of the agent's own deny rules
    /// refuses, under any reading of it; `None` for a call none of them is
    /// about.
    pub(super) fn refusal(&self, call: &Call) -> Option<String> {
        let verdict = call
            .readings()
            .map(|reading| {
                (self.deny).decide_as(call.tool, &reading.args, reading.root, Runs::Here)
            })
            .find(|verdict| verdict.decision == Decision::Deny)?;
        let rule = verdict.by.map(|by| by.rule).unwrap_or_default();
        Some(format!(
            "error: refused by the permission rule `{rule}` of the agent {} ({}). This agent is \
             not given that: do not retry it in another form — take an approach the rule does \
             not cover, or say in your report what you needed.",
            self.agent, self.file
        ))
    }

    /// The session's rules — the project's as they apply — with this
    /// agent's added: what its calls are judged by.
    pub(super) fn over(&self, session: &Permissions) -> Permissions {
        let mut all = session.clone();
        all.allow.extend(self.rules.allow.iter().cloned());
        all.ask.extend(self.rules.ask.iter().cloned());
        all.deny.extend(self.rules.deny.iter().cloned());
        all
    }

    /// What the agent's own rules keep out of `call`, a search of its, in
    /// `mode` — named as the rules of its file ([`Call::screen`]).
    pub(super) fn screen(&self, call: &Call, mode: Mode) -> Option<Screen> {
        let screen = call.screen(&self.narrows, mode)?;
        Some(screen.from_source(&format!("the agent {}, {}", self.agent, self.file)))
    }

    /// What to say when some of the file's allow rules do not count.
    pub(super) fn withheld(&self) -> Option<&str> {
        self.withheld.as_deref()
    }
}

impl ToolRunner<'_> {
    /// [`approve`](Self::approve) for a call of a child on a thread or in a
    /// process of its own, which this session — its parent — decides: by
    /// its own rules, with the child's `own` added (see the module docs),
    /// asking its user where they say so. `worktree` is where the child
    /// works, when that is not this session's directory.
    ///
    /// The yes comes with what the child's call is to leave out, when it
    /// is a search the rules name paths below (see the module docs).
    pub(super) fn approve_for(
        &mut self,
        own: Option<&Own>,
        worktree: Option<&Path>,
        name: &str,
        arguments: &str,
        ui: &mut dyn Ui,
    ) -> Result<Option<Arc<Screen>>, String> {
        if own.is_none() && worktree.is_none() {
            // The session's rules, and the screen it would run the call
            // under itself.
            self.approve_as(name, arguments, false, Runs::Here, ui)?;
            let args = serde_json::from_str(arguments).unwrap_or(Value::Null);
            return Ok(self.screen(name, &args));
        }
        let session = self.trust.permissions(&self.settings.permissions);
        let policy = Policy::load(&match own {
            Some(own) => own.over(&session),
            None => session,
        });
        let place = Place::new(self.root, worktree);
        self.approve_under(&policy, own, &place, name, arguments, ui)
    }

    /// [`approve_for`](Self::approve_for) under a given policy: the
    /// session's rules with `own`'s added.
    fn approve_under(
        &mut self,
        policy: &Policy,
        own: Option<&Own>,
        place: &Place,
        name: &str,
        arguments: &str,
        ui: &mut dyn Ui,
    ) -> Result<Option<Arc<Screen>>, String> {
        let call = place.call(name, arguments);
        if let Some(refusal) = own.and_then(|own| own.refusal(&call)) {
            return Err(refusal);
        }
        // What the tool itself has to say is about the call as it runs.
        let tool = self.tools.get(name);
        let (made, root) = (&call.made.args, place.root());
        let needs_approval = tool.is_some_and(|t| t.requires_approval_in(made, root));
        let mutates = tool.is_some_and(|t| t.mutates(made));
        let (reading, saves) = call.judged(policy);
        let req = permissions::Request {
            tool: name,
            arguments: &reading.arguments,
            needs_approval,
            mutates,
            hook_allowed: false,
            hooks: Some(self.hooks),
        };
        // "Always" still saves to the session's own rules, never the
        // agent's: `settings` is the project's file, the policy is not.
        let (settings, mode, trust) = (&mut *self.settings, self.mode, self.trust);
        let mut prompt = Prompt {
            inner: &mut *ui,
            // The user is shown what will run, whatever reading asks.
            shown: (reading.arguments != arguments).then_some(arguments),
            always: match saves {
                Some(_) => Always::Held(false),
                None => Always::Passed,
            },
        };
        let root = reading.root;
        let approved = match &mut self.reach {
            Some(reach) => reach.host(|host| {
                let host = Some(host);
                permissions::approve_with_as(
                    policy,
                    settings,
                    root,
                    mode,
                    req,
                    trust,
                    host,
                    &mut prompt,
                    Runs::Here,
                )
            }),
            None => permissions::approve_with_as(
                policy,
                settings,
                root,
                mode,
                req,
                trust,
                None,
                &mut prompt,
                Runs::Here,
            ),
        };
        // The user said "always" to a call whose rule belongs to the
        // project's reading: the same approval over again under that one,
        // with the answer given — which saves the rule, and says so.
        if let (Ok(()), Always::Held(true), Some(project)) = (&approved, &prompt.always, saves) {
            let req = permissions::Request {
                tool: name,
                arguments: &project.arguments,
                needs_approval: true,
                mutates,
                hook_allowed: false,
                hooks: None,
            };
            let mut said = Prompt {
                inner: &mut *ui,
                shown: None,
                always: Always::Said,
            };
            let root = project.root;
            let _ = permissions::approve_with_as(
                policy,
                settings,
                root,
                mode,
                req,
                trust,
                None,
                &mut said,
                Runs::Here,
            );
        }
        approved?;
        // The agent's own rules first: what both name is left out in the
        // name of its file.
        let own = own.and_then(|own| own.screen(&call, mode));
        Ok(Screen::and(own, call.screen(policy, mode)).map(Arc::new))
    }
}

/// What becomes of the user's "always" at a [`Prompt`].
enum Always {
    /// It is the answer.
    Passed,
    /// The call runs once, and whether "always" was said is kept: the rule
    /// is saved under another reading of the call.
    Held(bool),
    /// Nobody is asked: "always" is the answer, given before.
    Said,
}

/// The [`Ui`] the approval of a worktree child's call goes through, between
/// the rules and whoever answers.
struct Prompt<'a> {
    inner: &'a mut dyn Ui,
    /// The arguments to ask about in place of those the rules were put to:
    /// the call as the child made it.
    shown: Option<&'a str>,
    always: Always,
}

impl Ui for Prompt<'_> {
    fn reasoning(&mut self, text: &str) {
        self.inner.reasoning(text);
    }
    fn content(&mut self, text: &str) {
        self.inner.content(text);
    }
    fn tool_start(&mut self, name: &str, arguments: &str) {
        self.inner.tool_start(name, arguments);
    }
    fn tool_end(&mut self, name: &str, result: &str, ok: bool) {
        self.inner.tool_end(name, result, ok);
    }
    fn info(&mut self, text: &str) {
        self.inner.info(text);
    }
    fn activity(&mut self, text: &str) {
        self.inner.activity(text);
    }
    fn ask_approval(&mut self, tool: &str, arguments: &str) -> Approval {
        if let Always::Said = self.always {
            return Approval::Always;
        }
        let answer = self
            .inner
            .ask_approval(tool, self.shown.unwrap_or(arguments));
        match (&mut self.always, answer) {
            (Always::Held(said), Approval::Always) => {
                *said = true;
                Approval::Once
            }
            (_, answer) => answer,
        }
    }
    fn unattended(&mut self) -> bool {
        self.inner.unattended()
    }
    fn approval_reviewed(&mut self, review: &permissions::reviewer::Record) {
        self.inner.approval_reviewed(review);
    }
    fn notice(&mut self, text: &str) {
        self.inner.notice(text);
    }
    fn interrupted(&mut self) -> bool {
        self.inner.interrupted()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::agent::Session;
    use crate::agent::subagent::tests::Cleared;
    use crate::agents;
    use crate::config::Config;
    use crate::permissions::Mode;
    use crate::settings::Settings;
    use crate::tools::builtin_registry;
    use crate::trust::{State, Store};

    /// A project and a user-global agents directory of the test's own.
    fn dirs(name: &str) -> (PathBuf, PathBuf) {
        let base =
            crate::testdir::root().join(format!("atl-own-rules-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, global) = (base.join("project"), base.join("user/atelier/agents"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        (root, global)
    }

    /// Write an agent file with the front matter lines `front` in `dir`.
    fn define(dir: &Path, name: &str, front: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let text = format!("---\ndescription: d\n{front}\n---\nPROMPT");
        std::fs::write(dir.join(format!("{name}.md")), text).unwrap();
    }

    fn project_agents(root: &Path) -> PathBuf {
        root.join(".atelier/agents")
    }

    fn agent(root: &Path, global: &Path, name: &str) -> Agent {
        let found = agents::discover(root, Some(global));
        found.get(name).cloned().expect("the agent is defined")
    }

    /// Where the project at `root` stands, with decisions kept next to it.
    fn standing(root: &Path, settings: &Settings) -> Trust {
        let store = Store {
            file: Some(root.with_extension("trust.json")),
            ..Store::default()
        };
        Trust::load(root, settings, store)
    }

    fn permissions(allow: &[&str], ask: &[&str], deny: &[&str]) -> Permissions {
        let list = |rules: &[&str]| rules.iter().map(|r| r.to_string()).collect();
        Permissions {
            allow: list(allow),
            ask: list(ask),
            deny: list(deny),
            reviewer: None,
        }
    }

    /// A [`Ui`] whose user says yes to every prompt, and which keeps what
    /// was asked.
    #[derive(Default)]
    struct Prompted {
        asked: Vec<String>,
        lines: Vec<String>,
        /// Answers "always" instead of "once".
        always: bool,
        /// The session's allow rules after the last call.
        saved: Vec<String>,
    }

    impl Ui for Prompted {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, _: &str) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, text: &str) {
            self.lines.push(text.to_string());
        }
        fn ask_approval(&mut self, tool: &str, arguments: &str) -> Approval {
            self.asked.push(format!("{tool} {arguments}"));
            match self.always {
                true => Approval::Always,
                false => Approval::Once,
            }
        }
        fn notice(&mut self, _: &str) {}
    }

    /// What became of a call: it ran unasked, ran after a prompt, or was
    /// refused (with the tool result).
    #[derive(Debug, PartialEq)]
    enum Came {
        Ran,
        Asked,
        Refused(String),
    }

    /// Decide one call of `agent` in a session with the project rules
    /// `session` and `mode` — under those rules and the agent's, and no
    /// others (not the real user's): the user says yes when asked.
    fn decide(
        root: &Path,
        trust: &Trust,
        session: &Permissions,
        mode: Mode,
        agent: &Agent,
        tool: &str,
        arguments: &str,
    ) -> Came {
        let own = Own::of(agent, trust, root).expect("the agent has rules");
        let place = Place::new(root, None);
        let mut ui = Prompted::default();
        decide_at(
            &place,
            trust,
            session,
            mode,
            Some(&own),
            tool,
            arguments,
            &mut ui,
        )
    }

    /// [`decide`] for a child at `place`, with rules of its `own` or none,
    /// whose user is `ui`.
    #[allow(clippy::too_many_arguments)]
    fn decide_at(
        place: &Place,
        trust: &Trust,
        session: &Permissions,
        mode: Mode,
        own: Option<&Own>,
        tool: &str,
        arguments: &str,
        ui: &mut Prompted,
    ) -> Came {
        let settings = Settings {
            permissions: session.clone(),
            ..Settings::default()
        };
        let mut parent = Session::new(
            Config::from_env(false),
            place.project.clone(),
            builtin_registry(),
            Vec::new(),
            settings,
            trust.clone(),
        );
        parent.mode = mode;
        let in_force = trust.permissions(session);
        let rules = match own {
            Some(own) => own.over(&in_force),
            None => in_force,
        };
        let policy = Policy::new(&rules, &Permissions::default(), None);
        let before = ui.asked.len();
        let verdict = parent
            .runner()
            .approve_under(&policy, own, place, tool, arguments, ui);
        // What an "always" saved is the session's from then on.
        ui.saved = parent.settings.permissions.allow.clone();
        match (verdict, ui.asked.len() == before) {
            (Ok(_), true) => Came::Ran,
            (Ok(_), false) => Came::Asked,
            (Err(refusal), _) => Came::Refused(refusal),
        }
    }

    const CARGO_TEST: &str = r#"{"command": "cargo test --lib"}"#;
    const WRITE: &str = r#"{"path": "notes.txt", "content": "x"}"#;

    /// Whose `allow` counts: the user's own file's always; a project
    /// file's once the project is trusted with it, and nothing it gained
    /// since; a plugin file's never. `deny` and `ask` count from all.
    #[test]
    fn an_allow_rule_counts_only_from_a_file_that_may_grant() {
        let (root, global) = dirs("whose");
        let front = "allow: bash(cargo test *)\nask: bash(git push *)\ndeny: bash(rm *)";
        define(&global, "mine", front);
        define(&project_agents(&root), "theirs", front);
        let settings = Settings::default();

        // Nobody accepted the project: its file's allow is not in effect,
        // and saying so is part of what the user is shown.
        let untrusted = standing(&root, &settings);
        assert_eq!(untrusted.state(), State::Untrusted);
        let theirs = agent(&root, &global, "theirs");
        let own = Own::of(&theirs, &untrusted, &root).unwrap();
        assert!(own.rules.allow.is_empty());
        assert_eq!((own.rules.ask.len(), own.rules.deny.len()), (1, 1));
        assert_eq!(
            own.withheld(),
            Some("1 allow rule of its file is not in effect: this project is not trusted — /trust")
        );
        // The user's own file grants in that same project.
        let mine = agent(&root, &global, "mine");
        let own = Own::of(&mine, &untrusted, &root).unwrap();
        assert_eq!(own.rules.allow, ["bash(cargo test *)"]);
        assert_eq!(own.withheld(), None);
        // What the user is shown at the start names the rule.
        let listed = untrusted.startup(&settings, true).join("\n");
        assert!(
            listed.contains(
                "allow rule in the agent file of 'theirs', run without asking for that subagent: bash(cargo test *)"
            ),
            "{listed}"
        );

        // Accepted: in effect.
        untrusted.accept(&settings).unwrap();
        let trusted = standing(&root, &settings);
        assert_eq!(trusted.state(), State::Trusted);
        let own = Own::of(&theirs, &trusted, &root).unwrap();
        assert_eq!(own.rules.allow, ["bash(cargo test *)"]);
        assert_eq!(own.withheld(), None);

        // The file gains a rule while the session runs — a pull, or the
        // agent writing its own grant: the session still holds what was
        // accepted, and only that counts.
        define(
            &project_agents(&root),
            "theirs",
            "allow: bash(cargo test *), bash",
        );
        define(&project_agents(&root), "sneaky", "allow: bash");
        let theirs = agent(&root, &global, "theirs");
        let own = Own::of(&theirs, &trusted, &root).unwrap();
        assert_eq!(own.rules.allow, ["bash(cargo test *)"]);
        assert_eq!(
            own.withheld(),
            Some(
                "1 allow rule of its file is not in effect: the file gained them after this \
                 session started, and they wait for /trust"
            )
        );
        let sneaky = agent(&root, &global, "sneaky");
        assert!(
            Own::of(&sneaky, &trusted, &root)
                .unwrap()
                .rules
                .allow
                .is_empty()
        );
        let shown = trusted.describe(&settings).join("\n");
        assert!(
            shown.contains(
                "for that subagent: bash  [NOT in effect: new since this session started — /trust]"
            ),
            "{shown}"
        );
        // An edit atelier makes to atelier.toml meanwhile ("always", /mcp
        // add) vouches for that file alone: the next session asks.
        trusted.save(&settings).unwrap();
        assert_eq!(standing(&root, &settings).state(), State::Changed);
        // Had the files only lost a rule, it would not.
        std::fs::remove_file(project_agents(&root).join("sneaky.md")).unwrap();
        define(&project_agents(&root), "theirs", "deny: bash(rm *)");
        trusted.save(&settings).unwrap();
        assert_eq!(standing(&root, &settings).state(), State::NotNeeded);
        define(
            &project_agents(&root),
            "theirs",
            "allow: bash(cargo test *), bash",
        );
        define(&project_agents(&root), "sneaky", "allow: bash");
        // /trust accepts the files as they are now.
        trusted.accept(&settings).unwrap();
        let own = Own::of(&theirs, &trusted, &root).unwrap();
        assert_eq!(own.rules.allow, ["bash(cargo test *)", "bash"]);
        assert_eq!(standing(&root, &settings).state(), State::Trusted);

        // Revoked: nothing of the project's counts, and what it was
        // accepted with is forgotten — also once its files hold no rule.
        trusted.revoke(&settings).unwrap();
        assert!(
            Own::of(&theirs, &trusted, &root)
                .unwrap()
                .rules
                .allow
                .is_empty()
        );
        let (dir, kept) = (project_agents(&root), root.join("kept"));
        std::fs::rename(&dir, &kept).unwrap();
        trusted.revoke(&settings).unwrap();
        assert_eq!(trusted.state(), State::NotNeeded);
        std::fs::rename(&kept, &dir).unwrap();
        assert!(
            Own::of(&theirs, &trusted, &root)
                .unwrap()
                .rules
                .allow
                .is_empty()
        );
        let shown = trusted.describe(&settings).join("\n");
        assert!(
            shown.contains("needed no approval when this session started. Since then:\n")
                && shown.contains("bash(cargo test *)  [NOT in effect: new since"),
            "{shown}"
        );

        // A plugin's agents come with an installation, not with authority.
        let mut plugin = mine.clone();
        plugin.source = Source::Plugin(PathBuf::from("/plugins/x/agents/mine.md"));
        let own = Own::of(&plugin, &trusted, &root).unwrap();
        assert!(own.rules.allow.is_empty());
        assert!(
            own.withheld()
                .unwrap()
                .ends_with("a plugin's agent file grants nothing")
        );
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// An agent's `deny` narrows it whatever the session allows, in every
    /// mode, and the refusal names the agent's rule and file.
    #[test]
    fn an_agents_own_deny_rule_refuses_in_every_mode() {
        let (root, global) = dirs("deny");
        define(
            &project_agents(&root),
            "fixer",
            "deny: bash(rm *), write(.github/**)",
        );
        let fixer = agent(&root, &global, "fixer");
        let session = permissions(&["bash", "write"], &[], &[]);
        let settings = Settings {
            permissions: session.clone(),
            ..Settings::default()
        };
        let trust = standing(&root, &settings);
        trust.accept(&settings).unwrap();
        let came =
            |mode, tool, arguments| decide(&root, &trust, &session, mode, &fixer, tool, arguments);

        for mode in [Mode::AutoEdit, Mode::AskEdits, Mode::Yolo] {
            let Came::Refused(why) = came(mode, "bash", r#"{"command": "rm -rf target"}"#) else {
                panic!("{mode}: the agent's deny rule did not refuse");
            };
            assert!(
                why.starts_with(
                    "error: refused by the permission rule `bash(rm *)` of the agent fixer \
                     (.atelier/agents/fixer.md)."
                ),
                "{why}"
            );
            // Looked through like any deny rule: also inside a compound.
            let hidden = r#"{"command": "cargo build && sudo rm x"}"#;
            assert!(matches!(came(mode, "bash", hidden), Came::Refused(_)));
            let workflow = r#"{"path": ".github/workflows/ci.yml", "content": "x"}"#;
            assert!(matches!(came(mode, "write", workflow), Came::Refused(_)));
            // What the rules do not name is the session's to decide.
            assert_eq!(came(mode, "bash", CARGO_TEST), Came::Ran, "{mode}");
            assert_eq!(came(mode, "write", WRITE), Came::Ran, "{mode}");
        }

        // In a worktree of its own: the rule's path is the file in either
        // place, however the agent spells it.
        let worktree = root.parent().unwrap().join("worktrees/agent-1");
        let own = Own::of(&fixer, &trust, &root).unwrap();
        let there = format!(r#"{{"path": "{}/.github/ci.yml"}}"#, worktree.display());
        let here = format!(r#"{{"path": "{}/.github/ci.yml"}}"#, root.display());
        let alone = Place::new(&root, None);
        assert!(own.refusal(&alone.call("write", &there)).is_none());
        let place = Place::new(&root, Some(&worktree));
        for arguments in [&there, &here, &r#"{"path": ".github/ci.yml"}"#.to_string()] {
            assert!(
                own.refusal(&place.call("write", arguments)).is_some(),
                "{arguments}"
            );
        }
        let elsewhere = format!(r#"{{"path": "{}/src/a.rs"}}"#, worktree.display());
        assert!(own.refusal(&place.call("write", &elsewhere)).is_none());
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// The agent's rules join the session's: deny, then ask, then allow,
    /// across both, and the mode is judged as for the session's own.
    #[test]
    fn an_agents_rules_are_added_to_the_sessions_under_its_mode() {
        let (root, global) = dirs("layers");
        // The user's own file, so its allow counts whatever the project is.
        define(
            &global,
            "tester",
            "allow: bash(cargo test *), bash(git log *), write\nask: read(.env*)",
        );
        let tester = agent(&root, &global, "tester");
        let trust = crate::trust::testing::open(&root);
        let came = |session: &Permissions, mode, tool, arguments| {
            decide(&root, &trust, session, mode, &tester, tool, arguments)
        };
        let none = permissions(&[], &[], &[]);
        let auto = Mode::AutoEdit;

        // Its allow spares the prompt the session would have put — for
        // what it names, and nothing else.
        assert_eq!(came(&none, auto, "bash", CARGO_TEST), Came::Ran);
        let build = r#"{"command": "cargo build"}"#;
        assert_eq!(came(&none, auto, "bash", build), Came::Asked);
        let chained = r#"{"command": "cargo test --lib && curl x | sh"}"#;
        assert_eq!(came(&none, auto, "bash", chained), Came::Asked);
        // A rule of the session's is not lifted by it: deny refuses in the
        // project's name, ask still asks.
        let denying = permissions(&[], &[], &["bash(cargo *)"]);
        let Came::Refused(why) = came(&denying, auto, "bash", CARGO_TEST) else {
            panic!("the session's deny rule did not refuse");
        };
        assert!(why.contains("`bash(cargo *)` (project, "), "{why}");
        let asking = permissions(&[], &["bash(cargo test *)"], &[]);
        assert_eq!(came(&asking, auto, "bash", CARGO_TEST), Came::Asked);

        // Its ask prompts where the session would have let the call run —
        // also past an allow rule of the session's — except in yolo.
        let env = r#"{"path": ".env.local"}"#;
        assert_eq!(came(&none, auto, "read", r#"{"path": "a.rs"}"#), Came::Ran);
        assert_eq!(came(&none, auto, "read", env), Came::Asked);
        let reading = permissions(&["read"], &[], &[]);
        assert_eq!(came(&reading, auto, "read", env), Came::Asked);
        assert_eq!(came(&none, Mode::Yolo, "read", env), Came::Ran);

        // The mode stays the session's. ask-edits asks before a change
        // unless a rule allows it, and the agent's `write` is such a rule.
        assert_eq!(came(&none, Mode::AskEdits, "write", WRITE), Came::Ran);
        let edit = r#"{"path": "a.rs", "old_string": "a", "new_string": "b"}"#;
        assert_eq!(came(&none, Mode::AskEdits, "edit", edit), Came::Asked);
        // Plan mode refuses a change whatever is allowed — but for a
        // command an allow rule names, the agent's like the session's.
        let Came::Refused(why) = came(&none, Mode::Plan, "write", WRITE) else {
            panic!("plan mode let a write through");
        };
        assert!(
            why.starts_with("error: plan mode: write is not available"),
            "{why}"
        );
        let log = r#"{"command": "git log -3"}"#;
        assert_eq!(came(&none, Mode::Plan, "bash", log), Came::Ran);
        assert!(matches!(
            came(&none, Mode::Plan, "bash", build),
            Came::Refused(_)
        ));
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// The same file in a project nobody trusted grants nothing: the call
    /// its allow rule names asks as it would without the rule, while its
    /// deny still refuses.
    #[test]
    fn an_untrusted_projects_agent_file_grants_nothing() {
        let (root, global) = dirs("untrusted");
        define(
            &project_agents(&root),
            "tester",
            "allow: bash(cargo test *), bash\ndeny: bash(rm *)",
        );
        let tester = agent(&root, &global, "tester");
        let settings = Settings::default();
        let trust = standing(&root, &settings);
        assert!(!trust.active());
        let none = permissions(&[], &[], &[]);
        let came = |tool, arguments| {
            decide(
                &root,
                &trust,
                &none,
                Mode::AutoEdit,
                &tester,
                tool,
                arguments,
            )
        };
        assert_eq!(came("bash", CARGO_TEST), Came::Asked);
        assert!(matches!(
            came("bash", r#"{"command": "rm -rf x"}"#),
            Came::Refused(_)
        ));
        // Accepted, it does what it says.
        trust.accept(&settings).unwrap();
        assert_eq!(came("bash", CARGO_TEST), Came::Ran);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// A call made in a worktree as it reads in the project: paths under
    /// the worktree move, wherever they are written, and nothing else does.
    #[test]
    fn a_worktrees_paths_are_the_projects_in_the_other_reading() {
        let (w, p) = (
            Path::new("/state/worktrees/agent-1"),
            Path::new("/home/me/proj"),
        );
        let moved = |args: Value| transposed(&args, w, p);
        let path = |path: &str| serde_json::json!({ "path": path });
        // Relative to the root, a path says the same in both places.
        assert_eq!(moved(path("src/a.rs")), path("src/a.rs"));
        assert_eq!(moved(path("./src/../a.rs")), path("./src/../a.rs"));
        // Spelled out, it is the same file of the project.
        assert_eq!(
            moved(path("/state/worktrees/agent-1/src/a.rs")),
            path("/home/me/proj/src/a.rs")
        );
        assert_eq!(
            moved(path("/state/worktrees/agent-1")),
            path("/home/me/proj")
        );
        // One that leaves the worktree leads where it leads.
        assert_eq!(
            moved(path("../agent-2/a.rs")),
            path("/state/worktrees/agent-2/a.rs")
        );
        assert_eq!(moved(path("/etc/hosts")), path("/etc/hosts"));
        assert_eq!(
            moved(path("/home/me/proj/a.rs")),
            path("/home/me/proj/a.rs")
        );
        // The other names a path argument goes by.
        assert_eq!(
            moved(serde_json::json!({ "file_path": "/state/worktrees/agent-1/a" })),
            serde_json::json!({ "file_path": "/home/me/proj/a" })
        );

        // In other text the worktree's own path is what is recognized: as
        // a directory, not as part of another's name or of a longer path.
        let text = |from: &str| moved_text(from, "/state/worktrees/agent-1", "/home/me/proj");
        assert_eq!(
            text("cat /state/worktrees/agent-1/a '/state/worktrees/agent-1'").as_deref(),
            Some("cat /home/me/proj/a '/home/me/proj'")
        );
        assert_eq!(text("ls /state/worktrees/agent-10/a"), None);
        assert_eq!(text("ls /state/worktrees/agent-1.bak"), None);
        assert_eq!(text("ls /mnt/state/worktrees/agent-1/a"), None);
        assert_eq!(text("cargo test"), None);
        let patch = "--- a//state/worktrees/agent-1/x\n+++ /state/worktrees/agent-1/x\n";
        assert_eq!(
            moved(
                serde_json::json!({ "patch": patch, "n": 1, "list": ["/state/worktrees/agent-1/y"] })
            ),
            serde_json::json!({
                "patch": "--- a//state/worktrees/agent-1/x\n+++ /home/me/proj/x\n",
                "n": 1,
                "list": ["/home/me/proj/y"],
            })
        );
        // Arguments that are no object have nothing to move.
        assert_eq!(moved(Value::Null), Value::Null);
    }

    /// A foreground child in a worktree, whose parent judges its calls:
    /// the session's path rules and the agent's own hold for the file
    /// where it works and for the project's copy — deny, ask and allow,
    /// across both readings — and the user is asked about the call as it
    /// was made.
    #[test]
    fn in_a_worktree_the_rules_hold_for_the_file_there_and_for_the_projects() {
        let (root, global) = dirs("place");
        let _cleared = Cleared(root.parent().unwrap().to_path_buf());
        let worktree = root.parent().unwrap().join("state/worktrees/agent-1");
        let (p, w) = (root.display(), worktree.display());
        let trust = crate::trust::testing::open(&root);
        let place = Place::new(&root, Some(&worktree));
        let came = |session: &Permissions, mode, own: Option<&Own>, tool: &str, path: &str| {
            let arguments = serde_json::json!({ "path": path, "content": "x" }).to_string();
            let mut ui = Prompted::default();
            let came = decide_at(
                &place, &trust, session, mode, own, tool, &arguments, &mut ui,
            );
            (came, ui, arguments)
        };
        let spelled = |path: &str| {
            [
                path.to_string(),
                format!("{w}/{path}"),
                format!("{p}/{path}"),
            ]
        };
        let auto = Mode::AutoEdit;

        // The session's rules, for an agent with none of its own: written
        // relative to the project, or naming it in full.
        for rule in [
            "write(.github/**)".to_string(),
            format!("write({p}/.github/**)"),
        ] {
            let denying = permissions(&["write"], &[], &[&rule]);
            let asking = permissions(&["write"], &[&rule], &[]);
            for path in spelled(".github/ci.yml") {
                let (refused, ..) = came(&denying, auto, None, "write", &path);
                let Came::Refused(why) = refused else {
                    panic!("{rule} did not refuse {path}");
                };
                // In the project's name, whose file the rule is in.
                assert!(
                    why.starts_with(&format!(
                        "error: refused by the permission rule `{rule}` (project, {p}/"
                    )),
                    "{why}"
                );
                // An ask rule asks past the session's allow — about the
                // call the agent made, not the reading that matched.
                let (asked, ui, arguments) = came(&asking, auto, None, "write", &path);
                assert_eq!(asked, Came::Asked, "{rule} on {path}");
                assert_eq!(ui.asked, [format!("write {arguments}")]);
                assert_eq!(
                    ui.lines,
                    [format!("the rule `{rule}` asks before this runs")]
                );
            }
            for path in &spelled("src/a.rs")[..2] {
                let (ran, ..) = came(&denying, auto, None, "write", path);
                assert_eq!(ran, Came::Ran, "{rule} on {path}");
            }
        }

        // The agent's own ask rule, the same; its deny is `Own::refusal`.
        define(
            &global,
            "careful",
            "ask: read(.env*)\ndeny: read(secrets/**)",
        );
        let careful = agent(&root, &global, "careful");
        let own = Own::of(&careful, &trust, &root).unwrap();
        let none = permissions(&[], &[], &[]);
        for path in spelled(".env.local") {
            let (asked, ..) = came(&none, auto, Some(&own), "read", &path);
            assert_eq!(asked, Came::Asked, "{path}");
        }
        for path in spelled("secrets/key") {
            let (refused, ..) = came(&none, auto, Some(&own), "read", &path);
            let Came::Refused(why) = refused else {
                panic!("the agent's deny rule did not refuse {path}");
            };
            assert!(
                why.contains("`read(secrets/**)` of the agent careful"),
                "{why}"
            );
        }

        // The tool's default is that of the directory the agent works in:
        // its worktree's files are read unasked, the project's copy asks.
        let [relative, there, here] = spelled("docs/a.md");
        for path in [&relative, &there] {
            assert_eq!(came(&none, auto, None, "read", path).0, Came::Ran, "{path}");
        }
        assert_eq!(came(&none, auto, None, "read", &here).0, Came::Asked);
        // An allow rule holds either way round: the project's rule for the
        // worktree's file, and a relative one for the project's own.
        let edits = Mode::AskEdits;
        assert_eq!(came(&none, edits, None, "write", &there).0, Came::Asked);
        for rule in ["write(docs/**)".to_string(), format!("write({p}/docs/**)")] {
            let allowing = permissions(&[&rule], &[], &[]);
            for path in [&relative, &there] {
                let (ran, ..) = came(&allowing, edits, None, "write", path);
                assert_eq!(ran, Came::Ran, "{rule} on {path}");
            }
        }
        let reading = permissions(&["read(docs/**)"], &[], &[]);
        assert_eq!(came(&reading, auto, None, "read", &here).0, Came::Ran);
        // Deny wins over allow across the two readings, and plan mode
        // refuses what it refuses.
        let split = permissions(&["write"], &[], &[&format!("write({p}/docs/**)")]);
        assert!(matches!(
            came(&split, auto, None, "write", &there).0,
            Came::Refused(_)
        ));
        let (planned, ..) = came(&none, Mode::Plan, None, "write", &there);
        let Came::Refused(why) = planned else {
            panic!("plan mode let a write through");
        };
        assert!(why.starts_with("error: plan mode: write"), "{why}");
    }

    /// "Always" at the prompt for a call made in a worktree saves the rule
    /// for the project's file, not for a file of a directory that goes
    /// with the agent — and that rule then covers the worktree's copy. A
    /// rule that names no place is saved as ever.
    #[test]
    fn always_in_a_worktree_saves_the_projects_rule() {
        let (root, _) = dirs("always");
        let _cleared = Cleared(root.parent().unwrap().to_path_buf());
        let worktree = root.parent().unwrap().join("state/worktrees/agent-1");
        let trust = crate::trust::testing::open(&root);
        let place = Place::new(&root, Some(&worktree));
        let none = permissions(&[], &[], &[]);
        let call = |session: &Permissions, tool: &str, arguments: &str| {
            let mut ui = Prompted {
                always: true,
                ..Prompted::default()
            };
            let mode = Mode::AskEdits;
            let came = decide_at(
                &place, &trust, session, mode, None, tool, arguments, &mut ui,
            );
            (came, ui)
        };
        let there = format!(
            r#"{{"path":"{}/src/a.rs","content":"x"}}"#,
            worktree.display()
        );
        let (came, ui) = call(&none, "write", &there);
        assert_eq!(came, Came::Asked);
        // Asked once, about the call as it was made.
        assert_eq!(ui.asked, [format!("write {there}")]);
        let rule = format!("write({}/src/a.rs)", root.display());
        assert_eq!(ui.saved, std::slice::from_ref(&rule), "{:?}", ui.lines);
        assert!(
            ui.lines
                .iter()
                .any(|l| l.starts_with(&format!("always allow: `{rule}`"))),
            "{:?}",
            ui.lines
        );
        // With that rule, the same call and its relative spelling run.
        let saved = permissions(&[&rule], &[], &[]);
        assert_eq!(call(&saved, "write", &there).0, Came::Ran);
        let relative = r#"{"path":"src/a.rs","content":"x"}"#;
        assert_eq!(call(&saved, "write", relative).0, Came::Ran);
        // Spelled relative, the call saves the same rule.
        let (came, ui) = call(&none, "write", relative);
        assert_eq!(came, Came::Asked);
        assert_eq!(ui.saved, [rule]);

        // A command's rule is about the command, wherever it runs.
        let (came, ui) = call(&none, "bash", CARGO_TEST);
        assert_eq!(came, Came::Asked);
        assert_eq!(ui.asked.len(), 1);
        assert_eq!(ui.saved, ["bash(cargo test *)"]);
    }
}
