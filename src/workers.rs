//! Standalone CLI agents in disposable Azusa guests. Only a per-run staging
//! directory is mounted at /work. The checkout lives at its real path in
//! the guest root. No fallback to host execution.

mod environment;
mod git;
pub(crate) mod jobs;
mod output;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::config::{self, Backend};
use crate::provider::ToolSpec;
use crate::tools::{Tool, ToolCtx, ToolRegistry};

const GUEST: &str = include_str!("workers/guest.sh");
const MAX_OUTPUT: usize = 32 * 1024;

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

fn home() -> Option<PathBuf> {
    env("HOME").map(PathBuf::from).filter(|p| p.is_absolute())
}

fn nixvm() -> Result<PathBuf> {
    let Some(bin) = env("ATELIER_NIXVM_BIN") else {
        return Ok(PathBuf::from(
            "/pkg/main/app-emulation.nixvm.core/bin/nixvm",
        ));
    };
    // Resolve an explicit override before switching to the staging directory.
    config::cli_path(&bin)
        .with_context(|| format!("ATELIER_NIXVM_BIN is not executable: {bin}"))?
        .canonicalize()
        .context("resolving ATELIER_NIXVM_BIN")
}

pub(crate) fn offered(tool: &dyn Tool) -> bool {
    match tool.name() {
        "task" => false,
        "vm_task" | "vm_test" | "vm_git" | "memory" | "brain" => true,
        _ => !tool.mutates(&Value::Null),
    }
}

/// The Git boundary decides the default even if a VM fails to launch.
pub(crate) fn git_project(root: &Path) -> bool {
    root.ancestors().any(|dir| {
        let git = dir.join(".git");
        // Linked worktrees use a gitfile. A plain empty .git directory
        // (e.g. a mount point in a temporary directory) is not a checkout.
        git.is_file() || git.join("HEAD").is_file()
    })
}

#[derive(Clone, Copy)]
enum ToolKind {
    Task,
    Test,
    Git,
    Issues,
}

struct WorkerTool {
    kind: ToolKind,
    agents: std::sync::Arc<Agents>,
    jobs: std::sync::Arc<jobs::Supervisor>,
    budget: std::sync::Arc<crate::usage::Budget>,
}

pub(crate) fn register(tools: &mut ToolRegistry, backend: &Backend) {
    register_with_limit(tools, backend, None, Default::default());
}

pub(crate) fn register_with_limit(
    tools: &mut ToolRegistry,
    backend: &Backend,
    limit: Option<usize>,
    budget: std::sync::Arc<crate::usage::Budget>,
) {
    if tools.get("vm_task").is_some() {
        return;
    }
    let agents = std::sync::Arc::new(Agents::discover(backend));
    let jobs = std::sync::Arc::new(jobs::Supervisor::new(limit.unwrap_or(4)));
    for kind in [
        ToolKind::Task,
        ToolKind::Test,
        ToolKind::Git,
        ToolKind::Issues,
    ] {
        tools.register(Box::new(WorkerTool {
            kind,
            agents: agents.clone(),
            jobs: jobs.clone(),
            budget: budget.clone(),
        }));
    }
}

