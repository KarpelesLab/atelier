//! Translate events for the active Codex turn into atelier's UI callbacks.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::agent::{StepLimit, Ui};
use crate::cli_bridge::ToolHost;
use crate::permissions::{Mode, Request};
use crate::usage::{Budget, BudgetError};
use crate::{Answer, Question};

#[derive(Default)]
pub(crate) struct Turn {
    pub thread: String,
    pub id: Option<String>,
    pub(super) params: Value,
    pub answer: String,
    pub context: u32,
    pub output: u64,
    pub max_steps: Option<u32>,
    budget: Option<(Arc<Budget>, String)>,
    reports: u32,
    tool_rounds: u32,
    last_total: Option<u64>,
    error: Option<String>,
    // Deltas precede a complete copy of the message. Some models send
    // only the complete item. Progress should never enter a JSON answer.
    messages: HashMap<String, (bool, String)>,
    tools: HashMap<String, (String, Value)>,
}

impl Turn {
    pub fn new(
        thread: &str,
        model: Option<&str>,
        mode: Mode,
        text: &str,
        images: &[String],
    ) -> Self {
        let (sandbox, approval) = super::policy(mode);
        let policy = if sandbox == "read-only" {
            "readOnly"
        } else {
            "workspaceWrite"
        };
        let mut params = json!({
            "threadId":thread, "input": super::input(text, images),
            "sandboxPolicy":{"type":policy,"networkAccess":false},
            "approvalPolicy":approval, "approvalsReviewer":"user"
        });
        if let Some(model) = model {
            params["model"] = model.into();
        }
        Self {
            thread: thread.into(),
            params,
            ..Self::default()
        }
    }

    /// The turn of a session that works with atelier's relay alone (see
    /// [`super::Own::Role`]): Codex's own sandbox and approval policy at
    /// their most restrictive, whatever the session's mode. A turn states
    /// both anew, so each turn of such a session says so.
    pub fn relay_only(&mut self) {
        let (_, approval) = super::RELAY_ONLY;
        self.params["sandboxPolicy"] = json!({"type":"readOnly","networkAccess":false});
        self.params["approvalPolicy"] = approval.into();
    }

    pub(super) fn working(&self) -> bool {
        !self.tools.is_empty()
    }

    pub fn set_budget(&mut self, budget: Arc<Budget>, model: String) {
        self.budget = Some((budget, model));
    }

    pub(super) fn budget_error(&self) -> Option<BudgetError> {
        let (budget, model) = self.budget.as_ref()?;
        budget.check_running_cli("codex", model).err()
    }

    pub fn steps(&self) -> u32 {
        let answer = u32::from(!self.answer.is_empty());
        self.reports
            .max(self.tool_rounds.saturating_add(answer))
            .max(1)
    }

    /// Codex starts tools before reporting the generating request's usage.
    /// An answer after a tool would require another model request. Refuse
    /// that tool on the last available step, even with no usage telemetry.
    /// Overlapping tool calls share a round.
    pub(super) fn begin_tool(&mut self, approval_only: bool) -> Result<()> {
        if let Some(max) = self.max_steps
            && !self.working()
        {
            let round = self.tool_rounds.max(self.reports).saturating_add(1);
            // A server can ask first, then announce the same tool starting.
            if !approval_only || round >= max {
                self.tool_rounds = round;
            }
            if round >= max {
                return Err(StepLimit.into());
            }
        }
        Ok(())
    }

    pub(super) fn limit_error(&self) -> Option<anyhow::Error> {
        if self.max_steps.is_some_and(|n| self.reports >= n) {
            Some(StepLimit.into())
        } else {
            self.budget_error().map(Into::into)
        }
    }

    pub(super) fn over_limit(&self) -> bool {
        self.max_steps.is_some_and(|n| self.reports > n)
    }

