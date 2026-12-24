//! OpenAI **Responses API** backend — used with a Sign-in-with-ChatGPT bearer
//! token (the ChatGPT-plan access token is valid for `/v1/responses`, not
//! `/v1/chat/completions`). Mirrors [`super::stream_chat`] but speaks the
//! Responses protocol, mapping its typed SSE events back onto the shared
//! [`Completion`]/[`StreamEvent`]/[`ToolCall`] types so the agent loop is
//! backend-agnostic.
//!
//! # Contract (stable — the implementer owns this file)
//!
//! `stream_responses(base_url, access_token, model, messages, tools, on_event)`
//! POSTs `base_url`/responses (e.g. `https://api.openai.com/v1/responses`) with
//! `Authorization: Bearer <access_token>` and `stream:true`, and returns the
//! accumulated [`Completion`].
//!
//! ## Request mapping (our `Message` → Responses `input`/`instructions`/`tools`)
//! - Build JSON: `{ model, instructions, input: [...], tools: [...], stream:true }`.
//! - The single leading `system` message → top-level `instructions` (string).
//! - `user` → `{ "role":"user", "content": <text> }` (for images, content is an
//!   array of parts incl. `{ "type":"input_image", "image_url": <data-url> }`
//!   alongside `{ "type":"input_text", "text": <text> }`).
//! - `assistant` text → `{ "role":"assistant", "content": <text> }`.
//! - an assistant turn's tool calls → one input item each:
//!   `{ "type":"function_call", "call_id": <id>, "name": <name>, "arguments": <json string> }`.
//! - a tool result (`role="tool"`, `tool_call_id`) →
//!   `{ "type":"function_call_output", "call_id": <id>, "output": <result string> }`.
//! - tools: the Responses **function tool is flat** —
//!   `{ "type":"function", "name", "description", "parameters": <schema> }`
//!   (NOT nested under a `function` key like chat/completions).
//!
//! ## Streaming events (SSE `data: {json}` frames; dispatch on the `type` field)
//! - `response.output_text.delta` → `StreamEvent::Content(ev.delta)`.
//! - reasoning deltas (`response.reasoning_summary_text.delta`, if present) →
//!   `StreamEvent::Reasoning(ev.delta)`.
//! - `response.output_item.added` with `item.type=="function_call"` starts a
//!   tool call (record `call_id`/`name`); `response.function_call_arguments.delta`
//!   (`{ item_id, delta }`) appends argument fragments; the call completes at
//!   `response.function_call_arguments.done` / `response.output_item.done`.
//! - `response.completed` and `response.incomplete` carry `response.usage`.
//!   Incomplete responses cannot dispatch tools.
//! - ignore unrecognized event types; a `response.failed`/`error` event → `Err`.
//!
//! Use the same connection hygiene as `stream_chat` (fresh connection per
//! request / drain on `[DONE]` if sent). `rsurl`'s `send_reader()` gives the
//! blocking `Read` + status to drive the SSE line-by-line.

use std::io::{BufRead, BufReader};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Completion, Message, StreamEvent, ToolCall, ToolSpec, Usage};

/// Stream a Responses-API turn. See the module contract.
///
/// Mirrors [`super::stream_chat`] but speaks the Responses protocol: it builds
/// the `{ model, instructions, input, tools, stream }` body (see
/// [`build_body`]), POSTs it through [`super::send_reader_retrying`] (which
/// sets `Authorization: Bearer`, `content-type: application/json`,
/// `accept: text/event-stream` and `connection: close`, with the same
/// connect-timeout / retry hygiene), then drives the typed SSE event stream
/// line-by-line, folding each event into a [`ResponsesAccum`] that assembles
/// the final [`Completion`].
///
/// Every request that completes is logged under the provider name
/// [`USAGE_PROVIDER`] (see [`crate::usage`]).
pub fn stream_responses(
    base_url: &str,
    access_token: &str,
    model: &str,
    options: &Map<String, Value>,
    messages: &[Message],
    tools: &[ToolSpec],
    on_event: impl FnMut(StreamEvent) -> ControlFlow<()>,
) -> Result<Completion> {
    stream_in_session(
        (base_url, access_token),
        model,
        options,
        messages,
        tools,
        &crate::usage::Budget::default(),
        on_event,
    )
}

