//! The `web_fetch` tool: fetch a URL over HTTP(S).
//!
//! HTML is converted to readable text (headings, list items and links kept,
//! scripts and styles dropped) so a page's content fits where its markup
//! wouldn't; long results are paged with `offset`/`max_chars`.
//!
//! # Redirects
//!
//! The call was approved for the URL it names. A redirect names another,
//! so the tool follows redirects itself, one at a time, and has each
//! address decided before going there — as the `web_fetch` call it amounts
//! to, by whoever decides the calls of the session this one runs in (see
//! [`crate::permissions::redirect`] and [`Escort::onward`]): one the rules
//! allow is followed, one that needs asking is asked about while the fetch
//! waits, and one that is refused — by a deny rule, by whoever was asked, or
//! because nobody can be — ends the call with an error naming both
//! addresses and the reason. A call with nobody to turn to (one made
//! outside a session's loop) stops at its first redirect, with the redirect
//! itself as the result: where it leads, and that fetching it takes a call
//! of its own.
//!
//! A `Location` is resolved against the URL that answered with it (RFC 3986
//! §5.2: absolute, `//host/…`, `/path`, relative, `?query`), and what is
//! judged is the result — so a change of scheme or host is seen as what it
//! is. An address that is not `http(s)`, one the fetch has already been
//! through, and an eleventh redirect end the call with an error.

use anyhow::{Context, Result, anyhow, bail};
use rsurl::{Request, Response};
use serde_json::{Value, json};

use super::{Escort, Tool, ToolCtx, ToolOutput, ToolSpec};
use crate::permissions::{DENIED, redirect};

/// Default cap on the returned text (in characters), so a large page doesn't
/// blow up the context window; `offset` pages through the rest.
const DEFAULT_MAX_CHARS: usize = 30_000;

/// How many redirects one call follows. A chain longer than this is a
/// loop in all but name.
const MAX_REDIRECTS: usize = 10;

pub struct WebFetchTool;

impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    // Reaches out (and so asks), but changes nothing here.
    fn mutates(&self, _args: &Value) -> bool {
        false
    }

    // Leave the default (`true`): this reaches out over the network and is
    // not confined to the project directory, so it needs approval like `bash`.

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Fetch a URL over HTTP(S) and return its status and body as text. \
                HTML pages are converted to readable text (links kept as [text](url)); pass \
                raw=true for the original markup. Long results are cut at max_chars \
                (default 30000); fetch again with `offset` to read further. Redirects are \
                followed: one to an address the user's permission rules do not already allow \
                is put to the user while the fetch waits, and a refused one ends the call \
                with an error that says why."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "The http:// or https:// URL to fetch."
                    },
                    "method": {
                        "type": "string",
                        "description": "HTTP method to use (default: GET)."
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Character offset to start from, to page through a long result (default 0)."
                    },
                    "max_chars": {
                        "type": "integer",
                        "description": "Maximum characters to return (default 30000)."
                    },
                    "raw": {
                        "type": "boolean",
                        "description": "Return HTML as-is instead of converting it to text (default false)."
                    }
                },
                "required": ["url"]
            }),
        }
    }

    fn call(&self, _ctx: &mut ToolCtx, args: Value) -> Result<String> {
        // Nobody to put a redirect to.
        run(&args, None)
    }

    fn call_escorted(
        &self,
        ctx: &mut ToolCtx,
        args: Value,
        escort: &mut dyn Escort,
    ) -> Result<ToolOutput> {
        // A call nobody approved has nobody decide its redirects either.
        let escort = ctx.approved.then_some(escort);
        run(&args, escort).map(ToolOutput::text)
    }
}

/// The call: fetch what `args` name, and make text of it. A redirect is put
/// to `escort` before it is followed; without one, none is.
fn run(args: &Value, escort: Option<&mut dyn Escort>) -> Result<String> {
    // The mark of a redirect is the tool's to write (see
    // [`crate::permissions::redirect`]): a call that carries it was
    // decided as something it is not.
    if redirect::marked(redirect::TOOL, args) {
        bail!("{}", redirect::FORGED.trim_start_matches("error: "));
    }
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing required argument 'url'"))?;
    let method = args.get("method").and_then(Value::as_str).unwrap_or("GET");

    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("url {url:?} must start with http:// or https://");
    }

    let (response, landed) = match fetch(method, url, args, escort)? {
        Fetched::Page { response, landed } => (response, landed),
        Fetched::Halted(told) => return Ok(told),
    };

    let mut status_line = format!("HTTP {} {}", response.status, response.reason);
    if let Some(landed) = landed {
        status_line.push_str(&format!(" [redirected to {}]", shown(&landed)));
    }
    let body = response
        .text()
        .unwrap_or_else(|_| String::from_utf8_lossy(&response.body).into_owned());
    let is_html = response
        .header("content-type")
        .is_some_and(|t| t.to_ascii_lowercase().contains("html"));
    let raw = args.get("raw").and_then(Value::as_bool).unwrap_or(false);
    let text = if is_html && !raw {
        html_to_text(&body)
    } else {
        body
    };

    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let max = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_CHARS, |n| n.max(1) as usize);
    let total = text.chars().count();
    let page: String = text.chars().skip(offset).take(max).collect();
    let end = (offset + max).min(total);

    let mut out = status_line;
    if end < total || offset > 0 {
        out.push_str(&format!(" [characters {offset}-{end} of {total}]"));
    }
    out.push_str("\n\n");
    out.push_str(&page);
    if end < total {
        out.push_str(&format!(
            "\n[{} more characters: fetch again with offset {end}]",
            total - end
        ));
    }
    Ok(out)
}

