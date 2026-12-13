//! Normalize CLI token reports once, at the protocol boundary. A report can
//! cover several model requests. Never count both the aggregate and its parts.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{Budget, Record, log_record, now};

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Report {
    pub model: String,
    pub input: u64,
    pub cached: u64,
    pub output: u64,
    pub usd: Option<f64>,
    pub duration_ms: u64,
}

impl Report {
    pub fn record(self, provider: &str, fallback_model: &str, budget: &Budget) {
        let model = if self.model.is_empty() {
            match fallback_model {
                "" | "codex" | "claude" => "unknown".to_owned(),
                model => model.to_owned(),
            }
        } else {
            self.model
        };
        // A VM can return arbitrary data. Keep the model label safe to
        // display in tables and reject implausible counts on a single report.
        if model.len() > 256
            || model.chars().any(char::is_control)
            || [self.input, self.cached, self.output, self.duration_ms]
                .into_iter()
                .any(|n| n > u32::MAX as u64)
        {
            return;
        }
        log_record(
            Record {
                ts: now(),
                provider: provider.into(),
                model,
                project: std::env::current_dir()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                prompt_tokens: self.input,
                cached_tokens: self.cached.min(self.input),
                completion_tokens: self.output,
                duration_ms: self.duration_ms,
                reported_cost_usd: self.usd,
            },
            Some(budget),
        );
    }

    fn any(&self) -> bool {
        self.input > 0 || self.output > 0 || self.usd.is_some_and(|v| v > 0.0)
    }

    /// App-server sends camelCase, codex exec sends snake_case. The cached
    /// part of the prompt is already included in the input count.
    pub fn codex(usage: &Value) -> Option<Self> {
        let report = Self {
            input: count(usage, "inputTokens", "input_tokens"),
            cached: count(usage, "cachedInputTokens", "cached_input_tokens"),
            output: count(usage, "outputTokens", "output_tokens"),
            ..Self::default()
        };
        report.any().then_some(report)
    }

    fn claude(usage: &Value) -> Self {
        let cached = count(usage, "cacheReadInputTokens", "cache_read_input_tokens");
        Self {
            input: count(usage, "inputTokens", "input_tokens")
                .saturating_add(count(
                    usage,
                    "cacheCreationInputTokens",
                    "cache_creation_input_tokens",
                ))
                .saturating_add(cached),
            cached,
            output: count(usage, "outputTokens", "output_tokens"),
            usd: usd(&usage["costUSD"]),
            ..Self::default()
        }
    }

    fn since(&self, previous: &Self) -> Self {
        Self {
            model: self.model.clone(),
            input: self.input.saturating_sub(previous.input),
            cached: self.cached.saturating_sub(previous.cached),
            output: self.output.saturating_sub(previous.output),
            usd: difference(self.usd, previous.usd),
            duration_ms: 0,
        }
    }
}

fn count(value: &Value, camel: &str, snake: &str) -> u64 {
    value[camel]
        .as_u64()
        .or_else(|| value[snake].as_u64())
        .unwrap_or_default()
}