/// The session's sign-in and budget also apply to summary and review requests.
pub(crate) fn stream_in_session(
    (base_url, access_token): (&str, &str),
    model: &str,
    options: &Map<String, Value>,
    messages: &[Message],
    tools: &[ToolSpec],
    budget: &crate::usage::Budget,
    on_event: impl FnMut(StreamEvent) -> ControlFlow<()>,
) -> Result<Completion> {
    let mut body = build_body(model, options, messages, tools);
    let mut limit = budget.stream_limit(USAGE_PROVIDER, model, &mut body, "max_output_tokens")?;
    let started = Instant::now();
    let completion = responses_stream(base_url, access_token, &body, &mut limit, on_event)?;
    crate::usage::record_with_budget(
        USAGE_PROVIDER,
        model,
        completion.usage.as_ref(),
        started.elapsed(),
        Some(budget),
    );
    if let Some(error) = limit.error {
        return Err(error.into());
    }
    Ok(completion)
}

/// What requests made on a ChatGPT sign-in are logged under: not a
/// configured provider, but the usage log and `[[price]]` name it like one
/// (`chatgpt/gpt-5`).
const USAGE_PROVIDER: &str = "chatgpt";

/// [`stream_responses`] proper: the request and its stream.
fn responses_stream(
    base_url: &str,
    access_token: &str,
    body: &Value,
    limit: &mut crate::usage::StreamLimit<'_>,
    mut on_event: impl FnMut(StreamEvent) -> ControlFlow<()>,
) -> Result<Completion> {
    let body_bytes = serde_json::to_vec(body)?;
    if std::env::var_os("ATELIER_DEBUG").is_some() {
        eprintln!("--> {}", String::from_utf8_lossy(&body_bytes));
    }

    let url = format!("{}/responses", base_url.trim_end_matches('/'));
    // Reuse the shared transport helper (fresh connection per request,
    // `connection: close`, bounded retries). The access token rides as the
    // bearer credential, exactly like `stream_chat`'s api key.
    let timeout = Duration::from_millis(super::timeout_ms_from_env(super::DEFAULT_CHAT_TIMEOUT_MS));
    let reader = super::send_reader_retrying(&url, &body_bytes, Some(access_token), &[], timeout)?;
    let status = reader.status();
    if !(200..300).contains(&status) {
        return Err(super::HttpError::read(status, reader)
            .without(Some(access_token))
            .into());
    }

    let mut accum = ResponsesAccum::default();
    let mut lines = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        if lines.read_line(&mut line).context("reading stream")? == 0 {
            break; // EOF
        }
        // SSE: Responses emits an `event:` line plus a `data:` line whose JSON
        // *also* carries the `type`, so dispatching on the data payload alone
        // is sufficient. Only `data:` lines matter; blanks separate events.
        let Some(data) = line.trim_end().strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        if data == "[DONE]" {
            // Drain trailing bytes so the socket is left clean for reuse.
            let _ = std::io::copy(&mut lines, &mut std::io::sink());
            break;
        }
        // Be lenient: skip keep-alives / frames we can't parse.
        let Ok(ev) = serde_json::from_str::<RespEvent>(data) else {
            continue;
        };
        if limit.stop(accum.usage.as_ref()) {
            let mut out = accum.finish();
            out.tool_calls.clear();
            out.interrupted = true;
            return Ok(out);
        }
        // As in `stream_chat`, a `Break` from the caller ends the stream:
        // partial text is kept, possibly-incomplete tool calls are not.
        let mut stop = false;
        accum.handle_event(&ev, &mut |e| {
            stop = stop || on_event(e).is_break();
        })?;
        if stop {
            let mut out = accum.finish();
            out.tool_calls.clear();
            out.interrupted = true;
            return Ok(out);
        }
    }

    let mut out = accum.finish();
    if !out.tool_calls.is_empty() && limit.stop(out.usage.as_ref()) {
        out.tool_calls.clear();
        out.interrupted = true;
    }
    Ok(out)
}

