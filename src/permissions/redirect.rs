//! What a `web_fetch` call may do about a redirect.
//!
//! The rules judge the URL a call asks for. A server that answers with a
//! redirect names another one, and following it unseen would make the first
//! approval cover an address nobody approved: a `deny` on a host would be
//! one `302` away from being fetched. So every hop is put to the rules as
//! the `web_fetch` call it amounts to — the same arguments, the new URL —
//! before it is followed:
//!
//! - an **allow** rule covers it (or the mode is `yolo`): it is followed;
//! - a **deny** rule matches: the fetch is refused, naming the address and
//!   the rule;
//! - anything else — an ask rule, or no rule at all — would *ask*, and a
//!   tool's `call` has nobody to ask (the prompt is the loop's, and so are
//!   the hooks and the approval reviewer). The fetch stops there and says
//!   where the redirect leads; the model fetches that address in a call of
//!   its own, which goes through everything a call goes through.
//!
//! Whoever approves a call ([`approve_with`](super::approve_with),
//! [`approve_unattended`](super::approve_unattended)) leaves a
//! [`Clearance`] here for the tool to [`take`]: the rules and the mode the
//! call was approved under. A tool's context has no room for them, and the
//! approval may have happened on another thread than the one the call runs
//! on. A fetch that finds none — it was called without approval, or
//! approved in another process (a subagent run as one) — follows nothing:
//! it stops at the first redirect, which is always sound.
//!
//! A hop is also not followed where something other than the rules may
//! have a say on the address and cannot be consulted from here: `pre_tool`
//! hooks, which see a URL only as a call of its own. Where hooks are
//! configured — or cannot be known not to be — every redirect stops.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};

use super::{Decision, Mode, Policy, Request, Ruling, judge, url_host};

/// The tool whose calls are cleared here.
const TOOL: &str = "web_fetch";

/// How many approvals are kept waiting for their call. A call takes its own
/// as it starts; one that never runs (its turn was interrupted, or the
/// fetch is another program's) leaves its entry behind, to be pushed out.
const KEPT: usize = 256;

/// What a `web_fetch` call was approved under: what its redirects are
/// judged by.
pub(crate) struct Clearance {
    policy: Policy,
    mode: Mode,
    root: PathBuf,
    /// `pre_tool` hooks may gate a fetch here.
    hooked: bool,
    /// Nobody can be asked about a call here.
    unattended: bool,
}

/// What to do about one redirect.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Hop {
    /// Go on to the address.
    Follow,
    /// Do not, and say why: the address needs a call of its own.
    Stop(String),
    /// A deny rule refuses the address: the rule and where it is from.
    Refused(String),
}

/// The approvals not yet taken, oldest first, by the URL approved.
static CLEARED: Mutex<Vec<(String, Clearance)>> = Mutex::new(Vec::new());

/// The URL of `req` when it is a fetch, and whether hooks may gate one: what
/// [`clear`] needs of a request, taken before the request is given away.
pub(super) fn subject(req: &Request) -> Option<(String, bool)> {
    if req.tool != TOOL {
        return None;
    }
    let args: Value = serde_json::from_str(req.arguments).ok()?;
    let url = args.get("url")?.as_str()?.to_string();
    // No hooks at hand is not no hooks: a subagent in the background has
    // its own, which its approval is not shown.
    let hooked = req.hooks.is_none_or(|hooks| hooks.counts() != (0, 0));
    Some((url, hooked))
}

/// Record that the fetch of `url` was approved under `policy` and `mode`.
pub(super) fn clear(
    (url, hooked): (String, bool),
    policy: Policy,
    mode: Mode,
    root: &Path,
    unattended: bool,
) {
    let clearance = Clearance {
        policy,
        mode,
        root: root.to_path_buf(),
        hooked,
        unattended,
    };
    let mut cleared = CLEARED.lock().unwrap_or_else(PoisonError::into_inner);
    if cleared.len() >= KEPT {
        cleared.remove(0);
    }
    cleared.push((url, clearance));
}

/// The clearance of the approved fetch of `url` that is about to run in the
/// project at `root`: the latest one for that URL — approved there, or
/// failing that anywhere (a subagent in its own worktree is approved by its
/// parent, from the parent's directory). Each is taken once.
pub(crate) fn take(root: &Path, url: &str) -> Option<Clearance> {
    let mut cleared = CLEARED.lock().unwrap_or_else(PoisonError::into_inner);
    let latest = |here: bool| {
        cleared
            .iter()
            .rposition(|(u, c)| u == url && (!here || c.root == root))
    };
    let at = latest(true).or_else(|| latest(false))?;
    Some(cleared.remove(at).1)
}