fn usd(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

fn difference(current: Option<f64>, previous: Option<f64>) -> Option<f64> {
    current
        .zip(previous)
        .and_then(|(now, before)| (now >= before).then_some(now - before))
}

/// Claude Code's result.usage covers this turn. modelUsage and total_cost_usd
/// accumulate across results, even across --resume. Never use assistant
/// messages for billing since their output counts can still be provisional.
#[derive(Default)]
pub(crate) struct Claude {
    previous: BTreeMap<String, Report>,
    total_usd: Option<f64>,
    resumed: bool,
}

impl Claude {
    pub fn new(resumed: bool) -> Self {
        Self {
            resumed,
            total_usd: (!resumed).then_some(0.0),
            ..Self::default()
        }
    }

    pub fn result(&mut self, result: &Value) -> Vec<Report> {
        let mut reports = Vec::new();
        let total = usd(&result["total_cost_usd"]);
        let has_models = result["modelUsage"]
            .as_object()
            .is_some_and(|m| !m.is_empty());
        if let Some(models) = result["modelUsage"].as_object() {
            for (model, counts) in models {
                let mut current = Report::claude(counts);
                current.model.clone_from(model);
                let delta = match self.previous.get(model) {
                    Some(previous) => current.since(previous),
                    None => current.clone(),
                };
                self.previous.insert(model.clone(), current);
                if !self.resumed && delta.any() {
                    reports.push(delta);
                }
            }
        }
        if self.resumed || !has_models {
            // There is no baseline for a resumed conversation. Limit its
            // first record to turn-local usage, omitting cumulative USD.
            let mut aggregate = Report::claude(&result["usage"]);
            aggregate.usd = difference(total, self.total_usd);
            if aggregate.any() {
                reports.push(aggregate);
            }
        }
        // Charge reported model time once, and only when attributable.
        if let [row] = reports.as_mut_slice() {
            row.duration_ms = result["duration_api_ms"].as_u64().unwrap_or_default();
            if row.usd.is_none() && !self.resumed {
                row.usd = difference(total, self.total_usd);
            }
        }
        self.total_usd = total;
        // Switching from aggregate-only reporting to cumulative counters
        // also needs a baseline to avoid replaying earlier turns.
        self.resumed = !has_models;
        reports
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codex_formats_agree_and_count_cached_input_once() {
        let app = json!({"inputTokens": 12, "cachedInputTokens": 7, "outputTokens": 3, "reasoningOutputTokens": 2});
        let exec = json!({"input_tokens": 12, "cached_input_tokens": 7, "output_tokens": 3});
        assert_eq!(Report::codex(&app), Report::codex(&exec));
        let row = Report::codex(&app).unwrap();
        assert_eq!((row.input, row.cached, row.output), (12, 7, 3));
        assert_eq!(row.usd, None);
        assert_eq!(Report::codex(&Value::Null), None);
    }

    #[test]
    fn claude_per_model_counters_include_cache_writes_and_ignore_repeats() {
        let mut counter = Claude::new(false);
        let first = json!({"duration_api_ms":42,"usage":{"output_tokens":4},
            "modelUsage":{"main":{"inputTokens":1, "cacheCreationInputTokens":2, "cacheReadInputTokens":3, "outputTokens":4,"costUSD":0.5}}});
        let rows = counter.result(&first);
        let row = &rows[0];
        assert_eq!((row.input, row.cached, row.output), (6, 3, 4));
        assert_eq!(row.usd, Some(0.5));
        assert_eq!(row.duration_ms, 42);
        assert!(counter.result(&first).is_empty());
        let rows = counter.result(&json!({"modelUsage":{
            "main":{"inputTokens":4,"cacheCreationInputTokens":2,"cacheReadInputTokens":5,"outputTokens":5,"costUSD":0.75},
            "worker":{"inputTokens":7,"outputTokens":2,"costUSD":1.0}
        }}));
        assert_eq!(rows.len(), 2);
        let main = rows.iter().find(|r| r.model == "main").unwrap();
        assert_eq!((main.input, main.cached, main.output), (5, 2, 1));
        assert_eq!(main.usd, Some(0.25));
    }

    #[test]
    fn claude_resume_excludes_previous_process() {
        let mut counter = Claude::new(true);
        let mut event = json!({"total_cost_usd":2.5, "usage":{"input_tokens":8,"cache_creation_input_tokens":3,"cache_read_input_tokens":4,"output_tokens":1},
            "modelUsage":{"main":{"inputTokens":98,"cacheReadInputTokens":94,"outputTokens":81,"costUSD":2.5}}});
        let rows = counter.result(&event);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].input, rows[0].cached, rows[0].output), (15, 4, 1));
        assert_eq!(rows[0].usd, None);
        event["modelUsage"]["main"]["outputTokens"] = json!(83);
        event["modelUsage"]["main"]["costUSD"] = json!(2.75);
        let rows = counter.result(&event);
        assert_eq!(rows[0].output, 2);
        assert_eq!(rows[0].usd, Some(0.25));
    }
}