/// How a fetch ended.
enum Fetched {
    /// With a response that is not a redirect: from `landed`, when that is
    /// not the URL asked for.
    Page {
        response: Box<Response>,
        landed: Option<String>,
    },
    /// At a redirect nobody could decide: the result that says where it
    /// leads.
    Halted(String),
}

/// Fetch `url`, following the redirects `escort` lets it follow.
fn fetch(
    method: &str,
    url: &str,
    args: &Value,
    mut escort: Option<&mut dyn Escort>,
) -> Result<Fetched> {
    let mut method = method.to_string();
    // Every address this fetch has asked, the last being the current one.
    let mut been = vec![url.to_string()];
    loop {
        let current = been.last().expect("the URL asked for").clone();
        let from = shown(&current);
        let response = Request::new(&method, &current)
            .with_context(|| format!("building {method} request for {from:?}"))?
            .follow_redirects(false)
            .send()
            .with_context(|| format!("fetching {from:?}"))?;
        let Some(location) = location(&response) else {
            let landed = (been.len() > 1).then_some(current);
            let response = Box::new(response);
            return Ok(Fetched::Page { response, landed });
        };
        let target = resolve(&current, location)
            .map_err(|why| anyhow!("{from} redirects to {location:?}, {why}"))?;
        let to = shown(&target);
        if been.contains(&target) {
            bail!(
                "redirect loop: {from} redirects to {to}, which this fetch has already been \
                 through"
            );
        }
        if been.len() > MAX_REDIRECTS {
            bail!(
                "too many redirects: gave up after {MAX_REDIRECTS}, at {from} redirecting to {to}"
            );
        }
        // As a browser has it: `303` turns anything but a `HEAD` into a
        // `GET`, `301` and `302` do so for a `POST`, `307` and `308` keep
        // the method.
        let post = method.eq_ignore_ascii_case("POST");
        let head = method.eq_ignore_ascii_case("HEAD");
        let turned =
            (response.status == 303 && !head) || (matches!(response.status, 301 | 302) && post);
        let next = if turned { "GET" } else { method.as_str() };
        // The redirect as a result: what a fetch says when it goes no
        // further and the address may still be fetched by a call.
        let halted = |to: &str, why: &str| {
            Fetched::Halted(format!(
                "HTTP {} {} [redirect not followed]\n\n{from} redirects to {to}, which was not \
                 fetched: {why}. To read it, call web_fetch with that URL; that call is \
                 approved or refused like any other.",
                response.status, response.reason
            ))
        };
        // The rules read a host off the URL; so does the client. Where the
        // two do not agree, a decision on the address would be one on
        // another than the address fetched.
        if !redirect::read_alike(&target, client_host(&target).as_deref()) {
            return Ok(halted(&to, "its address cannot be read with certainty"));
        }
        // The hop is decided as the call it amounts to.
        let decided = match &mut escort {
            Some(escort) => {
                escort.onward(redirect::TOOL, &redirect::hop(args, &from, &target, next))
            }
            None => None,
        };
        let approved = match decided {
            None => return Ok(halted(&to, "a redirect needs approval of its own")),
            Some(Err(refusal)) => bail!(
                "the redirect from {from} to {to} was not followed: {}",
                refused(&refusal)
            ),
            Some(Ok(approved)) => approved,
        };
        // What was approved is what is fetched: the hop as it was put, or
        // as a hook rewrote it on the way.
        let approved: Value = serde_json::from_str(&approved).unwrap_or(Value::Null);
        let onward = match approved.get("url").and_then(Value::as_str) {
            Some(url) if url != target => {
                let rewritten = shown(url);
                if !(url.starts_with("http://") || url.starts_with("https://"))
                    || !redirect::read_alike(url, client_host(url).as_deref())
                {
                    bail!(
                        "the redirect from {from} to {to} was not followed: a hook sent it on \
                         to {rewritten:?}, which is not an address that can be read"
                    );
                }
                if been.iter().any(|b| b == url) {
                    bail!(
                        "redirect loop: {from} redirects to {to}, which a hook sent on to \
                         {rewritten}, which this fetch has already been through"
                    );
                }
                url.to_string()
            }
            _ => target,
        };
        method = match approved.get("method").and_then(Value::as_str) {
            Some(method) => method.to_string(),
            None => next.to_string(),
        };
        been.push(onward);
    }
}

/// Why a hop was refused, to follow "the redirect … was not followed: ".
/// A refusal is worded for a call; one of a hop is the same refusal, of
/// something the model did not ask for.
fn refused(refusal: &str) -> String {
    if refusal == DENIED {
        return "the user refused it. Do not fetch that address in a call of its own either: \
                go on without it, or ask the user."
            .to_string();
    }
    refusal
        .strip_prefix("error: ")
        .unwrap_or(refusal)
        .to_string()
}

/// The `Location` of a response that is a redirect. A `3xx` without one —
/// or with an empty one — is its own answer.
fn location(response: &Response) -> Option<&str> {
    if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    response
        .header("location")
        .map(str::trim)
        .filter(|location| !location.is_empty())
}

