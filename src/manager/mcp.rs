//! `atelier manager mcp`: Atelier Manager's tools ([`super::tools`]) as an
//! MCP server over stdio, one JSON-RPC message per line, for another
//! program's agent to run the operator's sessions with.
//!
//! The protocol is [`crate::mcp::server::answer`], shared with `atelier
//! mcp`. What this server adds to it:
//!
//! - **`instructions`** in the `initialize` result: how the tools go
//!   together ([`tools::guide`]), for clients that pass it to their model.
//! - **The operator's switch on tool approvals**, as [`tools::Switch`] has
//!   it: `--no-approvals` keeps them for as long as the server runs;
//!   without it `[manager] approvals` in the operator's own file is read
//!   at every decision, so that it counts from the moment it is set.
//! - **Cancellation.** `session_wait` blocks for as long as it is told to,
//!   so input is read on a thread of its own and a call can be cut short:
//!   by `notifications/cancelled` naming it (no response is sent, as the
//!   protocol asks), or by the client closing the stream. While a call
//!   runs, a `ping` is answered at once and other requests wait their turn.
//!
//! No session is opened here and nothing is claimed: the server looks at
//! the board and speaks to the sessions' own sockets, as the dashboard
//! does. It serves one call at a time, in the order they arrive.

use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use anyhow::Result;
use serde_json::{Value, json};

use super::tools::{self, Policy, Switch};
use crate::mcp::server::{answer, error};
use crate::tools::{FileState, Tool, ToolCtx, ToolOutput, ToolRegistry};

const USAGE: &str = "\
usage: atelier manager mcp [--no-approvals]

Serve Atelier Manager's controls over MCP on stdin/stdout, for an agent to
run your sessions with: list them, start one, send work, wait, read the
replies, answer questions and tool approvals, end one. Launched by an MCP
client:

    {\"command\": \"atelier\", \"args\": [\"manager\", \"mcp\"]}

  --no-approvals   keep tool approvals to yourself: the agent is told what a
                   session asks to run, and that you decide. Without it,
                   [manager] approvals = false in your own atelier.toml does
                   the same, from the moment you set it: the file is read at
                   each decision

See docs/manager-tools.md.";

/// `atelier manager mcp …`: serve until the client closes the stream.
pub(super) fn run(args: &[String]) -> Result<u8> {
    let mut switch = Switch::User;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(0);
            }
            // The flag can only keep approvals back, and nothing in a file
            // gives them again.
            "--no-approvals" => switch = Switch::Fixed(Policy { approvals: false }),
            other => {
                eprintln!("atelier: unknown argument '{other}'\n\n{USAGE}");
                return Ok(crate::headless::EXIT_USAGE);
            }
        }
    }
    // Without the flag the choice is the one in the operator's own file,
    // read again at each decision. A file that cannot be read may have
    // said no: said here once, and by each decision that it holds back.
    if let Err(e) = switch.read() {
        eprintln!(
            "warning: {e:#}; tool approvals stay with the operator until the file can be read"
        );
    }
    let served = Served {
        tools: &tools::registry(switch),
        guide: &tools::guide(switch),
        root: &std::env::current_dir()?,
    };
    serve(&served, lines(io::stdin()), io::stdout().lock())?;
    Ok(0)
}

/// What the client sent, as the reading thread hands it over.
enum Incoming {
    Message(Value),
    /// A line that is no message: the error to answer it with.
    Invalid(Value),
    /// The stream ended.
    End,
}

/// Read `input` on a thread of its own, so that a call in progress can
/// hear of its cancellation.
fn lines(input: impl io::Read + Send + 'static) -> Receiver<Incoming> {
    let (tx, incoming) = mpsc::channel();
    std::thread::spawn(move || {
        for line in io::BufReader::new(input).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let read = match serde_json::from_str::<Value>(&line) {
                Ok(message) if message.is_object() => Incoming::Message(message),
                // Batches left the protocol in 2025-06-18.
                Ok(_) => Incoming::Invalid(error(
                    Value::Null,
                    -32600,
                    "invalid request: expected one JSON-RPC message (an object) per line",
                )),
                Err(e) => {
                    Incoming::Invalid(error(Value::Null, -32700, &format!("parse error: {e}")))
                }
            };
            if tx.send(read).is_err() {
                return;
            }
        }
        let _ = tx.send(Incoming::End);
    });
    incoming
}

