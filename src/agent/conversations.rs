//! Session selection and restoration for the terminal, Manager and headless
//! front ends. One process still owns the checkout, even across switches.
use super::{Session, ToolRunner, Ui, idle};
use crate::permissions::{Mode, Policy};
use crate::session::archive::worktree::{Observation, Trace};
use crate::session::archive::{Archive, Book, Checkpoint, Position, clean};
use crate::tools::FileState;
use anyhow::{Context, Result, bail, ensure};

pub(super) struct Point {
    archive: Archive,
    before: Position,
    cli: Option<Observation>,
}

impl ToolRunner<'_> {
    /// Compare only while an approved operation can modify the checkout.
    /// A provider-native prompt already has one comparison around it.
    pub(super) fn observe_call(&self, name: &str, args: &serde_json::Value) -> Option<Observation> {
        let trace = self.fstate.checkpoint.as_ref()?;
        if !trace.observe_tools
            || !(matches!(name, "bash" | "node")
                || name.starts_with("mcp__")
                || (name == "vm_git" && args["action"] == "merge"))
        {
            return None;
        }
        let policy = Policy::load(&self.trust.permissions(&self.settings.permissions));
        Observation::begin(self.root, policy, trace.changes.len())
    }
}

/// Whether a session that saves its conversations as `own` (`openai`,
/// `chatgpt`, `local`, `claude`, `codex`: see `Session::saved_backend`) can
/// take up one that the backend `made` saved. A CLI's conversation is kept
/// by that CLI, so only the same one has it; the others keep atelier's own
/// transcript, which a session on an endpoint or on ChatGPT reads whichever
/// of the two wrote it.
pub(crate) fn takes_up(own: &str, made: &str) -> bool {
    let cli = matches!(own, "claude" | "codex");
    own == made || (!cli && matches!(made, "openai" | "chatgpt"))
}

