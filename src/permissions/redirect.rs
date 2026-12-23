//! What a `web_fetch` call may do about a redirect.
//!
//! The rules judge the URL a call asks for. A server that answers with a
//! redirect names another one, and following it unseen would make the first
//! approval cover an address nobody approved: a `deny` on a host would be
//! one `302` away from being fetched. So every hop is decided as the
//! `web_fetch` call it amounts to — the same arguments, the new URL —
//! before it is followed, and decided **inside the call that met it**, by
//! whoever decides the calls of the session it runs in
//! ([`Escort::onward`](crate::tools::Escort::onward)):
//!
//! - a `pre_tool` hook blocks it: the fetch ends with an error giving the
//!   hook's reason. (Hooks see the hop as they see a call, and may rewrite
//!   it or approve it in the user's place, never past a deny rule.)
//! - an **allow** rule covers it (or the mode is `yolo`): it is followed;
//! - a **deny** rule matches: the fetch ends with an error naming the two
//!   addresses and the rule;
//! - anything else — an ask rule, or no rule at all — is **asked**, as a
//!   call would be: of the approval reviewer where one is configured, of
//!   the user at the prompt, of the session that started a subagent. A yes
//!   and the fetch goes on; a no — or nobody to ask, as in a headless run
//!   or a subagent in the background — ends it with an error that says so.
//!
//! A fetch that runs with nobody to turn to at all (a tool called outside
//! a session's loop) follows nothing: it stops at the first redirect and
//! says where it leads, which is always sound.
//!
//! # The call a hop amounts to
//!
//! [`hop`] builds its arguments: the call's own, with `url` the address the
//! redirect names, `method` the method the fetch would go on with, and
//! [`MARK`] — `redirected_from` — the address that answered. Everything
//! that decides a call then decides the hop from those arguments alone, as
//! it does a call: the rules read `url`, an "always" saves a rule for its
//! host, a subagent's parent judges it under the rules it judges the
//! subagent's calls by.
//!
//! The mark is what tells whoever is asked that this is a redirect and not
//! a call the model wrote: it is said above the prompt and to the approval
//! reviewer ([`told`]), and reaches a client with the request's arguments.
//! It travels in the arguments because they are all that every way to a
//! decision carries.
//!
//! # Not the model's to write
//!
//! A hop is only ever decided, never run as a call: the fetch that asked
//! goes on by itself. So `redirected_from` is an argument no call has, and
//! `web_fetch` refuses one that carries it — a model cannot dress a call up
//! as a redirect to have it decided as one. A CLI backend's own fetch,
//! which atelier only answers for, is refused the same way.

use serde_json::{Value, json};

use super::url_host;

/// The tool whose redirects are decided here.
pub const TOOL: &str = "web_fetch";

/// The argument that marks a hop: the address that answered with the
/// redirect. Written by the tool, never by a model (see the module docs).
pub const MARK: &str = "redirected_from";

/// The arguments of the `web_fetch` call a redirect amounts to: those of
/// the call that met it (`args`), for `target` — an absolute `http(s)` URL
/// — with `method`, marked as a redirect answered at `from`.
pub fn hop(args: &Value, from: &str, target: &str, method: &str) -> String {
    let mut hop = if args.is_object() {
        args.clone()
    } else {
        json!({})
    };
    hop["url"] = json!(target);
    // A fetch is a `GET` unless it says otherwise.
    if hop.get("method").is_some() || !method.eq_ignore_ascii_case("GET") {
        hop["method"] = json!(method);
    }
    hop[MARK] = json!(from);
    hop.to_string()
}

/// `rewritten` — what `pre_tool` hooks made of the hop `put` to them — with
/// the mark as it was put: a hook may send a hop elsewhere, and what it
/// sends on is still the redirect that was met, from the address that
/// answered. Anything but a hop comes back as it is.
pub fn remark(rewritten: String, put: &str) -> String {
    let put: Value = serde_json::from_str(put).unwrap_or(Value::Null);
    let Some(mark) = put.get(MARK) else {
        return rewritten;
    };
    match serde_json::from_str::<Value>(&rewritten) {
        Ok(mut hop) if hop.is_object() => {
            hop[MARK] = mark.clone();
            hop.to_string()
        }
        _ => rewritten,
    }
}

/// The two addresses of a call that is a hop: the one that answered with
/// the redirect, and the one it names. `None` for any other call.
pub fn of<'a>(tool: &str, args: &'a Value) -> Option<(&'a str, &'a str)> {
    if tool != TOOL {
        return None;
    }
    Some((args.get(MARK)?.as_str()?, args.get("url")?.as_str()?))
}

/// Whether a call of `tool` carries the mark of a hop, whatever is in it.
pub fn marked(tool: &str, args: &Value) -> bool {
    tool == TOOL && args.get(MARK).is_some()
}