/// Capture both the choices advertised to the model and the executable for
/// each. A worker override belongs only to the default agent.
struct Agents {
    preferred: String,
    bins: [(&'static str, Result<PathBuf>); config::CLIS.len()],
}

impl Agents {
    fn discover(backend: &Backend) -> Self {
        let resolve = |name: &str, bin: &str| -> Result<PathBuf> {
            let path = config::cli_path(bin).with_context(|| {
                format!("{name} worker unavailable, cannot find executable {bin}")
            })?;
            if name == "codex" {
                codex_native(path)
            } else {
                Ok(path)
            }
        };
        let mut bins = config::CLIS.map(|name| (name, resolve(name, &config::cli_bin(name))));
        let preferred = env("ATELIER_WORKER").unwrap_or_else(|| {
            let main = match backend {
                Backend::Claude { .. } => "claude",
                _ => "codex",
            };
            if bins.iter().any(|(name, bin)| *name == main && bin.is_ok()) {
                return main.to_owned();
            }
            bins.iter()
                .find(|(_, bin)| bin.is_ok())
                .map_or(main, |(name, _)| *name)
                .to_owned()
        });
        if let Some(bin) = env("ATELIER_WORKER_BIN")
            && let Some((name, path)) = bins.iter_mut().find(|(name, _)| *name == preferred)
        {
            *path = resolve(name, &bin);
        }
        Self { preferred, bins }
    }

    fn available(&self) -> impl Iterator<Item = (&'static str, &Path)> {
        self.bins
            .iter()
            .filter_map(|(name, bin)| Some((*name, bin.as_deref().ok()?)))
    }

    fn binary(&self, agent: &str) -> Result<PathBuf> {
        let (_, bin) = self
            .bins
            .iter()
            .find(|(name, _)| *name == agent)
            .context("worker agent must be codex or claude")?;
        bin.as_ref().cloned().map_err(|e| anyhow::anyhow!("{e:#}"))
    }

    fn parameter(&self) -> Value {
        let names: Vec<_> = self.available().map(|(name, _)| name).collect();
        if names.is_empty() {
            return json!({"type":"string","description":"No worker CLI installed. Tell the user before attempting a task."});
        }
        let description = if names.contains(&self.preferred.as_str()) {
            format!(
                "Choose the worker CLI independently of the main AI. Defaults to {}.",
                self.preferred
            )
        } else {
            "Choose a worker CLI explicitly. The configured default is unavailable.".into()
        };
        json!({"type":"string","enum":names,"description":description})
    }
}

pub(crate) fn describe(backend: &Backend) -> Result<String> {
    let vm = nixvm()?;
    home().context("VM workers require an absolute HOME")?;
    let agents = Agents::discover(backend);
    let available = agents
        .available()
        .map(|(name, path)| format!("{name} at {}", path.display()))
        .collect::<Vec<_>>()
        .join(", ");
    if available.is_empty() {
        bail!(
            "No VM worker CLI available. Install Codex or Claude Code, or set ATELIER_WORKER and ATELIER_WORKER_BIN"
        );
    }
    agents
        .binary(&agents.preferred)
        .with_context(|| format!("Default worker unavailable. Installed workers: {available}"))?;
    Ok(format!(
        "delegate via {} with {available} (default {})",
        vm.display(),
        agents.preferred
    ))
}

impl Tool for WorkerTool {
    fn name(&self) -> &str {
        match self.kind {
            ToolKind::Task => "vm_task",
            ToolKind::Test => "vm_test",
            ToolKind::Git => "vm_git",
            ToolKind::Issues => "issues",
        }
    }

    fn spec(&self) -> ToolSpec {
        let from = json!({"type":"string", "description":"Optional worker id to continue instead of HEAD"});
        let background = json!({"type":"boolean","description":"Return a job id immediately to run independent jobs in parallel. Use vm_git jobs, wait or cancel before ending the session."});
        let (description, properties, required) = match self.kind {
            ToolKind::Task => (
                "Delegate coding to an independent CLI in Azusa. Give it complete instructions. It works on a copy of committed HEAD (or from), tests and commits locally, and returns a worker id for vm_git review. No pull or push.",
                json!({"prompt":{"type":"string"}, "agent":self.agents.parameter(), "from":from, "background":background}),
                "prompt",
            ),
            ToolKind::Test => (
                "Run a shell command or tests in an offline disposable Azusa guest on committed HEAD or a worker result. No agent credentials or host checkout. Changes are discarded.",
                json!({"command":{"type":"string"}, "from":from, "background":background}),
                "command",
            ),
            ToolKind::Git => (
                "Inspect host status or head. Use jobs to list session runs or inspect a job id, wait to poll a job id, cancel to stop it. List committed results with list. Use a worker result id for diff, log, tip, rebase (offline, returns a new id), or approved fast-forward merge.",
                json!({
                    "action":{"type":"string","enum":["status","head","list","diff","log","tip","rebase","merge","jobs","wait","cancel"]},
                    "id":{"type":"string","description":"Job id (job-...) for jobs, wait or cancel. Worker id (32 hex digits) for Git results."},
                    "onto":{"type":"string","description":"For rebase only. Replay id onto this other worker ID instead of host HEAD to review and test their combined result."},
                    "wait_ms":{"type":"integer","minimum":0,"maximum":120000,"description":"Time to wait for completion, default 10000 ms"},
                    "expected_tip":{"type":"string","description":"For merge, require this reviewed worker commit hash."},
                    "expected_head":{"type":"string","description":"For merge, require the full vm_git head output including both the reviewed commit hash and symbolic ref."}
                }),
                "action",
            ),
            ToolKind::Issues => (
                "Read GitHub issues for this repository using gh. Omit number to list open issues.",
                json!({"number":{"type":"integer","minimum":1}}),
                "",
            ),
        };
        let required = if required.is_empty() {
            vec![]
        } else {
            vec![required]
        };
        ToolSpec {
            name: self.name().into(),
            description: if matches!(self.kind, ToolKind::Task) {
                format!(
                    "{description} Uses a disposable copy of the chosen agent's configuration and credentials. Model usage may incur charges."
                )
            } else {
                description.into()
            },
            parameters: json!({
                "type":"object","properties":properties,"required":required,"additionalProperties":false
            }),
        }
    }

    fn requires_approval(&self, args: &Value) -> bool {
        match self.kind {
            ToolKind::Task | ToolKind::Issues => true,
            ToolKind::Git => args["action"] == "merge",
            ToolKind::Test => false,
        }
    }

    fn mutates(&self, args: &Value) -> bool {
        match self.kind {
            ToolKind::Task | ToolKind::Test => true,
            ToolKind::Git => !matches!(
                args["action"].as_str(),
                Some("status" | "head" | "list" | "diff" | "log" | "tip" | "jobs" | "wait")
            ),
            ToolKind::Issues => false,
        }
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        self.run(ctx.project_root, args, &mut || false)
    }

    fn call_interruptible(
        &self,
        ctx: &mut ToolCtx,
        args: Value,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<crate::tools::ToolOutput> {
        self.run(ctx.project_root, args, stop)
            .map(crate::tools::ToolOutput::text)
    }
}

impl WorkerTool {
    fn run(&self, project: &Path, args: Value, stop: &mut dyn FnMut() -> bool) -> Result<String> {
        let project = project.canonicalize()?;
        let text = |key: &str| {
            args[key]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .with_context(|| format!("expected nonempty {key}"))
        };
        let optional = |key: &str| args.get(key).map(|_| text(key)).transpose();
        ensure!(
            matches!(self.kind, ToolKind::Task) || args.get("agent").is_none(),
            "agent requires vm_task"
        );
        let onto = optional("onto")?;
        if let Some(target) = onto {
            ensure!(
                matches!(self.kind, ToolKind::Git) && args["action"] == "rebase",
                "onto requires vm_git rebase"
            );
            ensure!(
                text("id")? != target,
                "rebase requires two different worker ids"
            );
            git::reference(target)?;
        }
        if matches!(self.kind, ToolKind::Git)
            && let action @ ("jobs" | "wait" | "cancel") = text("action")?
        {
            let wait_ms = args
                .get("wait_ms")
                .map(|ms| ms.as_u64().context("expected nonnegative wait_ms"))
                .transpose()?;
            return jobs::inspect(&project, action, optional("id")?, wait_ms, stop);
        }
        let root = git::repo(&project)?;
        let from = optional("from")?;
        let (job, task, from) = match self.kind {
            ToolKind::Task => {
                let agent = optional("agent")?.unwrap_or(&self.agents.preferred);
                self.budget.check_cli(agent, "unknown")?;
                (agent, text("prompt")?.to_owned(), from)
            }
            ToolKind::Test => ("test", text("command")?.to_owned(), from),
            ToolKind::Git if args["action"] == "rebase" => {
                ("rebase", String::new(), Some(text("id")?))
            }
            ToolKind::Git => {
                return git::inspect(
                    &root,
                    text("action")?,
                    args["id"].as_str().unwrap_or(""),
                    optional("expected_tip")?,
                    optional("expected_head")?,
                );
            }
            ToolKind::Issues => {
                let mut cmd = Command::new("gh");
                cmd.current_dir(&root)
                    .env("GH_PROMPT_DISABLED", "1")
                    .arg("issue");
                if let Some(n) = args.get("number") {
                    cmd.arg("view").arg(
                        n.as_u64()
                            .filter(|n| *n > 0)
                            .context("invalid issue number")?
                            .to_string(),
                    );
                } else {
                    cmd.arg("list");
                }
                return run(cmd, Duration::from_secs(60), stop, false);
            }
        };
        if let Some(id) = from {
            git::reference(id)?;
        }
        let background = match args.get("background") {
            Some(value) => value.as_bool().context("expected boolean background")?,
            None => false,
        };
        ensure!(
            !background || job != "rebase",
            "rebase runs in the foreground"
        );
        self.jobs.submit(
            jobs::Request {
                project,
                root,
                kind: job.to_owned(),
                budget: self.budget.clone(),
                binary: matches!(self.kind, ToolKind::Task)
                    .then(|| self.agents.binary(job))
                    .transpose()?,
                task,
                from: from.map(str::to_owned),
                onto: onto.map(str::to_owned),
            },
            background,
            stop,
        )
    }
}

struct LaunchResult {
    report: String,
    worker_id: Option<String>,
}

fn launch(
    request: &jobs::Request,
    stop: &mut dyn FnMut() -> bool,
    progress: &mut dyn FnMut(&str),
) -> Result<LaunchResult> {
    ensure!(!stop(), "worker cancelled");
    let project = &request.project;
    let root = request.root.as_path();
    let job = request.kind.as_str();
    progress("Preparing the Git bundle");
    let bin = nixvm()?;
    let home = home().context("VM workers require an absolute HOME")?;
    ensure!(
        root.parent().is_some()
            && !root.starts_with("/work")
            && !home.starts_with("/work")
            && !home.starts_with(root),
        "project and HOME must be separate from /work and the project cannot contain HOME"
    );
    let stage = Stage::new()?;
    let share = stage.dir.join("share");
    fs::create_dir(&share)?;
    let input = git::Input::create(
        root,
        &share,
        request.from.as_deref(),
        request.onto.as_deref(),
    )?;
    let task = if matches!(job, "claude" | "codex") {
        format!(
            "Work in the local Git copy. Do not fetch, pull, push or add remotes. Commit your changes and report the tests run and any limitations.\n\n{}",
            request.task
        )
    } else {
        request.task.clone()
    };
    fs::write(share.join("task"), task)?;
    let mut cmd = Command::new(bin);
    cmd.current_dir(&share)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .args([
            "run",
            "--azusa",
            "--no-host-pkg",
            "--mem",
            "4G",
            "--workdir",
        ])
        .arg(&share);
    if let Some(cache) = std::env::var_os("NIXVM_CACHE") {
        cmd.env("NIXVM_CACHE", cache);
    }
    match job {
        "test" | "rebase" => {
            cmd.arg("--no-network");
        }
        _ => {
            let binary = request
                .binary
                .as_deref()
                .context("missing worker executable")?;
            stage_agent(job, binary, &home, &share)?;
            let hosts = if job == "codex" {
                ["api.openai.com", "chatgpt.com", "auth.openai.com"]
            } else {
                [
                    "api.anthropic.com",
                    "platform.claude.com",
                    "console.anthropic.com",
                ]
            };
            for host in hosts {
                cmd.args(["--allow-host", host]);
            }
        }
    }
    let _environment = environment::prepare(root, &share, job, &mut cmd)?;
    cmd.args(["--", "sh", "-ec", GUEST, "atelier-worker"])
        .arg(&home)
        .arg(root)
        .arg(project)
        .args([&input.base, &input.start, job]);
    if job == "claude" && request.budget.progress().is_some() {
        cmd.arg("meter");
    }
    ensure!(!stop(), "worker cancelled");
    progress(&format!("Running in Azusa at {}", input.start));
    let accounting = if request.binary.is_some() {
        request.budget.check_cli(job, "unknown")?;
        Some((job.to_owned(), request.budget.clone()))
    } else {
        None
    };
    let report = run_with_progress(
        cmd,
        Duration::from_secs(3600),
        stop,
        job == "test",
        progress,
        accounting,
    )?;
    ensure!(!stop(), "worker cancelled");
    if job == "test" {
        return Ok(LaunchResult {
            report: format!("[exit status: 0]\n{report}"),
            worker_id: None,
        });
    }
    if share
        .join("unchanged")
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
    {
        return Ok(LaunchResult {
            report,
            worker_id: None,
        });
    }
    let base = if job == "rebase" {
        &input.base
    } else {
        &input.start
    };
    progress("Checking the worker Git bundle");
    let result = git::import(root, &share, base, &stage.id)?;
    Ok(LaunchResult {
        report: format!("{report}\n{result}"),
        worker_id: Some(stage.id.clone()),
    })
}

/// Resolve npm's JavaScript launcher to the bundled Linux executable so
/// neither the host Node installation nor the npm tree needs to be mounted.
fn codex_native(path: PathBuf) -> Result<PathBuf> {
    let path = path.canonicalize()?;
    if path.extension().is_none_or(|e| e != "js") {
        return Ok(path);
    }
    let package = path
        .parent()
        .and_then(Path::parent)
        .context("invalid Codex npm path")?;
    let arch = std::env::consts::ARCH;
    let npm = if arch == "x86_64" { "x64" } else { "arm64" };
    for modules in [package.join("node_modules"), package.join("../..")] {
        let vendor = modules.join(format!(
            "@openai/codex-linux-{npm}/vendor/{arch}-unknown-linux-musl"
        ));
        for name in ["bin/codex", "codex/codex"] {
            let p = vendor.join(name);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    bail!("no Linux Codex binary in npm package, set ATELIER_WORKER_BIN")
}

fn stage_agent(job: &str, bin: &Path, home: &Path, share: &Path) -> Result<()> {
    let (source, files) = if job == "codex" {
        (
            env("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex")),
            ["auth.json", "config.toml"],
        )
    } else {
        (
            env("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude")),
            [".credentials.json", "settings.json"],
        )
    };
    fs::copy(bin, share.join(job)).with_context(|| format!("copying {}", bin.display()))?;
    if job == "codex" {
        // Recent Codex CLIs spawn this sibling to execute tool calls. Older
        // distributions implement the tools in the main binary.
        let helper = bin.with_file_name("codex-code-mode-host");
        if helper.is_file() {
            fs::copy(&helper, share.join("codex-code-mode-host"))
                .with_context(|| format!("copying {}", helper.display()))?;
        }
    }
    let config = share.join("config");
    fs::create_dir(&config)?;
    for name in files {
        let file = source.join(name);
        if file.try_exists()? {
            ensure!(
                file.is_file(),
                "invalid configuration file {}",
                file.display()
            );
            fs::copy(file, config.join(name))?;
        }
    }
    Ok(())
}

/// Where a job's Git bundle, its task and the agent's program and
/// credentials are staged for the guest: a directory of the job's own in
/// the user's state directory (it can be large, and is nobody else's to
/// read), removed with this — or, for a job whose atelier was killed, when
/// the next session starts (`scratch`).
struct Stage {
    dir: PathBuf,
    id: String,
    _scratch: crate::scratch::Scratch,
}

impl Stage {
    fn new() -> Result<Self> {
        // Parallel jobs in the same process can start on the same clock tick.
        use purecrypto::rng::{OsRng, RngCore};
        let mut bytes = [0; 16];
        OsRng.fill_bytes(&mut bytes);
        let id = crate::update::hex(&bytes);
        let scratch = crate::scratch::Scratch::state("worker")
            .context("making a directory to stage the worker in")?;
        Ok(Self {
            dir: scratch.path().to_path_buf(),
            id,
            _scratch: scratch,
        })
    }
}

/// Drain both pipes even for a very chatty test or agent, keeping only their tails.
fn tail(mut pipe: impl Read, stream: Option<std::sync::mpsc::SyncSender<String>>) -> String {
    let mut buf = [0; 8192];
    let mut out = Vec::new();
    while let Ok(n) = pipe.read(&mut buf) {
        if n == 0 {
            break;
        }
        if let Some(stream) = &stream {
            let _ = stream.try_send(String::from_utf8_lossy(&buf[..n]).into_owned());
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > MAX_OUTPUT {
            out.drain(..out.len() - MAX_OUTPUT);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn run(
    cmd: Command,
    timeout: Duration,
    stop: &mut dyn FnMut() -> bool,
    include_stderr: bool,
) -> Result<String> {
    run_with_progress(cmd, timeout, stop, include_stderr, &mut |_| {}, None)
}

fn run_with_progress(
    mut cmd: Command,
    timeout: Duration,
    stop: &mut dyn FnMut() -> bool,
    include_stderr: bool,
    progress: &mut dyn FnMut(&str),
    accounting: Option<(String, std::sync::Arc<crate::usage::Budget>)>,
) -> Result<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", cmd.get_program().to_string_lossy()))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    // Bounded and lossy so a slow observer never blocks guest output.
    let (tx, rx) = std::sync::mpsc::sync_channel(8);
    // The model can finish just as its final report reaches the limit.
    // Let Git package that worker's result, while stopping other AI jobs.
    let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reported = finished.clone();
    let reader_accounting = accounting.clone();
    let stdout = std::thread::spawn(move || match reader_accounting {
        Some((agent, budget)) => output::worker(stdout, tx, &agent, &budget, &reported),
        None => Ok(tail(stdout, Some(tx))),
    });
    let stderr = std::thread::spawn(move || tail(stderr, None));
    let start = Instant::now();
    let status = loop {
        for chunk in rx.try_iter().take(8) {
            progress(&chunk);
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if let Some((agent, budget)) = &accounting
            && let Err(err) = budget.check_running_cli(agent, "unknown")
            && !finished.load(std::sync::atomic::Ordering::Acquire)
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err.into());
        }
        if stop() || start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("worker interrupted or timed out");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let report = stdout
        .join()
        .map_err(|_| anyhow::anyhow!("worker output reader failed"))??;
    let diagnostic = stderr.join().unwrap_or_default();
    ensure!(status.success(), "{status}\n{diagnostic}\n{report}");
    Ok(if include_stderr && !diagnostic.is_empty() {
        format!("{report}\n[stderr]\n{diagnostic}")
    } else if report.is_empty() {
        diagnostic
    } else {
        report
    })
}

#[cfg(all(test, unixlike))]
mod tests {
    use super::*;

    #[test]
    fn another_job_exhausting_the_budget_stops_a_running_worker() {
        let budget = std::sync::Arc::new(crate::usage::Budget::default());
        budget.configure(Some(1.0), &[]);
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo ready; exec sleep 30"]);
        let err = run_with_progress(
            cmd,
            Duration::from_secs(5),
            &mut || false,
            false,
            &mut |message| {
                assert_eq!(message.trim(), "ready");
                // The balance changes while the worker has no more output.
                budget.configure(Some(0.0), &[]);
            },
            Some(("codex".into(), budget.clone())),
        )
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref(),
            Some(crate::usage::BudgetError::During(_))
        ));
    }
}
