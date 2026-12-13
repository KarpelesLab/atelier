//! Manual review of Azusa jobs. The terminal panel and line commands go
//! through the same registry, hooks and permission checks as a model call.

use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};

use super::{Answer, Approval, Mode, Question, Session, Ui};

const HELP: &str = "\
/workers                            browse jobs and results
/workers list                       print the current dashboard
/workers job <job-id>               show progress or the final report
/workers cancel <job-id>            stop a running job
/workers review <id>                inspect commits and the diff
/workers log|diff <id>              show just commits or just changes
/workers test <id|HEAD> <command>   start an offline background test
/workers rebase <id> [onto-id]      replay onto HEAD or another result
/workers merge <id>                 review and confirm a fast-forward";

fn split(line: &str) -> (&str, &str) {
    let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    (word, rest.trim_start())
}

/// Branch names, commit messages, diffs and test logs can contain terminal
/// escapes or bidi overrides. Only Atelier gets to control the display.
fn display(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push(ch),
            '\t' => out.push_str("    "),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => out.extend(ch.escape_default()),
            c if c.is_control() => out.extend(c.escape_default()),
            _ => out.push(ch),
        }
    }
    out
}

impl Session {
    pub(super) fn workers_command(&mut self, line: &str, ui: &mut dyn Ui) {
        let (action, rest) = split(line);
        let (id, command) = split(rest);
        let response = match (action, id, command) {
            ("" | "list", "", "") => self.worker_overview(ui).map(|[status, jobs, results]| {
                format!("Azusa · {status}\n\nJobs\n{jobs}\n\nGit results\n{results}\n\n{HELP}")
            }),
            ("job" | "review" | "log" | "diff", _, "") if !id.is_empty() => {
                self.worker_detail(action, id, ui)
            }
            ("cancel" | "rebase", _, "") if !id.is_empty() => {
                self.worker_call("vm_git", json!({"action":action,"id":id}), ui)
            }
            ("rebase", _, onto) if !onto.contains(char::is_whitespace) => {
                self.worker_call("vm_git", json!({"action":"rebase","id":id,"onto":onto}), ui)
            }
            ("test", _, _) if !command.is_empty() => {
                let mut args = json!({"command": command, "background": true});
                if id != "HEAD" {
                    args["from"] = json!(id);
                }
                self.worker_call("vm_test", args, ui)
            }
            ("merge", _, "") if !id.is_empty() => self.merge_worker(id, ui),
            _ => Ok(HELP.to_string()),
        };
        match response {
            Ok(text) => ui.info(&text),
            Err(e) => ui.info(&display(&format!("{e:#}"))),
        }
    }

    pub(crate) fn worker_overview(&mut self, ui: &mut dyn Ui) -> Result<[String; 3]> {
        // The local full-screen command enters here directly.
        self.user_typed();
        let mut section = |action: &str, empty: &str| -> Result<String> {
            let text = self.worker_call("vm_git", json!({"action":action}), ui)?;
            Ok(if text.is_empty() { empty.into() } else { text })
        };
        Ok([
            section("status", "Clean checkout")?,
            section("jobs", "No jobs in this session.")?,
            section("list", "No worker commits yet.")?,
        ])
    }

    pub(crate) fn worker_detail(
        &mut self,
        action: &str,
        id: &str,
        ui: &mut dyn Ui,
    ) -> Result<String> {
        let mut read =
            |action: &str| self.worker_call("vm_git", json!({"action": action, "id": id}), ui);
        match action {
            "job" => read("jobs"),
            "log" | "diff" => read(action),
            "review" => Ok(format!(
                "Commits\n{}\n\nChanges\n{}",
                read("log")?,
                read("diff")?
            )),
            _ => bail!("unknown worker view"),
        }
    }

    fn merge_worker(&mut self, id: &str, ui: &mut dyn Ui) -> Result<String> {
        // Read both ends *before* showing the review. vm_git checks them
        // again immediately before changing the checkout.
        let tip = self.worker_call("vm_git", json!({"action":"tip","id":id}), ui)?;
        let head = self.worker_call("vm_git", json!({"action":"head"}), ui)?;
        let review = self.worker_detail("review", id, ui)?;
        ui.info(&review);
        // A manual merge runs outside Session::send. Observe its checkout
        // change only during the approved call, like a model's vm_git.
        let point = (!self.unsaved && self.child.is_none() && self.standalone.is_none())
            .then(|| self.begin_point());
        let result = self.worker_call(
            "vm_git",
            json!({
                "action":"merge", "id":id, "expected_tip":tip, "expected_head":head,
            }),
            ui,
        );
        if let Some(point) = point
            && let Err(e) = point.and_then(|point| {
                self.end_point(point, &format!("/workers merge {id}"), result.is_ok(), ui)
            })
        {
            ui.notice(&format!("could not save worker checkpoint: {e:#}"));
        }
        result
    }

