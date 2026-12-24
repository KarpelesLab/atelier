//! Transport-agnostic JSON-RPC 2.0 interface shared by the stdio and HTTP MCP
//! transports.
//!
//! [`McpTool`](crate::mcp::tool::McpTool) and the handshake/`tools/list` logic
//! in [`crate::mcp`] are written once against this trait; [`Conn`](crate::mcp::conn::Conn)
//! (stdio, newline-delimited JSON) and [`HttpConn`](crate::mcp::http::HttpConn)
//! (Streamable HTTP) each implement it for their own wire format.
//!
//! # What a server sends on its own
//!
//! Besides answers, a server may send notifications and requests of its
//! own, at any time: over stdio they are read by the connection's reader
//! thread whether or not a request of atelier's is waiting, over HTTP as
//! they arrive on a stream. Both transports hand each such message to
//! [`reply_to`] and then to the connection's inbox (`live.rs`), so that they
//! cannot differ on what is done with it:
//!
//! - a **notification** is taken off the wire and gets no answer. The
//!   `list_changed` ones have the list they name read again, a
//!   `notifications/message` at `warning` or above is kept for the user,
//!   and the rest — `notifications/progress` among them — is dropped
//!   (`live.rs` has the details);
//! - **`ping`** is answered with an empty result, as the protocol requires
//!   of either side;
//! - **any other request** (`sampling/createMessage`, `elicitation/create`,
//!   `roots/list`, …) is answered with the JSON-RPC error `-32601` (method
//!   not found). atelier declares none of the client capabilities these
//!   belong to, so a server that follows the protocol does not send them.
//!
//! A message may come alone or in a JSON-RPC batch — an array of messages —
//! which the `2025-03-26` revision of the protocol requires a receiver to
//! accept; [`messages`] gives the messages of either. atelier never sends a
//! batch: it has one request in flight per connection, so there is nothing
//! to put in one.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use super::live::Inbox;

/// A live JSON-RPC 2.0 connection to an MCP server, independent of transport.
pub(crate) trait JsonRpc: Send {
    /// Send a request and block until the matching response arrives. Returns
    /// the response's `result` field, or `Err` if the response carried a
    /// JSON-RPC `error`.
    fn request(&mut self, method: &str, params: Value) -> Result<Value>;

    /// Send a notification (no response expected).
    fn notify(&mut self, method: &str, params: Value) -> Result<()>;

    /// [`request`](Self::request), given `limit` to be answered in rather
    /// than the time the connection gives its requests: for listing a
    /// server's tools again, which must not be waited for as long as a tool
    /// call. A connection that has no time limits just makes the request.
    fn request_within(&mut self, method: &str, params: Value, _limit: Duration) -> Result<Value> {
        self.request(method, params)
    }

    /// Where the connection puts what the server sends on its own
    /// initiative (see `live.rs`). `None` if nothing arrives on it unasked.
    fn inbox(&self) -> Option<Arc<Inbox>> {
        None
    }
}

/// The messages of `payload`: its items if it is a batch, else itself.
pub(crate) fn messages(payload: &Value) -> &[Value] {
    match payload {
        Value::Array(batch) => batch,
        one => std::slice::from_ref(one),
    }
}

/// Whether `msg` is something the server sent on its own initiative — a
/// request or a notification — as opposed to the response to a request of
/// ours. A response has no `method`, whatever its `id`: a server numbers its
/// requests as it likes, and one of its ids may equal one of ours.
pub(crate) fn is_from_server(msg: &Value) -> bool {
    msg.get("method").is_some()
}

/// What to send back for `msg`, a message the server sent on its own
/// initiative (see the module docs): `None` for a notification, which is
/// not answered, and for anything that is not a request.
pub(crate) fn reply_to(msg: &Value) -> Option<Value> {
    let method = msg.get("method")?.as_str()?;
    let id = msg.get("id").filter(|id| !id.is_null())?;
    Some(match method {
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") },
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ping_is_answered_and_other_requests_are_refused() {
        let pong = reply_to(&json!({ "jsonrpc": "2.0", "id": "p1", "method": "ping" })).unwrap();
        assert_eq!(pong, json!({ "jsonrpc": "2.0", "id": "p1", "result": {} }));

        for method in ["sampling/createMessage", "elicitation/create", "roots/list"] {
            let ask = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": {} });
            let reply = reply_to(&ask).unwrap();
            assert_eq!(reply["id"], 7);
            assert_eq!(reply["error"]["code"], -32601);
            assert!(reply.get("result").is_none());
        }
    }

    #[test]
    fn notifications_and_responses_get_no_reply() {
        for method in [
            "notifications/tools/list_changed",
            "notifications/resources/list_changed",
            "notifications/prompts/list_changed",
            "notifications/progress",
            "notifications/message",
        ] {
            let note = json!({ "jsonrpc": "2.0", "method": method });
            assert!(is_from_server(&note));
            assert!(reply_to(&note).is_none(), "{method}");
        }
        let response = json!({ "jsonrpc": "2.0", "id": 3, "result": {} });
        assert!(!is_from_server(&response));
        assert!(reply_to(&response).is_none());
    }

    #[test]
    fn a_batch_is_its_items_and_a_message_is_itself() {
        let one = json!({ "jsonrpc": "2.0", "method": "ping", "id": 1 });
        assert_eq!(messages(&one), std::slice::from_ref(&one));
        let batch = json!([one, { "jsonrpc": "2.0", "id": 2, "result": {} }]);
        assert_eq!(messages(&batch).len(), 2);
        assert!(messages(&json!([])).is_empty());
    }
}