impl Clearance {
    /// What to do about a redirect of the call with arguments `args` to
    /// `target`, an absolute `http(s)` URL. `host` is the host the client
    /// would connect to for it, as the client reads the URL.
    pub(crate) fn hop(&self, args: &Value, target: &str, host: Option<&str>) -> Hop {
        // The call it amounts to: the same arguments, another URL.
        let mut hop = if args.is_object() {
            args.clone()
        } else {
            json!({})
        };
        hop["url"] = json!(target);
        let arguments = hop.to_string();
        let req = Request {
            tool: TOOL,
            arguments: &arguments,
            // As the tool itself has it: a fetch asks, and changes nothing.
            needs_approval: true,
            mutates: false,
            hook_allowed: false,
            hooks: None,
        };
        let (ruling, verdict) = judge(&self.policy, self.mode, &req, &hop, &self.root);
        let rule = verdict
            .by
            .as_ref()
            .map(|by| format!("`{}` ({})", by.rule, by.source.describe(&self.root)));
        match ruling {
            Ruling::Denied => Hop::Refused(rule.unwrap_or_else(|| "in force".to_string())),
            // The rules read a host off the URL; so does the client. Where
            // the two do not agree, the rules judged another address than
            // the one that would be fetched.
            Ruling::Run if host.is_none() || url_host(target).as_deref() != host => {
                Hop::Stop("its address cannot be read with certainty".to_string())
            }
            Ruling::Run if self.hooked => Hop::Stop(
                "hooks may have a say on a fetch, and see an address only as a call of its own"
                    .to_string(),
            ),
            Ruling::Run => Hop::Follow,
            Ruling::Ask | Ruling::Planning => Hop::Stop(match rule {
                Some(rule) if verdict.decision == Decision::Ask => {
                    format!("the permission rule {rule} asks before it is fetched")
                }
                _ => "it needs approval of its own".to_string(),
            }),
        }
    }

    /// Nobody can be asked about a call where this one was approved.
    pub(crate) fn unattended(&self) -> bool {
        self.unattended
    }
}

/// Clearances for the tests of the tool.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::settings::Permissions;

    /// The project the rules of [`clearance`] are said to come from.
    pub(crate) const ROOT: &str = "/work/redirects";

    /// A clearance under `mode` and these project rules, where no hook
    /// gates a fetch and somebody can be asked.
    pub(crate) fn clearance(mode: Mode, allow: &[&str], ask: &[&str], deny: &[&str]) -> Clearance {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        let rules = Permissions {
            allow: list(allow),
            ask: list(ask),
            deny: list(deny),
            reviewer: None,
        };
        let policy = Policy::new(&rules, &Permissions::default(), None);
        assert!(policy.problems.is_empty(), "{:?}", policy.problems);
        Clearance {
            policy,
            mode,
            root: PathBuf::from(ROOT),
            hooked: false,
            unattended: false,
        }
    }

    /// The same, where nobody can be asked.
    pub(crate) fn unattended(clearance: Clearance) -> Clearance {
        Clearance {
            unattended: true,
            ..clearance
        }
    }

    /// Leave `clearance` for the next approved fetch of `url`, as an
    /// approval would.
    pub(crate) fn leave(url: &str, clearance: Clearance) {
        let mut cleared = CLEARED.lock().unwrap_or_else(PoisonError::into_inner);
        cleared.push((url.to_string(), clearance));
    }
}

#[cfg(test)]
mod tests {
    use super::testing::clearance;
    use super::*;
    use crate::settings::Permissions;

    /// A hop to `target`, read by the client as the rules read it.
    fn hop(clearance: &Clearance, target: &str) -> Hop {
        let args = json!({"url": "https://start.test/", "raw": true});
        clearance.hop(&args, target, url_host(target).as_deref())
    }