    pub(super) fn finish(&self, turn: &Value, stopping: bool) -> Result<()> {
        match turn["status"].as_str() {
            Some("completed") => Ok(()),
            Some("interrupted") if stopping => Ok(()),
            Some("interrupted") => bail!("codex turn interrupted"),
            _ => {
                let why = turn["error"]["message"]
                    .as_str()
                    .or(self.error.as_deref())
                    .unwrap_or("turn failed");
                bail!("codex: {why}")
            }
        }
    }

    pub(super) fn event(&mut self, method: &str, p: &Value, ui: &mut dyn Ui) {
        let delta = p["delta"].as_str().unwrap_or_default();
        match method {
            "item/started" | "item/completed" => {
                self.item(&p["item"], method == "item/started", ui)
            }
            "item/agentMessage/delta" => {
                if let Some(id) = p["itemId"].as_str() {
                    let (progress, text) = self.messages.entry(id.into()).or_default();
                    text.push_str(delta);
                    if !*progress {
                        ui.content(delta);
                        self.answer.push_str(delta);
                    }
                }
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" | "item/plan/delta" => {
                ui.reasoning(delta)
            }
            "item/fileChange/patchUpdated" => {
                if let Some(id) = p["itemId"].as_str()
                    && let Some((_, args)) = self.tools.get_mut(id)
                {
                    args["changes"] = p["changes"].clone();
                }
            }
            "thread/tokenUsage/updated" => {
                let usage = &p["tokenUsage"];
                let total = usage["total"]["totalTokens"].as_u64();
                if total.is_some() && total == self.last_total {
                    return;
                }
                if let Some(report) = crate::usage::cli::Report::codex(&usage["last"]) {
                    self.last_total = total;
                    self.context = report.input.min(u32::MAX as u64) as u32;
                    self.output = self.output.saturating_add(report.output);
                    self.reports = self.reports.saturating_add(1);
                    if let Some((budget, model)) = &self.budget {
                        report.record("codex", model, budget);
                    }
                }
            }
            "error" => {
                if let Some(message) = p["error"]["message"].as_str() {
                    if p["willRetry"] == true {
                        ui.notice(message);
                    } else {
                        self.error = Some(message.to_owned());
                    }
                }
            }
            "mcpServer/startupStatus/updated"
                if p["name"] == "atelier" && p["status"] == "failed" =>
            {
                ui.notice(
                    p["error"]
                        .as_str()
                        .unwrap_or("codex could not start the atelier tool relay"),
                );
            }
            _ => {}
        }
    }

    fn item(&mut self, item: &Value, start: bool, ui: &mut dyn Ui) {
        let Some(id) = item["id"].as_str() else {
            return;
        };
        if item["type"] == "agentMessage" {
            let progress = item["phase"] == "commentary";
            if start {
                self.messages.insert(id.into(), (progress, String::new()));
                if !progress {
                    self.answer.clear();
                }
            } else {
                let (commentary, sent) = self.messages.remove(id).unwrap_or_default();
                let text = item["text"].as_str().unwrap_or(&sent);
                if progress || commentary {
                    ui.activity(text);
                } else {
                    if let Some(rest) = text.strip_prefix(&sent)
                        && !rest.is_empty()
                    {
                        ui.content(rest);
                    }
                    self.answer = text.to_string();
                }
            }
            return;
        }
        if start {
            let (name, args) = match item["type"].as_str() {
                Some("commandExecution") => (
                    "bash".to_owned(),
                    json!({"command":item["command"],"cwd":item["cwd"]}),
                ),
                Some("fileChange") => {
                    ("apply_patch".to_owned(), json!({"changes":item["changes"]}))
                }
                Some("mcpToolCall") => {
                    let server = item["server"].as_str().unwrap_or_default();
                    let tool = item["tool"].as_str().unwrap_or_default();
                    let name = if server == "atelier" {
                        tool.to_string()
                    } else {
                        format!("mcp__{server}__{tool}")
                    };
                    (name, item["arguments"].clone())
                }
                Some("webSearch") => ("web_search".to_owned(), json!({"query":item["query"]})),
                _ => return,
            };
            ui.tool_start(&name, &args.to_string());
            self.tools.insert(id.to_string(), (name, args));
        } else if let Some((name, _)) = self.tools.remove(id) {
            let ok = item["status"].as_str().is_none_or(|s| s == "completed")
                && item["result"]["isError"] != true
                && item["error"].is_null()
                && item["exitCode"].as_i64().unwrap_or(0) == 0;
            let output = item["aggregatedOutput"]
                .as_str()
                .or(item["error"]["message"].as_str())
                .or(item["result"]["content"][0]["text"].as_str())
                .or(item["status"].as_str())
                .unwrap_or(if ok { "done" } else { "failed" });
            ui.tool_end(&name, output, ok);
        }
    }