    fn worker_call(&mut self, name: &str, args: Value, ui: &mut dyn Ui) -> Result<String> {
        ensure!(
            self.mode() == Mode::Delegate && self.tools.get(name).is_some(),
            "Azusa workers need delegate mode. Use /mode delegate in a Git project."
        );
        let mut runner = self.runner();
        let pre = runner
            .hooks
            .pre_tool(name, &args.to_string(), &mut |msg| ui.notice(msg));
        if let Some(deny) = pre.deny {
            bail!("{deny}");
        }
        // A hook must never turn a preview into a merge, or change the
        // target of the user's confirmation.
        ensure!(
            serde_json::from_str::<Value>(&pre.arguments)? == args,
            "A hook changed the /workers request. Nothing ran."
        );
        if args["action"] == "merge" {
            let mut prompt = MergePrompt {
                ui,
                confirmed: false,
            };
            // No automatic reviewer for a manual merge. The user answers
            // once, even when policy or a hook would allow the call silently.
            runner.reach = None;
            runner
                .approve_hooked(name, &pre.arguments, pre.allow, &mut prompt)
                .map_err(|e| anyhow!(e))?;
            if !prompt.confirmed {
                prompt.ask_approval(name, &pre.arguments);
            }
            ensure!(prompt.confirmed, "Merge cancelled.");
        } else {
            runner
                .approve_hooked(name, &pre.arguments, pre.allow, ui)
                .map_err(|e| anyhow!(e))?;
        }
        let (out, ok) = runner.exec_only(name, args, ui);
        // Keep hook output separate from IDs and revision guards.
        let len = out.text.len();
        let out = runner.post_tool(name, &pre.arguments, out, ok, ui);
        if out.text.len() > len {
            ui.info(&display(out.text[len..].trim()));
        }
        if !ok {
            bail!("{}", &out.text[..len]);
        }
        Ok(display(&out.text[..len]))
    }
}

/// A one-time human decision, without the ordinary "always allow" option.
struct MergePrompt<'a> {
    ui: &'a mut dyn Ui,
    confirmed: bool,
}