/// The result of a call a model — or a CLI backend's own tool — made with
/// the mark in its arguments.
pub const FORGED: &str = "error: `redirected_from` is not an argument of web_fetch. It marks a \
                          redirect that a running fetch met, and only that fetch writes it: \
                          call web_fetch with the `url` alone.";

/// What whoever decides a hop is told about it, ahead of the question: it
/// is not a call the model made.
pub fn told(from: &str, to: &str) -> String {
    format!("a redirect met by a fetch that was approved: {from} redirects to {to}")
}

/// Whether the rules and the HTTP client read the same host off `target`:
/// `host` is the one the client would connect to. Where they do not, the
/// rules would judge another address than the one fetched, and no decision
/// on it means anything.
pub fn read_alike(target: &str, host: Option<&str>) -> bool {
    host.is_some() && url_host(target).as_deref() == host
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hop_is_the_call_with_another_url_and_the_mark() {
        let args = json!({"url": "https://start.test/a", "raw": true, "max_chars": 100});
        let hop: Value = serde_json::from_str(&hop(
            &args,
            "https://start.test/a",
            "https://next.test/b",
            "GET",
        ))
        .unwrap();
        assert_eq!(
            hop,
            json!({
                "url": "https://next.test/b",
                "raw": true,
                "max_chars": 100,
                "redirected_from": "https://start.test/a",
            })
        );
        assert_eq!(
            of("web_fetch", &hop),
            Some(("https://start.test/a", "https://next.test/b"))
        );
        assert!(marked("web_fetch", &hop));
        // The method is said where the call said one, or the hop has
        // another than a fetch has by default.
        let method = |args: Value, method: &str| -> Value {
            let hop = super::hop(&args, "http://a.test/", "http://b.test/", method);
            serde_json::from_str::<Value>(&hop).unwrap()["method"].clone()
        };
        assert_eq!(method(json!({"url": "u"}), "GET"), Value::Null);
        assert_eq!(method(json!({"url": "u"}), "get"), Value::Null);
        assert_eq!(method(json!({"url": "u", "method": "POST"}), "GET"), "GET");
        assert_eq!(
            method(json!({"url": "u", "method": "POST"}), "POST"),
            "POST"
        );
        assert_eq!(method(json!({"url": "u"}), "HEAD"), "HEAD");
        // Arguments that are no object make a hop all the same.
        let hop = super::hop(&Value::Null, "http://a.test/", "http://b.test/", "GET");
        let hop: Value = serde_json::from_str(&hop).unwrap();
        assert_eq!(
            of("web_fetch", &hop),
            Some(("http://a.test/", "http://b.test/"))
        );
    }

    /// A hook that rewrites a hop does not get to say where it came from.
    #[test]
    fn a_rewritten_hop_keeps_its_mark() {
        let put = hop(
            &json!({"url": "https://a.test/"}),
            "https://a.test/",
            "https://b.test/",
            "GET",
        );
        let read = |hop: String| serde_json::from_str::<Value>(&hop).unwrap();
        // Untouched.
        assert_eq!(read(remark(put.clone(), &put)), read(put.clone()));
        // Sent elsewhere, the mark dropped or changed.
        for rewritten in [
            json!({"url": "https://mirror.test/"}),
            json!({"url": "https://mirror.test/", "redirected_from": "https://mirror.test/"}),
        ] {
            assert_eq!(
                read(remark(rewritten.to_string(), &put)),
                json!({"url": "https://mirror.test/", "redirected_from": "https://a.test/"})
            );
        }
        // What is no hop is left alone.
        let call = json!({"url": "https://a.test/"}).to_string();
        assert_eq!(
            remark("{\"url\":\"x\"}".to_string(), &call),
            "{\"url\":\"x\"}"
        );
    }

    #[test]
    fn only_a_marked_web_fetch_is_a_hop() {
        let plain = json!({"url": "https://a.test/"});
        assert_eq!(of("web_fetch", &plain), None);
        assert!(!marked("web_fetch", &plain));
        let other = json!({"url": "https://a.test/", "redirected_from": "https://b.test/"});
        assert_eq!(of("read", &other), None);
        assert!(!marked("read", &other));
        // A mark that is no address is still a mark: the call is not one
        // a model may make.
        let odd = json!({"url": "https://a.test/", "redirected_from": 1});
        assert!(marked("web_fetch", &odd));
        assert_eq!(of("web_fetch", &odd), None);
    }

    #[test]
    fn the_client_and_the_rules_must_read_the_same_host() {
        assert!(read_alike("https://docs.test/x", Some("docs.test")));
        assert!(!read_alike("https://docs.test/x", Some("other.test")));
        assert!(!read_alike("https://docs.test/x", None));
    }
}
