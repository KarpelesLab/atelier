//! Optional human input for sessions whose prompts belong to a program.
//! There is exactly one answer path: the client keeps its existing protocol
//! unless the user explicitly routed requests to Manager on launch.
use std::sync::OnceLock;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use crate::own::remote::{self, Answered};
use crate::{Answer, Approval, Question, Session, events};

static ROUTE: OnceLock<Option<Duration>> = OnceLock::new();

pub(crate) fn enable(session: &Session, timeout: Option<Duration>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    remote::publish(|| remote::Snapshot {
        describe: crate::serve::describe(session, &cwd),
        status: crate::serve::status(session, &cwd),
        ..Default::default()
    });
    remote::enable_requests()?;
    let _ = ROUTE.set(timeout);
    Ok(())
}

pub(crate) fn enabled() -> bool {
    ROUTE.get().is_some()
}

fn ask<T>(
    method: &str,
    params: Value,
    mut interrupted: impl FnMut() -> bool,
    parse: impl Fn(&Value) -> Option<(T, Value)>,
) -> Option<T> {
    let timeout = *ROUTE.get()?;
    let start = Instant::now();
    let pending = remote::request(method, || params)?;
    let reason = loop {
        if interrupted() || crate::own::yielding().is_some() {
            break "interrupted";
        }
        let poll = Duration::from_millis(50);
        let left = timeout
            .map(|limit| limit.saturating_sub(start.elapsed()))
            .unwrap_or(poll);
        if left.is_zero() {
            break "timeout";
        }
        match pending.answers.recv_timeout(left.min(poll)) {
            Ok((by, Answered::Result(answer))) => {
                if let Some((answer, how)) = parse(&answer) {
                    if interrupted() || crate::own::yielding().is_some() {
                        break "interrupted";
                    }
                    remote::settle(pending.id, Some(by), how);
                    return Some(answer);
                }
            }
            Ok((_, Answered::Error)) | Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => break "disconnected",
        }
    };
    remote::settle(pending.id, None, json!({"reason": reason}));
    None
}

pub(crate) fn approval(tool: &str, arguments: &str, interrupted: impl FnMut() -> bool) -> Approval {
    let params = json!({"tool":tool,"arguments":events::arguments(arguments),"risk":crate::risk::signals(tool,arguments)});
    ask("approval/request", params, interrupted, |v| {
        let decision = v["decision"].as_str()?;
        let result = match decision {
            "once" => Approval::Once,
            "always" => Approval::Always,
            "deny" => Approval::Deny,
            _ => return None,
        };
        Some((result, json!({"decision":decision})))
    })
    .unwrap_or(Approval::Deny)
}

pub(crate) fn question(q: &Question, interrupted: impl FnMut() -> bool) -> Answer {
    ask("question/request", events::question(q), interrupted, |v| {
        let a = if v["declined"] == true {
            Answer::Declined
        } else {
            events::answer(v, q).ok()?
        };
        let answer = match &a {
            Answer::Declined => json!({"declined":true}),
            Answer::Labels(labels) => json!({"labels":labels}),
            Answer::Text(text) => json!({"text":text}),
        };
        Some((a, json!({"answer":answer})))
    })
    .unwrap_or(Answer::Declined)
}