    /// Answer only the action Codex asked about. Never extend a grant to
    /// the whole session or install rules in the user's Codex configuration.
    pub(super) fn respond(
        &self,
        method: &str,
        p: &Value,
        relay: bool,
        host: &mut dyn ToolHost,
        ui: &mut dyn Ui,
    ) -> Option<Value> {
        let mut permit = |tool, args: &Value| {
            let arguments = args.to_string();
            let req = Request {
                tool,
                arguments: &arguments,
                needs_approval: true,
                mutates: true,
                hook_allowed: false,
                hooks: None,
            };
            host.permit(req, ui).is_ok()
        };
        let allowed = match method {
            "item/commandExecution/requestApproval" => {
                p["command"].as_str().is_some_and(|cmd| !cmd.is_empty())
                    && p["kind"].as_str().is_none_or(|kind| kind == "command")
                    && p["networkApprovalContext"].is_null()
                    && permit("bash", p)
            }
            "item/fileChange/requestApproval" => {
                // Paths and diffs arrive with item/started, not the request.
                let changes = p["itemId"]
                    .as_str()
                    .and_then(|id| self.tools.get(id))
                    .and_then(|(_, args)| args["changes"].as_array());
                p["grantRoot"].is_null()
                    && changes.is_some_and(|changes| {
                        !changes.is_empty()
                            && changes.iter().all(|change| {
                                change["path"].is_string()
                                    && permit("edit", change)
                                    && change["kind"]["move_path"]
                                        .as_str()
                                        .is_none_or(|path| permit("edit", &json!({"path":path})))
                            })
                    })
            }
            "item/permissions/requestApproval" => {
                return Some(json!({"permissions":{},"scope":"turn"}));
            }
            "mcpServer/elicitation/request" => {
                // This grants a single call to our relay. The relay still
                // checks the actual arguments, hooks and permission rules
                // inside atelier. Never answer a generic form this way.
                let ours = relay
                    && p["serverName"] == "atelier"
                    && p["environmentId"].is_null()
                    && p["mode"] == "form"
                    && p["_meta"]["codex_approval_kind"] == "mcp_tool_call"
                    && p["requestedSchema"]["properties"] == json!({});
                return Some(if ours {
                    json!({"action":"accept", "content":{}})
                } else {
                    json!({"action":"decline"})
                });
            }
            "item/tool/requestUserInput" => {
                let mut answers = json!({});
                for q in p["questions"].as_array()? {
                    let id = q["id"].as_str()?;
                    let answer = if q["isSecret"] == true {
                        None
                    } else {
                        Question::from_args(q)
                            .ok()
                            .and_then(|question| ui.ask_user(&question))
                    };
                    let labels = match answer {
                        Some(Answer::Labels(names)) => names,
                        Some(Answer::Text(text)) => vec![text],
                        _ => Vec::new(),
                    };
                    answers[id] = json!({"answers":labels});
                }
                return Some(json!({"answers":answers}));
            }
            _ => return None,
        };
        Some(json!({"decision": if allowed {"accept"} else {"decline"}}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Approval;
    use crate::permissions::{self, Policy, Runs};
    use crate::settings::{Permissions, Settings};
    use std::path::PathBuf;

    /// A [`Ui`] that counts what it is asked and says yes.
    #[derive(Default)]
    struct Asker(Vec<String>);

    impl Ui for Asker {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, _: &str) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, _: &str) {}
        fn ask_approval(&mut self, tool: &str, _: &str) -> Approval {
            self.0.push(tool.to_string());
            Approval::Once
        }
        fn notice(&mut self, _: &str) {}
    }

    /// A [`ToolHost`] that decides an approval as a session does, under
    /// rules given here: Codex runs the call, and leaves nothing out.
    struct RuleHost {
        policy: Policy,
        settings: Settings,
        dir: PathBuf,
        mode: Mode,
    }

    impl ToolHost for RuleHost {
        fn permit(&mut self, req: Request, ui: &mut dyn Ui) -> Result<(), String> {
            let trust = crate::trust::testing::open(&self.dir);
            let (policy, settings, dir) = (&self.policy, &mut self.settings, &self.dir);
            let runs = Runs::Elsewhere;
            permissions::approve_with_as(
                policy, settings, dir, self.mode, req, &trust, None, ui, runs,
            )
        }
        fn call(
            &mut self,
            name: &str,
            _: Value,
            _: &mut dyn Ui,
        ) -> (crate::tools::ToolOutput, bool) {
            panic!("unexpected tool call: {name}")
        }
    }

    /// Codex asks before it changes a file, and what its change prints of
    /// the file is its own affair: a change to a file a `read` deny rule
    /// names is declined — the file itself, or where it is moved to — in
    /// every mode, and nobody is asked. (Its reads are commands, which ask
    /// as `bash` when Codex asks at all: see `docs/permissions.md`.)
    #[test]
    fn a_change_to_a_file_read_may_not_open_is_declined() {
        let dir = crate::testdir::dir("codex-read");
        let rules = Permissions {
            allow: vec!["edit".to_string(), "bash".to_string()],
            deny: vec!["read(secrets/**)".to_string(), "read(.env*)".to_string()],
            ..Default::default()
        };
        let at = |path: &str| dir.join(path).display().to_string();
        let change = |path: &str| json!({"path": at(path), "kind": {"type": "update"}});
        let moved = |from: &str, to: &str| json!({"path": at(from), "kind": {"type": "update", "move_path": at(to)}});
        for mode in [Mode::AskEdits, Mode::AutoEdit, Mode::Yolo] {
            let mut host = RuleHost {
                policy: Policy::new(&rules, &Default::default(), None),
                settings: Settings::default(),
                dir: dir.clone(),
                mode,
            };
            let mut ui = Asker::default();
            let mut decide = |changes: Value| {
                let mut turn = Turn::default();
                let args = json!({ "changes": changes });
                turn.tools.insert("c1".into(), ("apply_patch".into(), args));
                let p = json!({"itemId": "c1"});
                let answer = turn.respond(
                    "item/fileChange/requestApproval",
                    &p,
                    false,
                    &mut host,
                    &mut ui,
                );
                answer.unwrap()["decision"].as_str().unwrap().to_string()
            };
            for changes in [
                json!([change("secrets/key.txt")]),
                json!([change(".env")]),
                json!([change("src/../secrets/./key.txt")]),
                // One of several, and the other end of a move.
                json!([change("src/a.rs"), change("deploy/.env.production")]),
                json!([moved("src/a.rs", "secrets/a.rs")]),
                json!([moved("secrets/a.rs", "src/a.rs")]),
            ] {
                assert_eq!(decide(changes.clone()), "decline", "{changes} in {mode:?}");
            }
            // What no rule names is changed under the allow rule.
            assert_eq!(decide(json!([change("src/a.rs")])), "accept", "{mode:?}");
            assert_eq!(
                decide(json!([moved("src/a.rs", "src/b.rs")])),
                "accept",
                "{mode:?}"
            );
            assert!(ui.0.is_empty(), "{mode:?}: {:?}", ui.0);
        }
    }
}
