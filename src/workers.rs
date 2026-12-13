//! Standalone CLI agents in disposable Azusa guests. Only a per-run staging
//! directory is mounted at /work. The checkout lives at its real path in
//! the guest root. No fallback to host execution.

mod environment;
mod git;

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
        "vm_task" | "vm_test" | "vm_git" | "memory" => true,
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
    agent: String,
}

pub(crate) fn register(tools: &mut ToolRegistry, backend: &Backend) {
    if tools.get("vm_task").is_some() {
        return;
    }
    let agent = selected_agent(backend);
    for kind in [
        ToolKind::Task,
        ToolKind::Test,
        ToolKind::Git,
        ToolKind::Issues,
    ] {
        tools.register(Box::new(WorkerTool {
            kind,
            agent: agent.clone(),
        }));
    }
}

fn selected_agent(backend: &Backend) -> String {
    env("ATELIER_WORKER").unwrap_or_else(|| {
        match backend {
            Backend::Claude { .. } => "claude",
            Backend::Codex { .. } => "codex",
            Backend::OpenAi => {
                let bin = env("ATELIER_CODEX_BIN").unwrap_or_else(config::default_codex_bin);
                if config::cli_path(&bin).is_some() {
                    "codex"
                } else {
                    "claude"
                }
            }
        }
        .to_owned()
    })
}

pub(crate) fn describe(backend: &Backend) -> Result<String> {
    let vm = nixvm()?;
    let agent = selected_agent(backend);
    let bin = agent_binary(
        &agent,
        &home().context("VM workers require an absolute HOME")?,
    )?;
    Ok(format!(
        "delegate via {} with {agent} at {}",
        vm.display(),
        bin.display()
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
        let (description, properties, required) = match self.kind {
            ToolKind::Task => (
                "Delegate coding to an independent CLI in Azusa. Give it complete instructions. It works on a copy of committed HEAD (or from), tests and commits locally, and returns a worker id for vm_git review. No pull or push.",
                json!({"prompt":{"type":"string"}, "from":from}),
                "prompt",
            ),
            ToolKind::Test => (
                "Run a shell command or tests in an offline disposable Azusa guest on committed HEAD or a worker result. No agent credentials or host checkout. Changes are discarded.",
                json!({"command":{"type":"string"}, "from":from}),
                "command",
            ),
            ToolKind::Git => (
                "Inspect host status or list workers. Supply id to review diff or log, rebase in an offline guest (new id), or merge by fast-forward into a clean host checkout after approval.",
                json!({"action":{"type":"string","enum":["status","list","diff","log","rebase","merge"]},"id":{"type":"string"}}),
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
                    "{description} Uses a disposable copy of the {} configuration and credentials. Model usage may incur charges.",
                    self.agent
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
                Some("status" | "list" | "diff" | "log")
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
        let root = git::repo(&project)?;
        let text = |key: &str| {
            args[key]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .with_context(|| format!("expected nonempty {key}"))
        };
        let from = args.get("from").map(|_| text("from")).transpose()?;
        let (job, task, from) = match self.kind {
            ToolKind::Task => {
                let agent = self.agent.as_str();
                ensure!(
                    matches!(agent, "codex" | "claude"),
                    "ATELIER_WORKER must be codex or claude"
                );
                (
                    agent,
                    format!(
                        "Work in the local Git copy. Do not fetch, pull, push or add remotes. Commit your changes and report the tests run and any limitations.\n\n{}",
                        text("prompt")?
                    ),
                    from,
                )
            }
            ToolKind::Test => ("test", text("command")?.to_owned(), from),
            ToolKind::Git if args["action"] == "rebase" => {
                ("rebase", String::new(), Some(text("id")?))
            }
            ToolKind::Git => {
                return git::inspect(&root, text("action")?, args["id"].as_str().unwrap_or(""));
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
        let bin = nixvm()?;
        let home = home().context("VM workers require an absolute HOME")?;
        ensure!(
            root.parent().is_some()
                && !root.starts_with("/work")
                && !home.starts_with("/work")
                && !home.starts_with(&root),
            "project and HOME must be separate from /work and the project cannot contain HOME"
        );
        let stage = Stage::new()?;
        let share = stage.dir.join("share");
        fs::create_dir(&share)?;
        let input = git::Input::create(&root, &share, from)?;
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
                stage_agent(job, &home, &share)?;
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
        let _environment = environment::prepare(&root, &share, job, &mut cmd)?;
        cmd.args(["--", "sh", "-ec", GUEST, "atelier-worker"])
            .arg(&home)
            .arg(&root)
            .arg(&project)
            .args([&input.head, &input.start, job]);
        let report = run(cmd, Duration::from_secs(3600), stop, job == "test")?;
        if job == "test" {
            return Ok(format!("[exit status: 0]\n{report}"));
        }
        if share
            .join("unchanged")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
        {
            return Ok(report);
        }
        let base = if job == "rebase" {
            &input.head
        } else {
            &input.start
        };
        let result = git::import(&root, &share, base, &stage.id)?;
        Ok(format!("{report}\n{result}"))
    }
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

fn agent_binary(job: &str, home: &Path) -> Result<PathBuf> {
    match job {
        "codex" => {
            let bin = env("ATELIER_WORKER_BIN")
                .or_else(|| env("ATELIER_CODEX_BIN"))
                .unwrap_or_else(config::default_codex_bin);
            codex_native(config::cli_path(&bin).context("Codex not found, set ATELIER_WORKER_BIN")?)
        }
        "claude" => {
            let bin = env("ATELIER_WORKER_BIN")
                .or_else(|| env("ATELIER_CLAUDE_BIN"))
                .unwrap_or_else(|| "claude".into());
            config::cli_path(&bin)
                .or_else(|| {
                    if bin != "claude" {
                        return None;
                    }
                    config::cli_path(home.join(".local/bin/claude").to_str()?)
                })
                .context("Claude not found, set ATELIER_WORKER_BIN")
        }
        _ => bail!("ATELIER_WORKER must be codex or claude"),
    }
}

fn stage_agent(job: &str, home: &Path, share: &Path) -> Result<()> {
    let bin = agent_binary(job, home)?;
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
    fs::copy(&bin, share.join(job)).with_context(|| format!("copying {}", bin.display()))?;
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

struct Stage {
    dir: PathBuf,
    id: String,
}

impl Stage {
    fn new() -> Result<Self> {
        // Parallel jobs in the same process can start on the same clock tick.
        use purecrypto::rng::{OsRng, RngCore};
        let mut bytes = [0; 16];
        OsRng.fill_bytes(&mut bytes);
        let id = crate::update::hex(&bytes);
        let dir = std::env::temp_dir().join(format!("atelier-worker-{id}"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unixlike)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        Ok(Self { dir, id })
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Drain both pipes even for a very chatty test or agent, keeping only their tails.
fn tail(mut pipe: impl Read) -> String {
    let mut buf = [0; 8192];
    let mut out = Vec::new();
    while let Ok(n) = pipe.read(&mut buf) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > MAX_OUTPUT {
            out.drain(..out.len() - MAX_OUTPUT);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn run(
    mut cmd: Command,
    timeout: Duration,
    stop: &mut dyn FnMut() -> bool,
    include_stderr: bool,
) -> Result<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", cmd.get_program().to_string_lossy()))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stdout = std::thread::spawn(move || tail(stdout));
    let stderr = std::thread::spawn(move || tail(stderr));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if stop() || start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("worker interrupted or timed out");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let report = stdout.join().unwrap_or_default();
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