fn write(output: &mut impl Write, message: &Value) -> Result<()> {
    writeln!(output, "{message}")?;
    output.flush()?;
    Ok(())
}

/// What one server serves.
struct Served<'a> {
    tools: &'a ToolRegistry,
    /// The `instructions` of the handshake.
    guide: &'a str,
    /// What a relative directory in a call is relative to.
    root: &'a Path,
}

/// Answer what arrives on `incoming` until it ends, writing to `output`.
fn serve(served: &Served, incoming: Receiver<Incoming>, mut output: impl Write) -> Result<()> {
    let Served { tools, guide, root } = *served;
    // Requests that arrived while a call was running, in order.
    let mut waiting: VecDeque<Value> = VecDeque::new();
    let mut fstate = FileState::new();
    loop {
        let message = match waiting.pop_front() {
            Some(message) => message,
            None => match incoming.recv() {
                Ok(Incoming::Message(message)) => message,
                Ok(Incoming::Invalid(reply)) => {
                    write(&mut output, &reply)?;
                    continue;
                }
                Ok(Incoming::End) | Err(_) => return Ok(()),
            },
        };
        let listing = match message["method"].as_str() {
            Some("tools/list") => tools.all().map(listed).collect(),
            _ => Vec::new(),
        };
        // How the call in progress ended, when not by itself.
        let (mut cancelled, mut ended) = (false, false);
        let mut failed = None;
        let mut reply = answer(
            &message,
            || listing,
            |name, arguments| {
                let Some(tool) = tools.get(name) else {
                    let text = format!("error: unknown tool '{name}'");
                    return (ToolOutput::text(text), false);
                };
                // Asked from inside the call, wherever it waits.
                let mut stop = || {
                    while !(cancelled || ended) {
                        match incoming.try_recv() {
                            Ok(Incoming::Message(other)) => {
                                let request = other.get("id").is_some();
                                if other["method"] == "notifications/cancelled" {
                                    let id = &other["params"]["requestId"];
                                    cancelled = *id == message["id"];
                                    waiting.retain(|queued| queued["id"] != *id);
                                } else if other["method"] == "ping" && request {
                                    let pong = answer(&other, Vec::new, |_, _| unreachable!());
                                    if let Some(pong) = pong
                                        && let Err(e) = write(&mut output, &pong)
                                    {
                                        failed = Some(e);
                                        ended = true;
                                    }
                                } else if other.get("method").is_some() && request {
                                    waiting.push_back(other);
                                }
                            }
                            Ok(Incoming::Invalid(reply)) => {
                                if let Err(e) = write(&mut output, &reply) {
                                    failed = Some(e);
                                    ended = true;
                                }
                            }
                            Ok(Incoming::End) | Err(TryRecvError::Disconnected) => ended = true,
                            Err(TryRecvError::Empty) => break,
                        }
                    }
                    cancelled || ended
                };
                let mut ctx = ToolCtx {
                    project_root: root,
                    fstate: &mut fstate,
                    approved: true,
                };
                match tool.call_interruptible(&mut ctx, arguments, &mut stop) {
                    Ok(output) => (output, true),
                    Err(e) => (ToolOutput::text(format!("error: {e:#}")), false),
                }
            },
        );
        if let Some(e) = failed {
            return Err(e);
        }
        if ended {
            return Ok(());
        }
        // A cancelled request gets no response.
        if cancelled {
            continue;
        }
        if message["method"] == "initialize"
            && let Some(result) = reply.as_mut().and_then(|r| r.get_mut("result"))
        {
            result["instructions"] = json!(guide);
        }
        if let Some(reply) = reply {
            write(&mut output, &reply)?;
        }
    }
}