/// `url` for a message: without the credentials it may carry.
fn shown(url: &str) -> String {
    match split(url) {
        Some(parts) => match parts.authority.rsplit_once('@') {
            Some((_, host)) => format!("{}://{host}{}", parts.scheme, parts.rest),
            None => url.to_string(),
        },
        None => url.to_string(),
    }
}

/// The host the client connects to for `url`, as the client reads it:
/// lowercased, without brackets or a trailing dot. `None` when it cannot
/// read one, or reads one that is not plain ASCII (which it would convert).
fn client_host(url: &str) -> Option<String> {
    let parsed = rsurl::Url::parse(url).ok()?;
    let host = parsed.host_unbracketed().trim_end_matches('.');
    (matches!(parsed.scheme.as_str(), "http" | "https") && !host.is_empty() && host.is_ascii())
        .then(|| host.to_ascii_lowercase())
}

/// An absolute URL in three pieces: `scheme://authority` and the rest (the
/// path with its query, starting with `/` or `?`, or empty).
struct Split<'a> {
    scheme: &'a str,
    authority: &'a str,
    rest: &'a str,
}

fn split(url: &str) -> Option<Split<'_>> {
    let (scheme, after) = url.split_once("://")?;
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (authority, rest) = after.split_at(end);
    // A fragment stays with the reader.
    let rest = rest.split('#').next().unwrap_or("");
    (!scheme.is_empty() && !authority.is_empty()).then_some(Split {
        scheme,
        authority,
        rest,
    })
}

/// Where `location` — the `Location` of a redirect answered at the absolute
/// `http(s)` URL `base` — leads: an absolute `http(s)` URL without fragment
/// or dot segments (RFC 3986 §5.2). `Err` says, after "redirects to
/// <location>, …", why it leads nowhere this tool goes.
fn resolve(base: &str, location: &str) -> Result<String, String> {
    const UNREADABLE: &str = "which is not an address that can be read";
    let base = split(base).ok_or(UNREADABLE)?;
    let location = location.trim();
    if location.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\') {
        return Err(UNREADABLE.to_string());
    }
    let location = location.split('#').next().unwrap_or("");
    // What `scheme://authority` and a path with its query come to.
    let compose = |scheme: &str, authority: &str, rest: &str| {
        let (path, query) = match rest.find('?') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        format!("{scheme}://{authority}{}{query}", remove_dot_segments(path))
    };
    // With an authority of its own: `scheme://host/…` or `//host/…`.
    let absolute = |scheme: &str, after: &str| {
        let end = after.find(['/', '?']).unwrap_or(after.len());
        let (authority, rest) = after.split_at(end);
        if authority.is_empty() {
            return Err(UNREADABLE.to_string());
        }
        Ok(compose(scheme, authority, rest))
    };
    // A colon in the first segment makes it a scheme (RFC 3986 §4.2).
    let first = location.split(['/', '?']).next().unwrap_or("");
    if let Some((scheme, _)) = first.split_once(':') {
        let lower = scheme.to_ascii_lowercase();
        if lower != "http" && lower != "https" {
            return Err(format!(
                "a `{lower}:` address, which web_fetch does not fetch"
            ));
        }
        return match location[scheme.len() + 1..].strip_prefix("//") {
            Some(after) => absolute(&lower, after),
            None => Err(UNREADABLE.to_string()),
        };
    }
    if let Some(after) = location.strip_prefix("//") {
        return absolute(base.scheme, after);
    }
    let (base_path, base_query) = match base.rest.find('?') {
        Some(at) => base.rest.split_at(at),
        None => (base.rest, ""),
    };
    let rest = if location.is_empty() {
        // Only a fragment: the same document.
        format!("{base_path}{base_query}")
    } else if location.starts_with('?') {
        format!("{base_path}{location}")
    } else if location.starts_with('/') {
        location.to_string()
    } else {
        // Relative: in the directory of the base's path.
        let directory = base_path.rfind('/').map_or("", |at| &base_path[..at]);
        format!("{directory}/{location}")
    };
    Ok(compose(base.scheme, base.authority, &rest))
}

/// `path` without its `.` and `..` segments (RFC 3986 §5.2.4), always
/// starting with `/`. A dot written as `%2e` is a dot.
fn remove_dot_segments(path: &str) -> String {
    let segments: Vec<&str> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
    let mut out: Vec<&str> = Vec::new();
    for (i, segment) in segments.iter().enumerate() {
        let last = i + 1 == segments.len();
        match segment.to_ascii_lowercase().replace("%2e", ".").as_str() {
            "." => {}
            ".." => {
                out.pop();
            }
            _ => {
                out.push(segment);
                continue;
            }
        }
        // A dot segment at the end leaves the directory: `/a/b/..` is `/a/`.
        if last {
            out.push("");
        }
    }
    format!("/{}", out.join("/"))
}