/// Build the Responses request body from our shared message/tool types. Pure
/// and deterministic, so it's unit-testable without touching the network.
///
/// See the module contract for the full mapping. In short: a single leading
/// `system` message becomes top-level `instructions`; `user`/`assistant` turns
/// become `{ role, content }` items (user images expand to an `input_text` +
/// `input_image` part array); an assistant turn's tool calls become
/// `function_call` items; a `tool` result becomes a `function_call_output`
/// item; and tools are advertised as *flat* function tools.
///
/// `options` are a model variant's request options, written for chat
/// completions (see [`crate::config`]); the two this API spells differently
/// are translated — `reasoning_effort` to `reasoning.effort`, `max_tokens`
/// to `max_output_tokens` — and the rest go in as they are, under the
/// fields built here.
pub(crate) fn build_body(
    model: &str,
    options: &Map<String, Value>,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Value {
    let mut instructions: Option<String> = None;
    let mut input: Vec<Value> = Vec::new();

    for (i, msg) in messages.iter().enumerate() {
        match msg.role.as_str() {
            // The single leading system message is lifted to `instructions`.
            "system" if i == 0 => {
                instructions = Some(msg.content.clone());
            }
            // Any further system message (unusual) stays an input item.
            "system" => {
                input.push(json!({ "role": "system", "content": msg.content }));
            }
            "user" => {
                // `wire_text`: the turn's context block rides in front of
                // what the user typed, as in the chat completions form.
                if msg.images.is_empty() {
                    input.push(json!({ "role": "user", "content": msg.wire_text() }));
                } else {
                    let mut parts = Vec::with_capacity(1 + msg.images.len());
                    parts.push(json!({ "type": "input_text", "text": msg.wire_text() }));
                    for img in &msg.images {
                        parts.push(json!({ "type": "input_image", "image_url": img }));
                    }
                    input.push(json!({ "role": "user", "content": parts }));
                }
            }
            "assistant" => {
                if msg.tool_calls.is_empty() {
                    input.push(json!({ "role": "assistant", "content": msg.content }));
                } else {
                    // Keep any assistant prose as its own item before the calls.
                    if !msg.content.is_empty() {
                        input.push(json!({ "role": "assistant", "content": msg.content }));
                    }
                    for tc in &msg.tool_calls {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": tc.id,
                            "name": tc.name,
                            "arguments": tc.arguments,
                        }));
                    }
                }
            }
            "tool" => {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": msg.tool_call_id.clone().unwrap_or_default(),
                    "output": msg.content,
                }));
            }
            // Unknown role: pass through as a plain item rather than drop it.
            other => {
                input.push(json!({ "role": other, "content": msg.content }));
            }
        }
    }

    let mut body = Value::Object(Map::new());
    for (key, value) in options {
        match key.as_str() {
            "reasoning_effort" => body["reasoning"]["effort"] = value.clone(),
            "max_tokens" => body["max_output_tokens"] = value.clone(),
            _ => body[key.as_str()] = value.clone(),
        }
    }
    body["model"] = json!(model);
    body["input"] = Value::Array(input);
    body["stream"] = json!(true);
    if let Some(instr) = instructions {
        body["instructions"] = Value::String(instr);
    }
    if !tools.is_empty() {
        // Flat function tool: `type`/`name`/`description`/`parameters` at the
        // top level (NOT nested under a `function` key like chat/completions).
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    })
                })
                .collect(),
        );
    }
    body
}