/// A tool's `tools/list` entry: its spec, and whether it only looks.
fn listed(tool: &dyn Tool) -> Value {
    let spec = tool.spec();
    let read_only = !tool.mutates(&json!({}));
    let mut annotations = json!({ "readOnlyHint": read_only });
    // What ends a session. The first only ends one with nothing left to
    // do; the second cuts its work short.
    if matches!(tool.name(), "session_close" | "session_stop") {
        annotations["destructiveHint"] = json!(true);
    }
    json!({
        "name": spec.name,
        "description": spec.description,
        "inputSchema": spec.parameters,
        "annotations": annotations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serve `input` with the default tools; what the server wrote.
    fn exchange(input: &str) -> Vec<Value> {
        let switch = Switch::Fixed(Policy { approvals: true });
        let served = Served {
            tools: &tools::registry(switch),
            guide: &tools::guide(switch),
            root: crate::testdir::root(),
        };
        let mut output = Vec::new();
        let incoming = lines(io::Cursor::new(input.to_string()));
        serve(&served, incoming, &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let replies = text.lines().map(|l| serde_json::from_str(l).unwrap());
        replies.collect()
    }

    fn request(id: u64, method: &str, params: Value) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string() + "\n"
    }

    #[test]
    fn the_handshake_carries_the_guide_and_the_tools_their_hints() {
        let input = request(1, "initialize", json!({ "protocolVersion": "2025-06-18" }))
            + "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n"
            + &request(2, "tools/list", json!({}))
            + "not json\n"
            + "[]\n"
            + &request(3, "ping", json!({}))
            + &request(4, "resources/list", json!({}));
        let replies = exchange(&input);
        assert_eq!(replies.len(), 6, "{replies:?}");
        let hello = &replies[0]["result"];
        assert_eq!(hello["protocolVersion"], "2025-06-18");
        assert!(hello["capabilities"]["tools"].is_object());
        let guide = hello["instructions"].as_str().unwrap();
        assert!(guide.contains("session_wait"), "{guide}");
        let listed = replies[1]["result"]["tools"].as_array().unwrap();
        let hint = |name: &str| {
            let tool = listed.iter().find(|t| t["name"] == name);
            tool.unwrap_or_else(|| panic!("no {name}"))["annotations"].clone()
        };
        assert_eq!(hint("sessions_list"), json!({ "readOnlyHint": true }));
        assert_eq!(hint("session_wait"), json!({ "readOnlyHint": true }));
        assert_eq!(hint("session_send"), json!({ "readOnlyHint": false }));
        assert_eq!(hint("session_approve"), json!({ "readOnlyHint": false }));
        #[cfg(tui)]
        for ends in ["session_close", "session_stop"] {
            let hints = json!({ "readOnlyHint": false, "destructiveHint": true });
            assert_eq!(hint(ends), hints, "{ends}");
        }
        for tool in listed {
            assert!(tool["description"].as_str().unwrap().len() > 80, "{tool}");
            assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        }
        assert_eq!(replies[2]["error"]["code"], -32700);
        assert_eq!(replies[3]["error"]["code"], -32600);
        assert_eq!(replies[4]["result"], json!({}));
        assert_eq!(replies[5]["error"]["code"], -32601);
    }

    #[test]
    fn a_bad_call_is_an_error_result_not_a_protocol_error() {
        let call = |id, name: &str, arguments: Value| {
            let params = json!({ "name": name, "arguments": arguments });
            request(id, "tools/call", params)
        };
        let input = call(1, "session_frobnicate", json!({}))
            + &call(2, "session_send", json!({ "session": "1", "txt": "x" }))
            + &call(3, "session_wait", json!({ "timeout_seconds": -3 }));
        let replies = exchange(&input);
        assert_eq!(replies.len(), 3, "{replies:?}");
        for reply in &replies {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
        }
        let text = |n: usize| replies[n]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text(0).contains("unknown tool 'session_frobnicate'"),
            "{}",
            text(0)
        );
        assert!(text(1).contains("unknown argument 'txt'"), "{}", text(1));
        assert!(text(2).contains("whole number"), "{}", text(2));
    }
}