/// Convert HTML to readable text: drop scripts, styles and markup; turn
/// block elements into line breaks, headings into `#` lines, list items into
/// `- ` lines and links into `[text](url)`; decode entities; squeeze blank
/// space.
fn html_to_text(html: &str) -> String {
    const SKIP: &[&str] = &["script", "style", "noscript", "svg", "head", "template"];
    const BLOCK: &[&str] = &[
        "p",
        "div",
        "br",
        "tr",
        "section",
        "article",
        "header",
        "footer",
        "nav",
        "main",
        "aside",
        "table",
        "ul",
        "ol",
        "pre",
        "blockquote",
        "hr",
        "dl",
        "dt",
        "dd",
        "figure",
        "form",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "li",
        "title",
        "body",
    ];
    let mut out = String::new();
    let mut rest = html;
    let mut href: Vec<Option<String>> = Vec::new();
    while let Some(lt) = rest.find('<') {
        out.push_str(&decode_entities(&rest[..lt]));
        rest = &rest[lt..];
        // Comments.
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map_or("", |e| &after[e + 3..]);
            continue;
        }
        let Some(gt) = rest.find('>') else {
            break;
        };
        let tag = &rest[1..gt];
        rest = &rest[gt + 1..];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        if !closing && SKIP.contains(&name.as_str()) {
            let end = format!("</{name}");
            let lower = rest.to_ascii_lowercase();
            rest = lower.find(&end).map_or("", |e| {
                let r = &rest[e..];
                r.find('>').map_or("", |g| &r[g + 1..])
            });
            continue;
        }
        match (name.as_str(), closing) {
            ("a", false) => {
                href.push(attr(tag, "href"));
                out.push('[');
            }
            ("a", true) => match href.pop().flatten() {
                Some(url) => out.push_str(&format!("]({url})")),
                None => out.push(']'),
            },
            ("li", false) => out.push_str("\n- "),
            // Items stay tight: the next one starts its own line.
            ("li", true) => {}
            (h, false)
                if h.len() == 2 && h.starts_with('h') && h.as_bytes()[1].is_ascii_digit() =>
            {
                let level = (h.as_bytes()[1] - b'0') as usize;
                out.push_str(&format!("\n\n{} ", "#".repeat(level)));
            }
            ("td" | "th", _) => out.push(' '),
            (n, _) if BLOCK.contains(&n) => out.push('\n'),
            _ => {}
        }
    }
    out.push_str(&decode_entities(rest));
    squeeze(&out)
}

/// The value of attribute `name` in a tag's text.
pub(super) fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let at = from + i;
        from = at + name.len();
        // Whole attribute name only.
        if at > 0 && !lower.as_bytes()[at - 1].is_ascii_whitespace() {
            continue;
        }
        let rest = tag[from..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let value = match rest.chars().next() {
            Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
            _ => rest
                .split(|c: char| c.is_whitespace() || c == '>')
                .next()
                .unwrap_or(""),
        };
        return Some(decode_entities(value));
    }
    None
}