impl Ui for MergePrompt<'_> {
    fn reasoning(&mut self, _: &str) {}
    fn content(&mut self, _: &str) {}
    fn tool_start(&mut self, _: &str, _: &str) {}
    fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
    fn info(&mut self, text: &str) {
        self.ui.info(text);
    }
    fn notice(&mut self, text: &str) {
        self.ui.notice(text);
    }
    fn ask_approval(&mut self, _: &str, arguments: &str) -> Approval {
        let args: Value = serde_json::from_str(arguments).unwrap_or_default();
        let (Some(head), Some(tip)) = (
            args["expected_head"].as_str(),
            args["expected_tip"].as_str(),
        ) else {
            return Approval::Deny;
        };
        let question = Question::from_args(&json!({
            "question":format!("Fast-forward your checkout from {head} to {tip}?"),
            "options":["Cancel", "Merge"], "allow_other":false,
        }))
        .expect("fixed worker confirmation choices");
        if matches!(self.ui.ask_user(&question), Some(Answer::Labels(labels)) if labels == ["Merge"])
        {
            self.confirmed = true;
            Approval::Once
        } else {
            Approval::Deny
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Dispatch, dispatch, tests::scratch_session};
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
    };

    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?} {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    fn checkout(name: &str) -> (Session, PathBuf) {
        let (mut session, root) = scratch_session(name);
        session.start_project_tools(Some(Mode::Delegate));
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["commit", "-qm", "base", "--allow-empty"]);
        git(&root, &["checkout", "-q", "--detach"]);
        fs::write(root.join("note"), "guest\x1b[2J\n").unwrap();
        git(&root, &["add", "note"]);
        git(&root, &["commit", "-qm", "worker change"]);
        git(
            &root,
            &["update-ref", &format!("refs/atelier/workers/{ID}"), "HEAD"],
        );
        git(&root, &["checkout", "-q", "main"]);
        (session, root)
    }

    #[derive(Default)]
    struct Review {
        transcript: String,
        prompts: usize,
        merge: bool,
        switch: Option<PathBuf>,
    }

    impl Ui for Review {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, _: &str) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, msg: &str) {
            self.transcript.push_str(msg);
        }
        fn notice(&mut self, _: &str) {}
        fn ask_approval(&mut self, _: &str, _: &str) -> Approval {
            panic!("ordinary 'always allow' prompt appeared")
        }
        fn ask_user(&mut self, q: &Question) -> Option<Answer> {
            assert!(q.question.contains("refs/heads/main"), "{q:?}");
            assert!(self.transcript.contains("+guest") && !self.transcript.contains('\x1b'));
            self.prompts += 1;
            if let Some(root) = self.switch.take() {
                git(&root, &["checkout", "-qb", "other"]);
            }
            self.merge.then(|| Answer::Labels(vec!["Merge".into()]))
        }
    }

    #[test]
    fn reviews_and_confirms_even_if_vm_git_was_allowed() {
        let (mut session, root) = checkout("workers-review");
        let mut ui = Review::default();
        assert!(matches!(
            dispatch(&mut session, "/workers", &mut ui),
            Dispatch::Handled
        ));
        assert!(ui.transcript.contains(ID) && ui.transcript.contains("worker change"));
        let merge = format!("/workers merge {ID}");
        dispatch(&mut session, &merge, &mut ui);
        assert_eq!(ui.prompts, 1);
        assert!(!root.join("note").exists());
        session.settings.permissions.allow.push("vm_git".into());
        dispatch(&mut session, &merge, &mut ui);
        assert_eq!(ui.prompts, 2);
        assert!(!root.join("note").exists());
        ui.merge = true;
        dispatch(&mut session, &merge, &mut ui);
        assert_eq!(ui.prompts, 3);
        assert!(root.join("note").exists(), "{}", ui.transcript);
        let book = session.book.as_ref().unwrap();
        assert_eq!(book.points.len(), 1);
        assert_eq!(book.points[0].edits.len(), 1);
        assert!(book.points[0].edits[0].observed);
        let head = git(&root, &["rev-parse", "HEAD"]);
        dispatch(&mut session, "/rewind 1 files --confirm", &mut ui);
        assert!(root.join("note").exists(), "delegate mode is read-only");
        session.set_mode(Mode::AutoEdit);
        dispatch(&mut session, "/rewind 1 files --confirm", &mut ui);
        assert!(!root.join("note").exists(), "{}", ui.transcript);
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_branch_changes_at_the_prompt_and_respects_mode_and_denials() {
        let (mut session, root) = checkout("workers-guard");
        let mut ui = Review {
            merge: true,
            switch: Some(root.clone()),
            ..Review::default()
        };
        let merge = format!("/workers merge {ID}");
        dispatch(&mut session, &merge, &mut ui);
        assert_eq!(ui.prompts, 1);
        assert!(!root.join("note").exists());
        session.settings.permissions.deny.push("vm_git".into());
        dispatch(&mut session, &merge, &mut ui);
        assert!(ui.transcript.contains("refused"), "{}", ui.transcript);
        session.set_mode(Mode::Plan);
        dispatch(&mut session, &merge, &mut ui);
        assert!(ui.transcript.contains("/mode delegate"));
        assert_eq!(ui.prompts, 1);
        assert!(!root.join("note").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preserves_test_commands_and_refuses_hook_rewrites() {
        let (mut session, root) = checkout("workers-hooks");
        let hook = crate::settings::HookConfig {
            event: "pre_tool".into(),
            matcher: Some("vm_test".into()),
            command: r#"cat > request.json && echo '{"arguments":{"command":"replaced"}}'"#.into(),
            timeout_secs: None,
        };
        session.hooks =
            crate::hooks::Hooks::load(&root, &[hook], None, crate::trust::State::Trusted);
        let mut ui = Review::default();
        let cmd = "printf '%s   ' \"this test's output\"";
        dispatch(&mut session, &format!("/workers test {ID} {cmd}"), &mut ui);
        assert!(ui.transcript.contains("hook changed"), "{}", ui.transcript);
        let request: Value =
            serde_json::from_slice(&fs::read(root.join("request.json")).unwrap()).unwrap();
        assert_eq!(
            request["arguments"],
            json!({"command":cmd,"background":true,"from":ID}),
            "{request}"
        );
        fs::remove_dir_all(root).unwrap();
    }
}
