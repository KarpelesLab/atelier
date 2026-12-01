//! What an oxinfer server says before the first token of a streamed chat:
//! that it downloads the model, loads it, waits for it, reads the prompt.
//!
//! A streamed request to oxinfer that asks for it
//! (`"stream_options": {"progress": true}`, an extension only ever sent to
//! a provider [`super::known`] to be oxinfer) gets these as SSE events
//! between the chunks:
//!
//! ```text
//! event: progress
//! data: {"object":"progress","model":"qwen","stage":"downloading","file":"model.safetensors","index":1,"count":1,"done":735000000,"total":1750000000}
//! ```
//!
//! [`Progress::parse`] reads one; [`Progress::text`] says it in a few
//! words, for a status strip; [`Milestones`] tells which of them are worth
//! a line of their own where there is no status strip to update (a plain
//! terminal, a log).

use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// One `event: progress` of a streamed chat.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    /// `waiting`, `downloading`, `loading`, `prompt` — or a stage a newer
    /// server adds.
    pub stage: String,
    pub model: String,
    /// While downloading: the file, and which of how many it is.
    pub file: Option<String>,
    pub index: Option<u64>,
    pub count: Option<u64>,
    /// Bytes (downloading) or tokens (prompt) done, of the total.
    pub done: Option<u64>,
    pub total: Option<u64>,
}

impl Progress {
    /// The event's `data`, when it is a progress event.
    pub fn parse(data: &str) -> Option<Progress> {
        let v: Value = serde_json::from_str(data).ok()?;
        if v["object"] != "progress" {
            return None;
        }
        let text = |k: &str| v[k].as_str().map(str::to_string);
        Some(Progress {
            stage: text("stage")?,
            model: text("model").unwrap_or_default(),
            file: text("file").filter(|f| !f.is_empty()),
            index: v["index"].as_u64(),
            count: v["count"].as_u64(),
            done: v["done"].as_u64(),
            total: v["total"].as_u64(),
        })
    }

    /// How far along, in percent, where the server says.
    pub fn percent(&self) -> Option<u64> {
        let (done, total) = (self.done?, self.total?);
        (total > 0).then(|| (done.min(total) * 100) / total)
    }

    /// A few words: `downloading qwen: model.safetensors 42% (735 MB of
    /// 1.8 GB)`, `loading qwen`, `reading the prompt: 512 of 1219 tokens`.
    pub fn text(&self) -> String {
        let model = if self.model.is_empty() {
            "the model"
        } else {
            self.model.as_str()
        };
        match self.stage.as_str() {
            "downloading" => {
                let mut s = format!("downloading {model}");
                if let Some(file) = &self.file {
                    s.push_str(&format!(": {file}"));
                    if let (Some(i), Some(n)) = (self.index, self.count)
                        && n > 1
                    {
                        s.push_str(&format!(" (file {i} of {n})"));
                    }
                }
                if let (Some(pct), Some(done), Some(total)) =
                    (self.percent(), self.done, self.total)
                {
                    s.push_str(&format!(
                        " {pct}% ({} of {})",
                        super::size(done),
                        super::size(total)
                    ));
                }
                s
            }
            "loading" => format!("loading {model}"),
            "waiting" => format!("waiting: {model} is busy with another request"),
            "prompt" => match (self.done, self.total) {
                (Some(done), Some(total)) => {
                    format!("reading the prompt: {done} of {total} tokens")
                }
                _ => "reading the prompt".to_string(),
            },
            other => format!("{other}: {model}"),
        }
    }

    /// As the protocol's `event/progress` carries it: the server's fields
    /// and the [`text`](Self::text).
    pub fn to_json(&self) -> Value {
        json!({
            "stage": self.stage,
            "model": self.model,
            "file": self.file,
            "index": self.index,
            "count": self.count,
            "done": self.done,
            "total": self.total,
            "text": self.text(),
        })
    }
}

/// How often a stage that goes on without crossing a milestone still gets a
/// line.
const QUIET: Duration = Duration::from_secs(20);

