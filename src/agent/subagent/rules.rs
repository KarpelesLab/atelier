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

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::agent::{ToolRunner, Ui};
use crate::agents::{Agent, Source};
use crate::permissions::{self, Decision, Policy};
use crate::settings::Permissions;
use crate::trust::Trust;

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
    /// The directory the agent works in, when that is not the one its
    /// calls are judged against (see [`Own::working_in`]).
    worktree: Option<PathBuf>,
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
        Some(Own {
            agent: agent.name.clone(),
            file,
            rules: Permissions {
                allow,
                ask: agent.rules.ask.clone(),
                deny: agent.rules.deny.clone(),
                reviewer: None,
            },
            deny: Policy::new(&deny, &Permissions::default(), home),
            worktree: None,
            withheld,
        })
    }

    /// These rules for an agent that works in `worktree`, a root of its
    /// own, while its parent judges its calls against the parent's. A path
    /// pattern of a deny rule (`write(.github/**)`) then names the file in
    /// either directory: the agent is to keep off it where it works, and
    /// is not let at the parent's copy instead.
    pub(super) fn working_in(mut self, worktree: Option<&Path>) -> Self {
        self.worktree = worktree.map(Path::to_path_buf);
        self
    }

    /// The tool result for a call one of the agent's own deny rules
    /// refuses; `None` for a call none of them is about. `root` is the
    /// directory the session's rules are read against for this agent.
    pub(super) fn refusal(&self, tool: &str, arguments: &str, root: &Path) -> Option<String> {
        let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
        let roots = [Some(root), self.worktree.as_deref()];
        let verdict = (roots.into_iter().flatten())
            .map(|root| self.deny.decide(tool, &args, root))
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

    /// What to say when some of the file's allow rules do not count.
    pub(super) fn withheld(&self) -> Option<&str> {
        self.withheld.as_deref()
    }
}

impl ToolRunner<'_> {
    /// [`approve`](Self::approve) for a call of a child on a thread or in a
    /// process of its own, which this session — its parent — decides: by
    /// its own rules, with the child's `own` added (see the module docs),
    /// asking its user where they say so.
    pub(super) fn approve_for(
        &mut self,
        own: Option<&Own>,
        name: &str,
        arguments: &str,
        ui: &mut dyn Ui,
    ) -> Result<(), String> {
        let Some(own) = own else {
            return self.approve(name, arguments, ui);
        };
        let session = self.trust.permissions(&self.settings.permissions);
        let policy = Policy::load(&own.over(&session));
        self.approve_under(&policy, own, name, arguments, ui)
    }

    /// [`approve_for`](Self::approve_for) under a given policy: the
    /// session's rules with `own`'s added.
    fn approve_under(
        &mut self,
        policy: &Policy,
        own: &Own,
        name: &str,
        arguments: &str,
        ui: &mut dyn Ui,
    ) -> Result<(), String> {
        if let Some(refusal) = own.refusal(name, arguments, self.root) {
            return Err(refusal);
        }
        let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
        let tool = self.tools.get(name);
        let req = permissions::Request {
            tool: name,
            arguments,
            needs_approval: tool.is_some_and(|t| t.requires_approval_in(&args, self.root)),
            mutates: tool.is_some_and(|t| t.mutates(&args)),
            hook_allowed: false,
            hooks: Some(self.hooks),
        };
        // "Always" still saves to the session's own rules, never the
        // agent's: `settings` is the project's file, the policy is not.
        let (settings, root, mode, trust) = (&mut *self.settings, self.root, self.mode, self.trust);
        match &mut self.reach {
            Some(reach) => reach.host(|host| {
                permissions::approve_with(policy, settings, root, mode, req, trust, Some(host), ui)
            }),
            None => permissions::approve_with(policy, settings, root, mode, req, trust, None, ui),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::agent::{Approval, Session};
    use crate::agents;
    use crate::config::Config;
    use crate::permissions::Mode;
    use crate::settings::Settings;
    use crate::tools::builtin_registry;
    use crate::trust::{State, Store};

    /// A project and a user-global agents directory of the test's own.
    fn dirs(name: &str) -> (PathBuf, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("atl-own-rules-{name}-{}", std::process::id()));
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
            Approval::Once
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
        let settings = Settings {
            permissions: session.clone(),
            ..Settings::default()
        };
        let mut parent = Session::new(
            Config::from_env(false),
            root.to_path_buf(),
            builtin_registry(),
            Vec::new(),
            settings,
            trust.clone(),
        );
        parent.mode = mode;
        let own = Own::of(agent, trust, root).expect("the agent has rules");
        let in_force = trust.permissions(session);
        let policy = Policy::new(&own.over(&in_force), &Permissions::default(), None);
        let mut ui = Prompted::default();
        let verdict = parent
            .runner()
            .approve_under(&policy, &own, tool, arguments, &mut ui);
        match (verdict, ui.asked.is_empty()) {
            (Ok(()), true) => Came::Ran,
            (Ok(()), false) => Came::Asked,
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

        // In a worktree of its own, judged by a parent whose root is the
        // project: the rule's path is the file in either place, however
        // the agent spells it.
        let worktree = root.parent().unwrap().join("worktrees/agent-1");
        let own = Own::of(&fixer, &trust, &root).unwrap();
        let there = format!(r#"{{"path": "{}/.github/ci.yml"}}"#, worktree.display());
        let here = format!(r#"{{"path": "{}/.github/ci.yml"}}"#, root.display());
        assert!(own.refusal("write", &there, &root).is_none());
        let own = own.working_in(Some(&worktree));
        for arguments in [&there, &here, &r#"{"path": ".github/ci.yml"}"#.to_string()] {
            assert!(
                own.refusal("write", arguments, &root).is_some(),
                "{arguments}"
            );
        }
        let elsewhere = format!(r#"{{"path": "{}/src/a.rs"}}"#, worktree.display());
        assert!(own.refusal("write", &elsewhere, &root).is_none());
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
}