/// A tool call under assembly, keyed by its streamed output-item `id`.
/// `call_id` is the stable identifier echoed back to the API (and becomes
/// [`ToolCall::id`]); `item_id` is only used to route argument deltas.
#[derive(Default)]
struct RespToolCall {
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
}

/// Running state folded from the Responses SSE event stream into a
/// [`Completion`].
#[derive(Default)]
struct ResponsesAccum {
    content: String,
    usage: Option<Usage>,
    incomplete: Option<String>,
    /// The model answered with a refusal (`response.refusal.delta`).
    refused: bool,
    /// Tool calls in stable insertion order (i.e. output-item order).
    calls: Vec<RespToolCall>,
}

impl ResponsesAccum {
    /// Find (or create) the accumulator slot for a given output-item id,
    /// preserving first-seen order.
    fn slot(&mut self, item_id: &str) -> &mut RespToolCall {
        if let Some(pos) = self.calls.iter().position(|c| c.item_id == item_id) {
            &mut self.calls[pos]
        } else {
            self.calls.push(RespToolCall {
                item_id: item_id.to_string(),
                ..Default::default()
            });
            self.calls
                .last_mut()
                .expect("just pushed an element, so last_mut is Some")
        }
    }

    /// Fold one parsed SSE event into the running state, emitting
    /// `Content`/`Reasoning` events as text arrives. Returns `Err` for a
    /// `response.failed` / top-level `error` event.
    fn handle_event<F: FnMut(StreamEvent)>(
        &mut self,
        ev: &RespEvent,
        on_event: &mut F,
    ) -> Result<()> {
        match ev.r#type.as_str() {
            "response.output_text.delta" => {
                if !ev.delta.is_empty() {
                    self.content.push_str(&ev.delta);
                    on_event(StreamEvent::Content(&ev.delta));
                }
            }
            // A refusal is what the model has to say in place of an answer:
            // shown and kept as one, and remembered for what it is.
            "response.refusal.delta" => {
                if !ev.delta.is_empty() {
                    self.refused = true;
                    self.content.push_str(&ev.delta);
                    on_event(StreamEvent::Content(&ev.delta));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if !ev.delta.is_empty() {
                    on_event(StreamEvent::Reasoning(&ev.delta));
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = &ev.item
                    && item.r#type == "function_call"
                {
                    let slot = self.slot(&item.id);
                    if !item.call_id.is_empty() {
                        slot.call_id = item.call_id.clone();
                    }
                    if !item.name.is_empty() {
                        slot.name = item.name.clone();
                    }
                    // `done` may carry the complete arguments; only adopt them
                    // if streamed deltas didn't already build the string.
                    if let Some(args) = &item.arguments
                        && slot.arguments.is_empty()
                        && !args.is_empty()
                    {
                        slot.arguments = args.clone();
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if !ev.item_id.is_empty() && !ev.delta.is_empty() {
                    self.slot(&ev.item_id).arguments.push_str(&ev.delta);
                }
            }
            "response.function_call_arguments.done" => {
                if !ev.item_id.is_empty()
                    && let Some(args) = &ev.arguments
                {
                    let slot = self.slot(&ev.item_id);
                    if slot.arguments.is_empty() && !args.is_empty() {
                        slot.arguments = args.clone();
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if ev.r#type == "response.incomplete" {
                    self.incomplete = Some(
                        ev.response
                            .as_ref()
                            .and_then(|r| r.incomplete_details["reason"].as_str())
                            .unwrap_or("incomplete")
                            .to_owned(),
                    );
                }
                if let Some(u) = ev.response.as_ref().and_then(|r| r.usage.as_ref()) {
                    self.usage = Some(Usage {
                        prompt_tokens: u.input_tokens,
                        completion_tokens: u.output_tokens,
                        total_tokens: u.total_tokens,
                        cached_tokens: u
                            .input_tokens_details
                            .as_ref()
                            .map_or(0, |d| d.cached_tokens),
                    });
                }
            }
            "response.failed" => {
                let msg = ev
                    .response
                    .as_ref()
                    .and_then(|r| r.error.as_ref())
                    .map(|e| e.message.clone())
                    .or_else(|| ev.error.as_ref().map(|e| e.message.clone()))
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "response failed".to_string());
                bail!("Responses API error: {msg}");
            }
            "error" => {
                let msg = ev
                    .error
                    .as_ref()
                    .map(|e| e.message.clone())
                    .or_else(|| ev.message.clone())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "stream error".to_string());
                bail!("Responses API error: {msg}");
            }
            // Ignore unrecognized / lifecycle event types.
            _ => {}
        }
        Ok(())
    }

    /// Keep partial text and usage, but never run a truncated tool call.
    fn finish(mut self) -> Completion {
        let refused = self.refused;
        let finish_reason = self.incomplete.map(|reason| {
            self.calls.clear();
            if reason == "max_output_tokens" {
                self.content.push_str(super::TRUNCATION_NOTE);
                "length".into()
            } else {
                self.content.push_str("\n\n[response incomplete]");
                // The one other reason the API names, kept as it is so the
                // turn can say what stopped the answer.
                match reason.as_str() {
                    "content_filter" => reason,
                    _ => "incomplete".into(),
                }
            }
        });
        // A refusal completes like any answer; nothing else says it was one.
        let finish_reason = finish_reason.or_else(|| refused.then(|| "refusal".to_string()));
        let tool_calls = self
            .calls
            .into_iter()
            .map(|c| ToolCall {
                id: c.call_id,
                name: c.name,
                arguments: c.arguments,
            })
            .collect();
        Completion {
            content: self.content,
            tool_calls,
            usage: self.usage,
            finish_reason,
            interrupted: false,
        }
    }
}

/// A Responses SSE event frame. Deliberately lenient: every field is
/// `#[serde(default)]` and the union of what the handled event types carry, so
/// a frame that only populates a subset still parses.
#[derive(Deserialize, Default)]
struct RespEvent {
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    delta: String,
    #[serde(default)]
    item_id: String,
    #[serde(default)]
    item: Option<RespItem>,
    #[serde(default)]
    arguments: Option<String>,
    #[serde(default)]
    response: Option<RespResponse>,
    #[serde(default)]
    error: Option<RespError>,
    /// Top-level message on an `error` event frame.
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize, Default)]
struct RespItem {
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    call_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Deserialize, Default)]
struct RespResponse {
    #[serde(default)]
    incomplete_details: Value,
    #[serde(default)]
    usage: Option<RespUsage>,
    #[serde(default)]
    error: Option<RespError>,
}

