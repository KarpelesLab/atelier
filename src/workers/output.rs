//! Preserve the worker's answer and usage without forwarding structured
//! tool payloads. The guest is untrusted. Bound memory even when a program
//! writes one very long line, and accept only one result per invocation.

use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::SyncSender;

use serde_json::Value;

use crate::usage::{Budget, cli};

const MAX_EVENT: usize = 512 * 1024;

pub(super) fn worker(
    pipe: impl Read,
    stream: SyncSender<String>,
    agent: &str,
    budget: &Budget,
    finished: &std::sync::atomic::AtomicBool,
) -> Result<String, crate::usage::BudgetError> {
    let mut reader = BufReader::new(pipe);
    let mut output = String::new();
    let mut emit = |text: &str| {
        if text.is_empty() {
            return;
        }
        let _ = stream.try_send(text.chars().take(super::MAX_OUTPUT).collect());
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(text);
        if output.len() > super::MAX_OUTPUT {
            output.drain(..output.ceil_char_boundary(output.len() - super::MAX_OUTPUT));
        }
    };
    let mut accounted = false;
    let mut live = cli::ClaudeLive::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut bounded = reader.by_ref().take(MAX_EVENT as u64);
        let Ok(n) = bounded.read_until(b'\n', &mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        if n == MAX_EVENT && !line.ends_with(b"\n") {
            let _ = reader.skip_until(b'\n');
            emit("[oversized worker event omitted]");
            continue;
        }
        let Ok(event) = serde_json::from_slice::<Value>(&line) else {
            // Plain text from the launcher, Git or a user-supplied wrapper.
            emit(&String::from_utf8_lossy(&line));
            continue;
        };
        let model = event["model"].as_str().unwrap_or("unknown");
        if agent == "claude" && !accounted && budget.progress().is_some() {
            live.observe(&event, model, budget)?;
        }
        match (agent, event["type"].as_str()) {
            ("codex", Some("turn.completed")) if !accounted => {
                finished.store(true, std::sync::atomic::Ordering::Release);
                if let Some(report) = cli::Report::codex(&event["usage"]) {
                    report.record(agent, model, budget);
                }
                accounted = true;
            }
            ("codex", Some("item.completed")) if event["item"]["type"] == "agent_message" => {
                emit(event["item"]["text"].as_str().unwrap_or_default());
            }
            ("claude", Some("result")) if !accounted && event["parent_tool_use_id"].is_null() => {
                finished.store(true, std::sync::atomic::Ordering::Release);
                for row in cli::Claude::new(false).result(&event).into_iter().take(128) {
                    row.record(agent, model, budget);
                }
                accounted = true;
                emit(event["result"].as_str().unwrap_or_default());
            }
            (_, Some("error" | "turn.failed")) => {
                emit(
                    event["message"]
                        .as_str()
                        .or(event["error"]["message"].as_str())
                        .unwrap_or_default(),
                );
            }
            _ => {}
        }
    }
    Ok(output)
}