    #[test]
    fn a_hop_is_judged_as_a_fetch_of_its_own() {
        let c = clearance(
            Mode::AutoEdit,
            &[
                "web_fetch(domain:docs.test)",
                "web_fetch(https://cdn.test/*)",
            ],
            &["web_fetch(domain:login.docs.test)"],
            &["web_fetch(domain:evil.test)", "web_fetch(http://*)"],
        );
        assert_eq!(hop(&c, "https://docs.test/next"), Hop::Follow);
        assert_eq!(hop(&c, "https://api.docs.test/v2"), Hop::Follow);
        assert_eq!(hop(&c, "https://cdn.test/a.js"), Hop::Follow);
        // No rule: it would ask.
        assert_eq!(
            hop(&c, "https://elsewhere.test/"),
            Hop::Stop("it needs approval of its own".into())
        );
        // An ask rule: named.
        assert_eq!(
            hop(&c, "https://login.docs.test/sso"),
            Hop::Stop(
                "the permission rule `web_fetch(domain:login.docs.test)` (project, \
                 /work/redirects/atelier.toml) asks before it is fetched"
                    .into()
            )
        );
        // A deny rule: refused, whatever allows it.
        assert_eq!(
            hop(&c, "https://evil.test/x"),
            Hop::Refused(
                "`web_fetch(domain:evil.test)` (project, /work/redirects/atelier.toml)".into()
            )
        );
        // A change of scheme is a change of URL: `https` to `http` here
        // lands on a deny rule, though the host is an allowed one.
        assert_eq!(
            hop(&c, "http://docs.test/next"),
            Hop::Refused("`web_fetch(http://*)` (project, /work/redirects/atelier.toml)".into())
        );
        // …and under a rule that allows only `https`, on no rule at all.
        let c = clearance(Mode::AutoEdit, &["web_fetch(https://*)"], &[], &[]);
        assert_eq!(hop(&c, "https://docs.test/next"), Hop::Follow);
        assert_eq!(
            hop(&c, "http://docs.test/next"),
            Hop::Stop("it needs approval of its own".into())
        );
    }

    #[test]
    fn the_mode_counts_for_a_hop_as_for_a_call() {
        let rules: (&[&str], &[&str], &[&str]) = (
            &[],
            &["web_fetch(domain:ask.test)"],
            &["web_fetch(domain:evil.test)"],
        );
        // `yolo` answers every prompt, and so follows what would ask…
        let yolo = clearance(Mode::Yolo, rules.0, rules.1, rules.2);
        assert_eq!(hop(&yolo, "https://anywhere.test/"), Hop::Follow);
        assert_eq!(hop(&yolo, "https://ask.test/"), Hop::Follow);
        // …and never what is denied.
        assert!(matches!(hop(&yolo, "https://evil.test/"), Hop::Refused(_)));
        // Every other mode stops at what would ask: a fetch changes
        // nothing, so `plan` has nothing to add.
        for mode in [Mode::Plan, Mode::AskEdits, Mode::AutoEdit] {
            let c = clearance(mode, rules.0, rules.1, rules.2);
            assert!(matches!(hop(&c, "https://anywhere.test/"), Hop::Stop(_)));
            assert!(matches!(hop(&c, "https://ask.test/"), Hop::Stop(_)));
            assert!(matches!(hop(&c, "https://evil.test/"), Hop::Refused(_)));
        }
    }

    #[test]
    fn a_hop_the_rules_allow_stops_where_something_else_may_object() {
        let mut c = clearance(Mode::AutoEdit, &["web_fetch"], &[], &["web_fetch(*evil*)"]);
        assert_eq!(hop(&c, "https://docs.test/"), Hop::Follow);
        // The client reads another host than the rules did, or none.
        let args = json!({"url": "https://start.test/"});
        for host in [Some("other.test"), None] {
            assert_eq!(
                c.hop(&args, "https://docs.test/", host),
                Hop::Stop("its address cannot be read with certainty".into())
            );
        }
        // Hooks see an address only as a call of its own.
        c.hooked = true;
        assert!(matches!(hop(&c, "https://docs.test/"), Hop::Stop(why) if why.contains("hooks")));
        // A deny rule needs nobody else.
        assert!(matches!(hop(&c, "https://evil.test/"), Hop::Refused(_)));
    }

    #[test]
    fn a_clearance_is_taken_once_latest_first_and_from_its_own_project() {
        let give = |url: &str, root: &str, mode: Mode| {
            clear(
                (url.to_string(), false),
                Policy::new(&Permissions::default(), &Permissions::default(), None),
                mode,
                Path::new(root),
                false,
            );
        };
        let url = "https://taken.test/once";
        assert!(take(Path::new("/a"), url).is_none());
        give(url, "/a", Mode::Plan);
        give(url, "/b", Mode::AskEdits);
        give(url, "/a", Mode::Yolo);
        give("https://taken.test/other", "/a", Mode::AutoEdit);
        // The latest for this project, then the one before it.
        assert_eq!(take(Path::new("/a"), url).unwrap().mode, Mode::Yolo);
        assert_eq!(take(Path::new("/a"), url).unwrap().mode, Mode::Plan);
        // None left here: the one approved elsewhere (a subagent's parent).
        assert_eq!(take(Path::new("/a"), url).unwrap().mode, Mode::AskEdits);
        assert!(take(Path::new("/a"), url).is_none());
        assert!(take(Path::new("/b"), url).is_none());
        assert!(take(Path::new("/a"), "https://taken.test/other").is_some());
    }
}
