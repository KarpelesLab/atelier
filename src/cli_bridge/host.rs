//! atelier's own tools, offered to CLI backends over MCP.
//!
//! The CLI can launch a separate MCP server, but atelier's tools need
//! the live session: the project root they're
//! confined to, the read-tracking that guards edits, the approval prompt and
//! the "always allow" list. So the server the CLI launches is only a relay:
//! `atelier mcp-serve <socket>` ([`relay`]) connects back to the atelier
//! process that started it, over a Unix socket in a private directory
//! (a [`Scratch`] in the user's runtime directory, never one in the
//! temporary directory), and pipes MCP's stdio JSON-RPC through it. The protocol is answered here,
//! in the original process: `initialize` and `tools/list` directly, and
//! `tools/call` by handing the call to the bridge's event loop
//! ([`super::Incoming::Call`]), which runs it with the session's tools and
//! interface — mid-turn or while idle — and sends back the result.
//!
//! The relay authenticates with a random token, passed to it through the
//! environment of the MCP server entry atelier gives the CLI; connections
//! that don't present it are dropped.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::Incoming;
use crate::mcp::server;
use crate::provider::ToolSpec;
use crate::scratch::Scratch;
use crate::tools::ToolOutput;

/// The MCP server name; claude exposes the tools as `mcp__atelier__<tool>`.
pub use server::SERVER_NAME;
/// Environment variable carrying the relay's token.
const TOKEN_ENV: &str = "ATELIER_MCP_TOKEN";

/// A `tools/call` waiting for the session to run it.
pub struct ToolRequest {
    pub name: String,
    pub arguments: Value,
    /// The output, and whether the call succeeded.
    pub reply: Sender<(ToolOutput, bool)>,
}

/// The socket end of the relay, owned by the bridge. Dropping it removes the
/// socket (its directory included).
pub struct Host {
    /// The socket's directory: private, and removed with this.
    _dir: Scratch,
    socket: PathBuf,
    token: String,
    live: Arc<std::sync::atomic::AtomicBool>,
}

impl Host {
    /// Listen for relays, serving `specs`; tool calls go to `calls`.
    pub fn start(specs: Vec<ToolSpec>, calls: Sender<Incoming>) -> Result<Self> {
        let token = super::new_uuid();
        // Private (0700): the socket is reachable only by this user.
        let dir = Scratch::runtime("relay").context("making a directory for the relay's socket")?;
        let socket = dir.path().join("mcp.sock");
        let listener = {
            let (short, _handle) = short(&socket)?;
            UnixListener::bind(short)
                .with_context(|| format!("listening on {}", socket.display()))?
        };
        let specs = Arc::new(specs);
        let expected = token.clone();
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let listening = live.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if !listening.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (specs, calls, token) = (Arc::clone(&specs), calls.clone(), expected.clone());
                std::thread::spawn(move || {
                    let _ = serve(stream, &token, &specs, &calls);
                });
            }
        });
        Ok(Self {
            _dir: dir,
            socket,
            token,
            live,
        })
    }

    /// The stdio server entry that launches the relay.
    pub fn mcp_entry(&self) -> Result<Value> {
        let exe = crate::app::helper_exe().context("locating the atelier executable")?;
        Ok(json!({
            "type": "stdio",
            "command": exe,
            "args": ["mcp-serve", self.socket],
            "env": { TOKEN_ENV: self.token },
        }))
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Wake accept so each restart releases the thread and tool schemas.
        self.live.store(false, std::sync::atomic::Ordering::Release);
        if let Ok((short, _handle)) = short(&self.socket) {
            let _ = UnixStream::connect(short);
        }
        // The directory goes with `_dir`, after this.
    }
}

/// `socket` as a path that fits in a socket address: itself, or — a
/// runtime directory deep in a long home — through a handle on its
/// directory, which must outlive the bind or connect.
fn short(socket: &std::path::Path) -> Result<(PathBuf, Option<std::fs::File>)> {
    crate::coord::short_socket(socket).with_context(|| {
        format!(
            "{} is too long for a socket path; point {} at a shorter directory",
            socket.display(),
            crate::coord::ENV_DIR
        )
    })
}