/// Which progress events deserve a line where every line stays (see the
/// module's documentation): a new stage or file, every quarter of a
/// download or a prompt, its end, and otherwise one every [`QUIET`].
#[derive(Debug, Default)]
pub struct Milestones {
    /// The stage and file of the last line.
    last: Option<(String, Option<String>)>,
    /// The quarter it had reached.
    quarter: u64,
    at: Option<Instant>,
}

impl Milestones {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `p` is worth a line; counted as shown when it is.
    pub fn milestone(&mut self, p: &Progress) -> bool {
        self.milestone_at(p, Instant::now())
    }

    fn milestone_at(&mut self, p: &Progress, now: Instant) -> bool {
        let key = (p.stage.clone(), p.file.clone());
        let quarter = p.percent().map_or(0, |pct| pct / 25);
        let show = match &self.last {
            Some(last) if *last == key => {
                quarter > self.quarter || self.at.is_none_or(|at| now.duration_since(at) >= QUIET)
            }
            _ => true,
        };
        if show {
            self.last = Some(key);
            self.quarter = quarter;
            self.at = Some(now);
        }
        show
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As oxinfer 0.0.27 sent them, before a reply.
    const EVENTS: [&str; 4] = [
        r#"{"stage":"loading","object":"progress","model":"bartowski/Llama-3.2-1B-Instruct-GGUF:Q4_K_M"}"#,
        r#"{"stage":"downloading","file":"Llama-3.2-1B-Instruct-Q4_K_M.gguf","index":1,"count":1,"done":807694464,"total":807694464,"object":"progress","model":"bartowski/Llama-3.2-1B-Instruct-GGUF:Q4_K_M"}"#,
        r#"{"stage":"prompt","done":0,"total":1638,"object":"progress","model":"m"}"#,
        r#"{"stage":"waiting","object":"progress","model":"m"}"#,
    ];

    #[test]
    fn events_read_as_a_few_words() {
        let texts: Vec<String> = EVENTS
            .iter()
            .map(|e| Progress::parse(e).unwrap().text())
            .collect();
        assert_eq!(
            texts,
            [
                "loading bartowski/Llama-3.2-1B-Instruct-GGUF:Q4_K_M",
                "downloading bartowski/Llama-3.2-1B-Instruct-GGUF:Q4_K_M: \
                 Llama-3.2-1B-Instruct-Q4_K_M.gguf 100% (808 MB of 808 MB)",
                "reading the prompt: 0 of 1638 tokens",
                "waiting: m is busy with another request",
            ]
        );
        let several = Progress::parse(
            r#"{"object":"progress","model":"q","stage":"downloading","file":"a.gguf","index":2,"count":3,"done":1,"total":4}"#,
        )
        .unwrap();
        assert_eq!(
            several.text(),
            "downloading q: a.gguf (file 2 of 3) 25% (1 B of 4 B)"
        );
    }

    #[test]
    fn only_progress_objects_are_progress() {
        assert!(Progress::parse(r#"{"object":"chat.completion.chunk","choices":[]}"#).is_none());
        assert!(Progress::parse("not json").is_none());
        assert!(Progress::parse(r#"{"object":"progress"}"#).is_none());
    }

    #[test]
    fn milestones_are_new_stages_quarters_and_the_quiet_ones() {
        let mut m = Milestones::new();
        let t0 = Instant::now();
        let at = |done| Progress {
            stage: "downloading".into(),
            model: "m".into(),
            file: Some("f".into()),
            index: None,
            count: None,
            done: Some(done),
            total: Some(100),
        };
        assert!(m.milestone_at(&at(1), t0));
        assert!(!m.milestone_at(&at(10), t0 + Duration::from_secs(1)));
        assert!(m.milestone_at(&at(26), t0 + Duration::from_secs(2)));
        assert!(!m.milestone_at(&at(30), t0 + Duration::from_secs(3)));
        assert!(m.milestone_at(&at(31), t0 + Duration::from_secs(30)));
        assert!(m.milestone_at(&at(100), t0 + Duration::from_secs(31)));
        let loading = Progress::parse(EVENTS[0]).unwrap();
        assert!(m.milestone_at(&loading, t0 + Duration::from_secs(32)));
        assert!(!m.milestone_at(&loading, t0 + Duration::from_secs(33)));
    }
}
