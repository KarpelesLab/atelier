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
//! # From the approval to the call
//!
//! Whoever approves a call ([`approve_with`](super::approve_with),
//! [`approve_unattended`](super::approve_unattended)) leaves here the
//! [`Terms`] it was approved under — the rules, the mode — for the tool to
//! [`take`] as a [`Clearance`]. A tool's context has no room for them, and
//! the approval may have happened on another thread than the one the call
//! runs on. A fetch that finds none — it was called without approval, or
//! approved in another process (a subagent run as one) — follows nothing:
//! it stops at the first redirect, which is always sound.
//!
//! An approval and its call have only the URL in common, so that is what
//! matches them, and it is not always enough: two agents under different
//! rules may have the same address approved before either fetches it, and
//! an approval's call may never run here (the turn was interrupted; the
//! fetch is another program's, as on the Claude backend). So a call takes
//! *every* set of terms left for its URL and not yet used up — its own is
//! among them — and a hop is followed, or refused, only where all of them
//! say the same. Where they differ the hop stops, and the call made for
//! its address is judged under the terms that are really its own.
//!
//! A hop is also not followed where something other than the rules may
//! have a say on the address and cannot be consulted from here: `pre_tool`
//! hooks, which see a URL only as a call of its own. Where hooks are
//! configured — or cannot be known not to be — every redirect stops.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

use super::{Decision, Entry, Mode, Policy, Request, Ruling, judge, url_host};

/// The tool whose calls are cleared here.
const TOOL: &str = "web_fetch";

/// How many URLs have approvals kept waiting for their call. One whose
/// call never runs here stays, until newer ones push it out.
const KEPT: usize = 256;

/// How many different sets of terms are kept for one URL. Past that, its
/// calls follow nothing.
const DISTINCT: usize = 8;

/// What one approval of a fetch was given under.
#[derive(Clone)]
struct Terms {
    policy: Policy,
    mode: Mode,
    root: PathBuf,
    /// `pre_tool` hooks may gate a fetch here.
    hooked: bool,
    /// Nobody can be asked about a call here.
    unattended: bool,
}

/// What a `web_fetch` call that is about to run goes by for its redirects:
/// the terms of every approval its own may be (see the module docs).
pub(crate) struct Clearance {
    terms: Vec<Arc<Terms>>,
    /// More sets of terms were left for the URL than are kept.
    crowded: bool,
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

/// The approvals of one URL that no call has used up yet.
struct Waiting {
    url: String,
    /// The terms they were given under, each once.
    terms: Vec<Arc<Terms>>,
    crowded: bool,
    /// How many approvals are still without their call.
    calls: usize,
}

/// Every URL with approvals waiting, the one touched last at the end.
static WAITING: Mutex<Vec<Waiting>> = Mutex::new(Vec::new());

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
    let terms = Terms {
        policy,
        mode,
        root: root.to_path_buf(),
        hooked,
        unattended,
    };
    leave(url, terms);
}

/// One more approval of `url`, given under `terms`, waits for its call.
fn leave(url: String, terms: Terms) {
    let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entry = match waiting.iter().position(|w| w.url == url) {
        Some(at) => waiting.remove(at),
        None => {
            if waiting.len() >= KEPT {
                waiting.remove(0);
            }
            Waiting {
                url,
                terms: Vec::new(),
                crowded: false,
                calls: 0,
            }
        }
    };
    if !entry.terms.iter().any(|known| known.same(&terms)) {
        if entry.terms.len() < DISTINCT {
            entry.terms.push(Arc::new(terms));
        } else {
            entry.crowded = true;
        }
    }
    entry.calls += 1;
    waiting.push(entry);
}

/// What the approved fetch of `url` that is about to run goes by: the
/// terms of the approvals of that URL still without their call, of which
/// it uses one up. `None` when no approval of it is waiting here.
pub(crate) fn take(url: &str) -> Option<Clearance> {
    let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
    let at = waiting.iter().position(|w| w.url == url)?;
    let entry = &mut waiting[at];
    let clearance = Clearance {
        terms: entry.terms.clone(),
        crowded: entry.crowded,
    };
    entry.calls -= 1;
    if entry.calls == 0 {
        waiting.remove(at);
    }
    Some(clearance)
}