pub(super) fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let entity = rest[1..]
            .find(';')
            .filter(|&e| e <= 10)
            .map(|e| &rest[1..=e]);
        let decoded = entity.and_then(|e| match e {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ => {
                let n = e.strip_prefix('#')?;
                let code = match n.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => n.parse().ok()?,
                };
                char::from_u32(code)
            }
        });
        match (entity, decoded) {
            (Some(e), Some(c)) => {
                out.push(c);
                rest = &rest[e.len() + 2..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Collapse runs of spaces within lines and of blank lines between them.
fn squeeze(s: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in s.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(&line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{Decided, FileState};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn project_root() -> PathBuf {
        crate::testdir::root().to_path_buf()
    }

    /// A local server that answers every request with what `route` makes
    /// of its `METHOD /path` (and of the server's own `host:port`), and
    /// keeps what it was asked.
    struct Server {
        addr: SocketAddr,
        asked: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
    }

    impl Server {
        fn start(route: impl Fn(&str, &str) -> String + Send + 'static) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let asked = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (seen, stopped) = (asked.clone(), stop.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else { continue };
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf) {
                            Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                            _ => break,
                        }
                    }
                    let text = String::from_utf8_lossy(&request);
                    let mut words = text.split_whitespace();
                    let line = format!(
                        "{} {}",
                        words.next().unwrap_or(""),
                        words.next().unwrap_or("")
                    );
                    let response = route(&line, &addr.to_string());
                    seen.lock().unwrap().push(line);
                    let _ = stream.write_all(response.as_bytes());
                }
            });
            Server { addr, asked, stop }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.addr)
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            // Wake the thread out of `accept`.
            let _ = TcpStream::connect(self.addr);
        }
    }

    fn moved(status: u16, location: &str) -> String {
        format!(
            "HTTP/1.1 {status} Moved\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        )
    }

    fn page(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// A server whose `/start` redirects to `location`, and whose every
    /// other path is a page saying which it is.
    fn redirecting(status: u16, location: String) -> Server {
        Server::start(move |line, _| match line {
            "GET /start" => moved(status, &location),
            other => page(&format!("landed on {other}")),
        })
    }

    /// The tool, called with nobody to turn to.
    fn call(args: Value) -> Result<String> {
        let root = project_root();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: true,
        };
        WebFetchTool.call(&mut ctx, args)
    }

    /// The tool, called as a session's loop calls it — with `escort`, and
    /// approved or not.
    fn escorted(args: Value, approved: bool, escort: &mut dyn Escort) -> Result<String> {
        let root = project_root();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved,
        };
        WebFetchTool
            .call_escorted(&mut ctx, args, escort)
            .map(|out| out.text)
    }

    /// Whoever decides a redirect, scripted: what it answers to each hop,
    /// and the hops it was put.
    struct Decides<'a> {
        hops: Vec<Value>,
        answer: Box<dyn FnMut(&Value) -> Decided + 'a>,
    }

    impl<'a> Decides<'a> {
        fn with(answer: impl FnMut(&Value) -> Decided + 'a) -> Self {
            Decides {
                hops: Vec::new(),
                answer: Box::new(answer),
            }
        }

        /// Every hop may be followed, as it was put.
        fn yes() -> Self {
            Self::with(|hop| Some(Ok(hop.to_string())))
        }

        /// Every hop is refused with `refusal`.
        fn no(refusal: &'a str) -> Self {
            Self::with(move |_| Some(Err(refusal.to_string())))
        }
    }

    impl Escort for Decides<'_> {
        fn onward(&mut self, tool: &str, arguments: &str) -> Decided {
            assert_eq!(tool, "web_fetch");
            let hop: Value = serde_json::from_str(arguments).expect("a hop's arguments");
            let answer = (self.answer)(&hop);
            self.hops.push(hop);
            answer
        }
    }

    /// A fetch of `url` with `escort` to decide its redirects: what came
    /// of it, in short.
    fn fetched(url: &str, escort: &mut dyn Escort) -> Result<String> {
        match fetch("GET", url, &json!({ "url": url }), Some(escort))? {
            Fetched::Halted(told) => Ok(told),
            Fetched::Page { response, landed } => Ok(format!(
                "{} {:?} {}",
                response.status,
                landed,
                String::from_utf8_lossy(&response.body)
            )),
        }
    }

    #[test]
    fn a_redirect_is_not_followed_with_nobody_to_decide_it() {
        let server = redirecting(302, "/next".into());
        let (start, next) = (server.url("/start"), server.url("/next"));
        let halted = format!(
            "HTTP 302 Moved [redirect not followed]\n\n{start} redirects to {next}, which \
             was not fetched: a redirect needs approval of its own. To read it, call \
             web_fetch with that URL; that call is approved or refused like any other."
        );
        // Called outside a session's loop.
        assert_eq!(call(json!({ "url": start })).unwrap(), halted);
        // Called by one, without approval: whoever is there is not asked.
        let mut all = Decides::yes();
        let out = escorted(json!({ "url": start }), false, &mut all).unwrap();
        assert_eq!(out, halted);
        assert!(all.hops.is_empty());
        // Whoever is there has nobody to put it to (`None`).
        let mut nobody = Decides::with(|_| None);
        let out = escorted(json!({ "url": start }), true, &mut nobody).unwrap();
        assert_eq!(out, halted);
        assert_eq!(nobody.hops.len(), 1);
        assert_eq!(server.asked(), ["GET /start", "GET /start", "GET /start"]);
        // Approved, and the hop allowed: followed, and the result says so.
        let out = escorted(json!({ "url": start }), true, &mut all).unwrap();
        assert_eq!(
            out,
            format!("HTTP 200 OK [redirected to {next}]\n\nlanded on GET /next")
        );
        // A page that is where it was asked for says nothing of redirects.
        let out = call(json!({ "url": next })).unwrap();
        assert_eq!(out, "HTTP 200 OK\n\nlanded on GET /next");
    }

    /// What is put to whoever decides: the call the hop amounts to — the
    /// same arguments for the address the redirect names, marked with the
    /// one that answered.
    #[test]
    fn a_hop_is_put_as_the_call_it_amounts_to() {
        let server = Server::start(|line, _| match line {
            "GET /start" => moved(302, "/middle"),
            "GET /middle" => moved(302, "/end"),
            other => page(&format!("landed on {other}")),
        });
        let start = server.url("/start");
        let mut all = Decides::yes();
        let args = json!({ "url": start, "raw": true, "max_chars": 50 });
        let out = escorted(args, true, &mut all).unwrap();
        assert!(out.ends_with("landed on GET /end"), "{out}");
        assert_eq!(
            all.hops,
            [
                json!({
                    "url": server.url("/middle"),
                    "raw": true,
                    "max_chars": 50,
                    "redirected_from": start,
                }),
                json!({
                    "url": server.url("/end"),
                    "raw": true,
                    "max_chars": 50,
                    "redirected_from": server.url("/middle"),
                }),
            ]
        );
        // The credentials an address carries are not said again.
        let with_login = format!("http://me:secret@{}/start", server.addr);
        let mut all = Decides::yes();
        assert!(escorted(json!({ "url": with_login }), true, &mut all).is_ok());
        assert_eq!(all.hops[0]["redirected_from"], json!(start));
        // …and go on where the redirect stays with the address they were for.
        assert_eq!(
            all.hops[0]["url"],
            json!(format!("http://me:secret@{}/middle", server.addr))
        );
    }

    /// The mark of a hop is the tool's to write: a call that carries it is
    /// refused, whoever decides and whatever they said.
    #[test]
    fn a_call_marked_as_a_redirect_is_refused() {
        let server = redirecting(302, "/next".into());
        let forged = json!({
            "url": server.url("/next"),
            "redirected_from": server.url("/start"),
        });
        let mut all = Decides::yes();
        for out in [
            call(forged.clone()),
            escorted(forged.clone(), true, &mut all),
        ] {
            let err = format!("{:#}", out.unwrap_err());
            assert!(
                err.starts_with("`redirected_from` is not an argument of web_fetch."),
                "{err}"
            );
        }
        assert!(server.asked().is_empty(), "{:?}", server.asked());
        assert!(all.hops.is_empty());
    }

    #[test]
    fn redirects_that_are_allowed_are_followed_relative_ones_included() {
        let server = Server::start(|line, me| match line {
            "GET /start" => moved(301, "/docs/v1/index?lang=en"),
            "GET /docs/v1/index?lang=en" => moved(302, "../v2/./intro#top"),
            "GET /docs/v2/intro" => moved(307, "?page=2"),
            "GET /docs/v2/intro?page=2" => moved(308, &format!("//{me}/a/b/../final")),
            "GET /a/final" => moved(303, &format!("http://{me}/end")),
            other => page(&format!("landed on {other}")),
        });
        let mut all = Decides::yes();
        let out = fetched(&server.url("/start"), &mut all).unwrap();
        let end = server.url("/end");
        assert_eq!(out, format!("200 Some({end:?}) landed on GET /end"));
        assert_eq!(
            server.asked(),
            [
                "GET /start",
                "GET /docs/v1/index?lang=en",
                "GET /docs/v2/intro",
                "GET /docs/v2/intro?page=2",
                "GET /a/final",
                "GET /end",
            ]
        );
        // Each was decided on the address it resolves to.
        let decided: Vec<&str> = (all.hops.iter())
            .map(|hop| hop["url"].as_str().unwrap())
            .collect();
        assert_eq!(
            decided,
            [
                server.url("/docs/v1/index?lang=en"),
                server.url("/docs/v2/intro"),
                server.url("/docs/v2/intro?page=2"),
                server.url("/a/final"),
                end,
            ]
        );
    }

    #[test]
    fn a_refused_redirect_ends_the_fetch_naming_the_addresses_and_the_reason() {
        let target = redirecting(302, "/unused".into());
        let secret = target.url("/secret?token=1");
        let server = redirecting(302, secret.clone());
        let start = server.url("/start");
        // A refusal is worded for a call: "error: " is the result's.
        let by_rule = "error: refused by the permission rule `web_fetch(domain:x.test)` \
                       (project, /p/atelier.toml). The user has ruled this out: do not retry it \
                       in another form — take an approach the rule does not cover, or ask the \
                       user.";
        let err = fetched(&start, &mut Decides::no(by_rule)).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "the redirect from {start} to {secret} was not followed: refused by the \
                 permission rule `web_fetch(domain:x.test)` (project, /p/atelier.toml). The \
                 user has ruled this out: do not retry it in another form — take an approach \
                 the rule does not cover, or ask the user."
            )
        );
        // The user's no at the prompt was to the redirect, not to a tool.
        let err = fetched(&start, &mut Decides::no(DENIED)).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "the redirect from {start} to {secret} was not followed: the user refused it. \
                 Do not fetch that address in a call of its own either: go on without it, or \
                 ask the user."
            )
        );
        // The address was never asked.
        assert_eq!(server.asked(), ["GET /start", "GET /start"]);
        assert!(target.asked().is_empty(), "{:?}", target.asked());
        // A refusal of a later hop: the ones before it were followed.
        let chain = Server::start(move |line, _| match line {
            "GET /start" => moved(302, "/middle"),
            _ => moved(302, &secret),
        });
        let mut picky = Decides::with(|hop| {
            let url = hop["url"].as_str().unwrap();
            Some(match url.ends_with("/middle") {
                true => Ok(hop.to_string()),
                false => Err("error: no".to_string()),
            })
        });
        let err = format!(
            "{:#}",
            fetched(&chain.url("/start"), &mut picky).unwrap_err()
        );
        assert!(
            err.starts_with(&format!("the redirect from {} to ", chain.url("/middle"))),
            "{err}"
        );
        assert!(err.ends_with("was not followed: no"), "{err}");
        assert_eq!(chain.asked(), ["GET /start", "GET /middle"]);
        assert!(target.asked().is_empty());
    }

    /// What was approved is what is fetched: a hook may have sent the hop
    /// to another address.
    #[test]
    fn a_hop_goes_where_it_was_approved_to_go() {
        let server = redirecting(302, "/next".into());
        let (start, mirror) = (server.url("/start"), server.url("/mirror"));
        let mut rewriting = Decides::with(|hop| {
            let mut hop = hop.clone();
            hop["url"] = json!(mirror);
            Some(Ok(hop.to_string()))
        });
        let out = fetched(&start, &mut rewriting).unwrap();
        assert_eq!(out, format!("200 Some({mirror:?}) landed on GET /mirror"));
        assert_eq!(server.asked(), ["GET /start", "GET /mirror"]);
        // …but nowhere this tool does not go, and not round in a circle.
        for (to, why) in [
            (
                "file:///etc/passwd",
                "a hook sent it on to \"file:///etc/passwd\", which is not an address that can \
                 be read",
            ),
            (start.as_str(), "which this fetch has already been through"),
        ] {
            let mut astray = Decides::with(|hop| {
                let mut hop = hop.clone();
                hop["url"] = json!(to);
                Some(Ok(hop.to_string()))
            });
            let err = format!("{:#}", fetched(&start, &mut astray).unwrap_err());
            assert!(err.ends_with(why), "{err}");
        }
    }

    #[test]
    fn a_redirect_loop_and_a_long_chain_end_the_fetch() {
        let server = Server::start(|line, me| match line {
            "GET /a" => moved(302, "/b"),
            "GET /b" => moved(302, &format!("http://{me}/a#again")),
            "GET /self" => moved(301, "/self"),
            line => {
                let n: usize = line.rsplit('/').next().unwrap().parse().unwrap();
                moved(302, &format!("/n/{}", n + 1))
            }
        });
        let mut all = Decides::yes();
        let err = format!("{:#}", fetched(&server.url("/a"), &mut all).unwrap_err());
        assert_eq!(
            err,
            format!(
                "redirect loop: {} redirects to {}, which this fetch has already been through",
                server.url("/b"),
                server.url("/a")
            )
        );
        assert_eq!(server.asked(), ["GET /a", "GET /b"]);
        let err = format!("{:#}", fetched(&server.url("/self"), &mut all).unwrap_err());
        assert!(err.starts_with("redirect loop: "), "{err}");
        assert_eq!(server.asked().len(), 3);
        // Nobody is asked about a hop that leads nowhere.
        assert_eq!(all.hops.len(), 1);

        // Ten redirects are followed; the eleventh is not.
        let err = format!("{:#}", fetched(&server.url("/n/0"), &mut all).unwrap_err());
        assert_eq!(
            err,
            format!(
                "too many redirects: gave up after 10, at {} redirecting to {}",
                server.url("/n/10"),
                server.url("/n/11")
            )
        );
        let asked = server.asked();
        assert_eq!(asked.len(), 3 + 11, "{asked:?}");
        assert_eq!(asked.last().unwrap(), "GET /n/10");
    }

    #[test]
    fn a_redirect_out_of_http_ends_the_fetch() {
        let mut all = Decides::yes();
        for (location, why) in [
            (
                "ftp://files.test/x",
                "a `ftp:` address, which web_fetch does not fetch",
            ),
            (
                "file:///etc/passwd",
                "a `file:` address, which web_fetch does not fetch",
            ),
            (
                "javascript:alert(1)",
                "a `javascript:` address, which web_fetch does not fetch",
            ),
            (
                "http:/one-slash",
                "which is not an address that can be read",
            ),
            ("/a b", "which is not an address that can be read"),
            ("//", "which is not an address that can be read"),
        ] {
            let server = redirecting(302, location.to_string());
            let start = server.url("/start");
            let err = format!("{:#}", fetched(&start, &mut all).unwrap_err());
            assert_eq!(err, format!("{start} redirects to {location:?}, {why}"));
            assert_eq!(server.asked(), ["GET /start"]);
        }
        assert!(all.hops.is_empty());
        // An address the client and the rules would not read alike is not
        // put to anybody: a decision on it would be one on another.
        let server = redirecting(302, "http://exämple.test/x".to_string());
        let start = server.url("/start");
        let out = fetched(&start, &mut all).unwrap();
        assert_eq!(
            out,
            format!(
                "HTTP 302 Moved [redirect not followed]\n\n{start} redirects to \
                 http://exämple.test/x, which was not fetched: its address cannot be read with \
                 certainty. To read it, call web_fetch with that URL; that call is approved or \
                 refused like any other."
            )
        );
        assert!(all.hops.is_empty());
        // A `3xx` that names nowhere is the answer itself.
        let server = Server::start(|_, _| {
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        });
        let out = fetched(&server.url("/"), &mut all).unwrap();
        assert_eq!(out, "304 None ");
        let server = Server::start(|_, _| {
            "HTTP/1.1 302 Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi".into()
        });
        assert_eq!(fetched(&server.url("/"), &mut all).unwrap(), "302 None hi");
    }

    #[test]
    fn a_redirect_changes_the_method_as_a_browser_would() {
        let server = Server::start(|line, _| match line.split_once(' ').unwrap().1 {
            "/see-other" => moved(303, "/done"),
            "/found" => moved(302, "/done"),
            "/temporary" => moved(307, "/done"),
            _ => page("ok"),
        });
        for (method, path, then) in [
            ("POST", "/see-other", "GET"),
            ("DELETE", "/see-other", "GET"),
            ("HEAD", "/see-other", "HEAD"),
            ("POST", "/found", "GET"),
            ("PUT", "/found", "PUT"),
            ("POST", "/temporary", "POST"),
        ] {
            let url = server.url(path);
            let args = json!({ "url": url, "method": method });
            let mut all = Decides::yes();
            assert!(fetch(method, &url, &args, Some(&mut all)).is_ok());
            let asked = server.asked();
            assert_eq!(
                asked[asked.len() - 2..],
                [format!("{method} {path}"), format!("{then} /done")]
            );
            // The hop was decided with the method it goes on with.
            assert_eq!(all.hops[0]["method"], json!(then), "{method} {path}");
        }
    }

    #[test]
    fn a_location_is_resolved_against_the_url_that_answered() {
        for (base, location, expected) in [
            // Absolute: a change of host, and of scheme, is seen as one.
            (
                "http://h.test/a/b?q=1",
                "https://o.test/x",
                "https://o.test/x",
            ),
            (
                "https://h.test/a/b",
                "http://h.test/a/b",
                "http://h.test/a/b",
            ),
            ("http://h.test/a", "https://o.test", "https://o.test/"),
            ("http://h.test/a", "HTTPS://O.test/x", "https://O.test/x"),
            // `//host`: the scheme of the base.
            ("https://h.test/a/b", "//o.test/x?y", "https://o.test/x?y"),
            ("http://h.test/a/b", "//o.test", "http://o.test/"),
            // A path, on the same host and port.
            (
                "http://h.test:8080/a/b?q=1",
                "/c/d",
                "http://h.test:8080/c/d",
            ),
            ("http://h.test/a/b", "/c?d=/../e", "http://h.test/c?d=/../e"),
            // Relative: in the directory of the base.
            ("http://h.test/a/b?q=1", "c", "http://h.test/a/c"),
            ("http://h.test/a/b/", "c", "http://h.test/a/b/c"),
            ("http://h.test", "c", "http://h.test/c"),
            ("http://h.test/a/b", "../../../c", "http://h.test/c"),
            ("http://h.test/a/b", "./c/./d/..", "http://h.test/a/c/"),
            ("http://h.test/a/b", "..", "http://h.test/"),
            // A query alone, a fragment alone.
            ("http://h.test/a/b?q=1", "?r=2", "http://h.test/a/b?r=2"),
            ("http://h.test/a/b?q=1", "#frag", "http://h.test/a/b?q=1"),
            ("http://h.test/a/b", "/c#frag", "http://h.test/c"),
            // Dot segments are gone before the rules see the address,
            // however they are written.
            ("http://h.test/a", "/public/../admin", "http://h.test/admin"),
            (
                "http://h.test/a",
                "/public/%2e%2E/admin",
                "http://h.test/admin",
            ),
            (
                "http://h.test/a",
                "https://o.test/x/.%2e/y",
                "https://o.test/y",
            ),
            // Credentials go only where the base's authority does.
            ("http://u:p@h.test/a", "/b", "http://u:p@h.test/b"),
            ("http://u:p@h.test/a", "http://h.test/b", "http://h.test/b"),
        ] {
            assert_eq!(
                resolve(base, location).as_deref(),
                Ok(expected),
                "{base} + {location}"
            );
        }
        for location in [
            "ftp://x.test/y",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:a@b.test",
            "data:text/plain,x",
            "http:/x",
            "https:x",
            "http:///x",
            "//",
            "///x",
            "/a b",
            "/a\\b",
            "x:y/z",
            "/a\tb",
        ] {
            assert!(resolve("http://h.test/a", location).is_err(), "{location}");
        }
    }

    #[test]
    fn urls_are_shown_without_credentials_and_read_as_the_client_reads_them() {
        assert_eq!(shown("http://u:p@h.test:81/a?b"), "http://h.test:81/a?b");
        assert_eq!(shown("http://h.test/a@b"), "http://h.test/a@b");
        assert_eq!(shown("not a url"), "not a url");
        for (url, host) in [
            ("http://127.0.0.1:8080/x", Some("127.0.0.1")),
            ("https://EXAMPLE.com./", Some("example.com")),
            ("http://u:p@h.test/x", Some("h.test")),
            ("http://[::1]:8080/", Some("::1")),
            ("ftp://h.test/", None),
            ("http://exämple.test/", None),
            ("nonsense", None),
        ] {
            assert_eq!(client_host(url).as_deref(), host, "{url}");
        }
    }

    #[test]
    fn fetches_body_from_local_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = "hello from test server";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let url = format!("http://{addr}/");
        let root = project_root();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let out = WebFetchTool.call(&mut ctx, json!({"url": url})).unwrap();
        server.join().unwrap();

        assert!(out.starts_with("HTTP 200"));
        assert!(out.contains("hello from test server"));
    }

    #[test]
    fn malformed_url_errors() {
        let root = project_root();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        assert!(
            WebFetchTool
                .call(&mut ctx, json!({"url": "not a url"}))
                .is_err()
        );
    }

    #[test]
    fn missing_url_errors() {
        let root = project_root();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        assert!(WebFetchTool.call(&mut ctx, json!({})).is_err());
    }

    #[test]
    fn connection_failure_errors() {
        // Bind then immediately drop, so the port is (almost certainly) refused.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let url = format!("http://{addr}/");
        let root = project_root();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        assert!(WebFetchTool.call(&mut ctx, json!({"url": url})).is_err());
    }

    #[test]
    fn html_becomes_readable_text() {
        let html = r#"<html><head><title>T</title><style>p{color:red}</style></head>
            <body><h1>Main &amp; Title</h1><script>var x = "<p>no</p>";</script>
            <p>Hello <b>world</b>, see <a href="https://e.x/a?b=1&amp;c=2">the docs</a>.</p>
            <!-- hidden --><ul><li>one</li><li>two&#33;</li></ul><p>caf&#xE9;&nbsp;ok</p></body></html>"#;
        assert_eq!(
            html_to_text(html),
            "# Main & Title\n\nHello world, see [the docs](https://e.x/a?b=1&c=2).\n\n- one\n- two!\n\ncafé ok"
        );
    }

    #[test]
    fn pages_long_results() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = "0123456789";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let root = project_root();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let out = WebFetchTool
            .call(
                &mut ctx,
                json!({"url": format!("http://{addr}/"), "offset": 3, "max_chars": 4}),
            )
            .unwrap();
        server.join().unwrap();
        assert!(out.contains("[characters 3-7 of 10]"), "{out}");
        assert!(out.contains("\n\n3456\n"), "{out}");
        assert!(out.contains("fetch again with offset 7"), "{out}");
    }
}
