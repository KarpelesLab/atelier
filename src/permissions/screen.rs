//! What a tool that comes to files of its own leaves out.
//!
//! `grep`, `glob`, `ls` and `tree` are judged on the path they start from,
//! and what they come to below it is not known until they run. A deny rule
//! that names paths below the start — `grep(*.pem)` names a file in any
//! directory — used to refuse the whole call for that. Here is the other
//! half of the answer: the call runs, and a [`Screen`] stands between the
//! tool and the paths the rules keep from it. A path it hides is not
//! opened, not listed and not matched, a directory it hides is not entered,
//! and the result says how many paths were left out and by which rule
//! ([`Screen::note`]).
//!
//! What a screen holds, for a call of a tool from a starting path
//! ([`Policy::screen`]):
//!
//! - the tool's own **deny** rules with a path pattern;
//! - for `grep`, which shows what files hold, the **deny** and **ask**
//!   rules of `read` with a path pattern: a file `read` may not open — or
//!   may open only once the user has said so — is not shown line by line
//!   by a search either.
//!
//! A rule that matches the starting path itself is not on the screen: it
//! decided the call ([`Policy::decide`]) — a deny refused it, and an ask
//! was put to the user, whose yes covers what the call was pointed at.
//!
//! # Tools that pick the files they show
//!
//! A search is not the only call that comes to files nobody named.
//! `symbols` quotes the line a name is declared on, wherever that is, and
//! a `node` script reads whatever path it works out: the rules can decide
//! such a call on what it is pointed at ([`Policy::decide`] holds `read`'s
//! rules against that), and not on the files it then comes to. For a call of one of these tools ([`READERS`]) the
//! screen holds every **deny** rule of `read` with a path pattern and —
//! outside `yolo` — every **ask** rule of `read` ([`Policy::kept_from_readers`]): the
//! tool asks it about each file before opening it ([`Screen::hides_file`]),
//! and says after its result what was left out. What the call was pointed
//! at stays open to an ask rule: the user was asked about that, and said
//! yes.
//!
//! Whatever reads the project's files with no call behind it at all — the
//! context gathered before a turn — holds itself to the same rules, as the
//! project's and the user's files have them ([`ambient`]). So does a tool
//! that is run with no session to lend it a screen.
//!
//! The tool's own **ask** rules are not on it either. One that reaches
//! below the start asks once for the call, saying so; approved, the call
//! reads what the rule names. And in `yolo` mode, where an ask rule stands
//! for a yes, `read`'s are not on it.
//!
//! # Who applies it
//!
//! Whoever runs the tool, from the rules in its own hands at that moment
//! (`ToolRunner::exec_only`, the calls of `agent::batch`). The decision
//! that goes with it — a deny rule that only reaches below the start does
//! not refuse — is [`Runs::Here`](super::Runs::Here), and is taken only by
//! a caller that runs the call itself under the screen of the same rules —
//! or that hands the screen to whoever runs it: a subagent's search is
//! decided by its parent, and runs under the screen its parent made of the
//! rules it decided by ([`Screen::and`], [`Screen::moved`] and — for a
//! subagent in a process of its own — [`Screen::wire`]; see
//! `agent::subagent`). A call decided for a runner that cannot be handed
//! one (a tool of a CLI backend's own) is judged whole, as before.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use globset::{GlobBuilder, GlobMatcher};

use super::{
    Entry, FOLD_CASE, Mode, Policy, Reach, Runs, Spot, Subject, WALK_TOOLS, json_pattern, led_to,
    shown,
};
use crate::settings::{Permissions, Settings};

/// Why a rule keeps a path out of a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// A deny rule of the tool, or of `read`.
    Denied,
    /// An ask rule of `read`: reading the file asks first, and a search
    /// asks nobody.
    Asks,
}

/// One rule on a [`Screen`].
struct Hidden {
    /// The paths the rule names: its glob, and — a pattern naming a
    /// directory covers what is under it — everything below a match.
    matchers: Vec<GlobMatcher>,
    /// The rule and where it is from, as a refusal names it.
    rule: String,
    why: Why,
    /// How many paths it kept out of this walk.
    count: AtomicUsize,
    /// For a rule read somewhere else than where the walk runs
    /// ([`Screen::moved`]): a path under the first directory is held
    /// against the rule as the same path under the second.
    moved: Option<(PathBuf, PathBuf)>,
    /// For a walk that starts through a symlink: the start as the call
    /// wrote it, and where that leads. A path under the first is held
    /// against the rule under the second as well — the walk follows no
    /// link below its start, so that is where the file is.
    led: Option<(PathBuf, PathBuf)>,
    /// What the rule does not hide although it names it: the paths the
    /// call was pointed at, and what is below them, when the rule is one
    /// that asks — the user was asked, and the call runs on their yes.
    open: Vec<PathBuf>,
}