impl Clearance {
    /// What to do about a redirect of the call with arguments `args` to
    /// `target`, an absolute `http(s)` URL. `host` is the host the client
    /// would connect to for it, as the client reads the URL.
    pub(crate) fn hop(&self, args: &Value, target: &str, host: Option<&str>) -> Hop {
        let own = || Hop::Stop("it needs approval of its own".to_string());
        if self.crowded {
            return own();
        }
        let mut hops = self.terms.iter().map(|t| t.hop(args, target, host));
        match hops.next() {
            // Whichever of them this call was approved under, it says this.
            Some(first) if hops.all(|hop| hop == first) => first,
            // They differ, and which is this call's cannot be told: the
            // call for the address will be judged under its own.
            _ => own(),
        }
    }

    /// Nobody can be asked about a call where this one was approved.
    pub(crate) fn unattended(&self) -> bool {
        !self.terms.is_empty() && self.terms.iter().all(|t| t.unattended)
    }
}

impl Terms {
    /// Whether a hop is judged the same under `other`.
    fn same(&self, other: &Terms) -> bool {
        let rules = |a: &[Entry], b: &[Entry]| {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(a, b)| a.rule == b.rule && a.source == b.source)
        };
        let (a, b) = (&self.policy, &other.policy);
        self.mode == other.mode
            && self.root == other.root
            && self.hooked == other.hooked
            && self.unattended == other.unattended
            && a.home == b.home
            && rules(&a.deny, &b.deny)
            && rules(&a.ask, &b.ask)
            && rules(&a.allow, &b.allow)
    }

    /// [`Clearance::hop`] under these terms alone.
    fn hop(&self, args: &Value, target: &str, host: Option<&str>) -> Hop {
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
}

