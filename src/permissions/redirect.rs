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
//! # The same resource
//!
//! One kind of redirect names no new address in any sense that matters: the
//! one that sends a fetch to the *same resource* — the same host, path and
//! query — over `https` where it was asked over `http` (both on their
//! default ports), or with one `/` more or less at the end of the path
//! ([`same_resource`]). The approval the fetch has was for that resource,
//! and such a hop is followed under it without asking again
//! (`follows_unasked` in the parent module, which is where the rules have
//! their say: a deny rule that names the new address refuses it, and an ask
//! rule that names it asks unless it asked about the address before).
//!
//! A `www.` more or less is *not* that: `example.com` and `www.example.com`
//! are two hosts, which may be two servers. (`domain:example.com` in a rule
//! covers both; an answer at the prompt covers the one that was shown.)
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

/// Whether a redirect from `from` to `to` — absolute `http(s)` URLs — stays
/// with the same resource (see the module docs): the same host, path and
/// query, reached over `https` instead of `http` on the default ports, or
/// with one trailing `/` more or less in the path, or both. Credentials in
/// either address are not part of the comparison. Never `https` to `http`,
/// never another host or port, never another query.
pub fn same_resource(from: &str, to: &str) -> bool {
    let (Some(a), Some(b)) = (Address::of(from), Address::of(to)) else {
        return false;
    };
    if a.host != b.host || a.query != b.query {
        return false;
    }
    let upgraded = a.scheme == "http" && b.scheme == "https";
    let same_port = match upgraded {
        // Another port is another service: the defaults, or nothing.
        true => a.port.is_none() && b.port.is_none(),
        false => a.scheme == b.scheme && a.port == b.port,
    };
    let slashed = a.path != b.path;
    let one_slash =
        |short: &str, long: &str| long.strip_suffix('/').is_some_and(|rest| rest == short);
    same_port
        && (!slashed || one_slash(a.path, b.path) || one_slash(b.path, a.path))
        && (upgraded || slashed)
}

/// An `http(s)` URL in the pieces [`same_resource`] compares.
struct Address<'a> {
    /// Lower case.
    scheme: String,
    /// Lower case, without credentials or port.
    host: String,
    /// The port, when it is not the scheme's default.
    port: Option<&'a str>,
    /// Never empty: no path is `/`.
    path: &'a str,
    /// With its `?`, or empty.
    query: &'a str,
}

impl<'a> Address<'a> {
    fn of(url: &'a str) -> Option<Self> {
        let (scheme, after) = url.split_once("://")?;
        let scheme = scheme.to_ascii_lowercase();
        let default = match scheme.as_str() {
            "http" => "80",
            "https" => "443",
            _ => return None,
        };
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let (authority, rest) = after.split_at(end);
        let rest = rest.split('#').next().unwrap_or("");
        let (path, query) = match rest.find('?') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        // A colon inside the brackets of an IPv6 address is no port.
        let (host, port) = match host.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => (host, Some(port)),
            _ => (host, None),
        };
        if host.is_empty() {
            return None;
        }
        Some(Address {
            scheme,
            host: host.to_ascii_lowercase(),
            port: port.filter(|port| !port.is_empty() && *port != default),
            path: if path.is_empty() { "/" } else { path },
            query,
        })
    }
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
    fn the_same_resource_is_an_upgrade_or_a_trailing_slash() {
        for (from, to) in [
            // `http` to `https`, on the default ports.
            ("http://example.com/docs", "https://example.com/docs"),
            ("http://example.com", "https://example.com/"),
            (
                "http://example.com:80/a?b=1",
                "https://example.com:443/a?b=1",
            ),
            ("http://Example.COM/a", "https://example.com/a"),
            ("http://[::1]/a", "https://[::1]/a"),
            // One trailing slash, either way; the port stays what it was.
            ("https://example.com/docs", "https://example.com/docs/"),
            ("https://example.com/docs/", "https://example.com/docs"),
            ("http://127.0.0.1:8080/docs", "http://127.0.0.1:8080/docs/"),
            (
                "http://example.com/docs?x=1",
                "http://example.com/docs/?x=1",
            ),
            // Both at once.
            ("http://example.com/docs", "https://example.com/docs/"),
            // Credentials are not part of the address.
            ("http://example.com/a", "https://me:pw@example.com/a"),
            ("http://example.com/a#top", "https://example.com/a"),
        ] {
            assert!(same_resource(from, to), "{from} -> {to}");
        }
        for (from, to) in [
            // Not a redirect at all.
            ("https://example.com/a", "https://example.com/a"),
            // Down to `http`.
            ("https://example.com/a", "http://example.com/a"),
            // Another host — `www.` included — or another port.
            ("http://example.com/a", "https://www.example.com/a"),
            ("https://www.example.com/a", "https://example.com/a"),
            ("http://example.com/a", "https://example.org/a"),
            ("http://example.com/a", "https://example.com.evil.test/a"),
            ("http://example.com:8080/a", "https://example.com:8443/a"),
            ("http://example.com:8080/a", "https://example.com/a"),
            ("http://example.com/a", "https://example.com:8443/a"),
            ("http://example.com:8080/a", "http://example.com:8081/a/"),
            ("http://[::1]:8080/a", "https://[::1]/a"),
            // Another path, or another query.
            ("http://example.com/a", "https://example.com/b"),
            ("http://example.com/a", "https://example.com/a//"),
            ("http://example.com/a", "https://example.com/a/b"),
            ("http://example.com/a", "https://example.com/A"),
            ("http://example.com/a?x=1", "https://example.com/a?x=2"),
            ("http://example.com/a", "https://example.com/a?x=1"),
            ("http://example.com/a?x=1", "http://example.com/a?x=1/"),
            // Not addresses this tool fetches.
            ("http://example.com/a", "ftp://example.com/a"),
            ("example.com/a", "https://example.com/a"),
            ("http:///a", "https:///a"),
        ] {
            assert!(!same_resource(from, to), "{from} -> {to}");
        }
    }

    #[test]
    fn the_client_and_the_rules_must_read_the_same_host() {
        assert!(read_alike("https://docs.test/x", Some("docs.test")));
        assert!(!read_alike("https://docs.test/x", Some("other.test")));
        assert!(!read_alike("https://docs.test/x", None));
    }
}