/// `path` under `to`, when it is under `from`.
fn under(path: &Path, (from, to): &(PathBuf, PathBuf)) -> Option<PathBuf> {
    let below = path.strip_prefix(from).ok()?;
    Some(match below.as_os_str().is_empty() {
        true => to.clone(),
        false => to.join(below),
    })
}

impl Hidden {
    /// Whether the rule names `path`, as the walk came to it.
    fn names(&self, path: &Path) -> bool {
        let there = self.moved.as_ref().and_then(|moved| under(path, moved));
        let path = there.as_deref().unwrap_or(path);
        if self.open.iter().any(|open| path.starts_with(open)) {
            return false;
        }
        let real = self.led.as_ref().and_then(|led| under(path, led));
        (self.matchers.iter())
            .any(|m| m.is_match(path) || real.as_deref().is_some_and(|real| m.is_match(real)))
    }

    /// The rule `rule`, which names the paths `globs` match — as a deny or
    /// an ask rule is read ([`Policy::restricting`]). `None` when one of
    /// them is no glob: a rule that names half of what it says is not put
    /// up as if it named all of it.
    fn built(globs: &[String], rule: String, why: Why) -> Option<Hidden> {
        let matchers: Vec<GlobMatcher> = globs
            .iter()
            .filter_map(|g| {
                GlobBuilder::new(g)
                    .literal_separator(true)
                    .case_insensitive(FOLD_CASE)
                    .build()
                    .ok()
            })
            .map(|g| g.compile_matcher())
            .collect();
        (!matchers.is_empty() && matchers.len() == globs.len()).then_some(Hidden {
            matchers,
            rule,
            why,
            count: AtomicUsize::new(0),
            moved: None,
            led: None,
            open: Vec::new(),
        })
    }
}

/// The paths the permission rules keep out of one call of a directory tool
/// (see the module docs). Shared with the walk's filter, which runs where
/// the walk does.
pub struct Screen {
    rules: Vec<Hidden>,
}

impl std::fmt::Debug for Screen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.rules()).finish()
    }
}

impl Screen {
    /// Whether `path` — absolute, as the walk came to it — is left out.
    /// Counts it against the rule that says so.
    pub fn hides(&self, path: &Path) -> bool {
        let hit = self.rules.iter().find(|rule| rule.names(path));
        if let Some(rule) = hit {
            rule.count.fetch_add(1, Ordering::Relaxed);
        }
        hit.is_some()
    }

    /// The rule that keeps back the file at `path`, a path that no walk
    /// came to: one a tool was given, or found named somewhere. It is held
    /// against the rules as it is spelled and as where it leads — a
    /// symlink on the way is followed, as [`Policy::decide`] follows it.
    ///
    /// Such a path may be spelled with a `.` or a `..` in it (a checker
    /// prints `./src/a.c`, a file imports `../keys/a`): it is also held
    /// against the rules as those read without the file system.
    fn keeps(&self, path: &Path) -> Option<&Hidden> {
        let named = |path: &Path| self.rules.iter().find(|rule| rule.names(path));
        named(path)
            .or_else(|| named(&crate::tools::normalize(path)))
            .or_else(|| named(&led_to(path)?))
    }

    /// [`hides`](Self::hides), for a file no walk came to (see
    /// [`keeps`](Self::keeps)). To be asked before the file is opened.
    pub fn hides_file(&self, path: &Path) -> bool {
        let hit = self.keeps(path);
        if let Some(rule) = hit {
            rule.count.fetch_add(1, Ordering::Relaxed);
        }
        hit.is_some()
    }

    /// The rule that keeps back the file at `path`, as a note names it:
    /// `` `read(.env*)` (project, /work/proj/atelier.toml) ``. For a
    /// refusal in the caller's own words; nothing is counted.
    pub fn keeper(&self, path: &Path) -> Option<&str> {
        self.keeps(path).map(|rule| rule.rule.as_str())
    }

    /// Why the file at `path` is kept back, for whoever asked for that one
    /// file: the words of [`note`](Self::note), about it alone. `who` is
    /// what asked — "a script" — which an ask rule cannot ask for. Nothing
    /// is counted: the answer is the telling.
    pub fn refusal(&self, path: &Path, who: &str) -> Option<String> {
        let rule = self.keeps(path)?;
        Some(match rule.why {
            Why::Denied => format!(
                "left out by the permission rule {}. The user has ruled it out: do not go \
                 after it another way.",
                rule.rule
            ),
            Why::Asks => format!(
                "left out: the permission rule {} asks before it is read, and {who} asks \
                 nobody. Read it with `read` and the user is asked.",
                rule.rule
            ),
        })
    }