/// Clearances for the tests of the tool.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::settings::Permissions;

    /// The project the rules of [`clearance`] are said to come from.
    pub(crate) const ROOT: &str = "/work/redirects";

    pub(super) fn terms(mode: Mode, allow: &[&str], ask: &[&str], deny: &[&str]) -> Terms {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        let rules = Permissions {
            allow: list(allow),
            ask: list(ask),
            deny: list(deny),
            reviewer: None,
        };
        let policy = Policy::new(&rules, &Permissions::default(), None);
        assert!(policy.problems.is_empty(), "{:?}", policy.problems);
        Terms {
            policy,
            mode,
            root: PathBuf::from(ROOT),
            hooked: false,
            unattended: false,
        }
    }

    /// The clearance of a call approved under `mode` and these project
    /// rules, where no hook gates a fetch and somebody can be asked.
    pub(crate) fn clearance(mode: Mode, allow: &[&str], ask: &[&str], deny: &[&str]) -> Clearance {
        Clearance {
            terms: vec![Arc::new(terms(mode, allow, ask, deny))],
            crowded: false,
        }
    }

    /// The same, where nobody can be asked.
    pub(crate) fn unattended(clearance: Clearance) -> Clearance {
        let alone = |terms: &Arc<Terms>| {
            Arc::new(Terms {
                unattended: true,
                ..Terms::clone(terms)
            })
        };
        Clearance {
            terms: clearance.terms.iter().map(alone).collect(),
            ..clearance
        }
    }

    /// Leave `clearance` for the next approved fetch of `url`, as its
    /// approval would.
    pub(crate) fn leave(url: &str, clearance: Clearance) {
        for terms in &clearance.terms {
            super::leave(url.to_string(), Terms::clone(terms));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{clearance, terms};
    use super::*;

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
        let allowed = || terms(Mode::AutoEdit, &["web_fetch"], &[], &["web_fetch(*evil*)"]);
        let of = |terms: Terms| Clearance {
            terms: vec![Arc::new(terms)],
            crowded: false,
        };
        let c = of(allowed());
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
        let c = of(Terms {
            hooked: true,
            ..allowed()
        });
        assert!(matches!(hop(&c, "https://docs.test/"), Hop::Stop(why) if why.contains("hooks")));
        // A deny rule needs nobody else.
        assert!(matches!(hop(&c, "https://evil.test/"), Hop::Refused(_)));
    }

    /// The registry, by what comes out of it: whether a hop to an address
    /// only `open` terms allow would be followed by the next call of `url`.
    fn follows(url: &str) -> Option<bool> {
        take(url).map(|c| hop(&c, "https://next.test/") == Hop::Follow)
    }

    fn open() -> Terms {
        terms(Mode::AutoEdit, &["web_fetch"], &[], &[])
    }

    fn closed() -> Terms {
        terms(Mode::AutoEdit, &[], &[], &[])
    }

    #[test]
    fn each_approval_clears_one_call() {
        let url = "https://taken.test/once";
        assert!(take(url).is_none());
        leave(url.to_string(), open());
        assert_eq!(follows(url), Some(true));
        assert_eq!(follows(url), None);
        // Two approvals, two calls — and no more.
        leave(url.to_string(), open());
        leave(url.to_string(), open());
        leave("https://taken.test/other".to_string(), closed());
        assert_eq!(follows(url), Some(true));
        assert_eq!(follows(url), Some(true));
        assert_eq!(follows(url), None);
        // Another URL's approval is another's.
        assert_eq!(follows("https://taken.test/other"), Some(false));
        assert_eq!(follows("https://taken.test/other"), None);
    }

    /// Two approvals of one URL under different terms, neither call run
    /// yet: which call is whose cannot be told, so neither goes where only
    /// one of them may — in whichever order they run.
    #[test]
    fn approvals_that_differ_clear_only_what_all_of_them_allow() {
        let url = "https://taken.test/twice";
        let strict = || {
            terms(
                Mode::AutoEdit,
                &["web_fetch(domain:shared.test)"],
                &[],
                &["web_fetch(domain:never.test)"],
            )
        };
        let wide = || {
            terms(
                Mode::AutoEdit,
                &["web_fetch"],
                &[],
                &["web_fetch(domain:never.test)"],
            )
        };
        for order in [[strict(), wide()], [wide(), strict()]] {
            for terms in order {
                leave(url.to_string(), terms);
            }
            for _ in 0..2 {
                let c = take(url).expect("an approval is waiting");
                // What both allow, and what both refuse.
                assert_eq!(hop(&c, "https://shared.test/"), Hop::Follow);
                assert!(matches!(hop(&c, "https://never.test/"), Hop::Refused(_)));
                // What only one allows.
                assert_eq!(
                    hop(&c, "https://next.test/"),
                    Hop::Stop("it needs approval of its own".into())
                );
            }
            assert!(take(url).is_none());
        }
        // A deny rule of one of them alone is not this call's to quote:
        // the hop stops, and the call for the address finds out.
        leave(url.to_string(), wide());
        leave(url.to_string(), open());
        let c = take(url).unwrap();
        assert_eq!(
            hop(&c, "https://never.test/"),
            Hop::Stop("it needs approval of its own".into())
        );
        assert!(!c.unattended());
        assert_eq!(follows(url), Some(true));
        assert!(take(url).is_none());
    }

    /// An approval whose call never ran here stays, and goes on counting.
    #[test]
    fn an_approval_without_a_call_does_not_widen_a_later_one() {
        let url = "https://taken.test/stale";
        leave(url.to_string(), open());
        // Its call never comes. Later, the same URL under other terms:
        leave(url.to_string(), closed());
        assert_eq!(follows(url), Some(false));
        // …and under the same terms as the one left behind: unchanged.
        let url = "https://taken.test/stale-same";
        leave(url.to_string(), open());
        leave(url.to_string(), open());
        assert_eq!(follows(url), Some(true));
        assert_eq!(follows(url), Some(true));
        assert_eq!(follows(url), None);
    }

    #[test]
    fn what_is_kept_is_bounded() {
        // More kinds of terms for one URL than are kept: nothing is followed.
        let url = "https://taken.test/crowd";
        for n in 0..=DISTINCT {
            let rule = format!("web_fetch(domain:n{n}.test)");
            leave(
                url.to_string(),
                terms(Mode::AutoEdit, &["web_fetch", &rule], &[], &[]),
            );
        }
        for _ in 0..=DISTINCT {
            assert_eq!(follows(url), Some(false));
        }
        assert_eq!(follows(url), None);
    }
}