/// Serve one relay connection: check its token, then answer JSON-RPC lines.
fn serve(
    stream: UnixStream,
    token: &str,
    specs: &[ToolSpec],
    calls: &Sender<Incoming>,
) -> Result<()> {
    let mut out = io::BufWriter::new(stream.try_clone()?);
    let mut lines = BufReader::new(stream).lines();
    if lines.next().transpose()?.as_deref() != Some(token) {
        return Ok(()); // not our relay
    }
    for line in lines {
        let Ok(msg) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        let reply = handle(&msg, specs, |name, arguments| {
            let (tx, rx) = mpsc::channel();
            let req = ToolRequest {
                name: name.to_string(),
                arguments,
                reply: tx,
            };
            let failed = |msg: &str| (ToolOutput::text(msg.to_string()), false);
            if calls.send(Incoming::Call(req)).is_err() {
                return failed("error: atelier is shutting down");
            }
            rx.recv()
                .unwrap_or_else(|_| failed("error: atelier dropped the call"))
        });
        if let Some(reply) = reply {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Answer one MCP JSON-RPC message; `None` for notifications. Tool calls go
/// through `call(name, arguments) -> (output, ok)`. The protocol itself is
/// [`server::answer`], shared with `atelier mcp`; what is the relay's own is
/// the listing.
fn handle(
    msg: &Value,
    specs: &[ToolSpec],
    call: impl FnOnce(&str, Value) -> (ToolOutput, bool),
) -> Option<Value> {
    // `alwaysLoad`: claude otherwise defers MCP tools behind a search
    // step, and these replace its everyday built-ins.
    let listing = || {
        let entry = |s: &ToolSpec| {
            json!({
                "name": s.name,
                "description": s.description,
                "inputSchema": s.parameters,
                "_meta": { "anthropic/alwaysLoad": true },
            })
        };
        specs.iter().map(entry).collect()
    };
    server::answer(msg, listing, call)
}

/// `atelier mcp-serve <socket>`: what the CLI launches. Connects to the
/// atelier process listening on `socket`, authenticates, and pipes stdio
/// through until either side closes.
pub fn relay(socket: &str) -> Result<()> {
    let token = std::env::var(TOKEN_ENV)
        .with_context(|| format!("{TOKEN_ENV} not set (mcp-serve is launched by atelier)"))?;
    let mut sock = {
        let (short, _handle) = short(std::path::Path::new(socket))?;
        UnixStream::connect(short).with_context(|| format!("connecting to {socket}"))?
    };
    writeln!(sock, "{token}")?;
    let mut up = sock.try_clone()?;
    std::thread::spawn(move || {
        let _ = forward(io::stdin().lock(), &mut up);
        let _ = up.shutdown(std::net::Shutdown::Write);
    });
    forward(BufReader::new(sock), &mut io::stdout().lock())?;
    Ok(())
}

/// Forward each JSON line immediately, including small handshake frames.
fn forward(mut from: impl BufRead, to: &mut impl Write) -> io::Result<()> {
    let mut line = Vec::new();
    while from.read_until(b'\n', &mut line)? != 0 {
        to.write_all(&line)?;
        to.flush()?;
        line.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }]
    }

    fn no_call(_: &str, _: Value) -> (ToolOutput, bool) {
        panic!("unexpected tool call")
    }

    #[test]
    fn initialize_echoes_protocol_version() {
        let r = handle(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {"protocolVersion": "2025-03-26"}}),
            &specs(),
            no_call,
        )
        .unwrap();
        assert_eq!(r["id"], 1);
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["serverInfo"]["name"], "atelier");
        assert!(r["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn lists_tools_with_input_schema() {
        let r = handle(
            &json!({"jsonrpc": "2.0", "id": "a", "method": "tools/list"}),
            &specs(),
            no_call,
        )
        .unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "read");
        assert_eq!(tools[0]["inputSchema"]["type"], "object");
        assert_eq!(tools[0]["_meta"]["anthropic/alwaysLoad"], true);
    }

    #[test]
    fn calls_tools_and_reports_errors() {
        let call = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                          "params": {"name": "read", "arguments": {"path": "a"}}});
        let r = handle(&call, &specs(), |name, args| {
            assert_eq!(name, "read");
            assert_eq!(args, json!({"path": "a"}));
            (ToolOutput::text("contents".into()), true)
        })
        .unwrap();
        assert_eq!(r["result"]["content"][0]["text"], "contents");
        assert_eq!(r["result"]["isError"], false);

        let r = handle(&call, &specs(), |_, _| {
            (ToolOutput::text("error: nope".into()), false)
        })
        .unwrap();
        assert_eq!(r["result"]["isError"], true);

        // Missing arguments become an empty object.
        let bare = json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call",
                          "params": {"name": "read"}});
        handle(&bare, &specs(), |_, args| {
            assert_eq!(args, json!({}));
            (ToolOutput::default(), true)
        });

        // Images ride along as MCP image content.
        let r = handle(&call, &specs(), |_, _| {
            let out = ToolOutput {
                text: "[image]".into(),
                images: vec![crate::tools::ToolImage {
                    mime: "image/png".into(),
                    data: "AAAA".into(),
                }],
            };
            (out, true)
        })
        .unwrap();
        assert_eq!(
            r["result"]["content"][1],
            json!({"type": "image", "data": "AAAA", "mimeType": "image/png"})
        );
    }

    #[test]
    fn notifications_get_no_reply_and_unknown_methods_an_error() {
        let n = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert!(handle(&n, &specs(), no_call).is_none());
        let r = handle(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "resources/list"}),
            &specs(),
            no_call,
        )
        .unwrap();
        assert_eq!(r["error"]["code"], -32601);
    }

    #[test]
    fn socket_round_trip_requires_token() {
        let (tx, rx) = mpsc::channel();
        let host = Host::start(specs(), tx).unwrap();
        // Answer tool calls the way the bridge would.
        std::thread::spawn(move || {
            for inc in rx {
                if let Incoming::Call(req) = inc {
                    let _ = req
                        .reply
                        .send((ToolOutput::text(format!("ran {}", req.name)), true));
                }
            }
        });

        // Wrong token: the connection is dropped without an answer.
        let mut bad = UnixStream::connect(&host.socket).unwrap();
        writeln!(bad, "wrong-token").unwrap();
        writeln!(bad, r#"{{"jsonrpc":"2.0","id":1,"method":"ping"}}"#).unwrap();
        let mut s = String::new();
        assert_eq!(BufReader::new(&bad).read_line(&mut s).unwrap(), 0);

        let mut good = UnixStream::connect(&host.socket).unwrap();
        writeln!(good, "{}", host.token).unwrap();
        writeln!(
            good,
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"read","arguments":{{}}}}}}"#
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(&good).read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["result"]["content"][0]["text"], "ran read");

        // Its directory is not one in the temporary directory, and goes
        // with it.
        let dir = host.socket.parent().unwrap().to_path_buf();
        assert_ne!(dir.parent(), Some(std::env::temp_dir().as_path()));
        drop(host);
        assert!(!dir.exists());
    }
}