#[derive(Deserialize, Default)]
struct RespUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    #[serde(default)]
    total_tokens: u32,
    #[serde(default)]
    input_tokens_details: Option<RespInputDetails>,
}

#[derive(Deserialize, Default)]
struct RespInputDetails {
    #[serde(default)]
    cached_tokens: u32,
}

#[derive(Deserialize, Default)]
struct RespError {
    #[serde(default)]
    message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_chatgpt_budget_stops_before_contacting_the_endpoint() {
        let budget = crate::usage::Budget::default();
        budget.configure(
            Some(0.0),
            &[crate::settings::PriceConfig {
                model: "chatgpt/example".into(),
                input: 1.0,
                output: 2.0,
                cached: None,
            }],
        );
        let error = stream_in_session(
            ("invalid URL", ""),
            "example",
            &Map::new(),
            &[],
            &[],
            &budget,
            |_| ControlFlow::Continue(()),
        )
        .unwrap_err();
        assert!(error.is::<crate::usage::BudgetError>(), "{error:#}");
    }

    fn tool_call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args.to_string(),
        }
    }

    /// The request builder maps a system+user+assistant-tool-call+tool-result
    /// conversation and one tool to the expected Responses body: a top-level
    /// `instructions` string, the correctly-shaped `input` items (including
    /// `function_call` / `function_call_output`), and a *flat* function tool.
    #[test]
    fn build_body_maps_messages_and_flat_tool() {
        let messages = vec![
            Message::system("be helpful"),
            Message::user("what's the weather in SF?"),
            Message::assistant_tool_calls(
                "let me check",
                vec![tool_call("call_1", "get_weather", r#"{"city":"SF"}"#)],
            ),
            Message::tool_result("call_1", "sunny, 21C"),
        ];
        let tools = vec![ToolSpec {
            name: "get_weather".to_string(),
            description: "Look up the weather".to_string(),
            parameters: json!({
                "type": "object",
                "properties": { "city": { "type": "string" } },
                "required": ["city"],
            }),
        }];

        let body = build_body("gpt-x", &Map::new(), &messages, &tools);

        assert_eq!(body["model"], json!("gpt-x"));
        assert_eq!(body["stream"], json!(true));
        // Leading system -> instructions, and NOT also an input item.
        assert_eq!(body["instructions"], json!("be helpful"));

        let input = body["input"].as_array().expect("input array");
        // user, assistant prose, function_call, function_call_output
        assert_eq!(input.len(), 4);
        assert_eq!(
            input[0],
            json!({ "role": "user", "content": "what's the weather in SF?" })
        );
        assert_eq!(
            input[1],
            json!({ "role": "assistant", "content": "let me check" })
        );
        assert_eq!(
            input[2],
            json!({
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_weather",
                "arguments": r#"{"city":"SF"}"#,
            })
        );
        assert_eq!(
            input[3],
            json!({
                "type": "function_call_output",
                "call_id": "call_1",
                "output": "sunny, 21C",
            })
        );

        // Flat function tool (no nested `function` key).
        let tools_json = body["tools"].as_array().expect("tools array");
        assert_eq!(tools_json.len(), 1);
        assert_eq!(tools_json[0]["type"], json!("function"));
        assert_eq!(tools_json[0]["name"], json!("get_weather"));
        assert_eq!(tools_json[0]["description"], json!("Look up the weather"));
        assert_eq!(tools_json[0]["parameters"]["type"], json!("object"));
        assert!(
            tools_json[0].get("function").is_none(),
            "tool must be flat, not nested under `function`"
        );
    }

    /// A variant's options, written for chat completions, in this API's
    /// spelling: effort nested under `reasoning`, the output cap renamed,
    /// the rest as they are — and none of them over the fields built here.
    #[test]
    fn build_body_translates_variant_options() {
        let options = json!({
            "reasoning_effort": "high",
            "max_tokens": 900,
            "temperature": 0.3,
            "model": "hijacked",
        });
        let body = build_body(
            "gpt-x",
            options.as_object().unwrap(),
            &[Message::user("hi")],
            &[],
        );
        assert_eq!(body["reasoning"], json!({ "effort": "high" }));
        assert_eq!(body["max_output_tokens"], 900);
        assert_eq!(body["temperature"], 0.3);
        assert_eq!(body["model"], "gpt-x");
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("max_tokens").is_none());
    }

    /// A user turn carrying images expands `content` into an `input_text` +
    /// `input_image` part array.
    #[test]
    fn build_body_user_images_become_part_array() {
        let messages = vec![Message::user_with_images(
            "look",
            vec!["data:image/png;base64,AAAA".to_string()],
        )];
        let body = build_body("gpt-x", &Map::new(), &messages, &[]);
        // No tools -> no `tools` key.
        assert!(body.get("tools").is_none());
        let content = body["input"][0]["content"]
            .as_array()
            .expect("array content");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0], json!({ "type": "input_text", "text": "look" }));
        assert_eq!(
            content[1],
            json!({ "type": "input_image", "image_url": "data:image/png;base64,AAAA" })
        );
    }

    /// Feed a representative event sequence through the per-event handler and
    /// assert: content accumulates across text deltas, reasoning is surfaced
    /// (not folded into content), the tool call is assembled from
    /// added/name/call_id + concatenated argument deltas, and usage is parsed
    /// from `response.completed`.
    #[test]
    fn handle_events_accumulate_content_tools_and_usage() {
        let lines = [
            r#"{"type":"response.reasoning_summary_text.delta","delta":"thinking..."}"#,
            r#"{"type":"response.output_text.delta","delta":"Hello"}"#,
            r#"{"type":"response.output_text.delta","delta":", world"}"#,
            r#"{"type":"response.output_item.added","item":{"id":"fc_1","type":"function_call","call_id":"call_42","name":"get_weather"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"city\":"}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"SF\"}"}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"city\":\"SF\"}"}"#,
            r#"{"type":"response.output_item.done","item":{"id":"fc_1","type":"function_call","call_id":"call_42","name":"get_weather","arguments":"{\"city\":\"SF\"}"}}"#,
            r#"{"type":"response.some_future_event","delta":"ignored"}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":12,"input_tokens_details":{"cached_tokens":8},"output_tokens":7,"total_tokens":19}}}"#,
        ];

        let mut accum = ResponsesAccum::default();
        let mut reasoning = String::new();
        let mut content = String::new();
        for raw in lines {
            let ev: RespEvent = serde_json::from_str(raw).expect("valid event");
            accum
                .handle_event(&ev, &mut |e| match e {
                    StreamEvent::Reasoning(r) => reasoning.push_str(r),
                    StreamEvent::Content(c) => content.push_str(c),
                    StreamEvent::Progress(_) => {}
                })
                .expect("no error event");
        }

        // Emitted events mirror the accumulated content.
        assert_eq!(reasoning, "thinking...");
        assert_eq!(content, "Hello, world");
        assert_eq!(accum.content, "Hello, world");

        let completion = accum.finish();
        assert_eq!(completion.content, "Hello, world");
        assert_eq!(completion.tool_calls.len(), 1);
        let tc = &completion.tool_calls[0];
        // `id` is the API `call_id`, not the streamed item id.
        assert_eq!(tc.id, "call_42");
        assert_eq!(tc.name, "get_weather");
        assert_eq!(tc.arguments, r#"{"city":"SF"}"#);

        let usage = completion.usage.expect("usage parsed");
        assert_eq!(usage.prompt_tokens, 12);
        assert_eq!(usage.completion_tokens, 7);
        assert_eq!(usage.total_tokens, 19);
        assert_eq!(usage.cached_tokens, 8);
        assert_eq!(completion.finish_reason, None);
    }

    /// Two concurrent tool calls keep a stable order (first-seen output item
    /// first) even when their argument deltas interleave.
    #[test]
    fn handle_events_assemble_multiple_tool_calls_in_order() {
        let lines = [
            r#"{"type":"response.output_item.added","item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"first"}}"#,
            r#"{"type":"response.output_item.added","item":{"id":"fc_b","type":"function_call","call_id":"call_b","name":"second"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_b","delta":"{\"b\":1}"}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"{\"a\":1}"}"#,
        ];
        let mut accum = ResponsesAccum::default();
        for raw in lines {
            let ev: RespEvent = serde_json::from_str(raw).expect("valid event");
            accum.handle_event(&ev, &mut |_| {}).expect("ok");
        }
        let completion = accum.finish();
        assert_eq!(completion.tool_calls.len(), 2);
        assert_eq!(completion.tool_calls[0].id, "call_a");
        assert_eq!(completion.tool_calls[0].name, "first");
        assert_eq!(completion.tool_calls[0].arguments, r#"{"a":1}"#);
        assert_eq!(completion.tool_calls[1].id, "call_b");
        assert_eq!(completion.tool_calls[1].arguments, r#"{"b":1}"#);
    }

    #[test]
    fn output_limit_keeps_usage_and_drops_unfinished_calls() {
        let mut accum = ResponsesAccum::default();
        for raw in [
            r#"{"type":"response.output_text.delta","delta":"partial"}"#,
            r#"{"type":"response.output_item.added","item":{"id":"fc_a","type":"function_call","call_id":"call_a","name":"write"}}"#,
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":9,"output_tokens":5}}}"#,
        ] {
            let event = serde_json::from_str(raw).unwrap();
            accum.handle_event(&event, &mut |_| {}).unwrap();
        }
        let out = accum.finish();
        assert_eq!(out.finish_reason.as_deref(), Some("length"));
        assert!(out.content.starts_with("partial"));
        assert!(out.content.ends_with(super::super::TRUNCATION_NOTE));
        assert!(out.tool_calls.is_empty());
        assert_eq!(out.usage.unwrap().completion_tokens, 5);
    }

    #[test]
    fn a_filtered_or_refused_answer_says_so_in_its_finish_reason() {
        use super::super::Finish;
        let fold = |frames: &[&str]| {
            let mut accum = ResponsesAccum::default();
            for raw in frames {
                let event = serde_json::from_str(raw).unwrap();
                accum.handle_event(&event, &mut |_| {}).unwrap();
            }
            accum.finish()
        };
        let filtered = fold(&[
            r#"{"type":"response.output_text.delta","delta":"so far"}"#,
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#,
        ]);
        assert_eq!(filtered.finish_reason.as_deref(), Some("content_filter"));
        assert_eq!(filtered.finish(), Finish::Refused);

        let refused = fold(&[
            r#"{"type":"response.refusal.delta","delta":"I can't help with that."}"#,
            r#"{"type":"response.completed","response":{}}"#,
        ]);
        assert_eq!(refused.finish(), Finish::Refused);
        assert_eq!(refused.content, "I can't help with that.");

        let cut = fold(&[
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        ]);
        assert_eq!(cut.finish(), Finish::Length);
        let plain = fold(&[r#"{"type":"response.completed","response":{}}"#]);
        assert_eq!(plain.finish(), Finish::Done);
    }

    /// A `response.failed` frame surfaces the nested error message as an `Err`.
    #[test]
    fn handle_response_failed_is_err() {
        let raw = r#"{"type":"response.failed","response":{"error":{"message":"model exploded"}}}"#;
        let ev: RespEvent = serde_json::from_str(raw).expect("valid event");
        let mut accum = ResponsesAccum::default();
        let err = accum
            .handle_event(&ev, &mut |_| {})
            .expect_err("failed event must error");
        assert!(err.to_string().contains("model exploded"), "{err}");
    }

    /// A top-level `error` frame surfaces its `message` as an `Err`.
    #[test]
    fn handle_top_level_error_is_err() {
        let raw = r#"{"type":"error","message":"bad token","code":"invalid_api_key"}"#;
        let ev: RespEvent = serde_json::from_str(raw).expect("valid event");
        let mut accum = ResponsesAccum::default();
        let err = accum
            .handle_event(&ev, &mut |_| {})
            .expect_err("error event must error");
        assert!(err.to_string().contains("bad token"), "{err}");
    }

    /// Lenient parsing: a frame missing most fields still deserializes and is
    /// handled as a no-op (nothing accumulated, no error).
    #[test]
    fn handle_sparse_frame_is_noop() {
        let raw = r#"{"type":"response.in_progress"}"#;
        let ev: RespEvent = serde_json::from_str(raw).expect("sparse frame parses");
        let mut accum = ResponsesAccum::default();
        accum.handle_event(&ev, &mut |_| {}).expect("ok");
        let completion = accum.finish();
        assert!(completion.content.is_empty());
        assert!(completion.tool_calls.is_empty());
        assert!(completion.usage.is_none());
    }
}