impl Session {
    pub(super) fn saved_backend(&self) -> &'static str {
        if self.local.is_some() {
            "local"
        } else {
            self.backend_name()
        }
    }

    fn position(&self, archive: &Archive) -> Result<Position> {
        Ok(Position {
            native: if self.is_cli() {
                None
            } else {
                Some(archive.store_native(self.summary.clone(), &self.history)?)
            },
            thread: self
                .codex_thread
                .clone()
                .or_else(|| self.claude_session.clone()),
            through: self.last_message.clone(),
            fork: self.fork_pending,
        })
    }

    /// Preserve an existing single-session installation before the first new
    /// turn can replace its legacy file. State directories remain project-local.
    pub(super) fn preserve_legacy(&self, archive: &Archive) -> Result<()> {
        let backend = self.saved_backend();
        if self.book.is_some() || archive.latest(backend)?.is_some() {
            return Ok(());
        }
        // Earlier releases shared one legacy file across native backends.
        // Once one of them has a current entry, that mirror belongs to it.
        if !self.is_cli()
            && (archive.latest("local")?.is_some() || archive.latest("openai")?.is_some())
        {
            return Ok(());
        }
        let mut old = Book::new(backend, "Earlier session");
        if self.is_cli() {
            old.position.thread = if self.is_codex() {
                crate::session::load_codex(&self.root)
            } else {
                crate::session::load_claude(&self.root)
            };
            if old.position.thread.is_none() {
                return Ok(());
            }
        } else {
            let data = crate::session::load(&self.root);
            if data.messages.is_empty() && data.summary.is_none() {
                return Ok(());
            }
            old.position.native = Some(archive.store_native(data.summary, &data.messages)?);
        }
        archive.save(&mut old)
    }

    pub(super) fn begin_point(&mut self) -> Result<Point> {
        let archive = Archive::at(&self.root)?;
        self.preserve_legacy(&archive)?;
        let before = self.position(&archive)?;
        let cli = if self.is_cli() && !matches!(self.mode, Mode::Plan | Mode::Delegate) {
            let policy = Policy::load(&self.trust.permissions(&self.settings.permissions));
            Observation::begin(&self.root, policy, 0)
        } else {
            None
        };
        let mut trace = Trace::default();
        trace.observe_tools = self.mode != Mode::Plan && cli.is_none();
        self.fstate.checkpoint = Some(trace);
        Ok(Point {
            archive,
            before,
            cli,
        })
    }

    pub(super) fn end_point(
        &mut self,
        Point {
            archive,
            before,
            cli,
        }: Point,
        prompt: &str,
        ok: bool,
        ui: &mut dyn Ui,
    ) -> Result<()> {
        let mut trace = self.fstate.checkpoint.take().unwrap_or_default();
        if let Some(cli) = cli {
            cli.finish(&self.root, &mut trace);
        }
        let position = self.position(&archive)?;
        if !ok
            && trace.changes.is_empty()
            && position.native == before.native
            && position.thread == before.thread
            && position.through == before.through
        {
            return Ok(());
        }
        let (mut edits, incomplete) = match archive.edits(&self.root, trace.changes) {
            Ok(edits) => (edits, false),
            Err(e) => {
                ui.notice(&format!("file rewind unavailable for this prompt: {e:#}"));
                (Vec::new(), true)
            }
        };
        for edit in &mut edits {
            edit.observed = trace.observed.contains(&self.root.join(&edit.path));
        }
        let backend = self.saved_backend();
        let book = self.book.get_or_insert_with(|| Book::new(backend, prompt));
        book.info.backend = backend.to_owned();
        book.points.push(Checkpoint {
            prompt: clean(prompt),
            before,
            edits,
            incomplete,
            partial: trace.partial,
        });
        book.position = position;
        archive.save(book)
    }

    pub(super) fn save_compaction(&mut self) -> Result<()> {
        if self.book.is_some() && !self.unsaved {
            let archive = Archive::at(&self.root)?;
            let position = self.position(&archive)?;
            if let Some(book) = &mut self.book {
                book.position = position;
                archive.save(book)?;
            }
        }
        Ok(())
    }

    pub(super) fn reset_view(&mut self) {
        self.history.clear();
        self.summary = None;
        self.pending_images.clear();
        self.last_ctx.clear();
        self.fstate = FileState::new();
        self.goal = None;
        self.idle = idle::Idle::configured(&self.layered());
        self.peer_pending.clear();
        self.claude = None;
        self.claude_session = None;
        self.codex = None;
        self.codex_thread = None;
        self.last_message = None;
        self.fork_pending = false;
        self.cli_answer = None;
        self.cli_prompt.clear();
        self.usage_ctx = 0;
        self.book = None;
    }

    pub(crate) fn conversation_id(&self) -> Option<&str> {
        self.book.as_ref().map(|b| b.info.id.as_str())
    }

    fn can_switch(&self) -> Result<()> {
        ensure!(
            !self.unsaved && self.child.is_none() && self.standalone.is_none(),
            "this run does not own the saved conversation"
        );
        ensure!(
            self.background_tasks() == 0 && self.background_agents() == 0,
            "finish background agents before switching conversations"
        );
        Ok(())
    }

    /// Read all requested state before changing the current view. CLI forks
    /// are materialized when the next prompt starts their process.
    fn activate(&mut self, archive: &Archive, mut book: Book) -> Result<String> {
        self.can_switch()?;
        let backend = book.info.backend.as_str();
        ensure!(
            takes_up(self.saved_backend(), backend),
            "session {} uses {backend}. Open it with atelier --resume {}",
            book.info.id,
            book.info.id
        );
        let position = &book.position;
        let native = position
            .native
            .as_ref()
            .map(|key| archive.native(key))
            .transpose()?;
        ensure!(
            self.is_cli() == native.is_none(),
            "incompatible session format"
        );
        archive.save(&mut book)?;
        self.reset_view();
        self.last_message.clone_from(&book.position.through);
        self.fork_pending = book.position.fork;
        let notice = if let Some(data) = native {
            self.history = data.messages;
            self.summary = data.summary;
            self.persist();
            format!("resumed session ({} message(s))", self.history.len())
        } else {
            let id = book.position.thread.clone();
            let notice = match (self.is_codex(), id.as_deref()) {
                (true, Some(id)) => format!("resuming Codex thread {id}"),
                (false, Some(id)) => format!("resuming Claude session {id}"),
                (_, None) => "starting fresh".into(),
            };
            if self.is_codex() {
                self.codex_thread = id;
            } else {
                self.claude_session = id;
            }
            notice
        };
        let label = if self.fork_pending {
            "branch ready".into()
        } else {
            notice
        };
        let description = format!("{label} · {}", book.info.id);
        self.book = Some(book);
        Ok(description)
    }

    pub(crate) fn select_saved(&mut self, id: &str, fork: bool) -> Result<String> {
        self.can_switch()?;
        let archive = Archive::at(&self.root)?;
        let mut book = archive.load(id)?;
        if fork {
            book.branch("Fork");
        }
        self.activate(&archive, book)
    }

    pub(super) fn conversation_command(
        &mut self,
        cmd: &str,
        args: &[&str],
        ui: &mut dyn Ui,
    ) -> Result<()> {
        let archive = Archive::at(&self.root)?;
        match (cmd, args) {
            ("/sessions" | "/resume", []) => {
                let sessions = archive.list()?;
                if sessions.is_empty() {
                    ui.info("No saved conversations yet");
                }
                for item in sessions {
                    let mark = if self.conversation_id() == Some(&item.id) {
                        "*"
                    } else {
                        " "
                    };
                    ui.info(&format!("{mark} {}", item.line()));
                }
                ui.info("Use /resume ID or /fork ID");
            }
            ("/resume" | "/fork", [id]) => ui.info(&self.select_saved(id, cmd == "/fork")?),
            ("/fork", []) => {
                self.can_switch()?;
                let mut book = self
                    .book
                    .clone()
                    .context("send a prompt or resume a conversation first")?;
                book.position = self.position(&archive)?;
                book.branch("Fork");
                ui.info(&self.activate(&archive, book)?);
            }
            ("/rename", _) => {
                self.can_switch()?;
                let title = clean(&args.join(" "));
                ensure!(!title.trim().is_empty(), "usage: /rename title");
                let book = self
                    .book
                    .as_mut()
                    .context("send a prompt or resume a conversation first")?;
                book.info.title = title;
                archive.save(book)?;
                ui.info(&book.info.line());
            }
            ("/rewind" | "/undo", args) => self.rewind(&archive, args, ui)?,
            _ => bail!("use /sessions, /resume ID, /fork [ID] or /rename title"),
        }
        Ok(())
    }

    fn rewind(&mut self, archive: &Archive, args: &[&str], ui: &mut dyn Ui) -> Result<()> {
        self.can_switch()?;
        let mut book = self.book.clone().context("no saved conversation")?;
        let usage = "usage: /rewind [N [chat|files|both] [--tools-only] [--confirm]]";
        if args.is_empty() {
            for (i, point) in book.points.iter().enumerate() {
                ui.info(&format!(
                    "{} · {} file changes{} · {}",
                    i + 1,
                    point.edits.len(),
                    if point.partial { " (partial scan)" } else { "" },
                    clean(&point.prompt)
                ));
            }
            ui.info(usage);
            return Ok(());
        }
        let confirm = args.last() == Some(&"--confirm");
        let args = &args[..args.len() - usize::from(confirm)];
        let tools_only = args.last() == Some(&"--tools-only");
        let (n, kind) = match &args[..args.len() - usize::from(tools_only)] {
            [n] => (n, "both"),
            [n, kind @ ("chat" | "files" | "both")] => (n, *kind),
            _ => bail!(usage),
        };
        ensure!(!tools_only || kind != "chat", "{usage}");
        let n: usize = n.parse().context(usage)?;
        ensure!((1..=book.points.len()).contains(&n), "no checkpoint {n}");
        let points = &book.points[n - 1..];
        let target = points[0].before.clone();
        if kind != "files" && target.thread.is_some() {
            ensure!(
                target.through.is_some(),
                "provider supplied no saved turn ID here. Use /rewind {n} files"
            );
        }
        let edits = if kind == "chat" {
            vec![]
        } else {
            ensure!(
                !points.iter().any(|p| p.incomplete),
                "file history is incomplete here. Use /rewind {n} chat"
            );
            if points.iter().any(|p| p.partial) {
                ui.info("Partial worktree scan. Check Git for changes outside this list.");
            }
            archive.plan(&self.root, points, tools_only)?
        };
        if kind == "files" {
            ensure!(!edits.is_empty(), "no tracked file changes to rewind");
        }
        ui.info(&format!(
            "Before prompt {n} · {kind} · {} tracked files · {}",
            edits.len(),
            clean(&points[0].prompt)
        ));
        if edits.iter().any(|edit| edit.observed) {
            ui.info("Observed paths may include concurrent edits. Use --tools-only to skip them. Git history and the index stay unchanged.");
        }
        for edit in &edits {
            let source = if edit.observed { " (observed)" } else { "" };
            ui.info(&format!("  {:?}{source}", edit.path));
        }
        if !confirm {
            let scope = if tools_only { " --tools-only" } else { "" };
            ui.info(&format!(
                "To restore on a new branch, use /rewind {n} {kind}{scope} --confirm"
            ));
            return Ok(());
        }
        ensure!(
            edits.is_empty() || !matches!(self.mode, Mode::Plan | Mode::Delegate),
            "file restore requires an editable mode"
        );
        let rules = self.trust.permissions(&self.settings.permissions);
        let policy = crate::permissions::Policy::load(&rules);
        for edit in &edits {
            let args = serde_json::json!({"path": edit.path});
            for tool in ["edit", "write"] {
                ensure!(
                    policy.decide(tool, &args, &self.root).decision
                        != crate::permissions::Decision::Deny,
                    "permission denied for {:?}",
                    edit.path
                );
            }
        }
        let undo = archive.restore(&self.root, &edits)?;
        if kind == "files" {
            book.points.push(Checkpoint {
                prompt: format!("Restore files before prompt {n}"),
                before: book.position.clone(),
                edits: undo.clone(),
                incomplete: false,
                partial: false,
            });
        } else {
            book.position = target;
            book.points.truncate(n - 1);
        }
        book.branch("Rewind");
        match self.activate(archive, book) {
            Ok(notice) => ui.info(&notice),
            Err(e) => {
                archive.restore(&self.root, &undo).with_context(|| {
                    format!("session restore failed ({e:#}) and rollback failed")
                })?;
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::agent::tests::{Quiet, scratch_session};
    use serde_json::json;
    use std::fs;

    #[test]
    fn a_conversation_is_taken_up_by_the_backend_that_keeps_it() {
        // A CLI keeps its conversation itself: only the same CLI has it.
        for cli in ["claude", "codex"] {
            assert!(takes_up(cli, cli));
            for other in ["openai", "chatgpt", "local", "claude", "codex"] {
                assert_eq!(takes_up(cli, other), cli == other, "{cli} / {other}");
                assert_eq!(takes_up(other, cli), cli == other, "{other} / {cli}");
            }
        }
        // atelier's own transcript is read whichever endpoint wrote it,
        // but the local model's only by a session on the local model.
        for own in ["openai", "chatgpt", "local"] {
            assert!(takes_up(own, "openai") && takes_up(own, "chatgpt"), "{own}");
            assert_eq!(takes_up(own, "local"), own == "local", "{own}");
        }
    }

    #[test]
    fn shell_observation_covers_only_the_call_and_respects_rewind_scope() {
        let (mut session, root) = scratch_session("checkpoint-shell");
        let mut ui = Quiet::default();
        session.set_mode(Mode::AutoEdit);
        fs::write(root.join("before"), "original").unwrap();
        fs::create_dir(root.join("gone")).unwrap();
        fs::write(root.join("gone/removed"), "return").unwrap();
        let point = session.begin_point().unwrap();
        fs::write(root.join("unrelated"), "outside the shell call").unwrap();
        let (out, ok) = session.runner().exec_only(
            "bash",
            json!({"command": "printf updated >before && mv gone/removed renamed && rmdir gone"}),
            &mut ui,
        );
        assert!(ok, "{}", out.text);
        let (out, ok) = session.runner().exec_only(
            "write",
            json!({"path":"direct","content":"created"}),
            &mut ui,
        );
        assert!(ok, "{}", out.text);
        session.end_point(point, "change", true, &mut ui).unwrap();
        let archive = Archive::at(&root).unwrap();
        session.rewind(&archive, &["1", "files"], &mut ui).unwrap();
        let preview = ui.infos.join("\n");
        assert!(
            preview.contains("4 tracked files") && preview.contains("observed"),
            "{preview}"
        );
        assert!(!preview.contains("unrelated"));
        session
            .rewind(
                &archive,
                &["1", "files", "--tools-only", "--confirm"],
                &mut ui,
            )
            .unwrap();
        assert!(!root.join("direct").exists());
        assert_eq!(fs::read_to_string(root.join("before")).unwrap(), "updated");
        assert!(root.join("renamed").exists());
        session
            .rewind(&archive, &["1", "files", "--confirm"], &mut ui)
            .unwrap();
        assert_eq!(fs::read_to_string(root.join("before")).unwrap(), "original");
        assert_eq!(
            fs::read_to_string(root.join("gone/removed")).unwrap(),
            "return"
        );
        assert!(!root.join("renamed").exists());
        assert!(root.join("unrelated").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