    /// What to add to the tool's result: one line for each rule that kept
    /// something out, saying how much and what to make of it. `None` when
    /// the walk came to nothing the rules name.
    pub fn note(&self) -> Option<String> {
        let lines: Vec<String> = (self.rules.iter())
            .filter_map(|rule| {
                let paths = match rule.count.load(Ordering::Relaxed) {
                    0 => return None,
                    1 => "1 path".to_string(),
                    n => format!("{n} paths"),
                };
                Some(match rule.why {
                    Why::Denied => format!(
                        "[{paths} left out by the permission rule {}. The user has ruled them \
                         out: do not go after them another way.]",
                        rule.rule
                    ),
                    Why::Asks => format!(
                        "[{paths} left out: the permission rule {} asks before they are read, \
                         and a search asks nobody. Read one with `read` and the user is asked.]",
                        rule.rule
                    ),
                })
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// The rules on the screen, for `permissions check`.
    pub(super) fn rules(&self) -> impl Iterator<Item = &str> {
        self.rules.iter().map(|rule| rule.rule.as_str())
    }

    /// Two screens as one: what either hides is hidden, and a path both
    /// name is counted against `first`'s rule.
    pub fn and(first: Option<Screen>, second: Option<Screen>) -> Option<Screen> {
        match (first, second) {
            (Some(mut first), Some(second)) => {
                first.rules.extend(second.rules);
                Some(first)
            }
            (first, second) => first.or(second),
        }
    }

    /// This screen — made of rules as they read in the directory `to` —
    /// for a walk that runs in `from`, a checkout of the same tree
    /// somewhere else (a subagent's worktree and the project): a path
    /// under `from` is hidden when the rules name the same path under
    /// `to`. Any other path is held against them as it is.
    pub fn moved(mut self, from: &Path, to: &Path) -> Self {
        for rule in &mut self.rules {
            rule.moved = Some((from.to_path_buf(), to.to_path_buf()));
        }
        self
    }

    /// This screen with its rules said to be from `source`, in place of
    /// the settings file they are taken to be written in: an agent's own
    /// rules are in its file.
    pub fn from_source(mut self, source: &str) -> Self {
        for rule in &mut self.rules {
            if let Some(at) = rule.rule.rfind("` (") {
                rule.rule = format!("{}` ({source})", &rule.rule[..at]);
            }
        }
        self
    }

    /// The screen as JSON, for the process that runs the call when that is
    /// another one than decided it (see [`Screen::from_wire`]). What was
    /// counted stays here: the walk has not run.
    pub fn wire(&self) -> serde_json::Value {
        let rules: Vec<serde_json::Value> = (self.rules.iter())
            .map(|rule| {
                let globs: Vec<&str> = rule.matchers.iter().map(|m| m.glob().glob()).collect();
                serde_json::json!({
                    "globs": globs,
                    "rule": rule.rule,
                    "asks": rule.why == Why::Asks,
                    "moved": rule.moved.as_ref().map(|(from, to)| [from, to]),
                    "led": rule.led.as_ref().map(|(from, to)| [from, to]),
                    "open": rule.open,
                })
            })
            .collect();
        rules.into()
    }

    /// The screen [`wire`](Self::wire) wrote. `None` for anything else —
    /// a rule left out would be a path shown, so the whole of it is
    /// refused, and whoever was handed it must not run the call.
    pub fn from_wire(wire: &serde_json::Value) -> Option<Screen> {
        let rules = wire.as_array()?.iter().map(|rule| {
            let globs: Option<Vec<String>> = (rule["globs"].as_array()?.iter())
                .map(|g| g.as_str().map(str::to_string))
                .collect();
            let why = match rule["asks"].as_bool()? {
                true => Why::Asks,
                false => Why::Denied,
            };
            let mut hidden = Hidden::built(&globs?, rule["rule"].as_str()?.to_string(), why)?;
            // A pair of paths, or nothing: anything else is not a screen.
            let pair = |pair: &serde_json::Value| match pair {
                serde_json::Value::Null => Some(None),
                pair => Some(Some((
                    PathBuf::from(pair[0].as_str()?),
                    PathBuf::from(pair[1].as_str()?),
                ))),
            };
            hidden.moved = pair(&rule["moved"])?;
            hidden.led = pair(&rule["led"])?;
            hidden.open = match &rule["open"] {
                serde_json::Value::Null => Vec::new(),
                open => (open.as_array()?.iter())
                    .map(|path| path.as_str().map(PathBuf::from))
                    .collect::<Option<_>>()?,
            };
            Some(hidden)
        });
        let rules: Vec<Hidden> = rules.collect::<Option<_>>()?;
        (!rules.is_empty()).then_some(Screen { rules })
    }
}

/// The tools that open files to show what they hold, other than `read`
/// and the directory tools: a call of one is decided on what it is pointed
/// at, and most come to other files on their own (see the module docs).
/// The media tools come to none, and ask all the same before opening the
/// one they were given: a tool is not always run by a session that decided
/// the call. `skill` returns files of a skill's directory, which no rule
/// of its own decides.
const READERS: &[&str] = &[
    "symbols",
    "node",
    "semantic_search",
    "skill",
    "ocr",
    "depth",
    "transcribe",
    "isolate_voice",
    "image_edit",
    "video_generate",
];

/// Whether `tool` is one whose calls may have a screen: a directory tool,
/// or one that picks the files it shows.
pub fn applies(tool: &str) -> bool {
    WALK_TOOLS.contains(&tool) || READERS.contains(&tool)
}

/// What `read`'s rules keep from whatever reads the files of the project
/// at `root` with no call of the model's to decide: the rules of the
/// project's file and of the user's, as they are on disk. A project's deny
/// and ask rules count whether or not it is trusted, as they do for a
/// call. Nobody is asked here, so an ask rule keeps its files back like a
/// deny rule, in every mode.
pub fn ambient(root: &Path) -> Option<Screen> {
    // A file that does not parse was reported when the session started,
    // and gives the session no rules either.
    let settings = Settings::load(root).unwrap_or_default();
    let rules = Permissions {
        allow: Vec::new(),
        ask: settings.permissions.ask,
        deny: settings.permissions.deny,
        reviewer: None,
    };
    let policy = match cfg!(test) {
        // The rules of whoever runs the tests are not the tests'.
        true => Policy::new(&rules, &Permissions::default(), None),
        false => Policy::load(&rules),
    };
    policy.kept_from_readers(root, true, &[])
}

impl Policy {
    /// What a call of the directory tool `tool` with `args` must leave out
    /// when it runs in `mode` (see the module docs); `None` for another
    /// tool, a call pointed at a file, and where no rule names a path.
    pub fn screen(
        &self,
        tool: &str,
        args: &serde_json::Value,
        root: &Path,
        mode: Mode,
    ) -> Option<Screen> {
        if !applies(tool) {
            return None;
        }
        if READERS.contains(&tool) {
            let subject = Subject::of(tool, args, root);
            let pointed: Vec<Spot> = shown(tool, args, root, Runs::Here, &subject)
                .into_iter()
                .map(|(spot, _)| spot)
                .collect();
            // In `yolo` an ask rule is a yes, here as for `read` itself.
            return self.kept_from_readers(root, mode != Mode::Yolo, &pointed);
        }
        let Subject::Walk {
            start, led, reach, ..
        } = Subject::of(tool, args, root)
        else {
            return None;
        };
        if reach == Reach::Itself {
            return None;
        }
        let mut rules = Vec::new();
        let mut add = |list: &[Entry], named: &str, why: Why| {
            for entry in list.iter().filter(|e| e.rule.names(named)) {
                let Some(pattern) = entry.rule.pattern.as_deref() else {
                    continue;
                };
                // One written for the JSON arguments names no path, and one
                // that matches the start — as written, or where it leads —
                // has decided the call.
                let at_start = [Some(&start), led.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|start| self.names_path(pattern, start, root));
                if json_pattern(pattern) || at_start {
                    continue;
                }
                let rule = format!("`{}` ({})", entry.rule.text, entry.source.describe(root));
                let Some(mut hidden) = Hidden::built(&self.restricting(pattern, root), rule, why)
                else {
                    continue;
                };
                hidden.led = led.clone().map(|led| (start.clone(), led));
                rules.push(hidden);
            }
        };
        add(&self.deny, tool, Why::Denied);
        // `grep` shows what files hold: what `read` may not open, or only
        // after asking, it does not show either.
        if tool == "grep" {
            add(&self.deny, "read", Why::Denied);
            // In `yolo` an ask rule is a yes, here as for `read` itself.
            if mode != Mode::Yolo {
                add(&self.ask, "read", Why::Asks);
            }
        }
        (!rules.is_empty()).then_some(Screen { rules })
    }
}

impl Policy {
    /// What `read`'s rules keep from a reader of the project at `root`
    /// that picks its own files: every deny rule with a path pattern, and
    /// with `asks` every ask rule — for whoever cannot ask, or was not
    /// asked about the files it comes to. `pointed` is what the call was
    /// pointed at: where an ask rule names one of those paths, the user
    /// was asked about it, and the rule does not keep it back — nor what
    /// is below it.
    pub(crate) fn kept_from_readers(
        &self,
        root: &Path,
        asks: bool,
        pointed: &[Spot],
    ) -> Option<Screen> {
        // A rule may spell the project's own path with its links resolved.
        let led = led_to(root).map(|real| (root.to_path_buf(), real));
        let mut rules = Vec::new();
        let mut add = |list: &[Entry], why: Why| {
            for entry in list.iter().filter(|e| e.rule.names("read")) {
                let Some(pattern) = entry.rule.pattern.as_deref() else {
                    continue;
                };
                if json_pattern(pattern) {
                    continue;
                }
                let rule = format!("`{}` ({})", entry.rule.text, entry.source.describe(root));
                let Some(mut hidden) = Hidden::built(&self.restricting(pattern, root), rule, why)
                else {
                    continue;
                };
                hidden.led = led.clone();
                if why == Why::Asks {
                    let asked =
                        |spot: &&Spot| spot.both().any(|path| self.names_path(pattern, path, root));
                    hidden.open = (pointed.iter().filter(asked))
                        .flat_map(Spot::both)
                        .map(Path::to_path_buf)
                        .collect();
                }
                rules.push(hidden);
            }
        };
        add(&self.deny, Why::Denied);
        if asks {
            add(&self.ask, Why::Asks);
        }
        (!rules.is_empty()).then_some(Screen { rules })
    }
}

/// Screens for the tests of the tools.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::settings::Permissions;
    use crate::tools::{Escort, FileState, Tool, ToolCtx};
    use std::path::PathBuf;
    use std::sync::Arc;

    /// The project's `ask` and `deny` rules, as a policy.
    pub(crate) fn policy(ask: &[&str], deny: &[&str]) -> Policy {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        let rules = Permissions {
            allow: Vec::new(),
            ask: list(ask),
            deny: list(deny),
            reviewer: None,
        };
        Policy::new(
            &rules,
            &Permissions::default(),
            Some(PathBuf::from("/home/me")),
        )
    }

    /// A project of the test's own holding `files` (a path and its text),
    /// removed when dropped.
    pub(crate) struct Project(pub(crate) PathBuf);

    impl Project {
        pub(crate) fn with(name: &str, files: &[(&str, &str)]) -> Project {
            let dir = crate::testdir::root()
                .join(format!("atelier-screened-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            for (path, text) in files {
                let file = dir.join(path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
            Project(dir)
        }

        /// What `tool` returns for `args` when a session whose project has
        /// these rules runs it: under their screen.
        pub(crate) fn run(
            &self,
            tool: &dyn Tool,
            args: serde_json::Value,
            ask: &[&str],
            deny: &[&str],
        ) -> String {
            struct Screened(Option<Arc<Screen>>);
            impl Escort for Screened {
                fn screen(&mut self) -> Option<Arc<Screen>> {
                    self.0.clone()
                }
            }
            let screen = policy(ask, deny).screen(tool.name(), &args, &self.0, Mode::AutoEdit);
            let mut fstate = FileState::new();
            let mut ctx = ToolCtx {
                project_root: &self.0,
                fstate: &mut fstate,
                approved: true,
            };
            let out = tool.call_escorted(&mut ctx, args, &mut Screened(screen.map(Arc::new)));
            out.expect("the tool runs").text
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{Project, policy};
    use super::*;
    use serde_json::json;

    const ROOT: &str = "/work/proj";

    fn screen(policy: &Policy, tool: &str, path: Option<&str>) -> Option<Screen> {
        let mut args = json!({ "pattern": "x" });
        if let Some(path) = path {
            args["path"] = json!(path);
        }
        policy.screen(tool, &args, Path::new(ROOT), Mode::AutoEdit)
    }

    /// Which of `paths` (relative to the project) the screen hides.
    fn hidden<'a>(screen: &Screen, paths: &[&'a str]) -> Vec<&'a str> {
        let root = Path::new(ROOT);
        (paths.iter().copied())
            .filter(|path| screen.hides(&root.join(path)))
            .collect()
    }

    #[test]
    fn a_screen_hides_what_the_tools_deny_rules_name() {
        let p = policy(&[], &["grep(*.pem)", "grep(secrets/**)", "tree(build)"]);
        let s = screen(&p, "grep", None).expect("two rules reach below the root");
        assert_eq!(
            hidden(
                &s,
                &[
                    "a.pem",
                    "src/deep/b.pem",
                    "src/a.rs",
                    "secrets",
                    "secrets/keys",
                    "secrets/keys/id",
                    "src/secrets/x",
                    "build",
                ]
            ),
            ["a.pem", "src/deep/b.pem", "secrets/keys", "secrets/keys/id"]
        );
        // A pattern naming a directory covers the directory and what is
        // under it; another tool's rule is another tool's.
        let s = screen(&p, "tree", None).unwrap();
        assert_eq!(
            hidden(&s, &["build", "build/out/a.o", "a.pem", "builder"]),
            ["build", "build/out/a.o"]
        );
        assert!(screen(&p, "ls", None).is_none());
        assert!(screen(&p, "read", None).is_none());
        assert!(screen(&p, "bash", None).is_none());
        // No rule, no screen.
        assert!(screen(&policy(&[], &[]), "grep", None).is_none());
    }

    /// A screen handed to a subagent: the rules as they read in the
    /// project hold for the same paths of its worktree, an agent's own
    /// rules are named as its file's, and the whole of it survives the
    /// way to another process.
    #[test]
    fn a_screen_is_handed_to_whoever_runs_the_call() {
        let (root, tree) = (Path::new(ROOT), Path::new("/trees/agent-1"));
        // The project named outright: nothing of the worktree, as written.
        let outright = policy(&[], &["grep(/work/proj/secrets/**)"]);
        let made = outright.screen("grep", &json!({"pattern": "x"}), tree, Mode::AutoEdit);
        let made = made.expect("a rule with a path");
        assert!(!made.hides(&tree.join("secrets/id")));
        let there = screen(&outright, "grep", None).unwrap().moved(tree, root);
        assert!(there.hides(&tree.join("secrets/id")));
        assert!(there.hides(&root.join("secrets/id")));
        assert!(!there.hides(&tree.join("src/a.rs")));
        assert!(!there.hides(Path::new("/trees/agent-10/secrets/id")));

        // Both readings as one, the first one's rule counted.
        let own = policy(&["read(notes/**)"], &["grep(certs/**)"]);
        let own = screen(&own, "grep", None).unwrap();
        let own = own.from_source("the agent explore, .atelier/agents/explore.md");
        let both = Screen::and(Some(own), Screen::and(None, Some(there))).unwrap();
        assert!(Screen::and(None, None).is_none());
        let seen = |screen: &Screen| {
            let hidden = ["certs/a.pem", "notes/todo", "secrets/id", "src/a.rs"]
                .into_iter()
                .filter(|path| screen.hides(&tree.join(path)))
                .collect::<Vec<_>>();
            (hidden, screen.note().unwrap_or_default())
        };
        assert!(both.hides(&root.join("certs/a.pem")) && both.hides(&root.join("notes/todo")));
        let (hidden, note) = seen(&both);
        assert_eq!(hidden, ["secrets/id"], "the own rules read in the project");
        assert!(
            note.contains("`grep(certs/**)` (the agent explore, .atelier/agents/explore.md)"),
            "{note}"
        );
        assert!(
            note.contains("`read(notes/**)` (the agent explore, "),
            "{note}"
        );
        assert!(
            note.contains("`grep(/work/proj/secrets/**)` (project, "),
            "{note}"
        );

        // Through another process: the same rules, nothing counted yet.
        let wire = both.wire();
        let far = Screen::from_wire(&serde_json::from_str(&wire.to_string()).unwrap());
        let far = far.expect("a screen");
        assert_eq!(far.rules().count(), 3);
        assert_eq!(far.note(), None);
        let (hidden, note) = seen(&far);
        assert_eq!(hidden, ["secrets/id"]);
        assert!(note.starts_with("[1 path left out by the permission rule `grep(/work/proj/"));
        assert!(far.hides(&root.join("notes/todo")));
        assert!(far.note().unwrap().contains("asks before they are read"));
        // What is not a whole screen is none: nothing runs under a part.
        let mut part = wire.clone();
        part[1]["globs"][0] = json!("a{b");
        assert!(Screen::from_wire(&part).is_none());
        part[1] = json!({"rule": "x"});
        assert!(Screen::from_wire(&part).is_none());
        assert!(Screen::from_wire(&json!("screen")).is_none());
        assert!(Screen::from_wire(&json!([])).is_none());
    }

    #[test]
    fn a_rule_that_matches_the_start_is_not_on_the_screen() {
        // Denied at the start: the call is refused, and never gets here. An
        // ask rule there was answered for all the call is pointed at.
        let p = policy(&["read(vault/**)"], &["grep(*.pem)"]);
        let s = screen(&p, "grep", Some("vault/inner")).expect("the deny rule still reaches");
        assert_eq!(
            hidden(&s, &["vault/inner/a.txt", "vault/inner/k.pem"]),
            ["vault/inner/k.pem"]
        );
        // From above it, the ask rule keeps its files out.
        let s = screen(&p, "grep", None).unwrap();
        assert_eq!(
            hidden(&s, &["vault/inner/a.txt", "src/a.rs", "vault"]),
            ["vault/inner/a.txt"]
        );
    }

    #[test]
    fn grep_leaves_out_what_read_may_not_open_and_the_others_do_not() {
        let p = policy(&["read(*.key)"], &["read(.env*)", "read(~/.ssh/**)"]);
        let s = screen(&p, "grep", None).unwrap();
        assert_eq!(
            hidden(
                &s,
                &[
                    ".env",
                    "web/.env.local",
                    "id.key",
                    "src/env.rs",
                    ".environment"
                ]
            ),
            [".env", "web/.env.local", "id.key", ".environment"]
        );
        assert!(s.hides(Path::new("/home/me/.ssh/id_rsa")));
        // Names are not contents: `read` rules say nothing of a listing.
        for tool in ["glob", "ls", "tree"] {
            assert!(screen(&p, tool, None).is_none(), "{tool}");
        }
        // A whole-tool rule names no path, and a pattern written for the
        // JSON arguments names none either.
        let p = policy(&["read"], &["read", "grep(*\"path\":\"vendor*)"]);
        assert!(screen(&p, "grep", Some("src")).is_none());
    }

    #[test]
    fn the_note_says_how_many_paths_which_rule_left_out() {
        let p = policy(&["read(*.key)"], &["grep(*.pem)", "read(.env*)"]);
        let s = screen(&p, "grep", None).unwrap();
        assert_eq!(s.note(), None);
        hidden(&s, &["a.pem", "b/c.pem", ".env", "id.key", "src/a.rs"]);
        assert_eq!(
            s.note().unwrap(),
            "[2 paths left out by the permission rule `grep(*.pem)` (project, \
             /work/proj/atelier.toml). The user has ruled them out: do not go after them \
             another way.]\n\
             [1 path left out by the permission rule `read(.env*)` (project, \
             /work/proj/atelier.toml). The user has ruled them out: do not go after them \
             another way.]\n\
             [1 path left out: the permission rule `read(*.key)` (project, \
             /work/proj/atelier.toml) asks before they are read, and a search asks nobody. \
             Read one with `read` and the user is asked.]"
        );
    }

    #[test]
    fn a_call_pointed_at_a_file_has_no_screen() {
        let project = Project::with("file", &[("notes.txt", "x")]);
        let dir = &project.0;
        let p = policy(&[], &["grep(*.pem)"]);
        let at_file = json!({"path": "notes.txt"});
        assert!(p.screen("grep", &at_file, dir, Mode::AutoEdit).is_none());
        assert!(p.screen("grep", &json!({}), dir, Mode::AutoEdit).is_some());
    }

    /// `yolo` answers every ask with a yes: what `read` would only ask
    /// about is searched. What a rule denies is left out in every mode.
    #[test]
    fn in_yolo_mode_what_read_asks_about_is_not_left_out() {
        let p = policy(&["read(*.key)"], &["read(.env*)"]);
        let root = Path::new(ROOT);
        for mode in [Mode::Plan, Mode::AskEdits, Mode::AutoEdit, Mode::Yolo] {
            let s = p
                .screen("grep", &json!({}), root, mode)
                .expect("a deny rule");
            let hidden = hidden(&s, &["id.key", ".env", "a.txt"]);
            if mode == Mode::Yolo {
                assert_eq!(hidden, [".env"]);
            } else {
                assert_eq!(hidden, ["id.key", ".env"], "{mode}");
            }
        }
    }

    /// A tool that picks the files it shows runs under every rule of
    /// `read` that names a path, whatever it was pointed at — but an ask
    /// rule lets through what the user was asked about.
    #[test]
    fn a_reader_is_kept_from_what_read_may_not_open() {
        let p = policy(
            &["read(*.key)", "read(notes/**)", "grep(asked/**)"],
            &["read(.env*)", "read(vault/**)", "glob(names/**)", "read"],
        );
        let root = Path::new(ROOT);
        let search = json!({"action": "search", "query": "x"});
        let s = p.screen("symbols", &search, root, Mode::AutoEdit).unwrap();
        // `read`'s rules, and no other tool's; one for all of `read` names
        // no path.
        let rules: Vec<&str> = s.rules().collect();
        assert_eq!(rules.len(), 4, "{rules:?}");
        assert!(rules.iter().all(|rule| rule.starts_with("`read(")));
        let files = [
            ".env",
            "web/.env.local",
            "vault/deep/a.rs",
            "id.key",
            "notes/a.md",
            "names/a.rs",
            "asked/a.rs",
            "src/a.rs",
        ];
        let kept = |s: &Screen| -> Vec<&str> {
            (files.iter().copied())
                .filter(|path| s.hides_file(&root.join(path)))
                .collect()
        };
        let all = [
            ".env",
            "web/.env.local",
            "vault/deep/a.rs",
            "id.key",
            "notes/a.md",
        ];
        assert_eq!(kept(&s), all);
        // A walk of the project does not enter a directory a rule names:
        // `vault/**` is what is in `vault`.
        assert!(!s.hides(&root.join("vault")) && s.hides(&root.join("vault/deep")));

        // Each file is told about in the words of the note.
        let why = |s: &Screen, path: &str| s.refusal(&root.join(path), "a script");
        assert_eq!(
            why(&s, ".env").unwrap(),
            "left out by the permission rule `read(.env*)` (project, /work/proj/atelier.toml). \
             The user has ruled it out: do not go after it another way."
        );
        assert_eq!(
            why(&s, "id.key").unwrap(),
            "left out: the permission rule `read(*.key)` (project, /work/proj/atelier.toml) \
             asks before it is read, and a script asks nobody. Read it with `read` and the \
             user is asked."
        );
        assert_eq!(why(&s, "src/a.rs"), None);

        // Pointed at a file an ask rule names, the call was put to the
        // user: that file is open to it, and no other the rule names. What
        // a deny rule names is open to nobody.
        let pointed = |path: &str| json!({"action": "outline", "path": path});
        let s = p.screen("symbols", &pointed("notes/a.md"), root, Mode::AutoEdit);
        let s = s.unwrap();
        assert!(!s.hides_file(&root.join("notes/a.md")));
        assert!(s.hides_file(&root.join("notes/b.md")) && s.hides_file(&root.join("id.key")));
        let s = p.screen("symbols", &pointed(".env"), root, Mode::AutoEdit);
        assert!(s.unwrap().hides_file(&root.join(".env")));
        // In `yolo` an ask rule is a yes.
        let s = p.screen("symbols", &search, root, Mode::Yolo).unwrap();
        assert_eq!(kept(&s), [".env", "web/.env.local", "vault/deep/a.rs"]);

        // The process of a subagent is handed the same screen, with what
        // is open to it.
        let s = p.screen("symbols", &pointed("notes/a.md"), root, Mode::AutoEdit);
        let far = Screen::from_wire(&serde_json::from_str(&s.unwrap().wire().to_string()).unwrap());
        let far = far.expect("a screen");
        assert!(!far.hides_file(&root.join("notes/a.md")));
        assert!(far.hides_file(&root.join("notes/b.md")) && far.hides_file(&root.join(".env")));
        // …and a subagent in a worktree is kept from the same files there.
        let tree = Path::new("/trees/agent-1");
        let there = p.screen("symbols", &pointed("notes/a.md"), root, Mode::AutoEdit);
        let there = there.unwrap().moved(tree, root);
        assert!(there.hides_file(&tree.join("vault/a.rs")));
        assert!(there.hides_file(&tree.join("notes/b.md")));
        assert!(!there.hides_file(&tree.join("notes/a.md")));
        assert!(!there.hides_file(&tree.join("src/a.rs")));

        // No rule of `read` with a path: nothing to keep.
        let none = policy(&["read", "grep(*.pem)"], &["glob(secrets/**)"]);
        assert!(
            none.screen("symbols", &search, root, Mode::AutoEdit)
                .is_none()
        );
        // A tool that is neither a search nor a reader has no screen.
        assert!(
            p.screen("read", &pointed(".env"), root, Mode::AutoEdit)
                .is_none()
        );
    }

    /// A file reached through a symlink is the file the rule names.
    #[cfg(unix)]
    #[test]
    fn a_reader_is_kept_from_a_file_by_any_path_to_it() {
        let project = Project::with("reader-links", &[("vault/key.rs", "x"), ("src/a.rs", "x")]);
        let root = project.0.canonicalize().unwrap();
        std::os::unix::fs::symlink("vault", root.join("door")).unwrap();
        std::os::unix::fs::symlink(root.join("vault/key.rs"), root.join("src/k.rs")).unwrap();
        let p = policy(&[], &["read(vault/**)"]);
        let s = p.kept_from_readers(&root, true, &[]).unwrap();
        for path in ["vault/key.rs", "door/key.rs", "src/k.rs", "door/new.rs"] {
            assert!(s.hides_file(&root.join(path)), "{path}");
            assert!(s.refusal(&root.join(path), "a script").is_some(), "{path}");
        }
        assert!(!s.hides_file(&root.join("src/a.rs")));
    }

    /// What is gathered with no call behind it is held to the rules as
    /// the project's file has them: deny and ask alike, nobody being there
    /// to ask.
    #[test]
    fn what_is_read_unasked_is_held_to_the_rules_on_disk() {
        let project = Project::with(
            "ambient",
            &[(
                "atelier.toml",
                "[permissions]\nallow = [\"read(secrets/**)\"]\n\
                 ask = [\"read(*.key)\"]\ndeny = [\"read(secrets/**)\", \"grep(*.pem)\"]\n",
            )],
        );
        let root = &project.0;
        let s = ambient(root).expect("two rules of `read`");
        assert!(s.hides_file(&root.join("secrets/a")) && s.hides_file(&root.join("id.key")));
        assert!(!s.hides_file(&root.join("a.pem")) && !s.hides_file(&root.join("src/a.rs")));
        let none = Project::with("ambient-none", &[("src/a.rs", "x")]);
        assert!(ambient(&none.0).is_none());
    }
}
