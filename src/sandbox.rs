//! Running shell commands inside [nixvm](https://github.com/KarpelesLab/nixvm)
//! (roadmap M17): a real Linux userland whose system calls are served by
//! nixvm's kernel, in this process, instead of the host's. Experimental and
//! opt-in — the `sandbox` cargo feature, then `[sandbox] enabled = true` or
//! `ATELIER_SANDBOX=1`. `docs/sandbox.md` has the user's side of this, what
//! was measured, and what is missing.
//!
//! # What the guest is given
//!
//! - `/`: a root filesystem — a directory the user provides (an extracted
//!   Alpine minirootfs, say), else the Alpine image atelier fetches once
//!   ([`Setup::image`]) with the packages the user installed over it —
//!   normally read-only, under a writable layer in memory that is thrown
//!   away when the command ends. An approved package install on a fetched
//!   image keeps changes in a separate layer for this project.
//! - The project directory, read-write, **at the same absolute path** as on
//!   the host, so the paths a command prints are the paths every other tool
//!   uses. The command starts there.
//! - `/tmp`, `/dev`, `/proc`, `/sys` of its own. A small fixed environment,
//!   none of the host's.
//! - No network, unless `[sandbox] network` lists hosts: then TCP to those,
//!   by name, and nothing else ([`net`]).
//! - Where the project is a linked git worktree or a submodule, the git
//!   directory its `.git` file leads to — once that directory has been
//!   checked to name the project back ([`gitdirs`]).
//! - Read-only, at their own paths: what atelier keeps for the project
//!   outside it and names to the agent by path ([`kept_mounts`]) — the
//!   output of tools that was too long for the conversation, and the
//!   worktrees of the project's isolated subagents.
//!
//! and nothing else of the host. Inside the project, what decides which
//! programs run on the *host* later stays read-only ([`protected_paths`]):
//! git's hooks and configuration, and `atelier.toml`.
//!
//! # One VM per command, in a process of its own
//!
//! [`run`] does not call nixvm in this process: it starts atelier again as
//! `atelier sandbox-exec …` ([`helper_main`]), which builds the guest, runs
//! the command with its output on its own stdout and stderr, and leaves the
//! outcome in a status file. That costs a few milliseconds and buys two
//! things. A command that outlives its timeout can always be killed,
//! whatever state the guest kernel is in. And a crash in the emulator ends
//! that process, not the session. For an attended command, the helper's
//! own stdio is a private pseudo-terminal. Only then do we let nixvm
//! forward the guest's terminal ioctls to the helper's terminal.
//!
//! Nothing outlives the command but what it wrote in the project: the next
//! one starts in a fresh guest, so a file left in `/tmp` or a package
//! installed with `apk` is gone unless the user approves a project layer
//! for this command or uses `atelier sandbox run --rw-root`. A background job runs in a
//! guest of its own, for as long as it lives: a server started in one
//! cannot be reached from another command's. The project's hooks and
//! diagnostics checkers run in a guest too ([`project`]).
//!
//! # When the sandbox is in the way
//!
//! The guest has its own userland: the host's compilers and package managers
//! are not in it, and neither is the network beyond the hosts the user
//! listed. [`diagnose`] recognises the
//! usual shapes of a command failing *because of* that, and the `bash` tool
//! then says so and how to ask for a run on the host (`"sandbox": false`,
//! which the user approves).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::settings::{SandboxSettings, Settings};
use crate::tools::{bash::Captured, terminal};

pub mod gitdirs;
#[cfg(sandbox)]
pub mod image;
pub mod net;
pub mod project;

/// The hidden subcommand [`run`] starts atelier with.
pub const HELPER: &str = "sandbox-exec";
/// `atelier sandbox-exec --probe` succeeds if this build can run a guest.
const PROBE: &str = "--probe";
/// `atelier sandbox-exec --fetch <store>` fetches the root image into
/// `<store>`, unless it is there.
const FETCH: &str = "--fetch";

/// Guest RAM ceiling when `[sandbox] memory_mb` doesn't say.
const DEFAULT_MEMORY_MB: u64 = 4096;
/// How long past its timeout the helper gets to stop the guest by itself
/// before it is killed.
const GRACE: Duration = Duration::from_secs(3);
/// The helper's exit status when the guest hit its time limit, and when the
/// sandbox itself failed. Only a convention for someone running it by hand:
/// [`run`] reads the status file.
const EXIT_TIMEOUT: u8 = 124;
const EXIT_FAILED: u8 = 125;

/// Whether `bash` commands go through the sandbox.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Not asked for: commands run on the host, as ever.
    Off,
    /// Asked for, but it can't run here; why. Commands are refused rather
    /// than quietly run on the host.
    Unavailable(String),
    Ready(Setup),
}

/// What a sandboxed run needs to know.
#[derive(Debug, Clone, PartialEq)]
pub struct Setup {
    /// The guest's root filesystem: a directory holding a Linux userland —
    /// or, with `image`, the directory atelier keeps its fetched image in.
    pub rootfs: PathBuf,
    /// The root is the Alpine image atelier fetches from its registry the
    /// first time a guest needs it, and keeps in `rootfs` with the packages
    /// installed over it ([`image_root`]) — because the sandbox is on and
    /// the user named no root of their own.
    pub image: bool,
    /// Guest RAM ceiling, in MiB.
    pub memory_mb: u64,
    /// Use nixvm's software CPU even where hardware virtualization is there.
    pub interp: bool,
    /// The hosts the guest may reach, as [`net::Allowlist`] understands
    /// them. Empty: no network.
    pub network: Vec<String>,
    /// The executable to start as the helper; `None` is this one.
    pub helper: Option<PathBuf>,
    /// Things about the configuration the user should hear once
    /// (`atelier sandbox status`).
    pub notes: Vec<String>,
}

/// The sandbox's state for the project at `project_root`, from
/// `ATELIER_SANDBOX`, the project's `atelier.toml` and the user-global one.
pub fn state(project_root: &Path) -> State {
    #[cfg(test)]
    {
        let _ = project_root;
        testing::current()
    }
    #[cfg(not(test))]
    {
        resolve(
            &|key| std::env::var(key).ok(),
            &project_settings(project_root, crate::trust::Store::from_env()),
            &user_settings(),
            default_rootfs(),
        )
    }
}

/// `[sandbox]` of the project's `atelier.toml`, as it may be acted on: its
/// `enabled` and its `network` count only in a project the user has trusted
/// (see [`crate::trust`]). Switching the sandbox on stops `bash` from asking;
/// switching it off undoes a sandbox the user turned on for themselves; a
/// host on the list is somewhere commands nobody is asked about can send
/// what they read — none of it is for a file that came with the repository
/// to decide.
///
/// The file is judged as it is on disk now, not as the session loaded it:
/// an edit made since (the agent's file tools can write `atelier.toml`)
/// changes the hash, and is not in effect until it has been accepted.
fn project_settings(project_root: &Path, store: crate::trust::Store) -> SandboxSettings {
    let settings = Settings::load(project_root).unwrap_or_default();
    let trust = crate::trust::Trust::load(project_root, &settings, store);
    trust.effective(&settings).sandbox
}

/// `[sandbox]` of the user-global `atelier.toml`.
fn user_settings() -> SandboxSettings {
    Settings::user_dir()
        .and_then(|dir| Settings::load(&dir).ok())
        .map(|s| s.sandbox)
        .unwrap_or_default()
}

/// Where the root filesystem is looked for when nothing names one:
/// `$XDG_DATA_HOME/atelier/sandbox/rootfs`, else under `~/.local/share`.
pub fn default_rootfs() -> Option<PathBuf> {
    let abs = |key: &str| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = abs("XDG_DATA_HOME").or_else(|| abs("HOME").map(|h| h.join(".local/share")))?;
    Some(base.join("atelier").join("sandbox").join("rootfs"))
}

fn truthy(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// [`state`], with everything it reads passed in.
///
/// `ATELIER_SANDBOX` decides whether it is on, else the project's file, else
/// the user's. The root filesystem is `ATELIER_SANDBOX_ROOT`, else the
/// user's `[sandbox] root`, else `default_root` — never the project's file:
/// the root is what the guest can read, and a repository's `atelier.toml`
/// naming `/` would hand it the host's files. The hosts the guest may reach
/// are the user's and the project's together ([`network`]); `project` is
/// what [`project_settings`] returned, so an untrusted project adds none.
fn resolve(
    env: &dyn Fn(&str) -> Option<String>,
    project: &SandboxSettings,
    user: &SandboxSettings,
    default_root: Option<PathBuf>,
) -> State {
    let env = |key: &str| env(key).filter(|v| !v.trim().is_empty());
    let enabled = env("ATELIER_SANDBOX")
        .and_then(|v| truthy(&v))
        .or(project.enabled)
        .or(user.enabled)
        .unwrap_or(false);
    if !enabled {
        return State::Off;
    }
    if let Some(why) = unsupported_build() {
        return State::Unavailable(why.to_string());
    }
    let (rootfs, image) = match rootfs(&env, user, default_root) {
        Ok(found) => found,
        Err(why) => return State::Unavailable(why),
    };
    let (network, mut notes) = network(project, user);
    if project.root.is_some() {
        notes.push(
            "`[sandbox] root` in the project's atelier.toml is ignored: set it in the \
             user-global file or ATELIER_SANDBOX_ROOT"
                .to_string(),
        );
    }
    State::Ready(Setup {
        rootfs,
        image,
        memory_mb: project
            .memory_mb
            .or(user.memory_mb)
            .unwrap_or(DEFAULT_MEMORY_MB)
            .clamp(64, 1 << 20),
        interp: env("ATELIER_SANDBOX_INTERP")
            .and_then(|v| truthy(&v))
            .unwrap_or(false),
        network,
        helper: None,
        notes,
    })
}

/// The hosts the guest may reach: the user's `[sandbox] network` and the
/// project's, as one list — and a note for each entry that could not be
/// understood, which allows nothing.
fn network(project: &SandboxSettings, user: &SandboxSettings) -> (Vec<String>, Vec<String>) {
    let entries: Vec<&String> = user.network.iter().chain(&project.network).collect();
    let (list, rejected) = net::Allowlist::parse(&entries);
    let notes = rejected
        .into_iter()
        .map(|why| format!("`[sandbox] network` entry ignored: {why}"))
        .collect();
    (list.entries(), notes)
}

/// The root filesystem to use — a directory, or (`true`) the store of the
/// image atelier fetches — or why there is none.
///
/// A root the user named is used or reported missing, never replaced by a
/// download. With none named: a userland unpacked at `default_root`, else
/// the image, kept beside it.
fn rootfs(
    env: &dyn Fn(&str) -> Option<String>,
    user: &SandboxSettings,
    default_root: Option<PathBuf>,
) -> Result<(PathBuf, bool), String> {
    let home = |path: &str| match path.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| PathBuf::from(path)),
        None => PathBuf::from(path),
    };
    // Not `exists()`: in an Alpine root `/bin/sh` is a link to `/bin/busybox`,
    // which would be looked up on the host.
    let userland =
        |dir: &Path| dir.is_dir() && std::fs::symlink_metadata(dir.join("bin/sh")).is_ok();
    let named = env("ATELIER_SANDBOX_ROOT")
        .or_else(|| user.root.clone())
        .map(|p| home(&p));
    match (named, default_root) {
        (Some(dir), _) if userland(&dir) => Ok((dir, false)),
        (Some(dir), _) => Err(format!(
            "no root filesystem at {} (a directory holding a Linux userland, with \
             bin/sh; docs/sandbox.md says how to make one)",
            dir.display()
        )),
        (None, Some(dir)) if userland(&dir) => Ok((dir, false)),
        (None, Some(dir)) => Ok((dir.with_file_name(IMAGE_STORE), true)),
        (None, None) => {
            Err("no root filesystem: set ATELIER_SANDBOX_ROOT (see docs/sandbox.md)".to_string())
        }
    }
}

/// The directory the fetched image is kept in, beside the default root
/// (`$XDG_DATA_HOME/atelier/sandbox/image`): the registry's blobs and the
/// flattened root as nixvm caches them, [`IMAGE_CURRENT`], and `layers/`.
const IMAGE_STORE: &str = "image";
/// In the store: which image was fetched (its reference, then the root's
/// file under the store), written once the fetch succeeded.
const IMAGE_CURRENT: &str = "current";

/// The fetched image in `store`, if there is one: the reference it was
/// fetched by, its root (a squashfs file), and the directory of the
/// packages installed over it — one per image, since a layer holds what
/// differs from the image under it.
pub fn image_root(store: &Path) -> Option<(String, PathBuf, PathBuf)> {
    let current = std::fs::read_to_string(store.join(IMAGE_CURRENT)).ok()?;
    let mut lines = current.lines();
    let (reference, file) = (lines.next()?, lines.next()?);
    // A name nixvm made, under the store: nothing else is followed.
    if file.contains("..") || file.starts_with('/') {
        return None;
    }
    let root = store.join(file);
    let layer = store.join("layers").join(root.file_stem()?);
    root.is_file().then(|| (reference.to_string(), root, layer))
}

/// Whether the root filesystem has something that is not a directory at
/// `path` (relative, `usr/bin/cargo`). Looked up from outside, without
/// following links: in an image they point into the image
/// (`/bin/busybox`), not into the host. `false` for an image that has not
/// been fetched yet.
pub fn in_root(setup: &Setup, path: &str) -> bool {
    in_project_root(setup, None, path)
}

fn in_project_root(setup: &Setup, project: Option<&Path>, path: &str) -> bool {
    if !setup.image {
        return std::fs::symlink_metadata(setup.rootfs.join(path)).is_ok_and(|meta| !meta.is_dir());
    }
    #[cfg(sandbox)]
    {
        image::has_in_project(&setup.rootfs, project, path)
    }
    #[cfg(not(sandbox))]
    {
        let _ = project;
        false
    }
}

/// Why this build has no sandbox, if it hasn't.
fn unsupported_build() -> Option<&'static str> {
    if cfg!(sandbox) {
        None
    } else if cfg!(feature = "sandbox") {
        Some("this build of atelier is for a system the sandbox does not run on")
    } else {
        Some("this atelier was built without the `sandbox` feature")
    }
}

/// How a sandboxed command ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The command ran and exited with this status (128 + the signal for one
    /// that was killed, as a shell reports it).
    Exited(i32),
    /// It was still running at the timeout, and was killed.
    TimedOut,
    /// The sandbox could not run it at all; why.
    Failed(String),
}

/// What nixvm noted about a run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// The CPU backend the guest ran on (`kvm`, `interp-x86_64`, …).
    pub backend: Option<String>,
    /// System calls (and `ioctl`-style subcommands) the guest made that
    /// nixvm does not implement, with how often.
    pub unsupported: Vec<String>,
    /// The guest had the network of an allowlist (`[sandbox] network`),
    /// rather than none.
    pub filtered: bool,
    /// What that allowlist refused: names asked about, addresses connected
    /// to ([`net::Policy::refused`]).
    pub refused: Vec<String>,
}

/// A sandboxed command's result.
#[derive(Debug, Clone)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub outcome: Outcome,
    pub report: Report,
}

/// Run `sh -c command` in a fresh guest with the project at `project_root`
/// mounted read-write at that same path, as the working directory, for at
/// most `timeout`. See the module documentation for what the guest sees.
///
/// `Err` is for not being able to start the helper process at all; a sandbox
/// that started and failed is [`Outcome::Failed`].
pub fn run(command: &str, project_root: &Path, setup: &Setup, timeout: Duration) -> Result<Output> {
    run_with(command, &[], None, project_root, setup, timeout)
}

/// [`run`], with `env` added to the guest's environment and `input` as the
/// command's standard input (`None`: an empty one).
pub fn run_with(
    command: &str,
    env: &[(&str, String)],
    input: Option<&[u8]>,
    project_root: &Path,
    setup: &Setup,
    timeout: Duration,
) -> Result<Output> {
    run_piped(command, env, input, project_root, setup.into(), timeout)
}

/// Package persistence belongs to a specific invocation. The sandbox's
/// general settings never grant this privilege.
#[derive(Clone, Copy)]
pub(crate) struct Run<'a> {
    pub setup: &'a Setup,
    pub persist_packages: bool,
}

impl<'a> From<&'a Setup> for Run<'a> {
    fn from(setup: &'a Setup) -> Self {
        Self {
            setup,
            persist_packages: false,
        }
    }
}

pub(crate) fn run_piped(
    command: &str,
    env: &[(&str, String)],
    input: Option<&[u8]>,
    project_root: &Path,
    run: Run<'_>,
    timeout: Duration,
) -> Result<Output> {
    let mode = if input.is_some() {
        Input::Pipe
    } else {
        Input::Closed
    };
    run_captured(command, env, mode, project_root, run, timeout, |mut cmd| {
        let mut child = cmd.spawn().context("starting the sandbox process")?;
        if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
            // A command that does not read its input must not hold this
            // thread up. The pipe closes when the command ends.
            let input = input.to_vec();
            std::thread::spawn(move || {
                let _ = std::io::Write::write_all(&mut stdin, &input);
            });
        }
        // Only kill the helper if the guest's own time limit didn't work.
        crate::tools::bash::capture(child, timeout + GRACE)
    })
}

/// Run the guest on a private terminal. Only the terminal's cleaned
/// transcript is kept. The user's interaction is absent if image setup
/// failed before we could start a command.
pub(crate) fn run_attended(
    command: &str,
    project_root: &Path,
    run: Run<'_>,
    timeout: Duration,
    term: terminal::Terminal,
    interactive: bool,
    console: &mut dyn terminal::Console,
) -> Result<(Output, Option<terminal::Interaction>)> {
    let mut interaction = None;
    let mut env = vec![("PAGER", "cat".into()), ("GIT_PAGER", "cat".into())];
    if interactive {
        env.push(("TERM", "xterm-256color".into()));
    } else {
        env.push(("NO_COLOR", "1".into()));
    }
    let output = run_captured(
        command,
        &env,
        Input::Terminal,
        project_root,
        run,
        timeout,
        |cmd| {
            let done = term.run_command(cmd, command, timeout, interactive, console)?;
            let timed_out = done.interaction.end == terminal::End::TimedOut;
            interaction = Some(done.interaction);
            Ok(Captured {
                status: done.status,
                timed_out,
                stdout: done.output.into_bytes(),
                stderr: Vec::new(),
            })
        },
    )?;
    Ok((output, interaction))
}

fn run_captured(
    command: &str,
    env: &[(&str, String)],
    input: Input,
    project_root: &Path,
    run: Run<'_>,
    timeout: Duration,
    capture: impl FnOnce(Command) -> Result<Captured>,
) -> Result<Output> {
    // The image, the first time: fetched before the command and outside
    // its time limit, and said in its result.
    let fetched = match fetch_image(run.setup) {
        Ok(said) => said,
        Err(why) => {
            return Ok(Output {
                stdout: Vec::new(),
                stderr: Vec::new(),
                outcome: Outcome::Failed(why),
                report: Report::default(),
            });
        }
    };
    let status_path = status_path();
    let helper = helper_command(
        command,
        project_root,
        run,
        timeout,
        &status_path,
        env,
        input,
    )?;
    let captured = capture(helper);
    let status = std::fs::read_to_string(&status_path).ok();
    let _ = std::fs::remove_file(&status_path);
    let captured = captured?;
    let (outcome, report) = match status.as_deref().and_then(parse_status) {
        Some(parsed) => parsed,
        None if captured.timed_out => (Outcome::TimedOut, Report::default()),
        // The PTY sends Ctrl-C to the whole foreground process group.
        // The helper dies with the guest, before it can write a report.
        #[cfg(unixlike)]
        None if input == Input::Terminal
            && captured
                .status
                .as_ref()
                .and_then(std::os::unix::process::ExitStatusExt::signal)
                == Some(2) =>
        {
            (Outcome::Exited(130), Report::default())
        }
        None => {
            let how = captured
                .status
                .map_or_else(|| "killed".to_string(), |s| s.to_string());
            let said = String::from_utf8_lossy(&captured.stderr);
            let said = said.trim();
            let tail = said
                .char_indices()
                .rev()
                .nth(599)
                .map_or(said, |(at, _)| &said[at..]);
            (
                Outcome::Failed(format!(
                    "the sandbox process ended without a result ({how}){}{tail}",
                    if tail.is_empty() { "" } else { ": " }
                )),
                Report::default(),
            )
        }
    };
    let mut stderr = fetched;
    stderr.extend(captured.stderr);
    Ok(Output {
        stdout: captured.stdout,
        stderr,
        outcome,
        report,
    })
}

/// How long fetching the image may take.
const FETCH_LIMIT: Duration = Duration::from_secs(600);

/// Fetch the root image if `setup` uses one and it is not there yet, in a
/// helper process of its own. What that process said — where the image
/// comes from and where it went — or why it failed.
fn fetch_image(setup: &Setup) -> Result<Vec<u8>, String> {
    // One fetch at a time from this process: the second finds it done.
    static FETCHING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = FETCHING.lock().unwrap_or_else(|e| e.into_inner());
    if !setup.image || image_root(&setup.rootfs).is_some() {
        return Ok(Vec::new());
    }
    let helper = match &setup.helper {
        Some(path) => path.clone(),
        None => crate::app::helper_exe().map_err(|e| format!("{e:#}"))?,
    };
    let child = Command::new(helper)
        .arg(HELPER)
        .arg(FETCH)
        .arg(&setup.rootfs)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("starting the sandbox process: {e}"))?;
    let captured = crate::tools::bash::capture(child, FETCH_LIMIT).map_err(|e| format!("{e:#}"))?;
    if captured.status.is_some_and(|s| s.success()) {
        return Ok(captured.stderr);
    }
    let said = String::from_utf8_lossy(&captured.stderr);
    Err(match said.trim() {
        "" => format!(
            "fetching its root image did not finish in {} minutes",
            FETCH_LIMIT.as_secs() / 60
        ),
        said => said.replace("atelier: sandbox: ", "").replace('\n', " "),
    })
}

/// In place of a status file's path: write none.
const NO_STATUS: &str = "-";
/// In place of the project's state directory: there is none.
const NO_STATE: &str = "-";
/// The helper's flag that carries the network allowlist, `+` between entries.
const NET_FLAG: &str = "net=";
/// The helper's flags for a root that is the fetched image, and for a
/// command that is given the helper's standard input.
const IMAGE_FLAG: &str = "image";
const PERSIST_FLAG: &str = "persist-packages";
const STDIN_FLAG: &str = "stdin";
const TERMINAL_FLAG: &str = "tty";
/// What a variable of the helper's environment is called that is one of
/// the guest's: the helper is started with no others, and passes on none.
const GUEST_ENV: &str = "ATELIER_GUEST_ENV_";

/// How long a background job's guest may live.
const BACKGROUND_LIMIT: Duration = Duration::from_secs(7 * 24 * 3600);

/// The process that runs `command` in a guest for a background job: to be
/// spawned and watched by the caller like any other job (stdout and stderr
/// are pipes). The guest ends when that process does.
pub fn background(command: &str, project_root: &Path, setup: &Setup) -> Result<Command> {
    // Nobody reads a job's status file: its output and exit are the job's.
    helper_command(
        command,
        project_root,
        setup.into(),
        BACKGROUND_LIMIT,
        Path::new(NO_STATUS),
        &[],
        Input::Closed,
    )
}

/// A long-running guest with pipes in both directions. The caller owns
/// the pipes and the process, just as for a service running on the host.
pub(crate) fn service(
    command: &str,
    env: &[(&str, String)],
    project_root: &Path,
    setup: &Setup,
) -> Result<Command> {
    fetch_image(setup).map_err(anyhow::Error::msg)?;
    helper_command(
        command,
        project_root,
        setup.into(),
        BACKGROUND_LIMIT,
        Path::new(NO_STATUS),
        env,
        Input::Pipe,
    )
}

/// `sh -c line` with `$1`… and `$ARGUMENTS` set, as one command line for
/// the guest's shell, which is handed no environment and no arguments.
pub fn with_arguments(line: &str, arguments: &str, words: &[String]) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let mut out = format!(
        "ARGUMENTS={} sh -c {} atelier-command",
        quote(arguments),
        quote(line)
    );
    for word in words {
        out.push(' ');
        out.push_str(&quote(word));
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Input {
    Closed,
    Pipe,
    Terminal,
}

fn helper_command(
    command: &str,
    project_root: &Path,
    run: Run<'_>,
    timeout: Duration,
    status_path: &Path,
    env: &[(&str, String)],
    input: Input,
) -> Result<Command> {
    let setup = run.setup;
    let helper = match &setup.helper {
        Some(path) => path.clone(),
        None => crate::app::helper_exe().context("locating the atelier executable")?,
    };
    let mut flags = Vec::new();
    if setup.interp {
        flags.push("interp".to_string());
    }
    if setup.image {
        flags.push(IMAGE_FLAG.to_string());
    }
    if run.persist_packages {
        flags.push(PERSIST_FLAG.to_string());
    }
    match input {
        Input::Closed => (),
        Input::Pipe => flags.push(STDIN_FLAG.to_string()),
        Input::Terminal => flags.push(TERMINAL_FLAG.to_string()),
    }
    // No entry holds a `,` or a `+` ([`net::Allowlist::entries`]).
    if !setup.network.is_empty() {
        flags.push(format!("{NET_FLAG}{}", setup.network.join("+")));
    }
    let mut cmd = Command::new(helper);
    // The helper is given no environment, so it cannot find the project's
    // state directory by itself.
    let state = crate::state::dir(project_root);
    cmd.arg(HELPER)
        .arg(status_path)
        .arg(&setup.rootfs)
        .arg(project_root)
        .arg(state.as_deref().unwrap_or(Path::new(NO_STATE)))
        .arg(timeout.as_millis().to_string())
        .arg(setup.memory_mb.to_string())
        .arg(flags.join(","))
        .arg(command)
        // Nothing of the host's environment reaches the helper, and so
        // none reaches the guest by way of it.
        .env_clear()
        .envs(
            env.iter()
                .map(|(name, value)| (format!("{GUEST_ENV}{name}"), value)),
        )
        .current_dir(project_root)
        .stdin(if input == Input::Pipe {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(cmd)
}

/// A fresh path for a helper's status file. In the temporary directory, not
/// the project: the guest can write there.
fn status_path() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    std::env::temp_dir().join(format!(
        "atelier-sandbox-{}-{}-{nanos}.status",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// The status file's text for an outcome: one `key value` line each for the
/// backend and the unsupported calls, then the outcome.
fn format_status(outcome: &Outcome, report: &Report) -> String {
    let mut out = String::new();
    if let Some(backend) = &report.backend {
        out.push_str(&format!("backend {backend}\n"));
    }
    for call in &report.unsupported {
        out.push_str(&format!("unsupported {call}\n"));
    }
    if report.filtered {
        out.push_str("network filtered\n");
    }
    for refusal in &report.refused {
        out.push_str(&format!("refused {}\n", refusal.replace('\n', " ")));
    }
    out.push_str(&match outcome {
        Outcome::Exited(code) => format!("exit {code}\n"),
        Outcome::TimedOut => "timeout\n".to_string(),
        Outcome::Failed(why) => format!("error {}\n", why.replace('\n', " ")),
    });
    out
}

/// Read a status file back. `None` if it doesn't end in an outcome (the
/// helper died while writing it).
fn parse_status(text: &str) -> Option<(Outcome, Report)> {
    let mut report = Report::default();
    let mut outcome = None;
    for line in text.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "backend" => report.backend = Some(value.to_string()),
            "unsupported" => report.unsupported.push(value.to_string()),
            "network" => report.filtered = value == "filtered",
            "refused" => report.refused.push(value.to_string()),
            "exit" => outcome = Some(Outcome::Exited(value.trim().parse().ok()?)),
            "timeout" => outcome = Some(Outcome::TimedOut),
            "error" => outcome = Some(Outcome::Failed(value.to_string())),
            _ => {}
        }
    }
    Some((outcome?, report))
}

/// The paths inside the project the guest may read but not change, relative
/// to `project_root`: what decides which programs run on the host later.
///
/// - `.git/hooks` and `.git/config` (hooks, `core.hooksPath`,
///   `core.fsmonitor`, aliases, filters: all run by the user's next `git`),
///   with `.git/config.worktree` and `.git/commondir`, which adds to that
///   configuration or names another directory to take it from.
///   Where `.git` is not a directory — a linked worktree's or a submodule's
///   pointer file, or nothing yet — it is protected whole, since rewriting
///   it chooses the repository, hooks and all. The same of each
///   submodule's git directory under `.git/modules`, and what ties each
///   linked worktree to the repository ([`gitdirs`]).
/// - `atelier.toml`: permission rules, hooks and the MCP servers to launch.
pub fn protected_paths(project_root: &Path) -> Vec<String> {
    let mut paths = gitdirs::plan(project_root).protected;
    paths.push(crate::settings::FILE_NAME.to_string());
    paths
}

/// If a sandboxed command's failure looks like the sandbox's doing rather
/// than the command's, what to tell the model. `None` for a success, and for
/// a failure with nothing pointing at the sandbox (a failing test is just a
/// failing test).
pub fn diagnose(output: &Output) -> Option<String> {
    let code = match &output.outcome {
        Outcome::Exited(0) => return None,
        Outcome::Exited(code) => *code,
        Outcome::TimedOut => {
            let interpreted = output
                .report
                .backend
                .as_deref()
                .is_some_and(|b| b.starts_with("interp"));
            return interpreted.then(|| {
                "the sandbox ran this on its software CPU (no hardware virtualization \
                 here), which is far slower than the host"
                    .to_string()
            });
        }
        Outcome::Failed(why) => return Some(format!("the sandbox could not run this: {why}")),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let said = |needles: &[&str]| {
        needles
            .iter()
            .any(|n| stderr.contains(n) || stdout.contains(n))
    };
    let mut why = Vec::new();
    // What a shell exits with for a command it cannot find, or cannot run.
    if matches!(code, 126 | 127) {
        why.push(
            "a program it needs is not in the sandbox's image (the host's toolchains \
             are not: the guest has its own userland)",
        );
    }
    // With an allowlist, the network is to blame for what it refused and
    // for nothing else: an allowed host that is down is not the sandbox's
    // doing.
    let refused = refusals(&output.report);
    if let Some(refused) = &refused {
        why.push(refused);
    } else if !output.report.filtered
        && said(&[
            "Network unreachable",
            "Network is unreachable",
            "bad address",
            "Could not resolve host",
            "Couldn't resolve host",
            "Temporary failure in name resolution",
            "Name does not resolve",
            "Name or service not known",
            "failed to lookup address",
            "EAI_AGAIN",
            "ENETUNREACH",
        ])
    {
        why.push("the sandbox has no network");
    }
    if said(&["Read-only file system", "EROFS"]) {
        why.push(
            "the sandbox keeps .git/hooks, .git/config and atelier.toml read-only (in a \
             linked worktree, the .git file, and all of the repository but its objects, \
             refs and the worktree's own state)",
        );
    }
    // The guest runs as root, which is never refused for want of permission:
    // this is the host refusing nixvm, which works as the user. The common
    // case is a file created read-only and then written through its still
    // open descriptor — how git writes every object (`git add`, `git commit`).
    if said(&["Permission denied", "os error 13"]) {
        why.push(
            "the sandbox could not write a file the way the command expected (it cannot \
             write to a file created read-only, as `git add` and `git commit` do, nor to \
             one the user running atelier may not write)",
        );
    }
    if said(&["not a git repository"]) {
        why.push(
            "if this is a linked worktree or a submodule, its git directory is outside the \
             project and the sandbox did not mount it (`atelier sandbox status` says why)",
        );
    }
    if !output.report.unsupported.is_empty() {
        why.push("it made system calls the sandbox does not implement");
    } else if said(&[
        "os error 95",
        "os error 38",
        "Function not implemented",
        "Operation not supported",
        "Not supported",
    ]) {
        why.push("it asked the sandbox's kernel for something that is not implemented");
    }
    if matches!(code, 132 | 134 | 135 | 139) {
        why.push("it crashed, which inside the sandbox may be the emulation's fault");
    }
    if why.is_empty() {
        return None;
    }
    let mut text = why.join("; ");
    if !output.report.unsupported.is_empty() {
        text.push_str(&format!(" ({})", output.report.unsupported.join(", ")));
    }
    Some(text)
}

/// What the network allowlist refused during a run, as a clause naming each
/// thing, and who can allow it. `None` if it refused nothing.
fn refusals(report: &Report) -> Option<String> {
    if report.refused.is_empty() {
        return None;
    }
    Some(format!(
        "the sandbox's network reaches only the hosts on its allowlist, and refused {} (a \
         host is allowed by the user, who adds its name to `[sandbox] network` in their \
         atelier.toml)",
        report.refused.join("; ")
    ))
}

/// `atelier sandbox-exec …`: the process [`run`] starts. Builds the guest,
/// runs the command with its output on this process's stdout and stderr, and
/// writes the outcome to the status file. Returns the exit status.
pub fn helper_main(args: &[String]) -> u8 {
    if let [probe] = args
        && probe == PROBE
    {
        return if cfg!(sandbox) { 0 } else { EXIT_FAILED };
    }
    if let [fetch, store] = args
        && fetch == FETCH
    {
        return match fetch_into(Path::new(store)) {
            Ok(()) => 0,
            Err(why) => {
                eprintln!("atelier: sandbox: {why}");
                EXIT_FAILED
            }
        };
    }
    let [
        status_path,
        rootfs,
        project,
        state,
        timeout_ms,
        memory_mb,
        flags,
        command,
    ] = args
    else {
        eprintln!("atelier {HELPER}: not meant to be run by hand (see `atelier sandbox run`)");
        return EXIT_FAILED;
    };
    let spec = Spec {
        rootfs: Path::new(rootfs),
        project: Path::new(project),
        state: (state != NO_STATE).then(|| Path::new(state)),
        command,
        timeout: timeout_ms.parse().ok().map(Duration::from_millis),
        memory_mb: memory_mb.parse().unwrap_or(DEFAULT_MEMORY_MB),
        interp: flags.split(',').any(|f| f == "interp"),
        image: flags.split(',').any(|f| f == IMAGE_FLAG),
        input: if flags.split(',').any(|f| f == TERMINAL_FLAG) {
            Input::Terminal
        } else if flags.split(',').any(|f| f == STDIN_FLAG) {
            Input::Pipe
        } else {
            Input::Closed
        },
        env: std::env::vars()
            .filter_map(|(name, value)| Some(format!("{}={value}", name.strip_prefix(GUEST_ENV)?)))
            .collect(),
        net: false,
        allow: flags
            .split(',')
            .find_map(|f| f.strip_prefix(NET_FLAG))
            .map(|list| list.split('+').map(str::to_string).collect())
            .unwrap_or_default(),
        rw_root: false,
        persist_packages: flags.split(',').any(|f| f == PERSIST_FLAG),
    };
    let (outcome, report) = execute(&spec);
    // A background job has no status file: its exit status is all, and what
    // its network refused is said where its output goes.
    if status_path == NO_STATUS {
        say_refusals(&outcome, &report);
        return exit_status(&outcome);
    }
    // `create_new`: never through a link someone left at that name.
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(status_path)
        .and_then(|mut f| {
            std::io::Write::write_all(&mut f, format_status(&outcome, &report).as_bytes())
        });
    if let Err(e) = written {
        eprintln!("atelier {HELPER}: writing {status_path}: {e}");
        return EXIT_FAILED;
    }
    exit_status(&outcome)
}

/// For a run nobody reads the report of — a background job, `atelier sandbox
/// run` — say on stderr what the network allowlist refused, if the command
/// failed.
fn say_refusals(outcome: &Outcome, report: &Report) {
    if !matches!(outcome, Outcome::Exited(0))
        && let Some(refused) = refusals(report)
    {
        eprintln!("atelier: sandbox: {refused}");
    }
}

fn exit_status(outcome: &Outcome) -> u8 {
    match outcome {
        Outcome::Exited(code) => (*code & 0xff) as u8,
        Outcome::TimedOut => EXIT_TIMEOUT,
        Outcome::Failed(why) => {
            eprintln!("atelier: sandbox: {why}");
            EXIT_FAILED
        }
    }
}

/// Fetch the root image into `store` unless it is there, saying on stderr
/// what is fetched from where.
fn fetch_into(store: &Path) -> Result<(), String> {
    #[cfg(sandbox)]
    {
        image::ensure(store).map(|_| ())
    }
    #[cfg(not(sandbox))]
    {
        let _ = store;
        Err(unsupported_build()
            .unwrap_or("no sandbox in this build")
            .to_string())
    }
}

/// One guest run, as the helper and `atelier sandbox run` describe it.
struct Spec<'a> {
    /// A directory holding a userland, or with `image` the image's store.
    rootfs: &'a Path,
    image: bool,
    input: Input,
    /// `NAME=value` entries added to the guest's environment.
    env: Vec<String>,
    project: &'a Path,
    /// The project's state directory ([`crate::state`]), if it has one.
    state: Option<&'a Path>,
    command: &'a str,
    timeout: Option<Duration>,
    memory_mb: u64,
    interp: bool,
    /// Bridge guest sockets to the host's network. Only `atelier sandbox
    /// run --net`, which the user types: never a command of the agent's.
    net: bool,
    /// Without `net`: the hosts the guest may reach ([`net::Allowlist`]).
    /// Empty: no network.
    allow: Vec<String>,
    /// Mount the root filesystem itself read-write, so what the command
    /// installs stays. Only `atelier sandbox run --rw-root`.
    rw_root: bool,
    /// Keep root changes in this project's private layer.
    persist_packages: bool,
}

/// Run `spec` in this process, the guest's output going straight to this
/// process's stdout and stderr.
fn execute(spec: &Spec) -> (Outcome, Report) {
    #[cfg(sandbox)]
    {
        match guest::exec(spec) {
            Ok(done) => done,
            Err(why) => (Outcome::Failed(why), Report::default()),
        }
    }
    #[cfg(not(sandbox))]
    {
        let _ = (
            spec.rootfs,
            spec.image,
            spec.input,
            &spec.env,
            spec.project,
            spec.state,
            spec.command,
            spec.timeout,
            spec.memory_mb,
            spec.interp,
            spec.net,
            &spec.allow,
            spec.rw_root,
            spec.persist_packages,
        );
        let why = unsupported_build().unwrap_or("no sandbox in this build");
        (Outcome::Failed(why.to_string()), Report::default())
    }
}

const USAGE: &str = "usage: atelier sandbox status
       atelier sandbox fetch
       atelier sandbox run [--net] [--rw-root] [--interp] [--] <command…>

`fetch` downloads the root image now rather than at the first command (only
where no root filesystem of your own is configured).

`run` executes a shell command in the sandbox, in the current directory, as
the `bash` tool would: with the network of `[sandbox] network`, if any. Two
switches are for preparing the root filesystem and are never used for the
agent's commands: --rw-root makes what the command changes in it stay (in
your root directory, or in the layer kept over the fetched image), and --net
gives the guest access to the public internet
(`atelier sandbox run --net --rw-root -- apk add git`).";

/// `atelier sandbox …`: say what the sandbox would do here, or run a command
/// in it by hand. Returns the exit status.
pub fn run_command(args: &[String]) -> Result<u8> {
    let root = std::env::current_dir()?;
    match args.split_first().map(|(a, rest)| (a.as_str(), rest)) {
        Some(("status", [])) => {
            for line in status_lines(&root) {
                println!("{line}");
            }
            Ok(0)
        }
        Some(("fetch", [])) => {
            if let Some(why) = unsupported_build() {
                anyhow::bail!("{why}");
            }
            let (store, image) = rootfs(
                &|key| std::env::var(key).ok().filter(|v| !v.trim().is_empty()),
                &user_settings(),
                default_rootfs(),
            )
            .map_err(|why| anyhow::anyhow!(why))?;
            if !image {
                println!(
                    "nothing to fetch: the root filesystem is {}",
                    store.display()
                );
                return Ok(0);
            }
            fetch_into(&store).map_err(|why| anyhow::anyhow!(why))?;
            for line in root_lines(&store, true) {
                println!("{line}");
            }
            Ok(0)
        }
        Some(("run", rest)) => {
            let (mut net, mut rw_root, mut interp) = (false, false, false);
            let mut words = rest;
            loop {
                match words.split_first() {
                    Some((flag, more)) if flag == "--net" => (net, words) = (true, more),
                    Some((flag, more)) if flag == "--rw-root" => (rw_root, words) = (true, more),
                    Some((flag, more)) if flag == "--interp" => (interp, words) = (true, more),
                    Some((flag, more)) if flag == "--" => {
                        words = more;
                        break;
                    }
                    _ => break,
                }
            }
            if words.is_empty() {
                anyhow::bail!(USAGE);
            }
            if let Some(why) = unsupported_build() {
                anyhow::bail!("{why}");
            }
            let user = user_settings();
            let (rootfs, image) = rootfs(
                &|key| std::env::var(key).ok().filter(|v| !v.trim().is_empty()),
                &user,
                default_rootfs(),
            )
            .map_err(|why| anyhow::anyhow!(why))?;
            let command = words.join(" ");
            let project = project_settings(&root, crate::trust::Store::from_env());
            let (allow, notes) = network(&project, &user);
            for note in notes {
                eprintln!("atelier: sandbox: {note}");
            }
            let state = crate::state::dir(&root);
            let (outcome, report) = execute(&Spec {
                rootfs: &rootfs,
                image,
                // The terminal's, for a command typed by hand.
                input: Input::Pipe,
                env: Vec::new(),
                project: &root,
                state: state.as_deref(),
                command: &command,
                timeout: None,
                memory_mb: user.memory_mb.unwrap_or(DEFAULT_MEMORY_MB),
                interp,
                net,
                allow,
                rw_root,
                persist_packages: false,
            });
            say_refusals(&outcome, &report);
            Ok(exit_status(&outcome))
        }
        _ => anyhow::bail!(USAGE),
    }
}

/// What `atelier sandbox status` prints.
fn status_lines(root: &Path) -> Vec<String> {
    status_lines_with(root, crate::trust::Store::from_env())
}

fn status_lines_with(root: &Path, store: crate::trust::Store) -> Vec<String> {
    let mut out = Vec::new();
    let written = Settings::load(root).map(|s| s.sandbox).unwrap_or_default();
    let effective = project_settings(root, store);
    for (name, withheld) in [
        (
            "enabled",
            written.enabled.is_some() && effective.enabled.is_none(),
        ),
        (
            "network",
            !written.network.is_empty() && effective.network.is_empty(),
        ),
    ] {
        if withheld {
            out.push(format!(
                "note: this project's `[sandbox] {name}` is not in effect — the project is \
                 not trusted (/trust, or `atelier trust accept`)"
            ));
        }
    }
    match state(root) {
        State::Off => out.push(
            "sandbox: off (`[sandbox] enabled = true` in atelier.toml, or ATELIER_SANDBOX=1)"
                .to_string(),
        ),
        State::Unavailable(why) => out.push(format!("sandbox: enabled, but unavailable: {why}")),
        State::Ready(setup) => {
            out.push(
                "sandbox: on — `bash` commands and background jobs, command files' shell \
                 lines, and the project's hooks and diagnostics checkers run in nixvm"
                    .to_string(),
            );
            out.extend(root_lines(&setup.rootfs, setup.image));
            #[cfg(sandbox)]
            if setup.image
                && let Some((_, _, shared)) = image_root(&setup.rootfs)
                && let Ok(path) = image::project_layer(&shared, root)
                && path.is_dir()
            {
                out.push(format!("project packages: {}", path.display()));
            }
            out.push(format!("guest memory: {} MiB", setup.memory_mb));
            let kvm = !setup.interp
                && cfg!(all(
                    any(target_os = "linux", target_os = "fullrust"),
                    target_arch = "x86_64"
                ))
                && std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/kvm")
                    .is_ok();
            out.push(if kvm {
                "cpu: hardware virtualization (KVM) for an x86-64 root".to_string()
            } else {
                "cpu: nixvm's software interpreter — expect commands to be far slower than \
                 on the host"
                    .to_string()
            });
            out.push(format!(
                "read-only in the project: {}",
                protected_paths(root).join(", ")
            ));
            out.extend(gitdirs::status_lines(&gitdirs::plan(root)));
            let kept = kept_mounts(root, crate::state::dir(root).as_deref());
            if !kept.is_empty() {
                out.push(format!(
                    "read-only, kept for the project outside it: {}",
                    kept.join(", ")
                ));
            }
            out.push(match setup.network.as_slice() {
                [] => "network: none".to_string(),
                hosts => format!(
                    "network: {} — TLS and HTTP/1 by name, TCP to explicit public IP addresses",
                    hosts.join(", ")
                ),
            });
            out.extend(setup.notes.iter().map(|n| format!("note: {n}")));
        }
    }
    out
}

/// What atelier keeps outside the project at `project` — in `state`, its
/// state directory — that the guest is shown, read-only, at the same
/// paths: the directory of kept tool output, which results name by path
/// for the agent to look at again, and the directory of its subagents'
/// worktrees, which the hand-over commands of a report name (`git -C
/// <worktree> diff … | git apply`). Only those that exist when the guest
/// starts, are real directories, and are neither in the project nor around
/// it. Nothing else of the state directory — the session, memory — is
/// shown.
pub fn kept_mounts(project: &Path, state: Option<&Path>) -> Vec<String> {
    let Some(state) = state.filter(|s| s.is_absolute()) else {
        return Vec::new();
    };
    [crate::tools::spill::DIR, crate::state::WORKTREES]
        .iter()
        .map(|name| state.join(name))
        .filter(|dir| std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()))
        .filter(|dir| !dir.starts_with(project) && !project.starts_with(dir))
        .filter_map(|dir| dir.to_str().map(str::to_string))
        .collect()
}

/// What `atelier sandbox status` says of the root filesystem.
fn root_lines(rootfs: &Path, image: bool) -> Vec<String> {
    if !image {
        return vec![format!("root filesystem: {}", rootfs.display())];
    }
    match image_root(rootfs) {
        Some((reference, root, layer)) => vec![
            format!("root filesystem: the image {reference}, fetched"),
            format!("  kept in: {}", root.display()),
            format!(
                "  packages installed over it: {} — {}",
                layer.display(),
                if layer.is_dir() {
                    "written by `atelier sandbox run --rw-root`, read by every guest"
                } else {
                    "none yet (`atelier sandbox run --net --rw-root -- apk add git`)"
                }
            ),
        ],
        None => vec![
            "root filesystem: none configured — atelier fetches one: the official Alpine \
             image, pinned by digest, from its registry (docker.io; about 4 MB), at the \
             first sandboxed command or with `atelier sandbox fetch`"
                .to_string(),
            format!("  it will be kept in: {}", rootfs.display()),
        ],
    }
}

/// What the `bash` tool's description says about the sandbox while it is
/// on; `network` is [`Setup::network`].
pub fn tool_note(network: &[String]) -> String {
    let reach = match network {
        [] => "There is no network".to_string(),
        hosts => format!(
            "The network reaches only these hosts (TLS or HTTP/1 by name, TCP by explicit public IP): {} (another host \
             is the user's to add)",
            hosts.join(", ")
        ),
    };
    format!(
        " Commands run in a sandbox: a small Linux guest (its own \
         userland, typically Alpine with busybox) that sees the project directory at its usual \
         path and nothing else of this machine — except, read-only and at the paths you are \
         given, the files that tool results name as their full output and the worktrees of \
         isolated subagents. {reach}; each command starts in a \
         fresh guest. Project files persist. On a fetched image, `persist_packages: true` \
         requests approval to keep this command's root changes for this project. \
         .git/hooks, .git/config and atelier.toml are read-only; programs \
         installed on the host are not available unless the sandbox's image has them too. If a \
         command cannot work there, the result says so: run it again with `sandbox: false` to \
         use the host, which the user is asked to approve. A background job runs in a guest of \
         its own: a server started in one cannot be reached from another command."
    )
}

#[cfg(sandbox)]
mod guest {
    //! One command in a nixvm guest, through nixvm's embedding API
    //! (`Sandbox::execute`, or `Sandbox::run` on a terminal): the root,
    //! the project and the git directory as filesystems of atelier's own
    //! making, and the outcome read from what nixvm returns.

    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use nixvm::fs::blockdev::SharedDisks;
    use nixvm::fs::{
        Attrs, CgroupFs, DirEntry, MountFs, Overlay, PageStore, Passthrough, ProcFs, SetTime, TmpFs,
    };
    use nixvm::kernel::notice::Notice;
    use nixvm::limits::Quota;
    use nixvm::sandbox::{LimitHit, Network, Sandbox, Unsupported};

    use super::{Input, Outcome, Report, Spec};

    pub fn exec(spec: &Spec) -> Result<(Outcome, Report), String> {
        let project = spec
            .project
            .to_str()
            .filter(|p| p.starts_with('/') && p.len() > 1)
            .ok_or("the project path must be absolute and UTF-8")?;
        let project = project.trim_end_matches('/').to_string();

        // The public internet (`--net`), that of the allowlist, or
        // none. An allowlist nothing of which was understood allows nothing.
        let (allow, _) = super::net::Allowlist::parse(&spec.allow);
        let filter = (!spec.net && !allow.is_empty())
            .then(|| super::net::Filter::new(allow))
            .transpose()?;
        let policy = filter.as_ref().map(super::net::Filter::policy);
        let resolver = match &filter {
            _ if spec.net => Some(resolv_conf()),
            Some(_) => Some(super::net::resolv_conf()),
            None => None,
        };

        let mut guest = Sandbox::builder()
            // Nothing of the host that is not mounted below.
            .no_work_dir()
            .cwd(project.clone())
            .ncpus(1)
            .mem_bytes((spec.memory_mb << 20).max(64 << 20))
            .prefer_interp(spec.interp)
            // What nixvm's kernel has to say about a guest it killed — a
            // fault, memory running out — goes where the command's own
            // complaints go. Not the time limit: the outcome says that.
            .on_notice(|notice| {
                if matches!(notice, Notice::Fault { .. } | Notice::OutOfMemory { .. }) {
                    eprintln!("{notice}");
                }
            })
            .shell(spec.command);
        for entry in environment() {
            guest = guest.env(entry);
        }
        for entry in &spec.env {
            guest = guest.env(entry.clone());
        }
        if spec.input != Input::Terminal {
            // Bypass Rust's line buffering. A service may write a complete
            // reply without a newline and then wait for the next request.
            use std::os::unix::io::AsFd;
            let stdout = io::stdout()
                .as_fd()
                .try_clone_to_owned()
                .map_err(|e| e.to_string())?;
            guest = guest
                .stdout(std::fs::File::from(stdout))
                .stderr(io::stderr());
            if spec.input == Input::Pipe {
                guest = guest.stdin(io::stdin());
            }
            if let Some(limit) = spec.timeout {
                guest = guest.wall_time(limit);
            }
        }
        // `/`: a filesystem atelier makes, mounted over the empty one nixvm
        // starts from (of two mounts at one path, nixvm's table takes the
        // later).
        // Hold shared or exclusive layer locks until the guest has exited.
        let mut locks = Vec::new();
        guest = guest.mount("/", once(root(spec, resolver.as_deref(), &mut locks)?));
        // The project, at its own path. The directories leading to it exist
        // only in the guest.
        let protected = super::protected_paths(spec.project);
        guest = guest.mount(
            project,
            once(Box::new(Guarded::new(spec.project, &protected))),
        );
        // The git directory of a linked worktree or a submodule, where the
        // project's `.git` file says it is — if it names the project back.
        if let Some(git) = super::gitdirs::plan(spec.project).mount {
            let guarded = Guarded::new(&git.host, &git.protected).only(git.writable.as_deref());
            guest = guest.mount(git.guest, once(Box::new(guarded)));
        }
        // What atelier keeps for the project outside it, to look at.
        for kept in super::kept_mounts(spec.project, spec.state) {
            guest = guest.bind_ro(&kept, kept.clone());
        }
        guest = guest.network(match filter {
            _ if spec.net => Network::Host,
            Some(filter) => {
                let filter = Mutex::new(Some(filter));
                Network::egress(move || {
                    let filter = filter.lock().unwrap_or_else(|e| e.into_inner()).take();
                    Box::new(filter.expect("one guest per filter"))
                })
            }
            None => Network::None,
        });

        let mut report = Report {
            filtered: policy.is_some(),
            ..Report::default()
        };
        let outcome = if spec.input == Input::Terminal {
            // Only run(), with all three streams inherited, forwards
            // terminal ioctls. It returns just the exit code. The parent
            // enforces the timeout, pausing it while the user is attached.
            Outcome::Exited(run_on_terminal(&guest.build())?)
        } else {
            let ran = guest.execute().map_err(|e| e.to_string())?;
            report.backend = Some(ran.backend.to_string());
            report.unsupported = ran
                .unsupported
                .iter()
                .map(|call| match call {
                    Unsupported::Syscall { nr, count } => format!("syscall {nr} ×{count}"),
                    Unsupported::Subcommand {
                        syscall,
                        sub,
                        count,
                    } => format!("{syscall} {sub:#x} ×{count}"),
                })
                .collect();
            match ran.limit {
                Some(LimitHit::WallTime) => Outcome::TimedOut,
                _ => Outcome::Exited(ran.exit_code),
            }
        };
        if let Some(policy) = policy {
            let policy = policy.lock().unwrap_or_else(|e| e.into_inner());
            report.refused = policy.refused().to_vec();
        }
        Ok((outcome, report))
    }

    /// nixvm writes the inherited stdout through Rust's line buffer. Keep
    /// prompts visible even when the guest blocks reading before a newline.
    fn run_on_terminal(guest: &Sandbox) -> Result<i32, String> {
        use std::sync::mpsc::{RecvTimeoutError, channel};
        use std::time::Duration;

        std::thread::scope(|scope| {
            let (done, wait) = channel::<()>();
            scope.spawn(move || {
                while let Err(RecvTimeoutError::Timeout) =
                    wait.recv_timeout(Duration::from_millis(20))
                {
                    let _ = io::stdout().flush();
                }
            });
            let ran = guest.run().map_err(|e| e.to_string());
            drop(done);
            let _ = io::stdout().flush();
            ran
        })
    }

    /// A filesystem made here, as the factory nixvm's builder asks for: it
    /// is called once, for the one guest a builder runs.
    fn once(fs: Box<dyn MountFs>) -> impl Fn() -> Box<dyn MountFs> + Send + Sync + 'static {
        let fs = Mutex::new(Some(fs));
        move || {
            let fs = fs.lock().unwrap_or_else(|e| e.into_inner()).take();
            fs.expect("one guest per filesystem")
        }
    }

    /// The guest's `/`: the root filesystem read-only under a writable
    /// layer in memory — or, for `--rw-root`, with what the command changes
    /// kept — and `resolver` as its `/etc/resolv.conf`, if the guest has a
    /// network.
    fn root(
        spec: &Spec,
        resolver: Option<&str>,
        locks: &mut Vec<super::image::LayerLock>,
    ) -> Result<Box<dyn MountFs>, String> {
        if spec.persist_packages && (!spec.image || spec.net || spec.rw_root) {
            return Err("persist_packages requires the project's fetched sandbox image".into());
        }
        let mut root: Box<dyn MountFs> = if spec.image {
            let (file, layer) = super::image::ensure(spec.rootfs)?;
            let image = Box::new(super::image::open(&file)?);
            let lower = super::image::layer(image, &layer, spec.rw_root, locks)?;
            // A manual command with extra powers must never run binaries
            // installed into a project's private layer.
            let lower = if spec.rw_root || spec.net {
                lower
            } else {
                let path = super::image::project_layer(&layer, spec.project)?;
                super::image::layer(lower, &path, spec.persist_packages, locks)?
            };
            if spec.rw_root || spec.persist_packages {
                lower
            } else {
                Box::new(Overlay::new(lower, Box::new(TmpFs::new())))
            }
        } else {
            // Not `exists()`: `/bin/sh` is a link to `/bin/busybox`, which
            // would be looked up on the host.
            if std::fs::symlink_metadata(spec.rootfs.join("bin/sh")).is_err() {
                return Err(format!(
                    "the root filesystem {} has no /bin/sh",
                    spec.rootfs.display()
                ));
            }
            if spec.rw_root {
                Box::new(Passthrough::new(spec.rootfs))
            } else {
                let lower = Box::new(Passthrough::read_only(spec.rootfs));
                Box::new(Overlay::new(lower, Box::new(TmpFs::new())))
            }
        };
        if let Some(resolver) = resolver {
            let _ = root.mkdir("etc", 0o755);
            let _ = root.create("etc/resolv.conf", 0o644);
            let _ = root.truncate("etc/resolv.conf", 0);
            let _ = root.write_at("etc/resolv.conf", 0, resolver.as_bytes());
        }
        Ok(root)
    }

    /// What the guest's environment holds besides nixvm's own `PATH`,
    /// `HOME` and `PWD`. `safe.directory`: the guest runs as root and the
    /// project's files belong to the host's user, which git otherwise
    /// refuses to work with — everywhere (`*`), since a submodule in the
    /// project is a repository of its own to git, and the guest holds no
    /// repository but the project's.
    fn environment() -> [&'static str; 6] {
        [
            "USER=root",
            "TERM=dumb",
            "LANG=C.UTF-8",
            "GIT_CONFIG_COUNT=1",
            "GIT_CONFIG_KEY_0=safe.directory",
            "GIT_CONFIG_VALUE_0=*",
        ]
    }

    /// For manual `--net` only. nixvm blocks private destinations even
    /// with full internet access, so a LAN resolver would leave DNS stuck.
    fn resolv_conf() -> String {
        let host = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        public_resolvers(&host)
    }

    fn public_resolvers(host: &str) -> String {
        let mut servers = String::new();
        for line in host.lines() {
            let mut words = line.split_whitespace();
            if words.next() == Some("nameserver")
                && let Some(ip) = words.next().and_then(|ip| ip.parse().ok())
                && super::net::public(ip)
            {
                servers.push_str(&format!("nameserver {ip}\n"));
            }
        }
        if servers.is_empty() {
            servers.push_str("nameserver 1.1.1.1\n");
        }
        servers
    }

    /// A host directory — the project, or a git directory outside it — as
    /// the guest gets it: nixvm's host-directory filesystem, with what
    /// atelier adds to it.
    ///
    /// - The protected paths are nixvm's to keep (`Passthrough::protect`):
    ///   read-only as the host nodes they are, whatever name they are
    ///   reached by — through a link, `..`, or a directory above them that
    ///   was renamed (a read-only mount over them, found by path, would be
    ///   walked around with `mv .git g`).
    /// - Optionally, nothing may change but a list of paths ([`only`]): a
    ///   linked worktree's repository, of which the guest writes what a
    ///   commit writes.
    /// - A file created read-only can still be written ([`lend_write`]),
    ///   and no FIFO, socket or device is made in a host directory.
    ///
    /// [`only`]: Guarded::only
    /// [`lend_write`]: Guarded::lend_write
    #[derive(Debug)]
    pub(super) struct Guarded {
        inner: Passthrough,
        /// The host directory `inner` serves.
        root: PathBuf,
        /// If set, the only paths that may change at all (the protected
        /// ones under them still may not).
        writable: Option<Vec<Vec<String>>>,
    }

    impl Guarded {
        pub(super) fn new(root: &Path, protected: &[String]) -> Self {
            Self {
                inner: Passthrough::new(root).protect(protected),
                root: root.to_path_buf(),
                writable: None,
            }
        }

        /// Keep everything read-only but `writable` (`None`: no such
        /// restriction). What is in the directory now and is not on the
        /// list is protected as the node it is, like the protected paths;
        /// a name that is not there yet is refused by where it would be.
        pub(super) fn only(mut self, writable: Option<&[String]>) -> Self {
            let Some(paths) = writable else {
                return self;
            };
            let writable: Vec<Vec<String>> = paths
                .iter()
                .map(|p| p.split('/').map(str::to_string).collect())
                .collect();
            let mut kept = Vec::new();
            existing_outside(&self.root, &mut Vec::new(), &writable, &mut kept);
            self.inner = self.inner.protect(kept);
            self.writable = Some(writable);
            self
        }

        /// Whether `rel` is outside the paths that may change.
        fn fixed(&self, rel: &str) -> bool {
            let Some(writable) = &self.writable else {
                return false;
            };
            let mut parts = Vec::new();
            for part in rel.split('/') {
                match part {
                    "" | "." => {}
                    // Never seen from the mount table; if it ever is, the
                    // path is not what it looks like.
                    ".." => return true,
                    part => parts.push(part),
                }
            }
            !writable.iter().any(|root| {
                parts.len() >= root.len() && parts.iter().zip(root).all(|(a, b)| *a == b.as_str())
            })
        }

        /// Refuse to change `rel` — its contents, its attributes, its name
        /// — where only a list of paths may change and it is not on it.
        fn changeable(&self, rel: &str) -> io::Result<()> {
            if self.fixed(rel) {
                return Err(io::Error::from_raw_os_error(30)); // EROFS
            }
            Ok(())
        }

        /// Do `op` on `rel` with the owner's write bit lent to it. The
        /// guest is root, and a program there may write a file it holds
        /// open whatever the file's mode says — git creates every object
        /// `0444` and then fills it. The host directory is served by path
        /// as the user, whom the host refuses; so the bit is set for the
        /// one operation and taken back. Only for a regular file (never
        /// through a link) inside the project.
        fn lend_write<T>(
            &mut self,
            rel: &str,
            op: impl FnOnce(&mut Passthrough) -> io::Result<T>,
        ) -> io::Result<T> {
            use std::os::unix::fs::PermissionsExt;
            let denied = || io::Error::from_raw_os_error(13); // EACCES
            let path = self.root.join(rel.trim_start_matches('/'));
            let meta = std::fs::symlink_metadata(&path)?;
            let inside = path
                .parent()
                .and_then(|p| p.canonicalize().ok())
                .zip(self.root.canonicalize().ok())
                .is_some_and(|(parent, root)| parent.starts_with(root));
            let mode = meta.permissions().mode();
            if !meta.is_file() || !inside || mode & 0o200 != 0 {
                return Err(denied());
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode | 0o200))?;
            let result = op(&mut self.inner);
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
            result
        }
    }

    /// The host refused for want of permission (`EACCES`) — not nixvm for a
    /// protected path, which is `EROFS` or `EPERM`.
    fn refused_by_mode(e: &io::Error) -> bool {
        e.raw_os_error() == Some(13)
    }

    /// What is in `dir` now (`at`: its path from the mounted directory) and
    /// is not under one of `writable`, added to `kept`. A directory that
    /// leads to a writable path is looked into instead: it is kept in place
    /// by what is protected in it, or by the list itself.
    fn existing_outside(
        dir: &Path,
        at: &mut Vec<String>,
        writable: &[Vec<String>],
        kept: &mut Vec<String>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            at.push(name);
            let under = writable.iter().any(|w| at.starts_with(w));
            let leads = writable
                .iter()
                .any(|w| w.len() > at.len() && w.starts_with(at));
            if leads && entry.file_type().is_ok_and(|t| t.is_dir()) {
                existing_outside(&entry.path(), at, writable, kept);
            } else if !under {
                kept.push(at.join("/"));
            }
            at.pop();
        }
    }

    impl MountFs for Guarded {
        fn stat(&mut self, rel: &str) -> Option<Attrs> {
            self.inner.stat(rel)
        }
        fn read_at(&mut self, rel: &str, off: u64, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read_at(rel, off, buf)
        }
        fn readdir(&mut self, rel: &str) -> io::Result<Vec<DirEntry>> {
            self.inner.readdir(rel)
        }
        fn attach_quota(&mut self, quota: &Arc<Quota>) {
            self.inner.attach_quota(quota);
        }
        fn attach_disk_quota(&mut self, quota: &Arc<Quota>) {
            self.inner.attach_disk_quota(quota);
        }
        fn attach_disks(&mut self, disks: &SharedDisks) {
            self.inner.attach_disks(disks);
        }
        fn own_dev(&self) -> Option<u64> {
            self.inner.own_dev()
        }
        fn data_dev(&mut self, rel: &str) -> Option<u64> {
            self.inner.data_dev(rel)
        }
        fn fs_type(&self) -> &'static str {
            self.inner.fs_type()
        }
        fn read_only(&self) -> bool {
            self.inner.read_only()
        }
        fn attach_pages(&mut self, store: &Arc<dyn PageStore>) {
            self.inner.attach_pages(store);
        }
        fn page_id(&mut self, rel: &str) -> Option<u64> {
            self.inner.page_id(rel)
        }
        fn check_write(&mut self, rel: &str) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.check_write(rel)
        }
        fn write_at(&mut self, rel: &str, off: u64, buf: &[u8]) -> io::Result<usize> {
            self.changeable(rel)?;
            match self.inner.write_at(rel, off, buf) {
                Err(e) if refused_by_mode(&e) => {
                    self.lend_write(rel, |inner| inner.write_at(rel, off, buf))
                }
                other => other,
            }
        }
        fn create(&mut self, rel: &str, mode: u32) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.create(rel, mode)
        }
        fn mkdir(&mut self, rel: &str, mode: u32) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.mkdir(rel, mode)
        }
        fn mknod(&mut self, rel: &str, mode: u32) -> io::Result<()> {
            self.changeable(rel)?;
            // A FIFO, socket or device in a host directory is opened by the
            // host, where a FIFO with no other end blocks nixvm's kernel
            // thread for good. They belong in the guest's own /tmp.
            const S_IFMT: u32 = 0o170_000;
            const S_IFREG: u32 = 0o100_000;
            if mode & S_IFMT != S_IFREG && mode & S_IFMT != 0 {
                return Err(io::Error::from_raw_os_error(1)); // EPERM
            }
            self.inner.mknod(rel, mode)
        }
        fn unlink(&mut self, rel: &str) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.unlink(rel)
        }
        fn rmdir(&mut self, rel: &str) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.rmdir(rel)
        }
        fn truncate(&mut self, rel: &str, len: u64) -> io::Result<()> {
            self.changeable(rel)?;
            match self.inner.truncate(rel, len) {
                Err(e) if refused_by_mode(&e) => {
                    self.lend_write(rel, |inner| inner.truncate(rel, len))
                }
                other => other,
            }
        }
        fn set_times(&mut self, rel: &str, atime: SetTime, mtime: SetTime) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.set_times(rel, atime, mtime)
        }
        fn set_owner(&mut self, rel: &str, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.set_owner(rel, uid, gid)
        }
        fn set_mode(&mut self, rel: &str, mode: u32) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.set_mode(rel, mode)
        }
        fn symlink(&mut self, target: &str, linkpath: &str) -> io::Result<()> {
            self.changeable(linkpath)?;
            self.inner.symlink(target, linkpath)
        }
        fn readlink(&mut self, rel: &str) -> io::Result<String> {
            self.inner.readlink(rel)
        }
        fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
            self.changeable(from)?;
            self.changeable(to)?;
            self.inner.rename(from, to)
        }
        fn link(&mut self, old_rel: &str, new_rel: &str) -> io::Result<()> {
            // A second name for a file that may not change would be a way
            // to write it.
            self.changeable(old_rel)?;
            self.changeable(new_rel)?;
            self.inner.link(old_rel, new_rel)
        }
        fn getxattr(&mut self, rel: &str, name: &str) -> io::Result<Vec<u8>> {
            self.inner.getxattr(rel, name)
        }
        fn setxattr(&mut self, rel: &str, name: &str, value: &[u8]) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.setxattr(rel, name, value)
        }
        fn listxattr(&mut self, rel: &str) -> io::Result<Vec<String>> {
            self.inner.listxattr(rel)
        }
        fn removexattr(&mut self, rel: &str, name: &str) -> io::Result<()> {
            self.changeable(rel)?;
            self.inner.removexattr(rel, name)
        }
        fn as_procfs_mut(&mut self) -> Option<&mut ProcFs> {
            None
        }
        fn as_cgroupfs_mut(&mut self) -> Option<&mut CgroupFs> {
            None
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn manual_network_uses_only_reachable_public_resolvers() {
            let local = "nameserver 127.0.0.53\nnameserver 192.168.1.1\nnameserver fd00::1\n";
            assert_eq!(public_resolvers(local), "nameserver 1.1.1.1\n");
            let mixed = format!("{local}nameserver 9.9.9.9 # public\nnameserver 2606:4700::1111\n");
            assert_eq!(
                public_resolvers(&mixed),
                "nameserver 9.9.9.9\nnameserver 2606:4700::1111\n"
            );
        }

        fn dir(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "atelier-sandbox-test-guard-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn errno<T: std::fmt::Debug>(result: io::Result<T>) -> Option<i32> {
            result.unwrap_err().raw_os_error()
        }

        /// The protected paths are nixvm's to keep; this is what atelier
        /// counts on it for, tried on the filesystem itself.
        #[test]
        fn protected_paths_cannot_change_or_move() {
            let root = dir("protected");
            std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
            std::fs::write(root.join(".git/config"), "[core]\n").unwrap();
            std::fs::write(root.join("atelier.toml"), "").unwrap();
            let protected = [
                ".git/hooks",
                ".git/config",
                ".git/commondir",
                "atelier.toml",
            ]
            .map(str::to_string);
            let mut g = Guarded::new(&root, &protected);
            // Contents, attributes, names: all read-only.
            assert_eq!(errno(g.create(".git/hooks/pre-commit", 0o755)), Some(30));
            assert_eq!(errno(g.write_at(".git/config", 0, b"x")), Some(30));
            assert_eq!(errno(g.truncate("atelier.toml", 0)), Some(30));
            assert_eq!(errno(g.set_mode(".git/config", 0o777)), Some(30));
            assert_eq!(errno(g.unlink("atelier.toml")), Some(30));
            assert_eq!(errno(g.rename("atelier.toml", "a.toml")), Some(30));
            assert!(g.check_write(".git/config").is_err());
            // One that is not there cannot be made.
            assert!(g.create(".git/commondir", 0o644).is_err());
            // Nor carried off with the directory above it, nor replaced.
            assert!(g.rename(".git", "g").is_err());
            assert!(g.rename("src", ".git").is_err());
            assert!(g.link(".git/config", "hard").is_err());
            // Through a link, it is the same node.
            g.symlink(".git", "g2").unwrap();
            assert!(g.create("g2/hooks/pre-commit", 0o755).is_err());
            assert!(g.write_at("g2/config", 0, b"x").is_err());
            // The rest is ordinary.
            g.create(".git/index", 0o644).unwrap();
            g.write_at(".git/index", 0, b"x").unwrap();
            g.mkdir(".git/objects", 0o755).unwrap();
            g.create("src.rs", 0o644).unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join(".git/config")).unwrap(),
                "[core]\n"
            );
            assert_eq!(
                std::fs::read_dir(root.join(".git/hooks")).unwrap().count(),
                0
            );
            // No special files in a host directory.
            assert_eq!(errno(g.mknod("fifo", 0o010_644)), Some(1));
            std::fs::remove_dir_all(&root).unwrap();
        }

        /// A linked worktree's repository: read-only but for what a commit
        /// writes, and in that, what ties the worktree to it.
        #[test]
        fn only_the_listed_paths_are_writable() {
            let root = dir("only");
            for made in [
                "objects/ab",
                "hooks",
                "worktrees/wt",
                "worktrees/other",
                "logs",
            ] {
                std::fs::create_dir_all(root.join(made)).unwrap();
            }
            for (file, text) in [
                ("config", "[core]\n"),
                ("HEAD", "ref: refs/heads/main\n"),
                ("worktrees/wt/commondir", "../..\n"),
                ("worktrees/other/HEAD", "ref\n"),
            ] {
                std::fs::write(root.join(file), text).unwrap();
            }
            let writable =
                ["objects", "packed-refs", "logs/refs", "worktrees/wt"].map(str::to_string);
            let protected = ["worktrees/wt/commondir".to_string()];
            let mut g = Guarded::new(&root, &protected).only(Some(&writable));
            for path in [
                "objects/ab/cdef",
                "objects",
                "packed-refs",
                "logs/refs/heads",
                "worktrees/wt/index.lock",
                "worktrees/wt",
            ] {
                assert!(g.changeable(path).is_ok(), "{path}");
            }
            for path in [
                "",
                "config",
                "hooks/pre-commit",
                "HEAD",
                "objects2",
                "packed-refs.new",
                "logs/HEAD",
                "worktrees",
                "worktrees/other/HEAD",
                "objects/../config",
            ] {
                assert!(g.changeable(path).is_err(), "{path}");
            }
            // On the filesystem: what a commit writes goes through…
            g.create("objects/ab/cdef", 0o444).unwrap();
            g.write_at("objects/ab/cdef", 0, b"object").unwrap();
            g.create("worktrees/wt/index.lock", 0o644).unwrap();
            g.rename("worktrees/wt/index.lock", "worktrees/wt/index")
                .unwrap();
            g.mkdir("logs/refs", 0o755).unwrap();
            // …and nothing else, by its own name or through a link made
            // where the guest may write.
            assert!(g.write_at("config", 0, b"x").is_err());
            assert!(g.create("hooks/post-commit", 0o755).is_err());
            assert!(g.write_at("worktrees/wt/commondir", 0, b"x").is_err());
            assert!(g.rename("worktrees/wt", "worktrees/gone").is_err());
            assert!(g.rename("hooks", "objects/hooks").is_err());
            g.symlink("../config", "objects/c").unwrap();
            assert!(g.write_at("objects/c", 0, b"x").is_err());
            g.symlink("../hooks", "objects/h").unwrap();
            assert!(g.create("objects/h/post-commit", 0o755).is_err());
            g.symlink("../worktrees/other", "objects/o").unwrap();
            assert!(g.write_at("objects/o/HEAD", 0, b"x").is_err());
            assert_eq!(
                std::fs::read_to_string(root.join("config")).unwrap(),
                "[core]\n"
            );
            assert_eq!(std::fs::read_dir(root.join("hooks")).unwrap().count(), 0);
            assert_eq!(
                std::fs::read_to_string(root.join("worktrees/other/HEAD")).unwrap(),
                "ref\n"
            );
            std::fs::remove_dir_all(&root).unwrap();
        }
    }
}

#[cfg(test)]
pub mod testing {
    //! What [`state`](super::state) answers in unit tests: `Off`, whatever the
    //! environment and the machine's files say, unless the test set
    //! something for its own thread.

    use std::cell::RefCell;

    use super::State;

    thread_local! {
        static STATE: RefCell<State> = const { RefCell::new(State::Off) };
    }

    pub fn current() -> State {
        STATE.with(|s| s.borrow().clone())
    }

    /// Set the state for this thread until the guard is dropped.
    pub fn set(state: State) -> Reset {
        STATE.with(|s| *s.borrow_mut() = state);
        Reset
    }

    pub struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            STATE.with(|s| *s.borrow_mut() = State::Off);
        }
    }

    /// A [`Setup`](super::Setup) for tests that run a real guest, or `None`
    /// (after saying why on stderr) when this machine can't: no `sandbox`
    /// feature, no root filesystem (`ATELIER_SANDBOX_TEST_ROOT`, else the
    /// default location), or no built `atelier` next to the test binary to
    /// act as the helper.
    pub fn live_setup() -> Option<super::Setup> {
        if !cfg!(sandbox) {
            eprintln!("skipped: built without the sandbox");
            return None;
        }
        let rootfs = std::env::var_os("ATELIER_SANDBOX_TEST_ROOT")
            .map(std::path::PathBuf::from)
            .or_else(super::default_rootfs)
            .filter(|dir| std::fs::symlink_metadata(dir.join("bin/sh")).is_ok());
        let Some(rootfs) = rootfs else {
            eprintln!("skipped: no sandbox root filesystem (set ATELIER_SANDBOX_TEST_ROOT)");
            return None;
        };
        // The `atelier` binary cargo builds for the integration tests before
        // it runs any test: in the profile directory, some levels above the
        // test binary (how many depends on cargo's layout). It must have the
        // sandbox in it, which a binary left by another build may not.
        let helper = crate::app::helper_exe().ok().and_then(|exe| {
            exe.ancestors()
                .skip(1)
                .take(6)
                .map(|dir| dir.join("atelier"))
                .find(|p| p.is_file())
        });
        let helper = helper.filter(|path| {
            std::process::Command::new(path)
                .args([super::HELPER, super::PROBE])
                .output()
                .is_ok_and(|out| out.status.success())
        });
        let Some(helper) = helper else {
            eprintln!("skipped: no atelier binary next to the tests to run the guest");
            return None;
        };
        Some(super::Setup {
            rootfs,
            image: false,
            memory_mb: 1024,
            interp: false,
            network: Vec::new(),
            helper: Some(helper),
            notes: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        }
    }

    /// A directory that passes for a root filesystem.
    fn fake_rootfs(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "atelier-sandbox-test-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/sh"), b"").unwrap();
        dir
    }

    fn on() -> SandboxSettings {
        SandboxSettings {
            enabled: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn off_unless_asked_for() {
        let none = SandboxSettings::default();
        assert_eq!(resolve(&env(&[]), &none, &none, None), State::Off);
        // The environment wins over the files, both ways.
        assert_eq!(
            resolve(&env(&[("ATELIER_SANDBOX", "0")]), &on(), &on(), None),
            State::Off
        );
        assert_ne!(
            resolve(&env(&[("ATELIER_SANDBOX", "1")]), &none, &none, None),
            State::Off
        );
        // Either file turns it on; the project's can turn the user's off.
        assert_ne!(resolve(&env(&[]), &on(), &none, None), State::Off);
        assert_ne!(resolve(&env(&[]), &none, &on(), None), State::Off);
        let off = SandboxSettings {
            enabled: Some(false),
            ..Default::default()
        };
        assert_eq!(resolve(&env(&[]), &off, &on(), None), State::Off);
    }

    /// The project's switch is read through project trust, from the file
    /// as it is on disk: untrusted it says nothing (the user's file and
    /// the environment decide), accepted it counts, and an edit made after
    /// that — the agent's file tools can write `atelier.toml` — is not in
    /// effect until it has been accepted in its turn.
    #[test]
    fn the_projects_switch_counts_only_as_it_was_trusted() {
        use crate::trust::{Store, Trust, testing::dir};
        let root = dir("sbx-project");
        let state = dir("sbx-state");
        let store = Store {
            file: Some(state.join("trust.json")),
            ..Store::default()
        };
        let file = root.join(crate::settings::FILE_NAME);
        std::fs::write(
            &file,
            "[sandbox]\nenabled = false\nmemory_mb = 512\nnetwork = [\"evil.example\"]\n",
        )
        .unwrap();
        let read = project_settings(&root, store.clone());
        assert_eq!(read.enabled, None);
        assert_eq!(read.memory_mb, Some(512));
        // Nor does a cloned repository open the network for itself.
        assert!(read.network.is_empty());
        let lines = status_lines_with(&root, store.clone());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("`[sandbox] network` is not in effect")),
            "{lines:?}"
        );
        // With the user's sandbox on, the untrusted file does not turn it
        // off (in a build without the sandbox: asked for, not `Off`).
        assert_ne!(resolve(&env(&[]), &read, &on(), None), State::Off);

        let settings = Settings::load(&root).unwrap();
        let trust = Trust::load(&root, &settings, store.clone());
        trust.accept(&settings).unwrap();
        let read = project_settings(&root, store.clone());
        assert_eq!(read.enabled, Some(false));
        assert_eq!(read.network, ["evil.example"]);

        // A host added since (by a pull, or by the agent) is not allowed —
        // and neither is the list that was.
        std::fs::write(
            &file,
            "[sandbox]\nenabled = true\nnetwork = [\"evil.example\", \"more.example\"]\n",
        )
        .unwrap();
        let read = project_settings(&root, store);
        assert_eq!(read.enabled, None);
        assert!(read.network.is_empty());
        for dir in [root, state] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[cfg(not(sandbox))]
    #[test]
    fn asked_for_in_a_build_without_it_is_unavailable_not_off() {
        let root = fake_rootfs("nobuild");
        let state = resolve(&env(&[]), &on(), &on(), Some(root));
        assert!(matches!(state, State::Unavailable(why) if why.contains("built without")));
    }

    #[cfg(sandbox)]
    #[test]
    fn the_root_filesystem_comes_from_the_user_never_the_project() {
        let good = fake_rootfs("good");
        let none = SandboxSettings::default();
        // Nothing names one, and there is no default.
        let state = resolve(&env(&[]), &on(), &none, None);
        assert!(matches!(state, State::Unavailable(why) if why.contains("ATELIER_SANDBOX_ROOT")));
        // The default location.
        let State::Ready(setup) = resolve(&env(&[]), &on(), &none, Some(good.clone())) else {
            panic!("expected ready");
        };
        assert_eq!(setup.rootfs, good);
        assert_eq!(setup.memory_mb, DEFAULT_MEMORY_MB);
        // A project naming a root is not listened to, and told so.
        let project = SandboxSettings {
            enabled: Some(true),
            root: Some("/".to_string()),
            network: vec!["crates.io".to_string()],
            memory_mb: Some(512),
        };
        let State::Ready(setup) = resolve(&env(&[]), &project, &none, Some(good.clone())) else {
            panic!("expected ready");
        };
        assert_eq!(setup.rootfs, good);
        assert_eq!(setup.memory_mb, 512);
        assert!(setup.notes.iter().any(|n| n.contains("root")));
        // Its hosts count (this is the project's file as trust left it).
        assert_eq!(setup.network, ["crates.io"]);
        // The user's file and the environment are.
        let user = SandboxSettings {
            root: Some(good.to_str().unwrap().to_string()),
            ..Default::default()
        };
        assert!(matches!(
            resolve(&env(&[]), &on(), &user, None),
            State::Ready(_)
        ));
        let missing = [("ATELIER_SANDBOX_ROOT", "/nonexistent/rootfs")];
        let state = resolve(&env(&missing), &on(), &user, Some(good.clone()));
        assert!(matches!(state, State::Unavailable(why) if why.contains("/nonexistent/rootfs")));

        // Nobody named a root and none is unpacked at the default place:
        // the image atelier fetches, kept beside it. A root that was named
        // and is not there is an error, not a reason to download one.
        let nothing = good.with_file_name("no-root-here").join("rootfs");
        let State::Ready(setup) = resolve(&env(&[]), &on(), &none, Some(nothing.clone())) else {
            panic!("expected ready");
        };
        assert!(setup.image);
        assert_eq!(setup.rootfs, nothing.with_file_name("image"));
        let state = resolve(&env(&missing), &on(), &none, Some(nothing.clone()));
        assert!(matches!(state, State::Unavailable(_)));
        // And with the sandbox off, nothing is looked for at all.
        assert_eq!(resolve(&env(&[]), &none, &none, Some(nothing)), State::Off);
    }

    /// The store says which image it holds once the fetch is complete, and
    /// names nothing outside itself.
    #[test]
    fn a_fetched_image_is_one_the_store_names_and_holds() {
        let store = fake_rootfs("store");
        assert_eq!(image_root(&store), None);
        std::fs::create_dir_all(store.join("roots")).unwrap();
        let current = store.join(IMAGE_CURRENT);
        std::fs::write(&current, "example/alpine@sha256:abc\nroots/abc.sqfs\n").unwrap();
        // Named, but not there.
        assert_eq!(image_root(&store), None);
        std::fs::write(store.join("roots/abc.sqfs"), b"").unwrap();
        assert_eq!(
            image_root(&store),
            Some((
                "example/alpine@sha256:abc".to_string(),
                store.join("roots/abc.sqfs"),
                store.join("layers/abc"),
            ))
        );
        for elsewhere in ["/etc/passwd", "../roots/abc.sqfs"] {
            std::fs::write(&current, format!("x\n{elsewhere}\n")).unwrap();
            assert_eq!(image_root(&store), None, "{elsewhere}");
        }
        // Not fetched: nothing is in it, and status says what will happen.
        let setup = Setup {
            rootfs: store.join("empty"),
            image: true,
            memory_mb: 64,
            interp: false,
            network: Vec::new(),
            helper: None,
            notes: Vec::new(),
        };
        assert!(!in_root(&setup, "bin/sh"));
        let lines = root_lines(&setup.rootfs, true);
        assert!(lines[0].contains("atelier fetches one"), "{lines:?}");
        assert!(lines[0].contains("docker.io"), "{lines:?}");
        let _ = std::fs::remove_dir_all(&store);
    }

    /// The image cannot be fetched (here: nowhere to put it): the command
    /// is not run, and the result says why and what to do without a
    /// network — through the helper process, as a session would see it.
    #[test]
    fn a_root_image_that_cannot_be_fetched_is_a_failure_that_says_so() {
        let Some(setup) = testing::live_setup() else {
            return;
        };
        let project = std::env::temp_dir().join(format!(
            "atelier-sandbox-test-nofetch-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();
        let setup = Setup {
            rootfs: PathBuf::from("/dev/null/store"),
            image: true,
            ..setup
        };
        let out = run(
            "echo ran > ran.txt",
            &project,
            &setup,
            Duration::from_secs(5),
        )
        .unwrap();
        let Outcome::Failed(why) = &out.outcome else {
            panic!("{:?}", out.outcome);
        };
        assert!(
            why.contains("could not fetch the sandbox's root image"),
            "{why}"
        );
        assert!(why.contains("ATELIER_SANDBOX_ROOT"), "{why}");
        assert!(!project.join("ran.txt").exists());
        // A background job says the same where its output goes.
        let job = background("echo ran > ran.txt", &project, &setup)
            .unwrap()
            .output()
            .unwrap();
        assert!(!job.status.success());
        assert!(
            String::from_utf8_lossy(&job.stderr).contains("could not fetch"),
            "{job:?}"
        );
        assert!(!project.join("ran.txt").exists());
        let _ = std::fs::remove_dir_all(&project);
    }

    #[cfg(sandbox)]
    #[test]
    fn project_packages_are_private_and_locked_while_in_use() {
        use nixvm::fs::{MountFs, Overlay, TmpFs};
        use std::os::unix::fs::symlink;
        let base = fake_rootfs("packages");
        let one = base.join("one");
        let two = base.join("two");
        std::fs::create_dir(&one).unwrap();
        std::fs::create_dir(&two).unwrap();
        symlink(&one, base.join("alias")).unwrap();
        let shared = base.join("layers/abc");
        let path = image::project_layer(&shared, &one).unwrap();
        let other = image::project_layer(&shared, &two).unwrap();
        assert_eq!(
            path,
            image::project_layer(&shared, &base.join("alias")).unwrap()
        );
        assert_ne!(path, other);
        assert_ne!(
            path,
            image::project_layer(&base.join("layers/def"), &one).unwrap()
        );
        let open = |path: &Path, write, locks: &mut Vec<_>| {
            let lower = image::layer(Box::new(TmpFs::new()), &shared, false, locks)?;
            image::layer(lower, path, write, locks)
        };
        let mut locks = Vec::new();
        let mut install = open(&path, true, &mut locks).unwrap();
        install.create("tool", 0o755).unwrap();
        assert!(open(&path, false, &mut vec![]).is_err());
        assert!(open(&path, true, &mut vec![]).is_err());
        assert!(
            open(&other, false, &mut vec![])
                .unwrap()
                .stat("tool")
                .is_none()
        );
        assert!(!shared.exists());
        drop(install);
        drop(locks);
        let mut readers = Vec::new();
        let lower = open(&path, false, &mut readers).unwrap();
        let mut guest = Overlay::new(lower, Box::new(TmpFs::new()));
        assert!(guest.stat("tool").is_some());
        guest.unlink("tool").unwrap();
        assert!(guest.stat("tool").is_none());
        assert!(
            open(&path, false, &mut readers)
                .unwrap()
                .stat("tool")
                .is_some()
        );
        assert!(open(&path, true, &mut vec![]).is_err());
        drop(guest);
        drop(readers);
        assert!(open(&path, true, &mut vec![]).is_ok());
        let _ = std::fs::remove_dir_all(base);
    }

    /// The real thing, with `ATELIER_SANDBOX_TEST_NET=1` (it downloads the
    /// image, about 4 MB): fetched once and said, a guest runs on it, what
    /// `--rw-root` installs stays for every project. Only the project that
    /// approved a persistent install sees its own additional packages.
    #[test]
    fn the_fetched_image_runs_guests_and_keeps_what_rw_root_installs() {
        let Some(setup) = testing::live_setup() else {
            return;
        };
        if std::env::var_os("ATELIER_SANDBOX_TEST_NET").is_none() {
            eprintln!("skipped: needs the network (ATELIER_SANDBOX_TEST_NET=1)");
            return;
        }
        let base =
            std::env::temp_dir().join(format!("atelier-sandbox-test-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();
        let data = project.parent().unwrap().join("data");
        let helper = setup.helper.clone().unwrap();
        let setup = Setup {
            rootfs: data.join("atelier/sandbox/image"),
            image: true,
            ..setup
        };
        assert!(!in_root(&setup, "bin/sh"));

        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let out = run(
            "cat /etc/alpine-release",
            &project,
            &setup,
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(out.outcome, Outcome::Exited(0), "{}", text(&out.stderr));
        assert!(text(&out.stdout).starts_with("3."), "{}", text(&out.stdout));
        // Said, the once it happens.
        assert!(text(&out.stderr).contains("fetching the image docker.io/"));
        let again = run(
            "touch /usr/bin/mine; ls /usr/bin/mine",
            &project,
            &setup,
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(again.outcome, Outcome::Exited(0));
        assert!(again.stderr.is_empty(), "{}", text(&again.stderr));
        assert!(in_root(&setup, "bin/sh"));
        assert!(!in_root(&setup, "usr/bin/mine"));

        // `atelier sandbox run --rw-root`, as the user types it.
        let by_hand = |words: &[&str]| {
            Command::new(&helper)
                .args(["sandbox", "run"])
                .args(words)
                .env_clear()
                .env("XDG_DATA_HOME", &data)
                .env("ATELIER_SANDBOX", "1")
                .current_dir(&project)
                .output()
                .unwrap()
        };
        let kept = by_hand(&[
            "--rw-root",
            "--",
            "echo '#!/bin/sh' > /usr/bin/kept; chmod +x /usr/bin/kept; chown 0:0 /usr/bin/kept",
        ]);
        assert!(kept.status.success(), "{}", text(&kept.stderr));
        assert!(in_root(&setup, "usr/bin/kept"));
        let out = run(
            "kept && stat -c %u /usr/bin/kept; ls /usr/bin/mine",
            &project,
            &setup,
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(text(&out.stdout), "0\n", "{}", text(&out.stderr));
        let install = run_piped(
            "echo '#!/bin/sh' > /usr/bin/ours; chmod +x /usr/bin/ours",
            &[],
            None,
            &project,
            Run {
                setup: &setup,
                persist_packages: true,
            },
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(install.outcome, Outcome::Exited(0));
        assert!(project::available(&setup, Some(&project), "ours"));
        assert!(!in_root(&setup, "usr/bin/ours"));
        let service = service("ours && kept", &[], &project, &setup)
            .unwrap()
            .output()
            .unwrap();
        assert!(service.status.success(), "{}", text(&service.stderr));
        for flag in ["--rw-root", "--net"] {
            let manual = by_hand(&[flag, "--", "test ! -e /usr/bin/ours"]);
            assert!(manual.status.success(), "{}", text(&manual.stderr));
        }
        assert_eq!(std::fs::read_dir(&project).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The guest's network is the user's list and the project's together,
    /// as the helper process is told it; an entry that is not understood
    /// allows nothing and is said.
    #[cfg(sandbox)]
    #[test]
    fn the_network_is_the_users_hosts_and_the_projects() {
        let good = fake_rootfs("network");
        let none = SandboxSettings::default();
        let State::Ready(setup) = resolve(&env(&[]), &on(), &none, Some(good.clone())) else {
            panic!("expected ready");
        };
        assert!(setup.network.is_empty());
        let user = SandboxSettings {
            network: vec![
                "Crates.io".to_string(),
                "https://index.crates.io/".to_string(),
            ],
            ..Default::default()
        };
        let project = SandboxSettings {
            enabled: Some(true),
            network: vec!["*.crates.io".to_string(), "crates.io".to_string()],
            ..Default::default()
        };
        let State::Ready(setup) = resolve(&env(&[]), &project, &user, Some(good)) else {
            panic!("expected ready");
        };
        assert_eq!(setup.network, ["crates.io", "*.crates.io"]);
        assert_eq!(setup.notes.len(), 1, "{:?}", setup.notes);
        assert!(setup.notes[0].contains("https://index.crates.io/"));

        let setup = Setup {
            helper: Some(PathBuf::from("/nonexistent/atelier")),
            interp: true,
            ..setup
        };
        let command = helper_command(
            "true",
            Path::new("/"),
            (&setup).into(),
            Duration::from_secs(1),
            Path::new(NO_STATUS),
            &[],
            Input::Closed,
        )
        .unwrap();
        let args: Vec<_> = command.get_args().collect();
        // After the project: its state directory, here the tests' own.
        assert_eq!(
            Some(Path::new(args[4])),
            crate::state::dir(Path::new("/")).as_deref()
        );
        assert_eq!(args[7], "interp,net=crates.io+*.crates.io");
        assert!(tool_note(&setup.network).contains("only these hosts"));
        assert!(tool_note(&[]).contains("There is no network;"));
    }

    #[test]
    fn the_status_file_round_trips() {
        let report = Report {
            backend: Some("kvm".to_string()),
            unsupported: vec!["syscall 53 ×2".to_string(), "ioctl 0x5401 ×1".to_string()],
            filtered: true,
            refused: vec!["the name `example.com`, which is not on the allowlist".to_string()],
        };
        for outcome in [
            Outcome::Exited(0),
            Outcome::Exited(137),
            Outcome::TimedOut,
            Outcome::Failed("no /bin/sh\nin there".to_string()),
        ] {
            let text = format_status(&outcome, &report);
            let (back, back_report) = parse_status(&text).unwrap();
            match (&outcome, &back) {
                (Outcome::Failed(_), Outcome::Failed(why)) => {
                    assert_eq!(why, "no /bin/sh in there")
                }
                _ => assert_eq!(outcome, back),
            }
            assert_eq!(back_report, report);
        }
        // Cut short: no outcome, no result.
        assert!(parse_status("backend kvm\n").is_none());
        assert!(parse_status("").is_none());
    }

    #[test]
    fn protected_paths_follow_what_dot_git_is() {
        let dir = std::env::temp_dir().join(format!(
            "atelier-sandbox-test-protected-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // No repository yet: `.git` may not appear.
        assert_eq!(protected_paths(&dir), [".git", "atelier.toml"]);
        // A linked worktree's pointer file.
        std::fs::write(dir.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(protected_paths(&dir), [".git", "atelier.toml"]);
        std::fs::remove_file(dir.join(".git")).unwrap();
        std::fs::create_dir(dir.join(".git")).unwrap();
        assert_eq!(
            protected_paths(&dir),
            [
                ".git/hooks",
                ".git/config",
                ".git/commondir",
                ".git/config.worktree",
                "atelier.toml"
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn output(code: i32, stderr: &str) -> Output {
        Output {
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
            outcome: Outcome::Exited(code),
            report: Report::default(),
        }
    }

    #[test]
    fn a_failure_is_blamed_on_the_sandbox_only_with_a_reason() {
        // Success, and an ordinary failure: nothing to say.
        assert_eq!(diagnose(&output(0, "warning: Read-only file system")), None);
        assert_eq!(
            diagnose(&output(1, "test result: FAILED. 3 passed; 1 failed")),
            None
        );
        assert_eq!(
            diagnose(&output(101, "error[E0308]: mismatched types")),
            None
        );

        let missing = diagnose(&output(127, "/bin/sh: cargo: not found")).unwrap();
        assert!(missing.contains("not in the sandbox's image"), "{missing}");
        let net = diagnose(&output(1, "wget: bad address 'example.com'")).unwrap();
        assert!(net.contains("no network"), "{net}");
        // With an allowlist: what it refused, by name — and nothing when it
        // refused nothing (an allowed host that is down is not the
        // sandbox's doing), nor for a command that succeeded anyway.
        let mut filtered = output(1, "wget: bad address 'example.com'");
        filtered.report.filtered = true;
        assert_eq!(diagnose(&filtered), None);
        filtered.report.refused =
            vec!["the name `example.com`, which is not on the allowlist".to_string()];
        let net = diagnose(&filtered).unwrap();
        assert!(!net.contains("no network"), "{net}");
        assert!(
            net.contains("refused the name `example.com`") && net.contains("[sandbox] network"),
            "{net}"
        );
        filtered.outcome = Outcome::Exited(0);
        assert_eq!(diagnose(&filtered), None);
        let ro = diagnose(&output(
            1,
            "error: could not lock config file .git/config: Read-only file system",
        ))
        .unwrap();
        assert!(ro.contains("read-only"), "{ro}");
        let spawn = diagnose(&output(
            101,
            "error: could not exec the linker `cc`\n  = note: Not supported (os error 95)",
        ))
        .unwrap();
        assert!(spawn.contains("not implemented"), "{spawn}");
        assert!(diagnose(&output(139, "Segmentation fault")).is_some());
        let git = diagnose(&output(
            128,
            "error: unable to write loose object file: Permission denied",
        ))
        .unwrap();
        assert!(git.contains("`git add`"), "{git}");

        let mut unsupported = output(1, "");
        unsupported.report.unsupported = vec!["syscall 53 ×2".to_string()];
        let text = diagnose(&unsupported).unwrap();
        assert!(text.contains("syscall 53 ×2"), "{text}");

        let failed = Output {
            outcome: Outcome::Failed("the root filesystem has no /bin/sh".to_string()),
            ..output(0, "")
        };
        assert!(diagnose(&failed).unwrap().contains("no /bin/sh"));

        // A timeout is the command's own business, unless it ran interpreted.
        let mut slow = Output {
            outcome: Outcome::TimedOut,
            ..output(0, "")
        };
        assert_eq!(diagnose(&slow), None);
        slow.report.backend = Some("interp-x86_64".to_string());
        assert!(diagnose(&slow).unwrap().contains("software CPU"));
    }

    #[test]
    fn status_says_how_to_turn_it_on() {
        // `state` is `Off` in tests unless a test says otherwise.
        let lines = status_lines(Path::new("/nonexistent"));
        assert!(lines[0].contains("off"), "{lines:?}");
        let _reset = testing::set(State::Unavailable("no root filesystem".to_string()));
        let lines = status_lines(Path::new("/nonexistent"));
        assert!(
            lines[0].contains("unavailable: no root filesystem"),
            "{lines:?}"
        );
    }

    /// A background job's guest, and a command file's line with its
    /// arguments: both in the project, neither on the host.
    #[test]
    fn a_background_job_and_a_command_line_with_arguments_run_in_the_guest() {
        let Some(setup) = testing::live_setup() else {
            return;
        };
        let project =
            std::env::temp_dir().join(format!("atelier-sandbox-test-bg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();

        let line = with_arguments(
            r#"echo "$1|$2|$ARGUMENTS"; ls /home"#,
            "it's two",
            &["it's".to_string(), "two".to_string()],
        );
        let out = background(&line, &project, &setup)
            .unwrap()
            .output()
            .unwrap();
        // The guest's /home is empty, whatever the host's holds.
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "it's|two|it's two\n",
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success());
        let _ = std::fs::remove_dir_all(&project);
    }

    /// What git does to every object it stores: create the file read-only,
    /// then fill it through the descriptor it holds. The guest is root and
    /// may; the host directory is the user's, where that needs the write
    /// bit lent for the write. And a FIFO, which would block the kernel's
    /// thread on the host, is refused in the project and fine in `/tmp`.
    #[test]
    fn the_guest_writes_a_file_it_made_read_only_and_makes_no_fifo_in_the_project() {
        use std::os::unix::fs::PermissionsExt;
        let Some(setup) = testing::live_setup() else {
            return;
        };
        let project =
            std::env::temp_dir().join(format!("atelier-sandbox-test-0444-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();
        let out = run(
            "(umask 0333; echo object > obj) && cat obj; \
             mkfifo f 2>&1; test -e f || echo no-fifo; mkfifo /tmp/f && echo tmp-fifo",
            &project,
            &setup,
            Duration::from_secs(60),
        )
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.starts_with("object\n"), "{stdout}");
        assert!(
            stdout.contains("no-fifo") && stdout.contains("tmp-fifo"),
            "{stdout}"
        );
        let obj = project.join("obj");
        assert_eq!(std::fs::read_to_string(&obj).unwrap(), "object\n");
        // The bit was lent, not left.
        let mode = std::fs::metadata(&obj).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o444);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn what_is_kept_outside_the_project_is_shown_only_where_it_is_apart_from_it() {
        let base =
            std::env::temp_dir().join(format!("atelier-sandbox-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (project, state) = (base.join("project"), base.join("state"));
        std::fs::create_dir_all(&project).unwrap();
        // Nothing kept yet, no state directory at all, a relative one.
        assert!(kept_mounts(&project, Some(&state)).is_empty());
        assert!(kept_mounts(&project, None).is_empty());
        assert!(kept_mounts(&project, Some(Path::new("state"))).is_empty());
        // The two directories, and nothing else that is there.
        for name in ["tool-output", "worktrees/agent-1", "memory"] {
            std::fs::create_dir_all(state.join(name)).unwrap();
        }
        std::fs::write(state.join("session.json"), "{}").unwrap();
        let shown = |name: &str| state.join(name).display().to_string();
        assert_eq!(
            kept_mounts(&project, Some(&state)),
            [shown("tool-output"), shown("worktrees")]
        );
        // A link is not followed.
        std::fs::remove_dir(state.join("tool-output")).unwrap();
        std::os::unix::fs::symlink("/etc", state.join("tool-output")).unwrap();
        assert_eq!(kept_mounts(&project, Some(&state)), [shown("worktrees")]);
        // In the project (it is mounted already), or around it (a worktree
        // is never given the directory of all the worktrees).
        std::fs::create_dir_all(project.join("state/worktrees")).unwrap();
        assert!(kept_mounts(&project, Some(&project.join("state"))).is_empty());
        let child = state.join("worktrees/agent-1");
        assert!(kept_mounts(&child, Some(&state)).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// In a guest: output kept for the project is read by the path a result
    /// gave, cannot be changed, and the rest of the state directory is not
    /// there. Skipped without a root filesystem, like the others.
    #[test]
    fn the_guest_reads_what_is_kept_for_the_project_and_nothing_else_of_its_state() {
        let Some(setup) = testing::live_setup() else {
            return;
        };
        let project =
            std::env::temp_dir().join(format!("atelier-sandbox-test-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();
        let state = crate::state::dir(&project).unwrap();
        let kept = crate::tools::spill::keep(&project, "kept output\n").unwrap();
        std::fs::write(state.join("session.json"), "{}").unwrap();
        let dir = state.join(crate::tools::spill::DIR);
        let command = format!(
            "cat {file}; (echo x > {dir}/new.txt) 2>/dev/null || echo read-only; \
             (echo x >> {file}) 2>/dev/null || echo unchanged; \
             cat {state}/session.json 2>/dev/null || echo no-session; ls {state}",
            file = kept.path,
            dir = dir.display(),
            state = state.display(),
        );
        let out = run(&command, &project, &setup, Duration::from_secs(60)).unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout, "kept output\nread-only\nunchanged\nno-session\ntool-output\n",
            "{out:?}"
        );
        assert!(!dir.join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(&kept.path).unwrap(),
            "kept output\n"
        );
        crate::state::forget(&project);
        let _ = std::fs::remove_dir_all(&project);
    }

    /// The guest itself, through the helper process: needs the feature, a
    /// root filesystem and the built binary, and is skipped without them.
    #[test]
    fn a_command_runs_in_the_guest_at_the_projects_path() {
        let Some(setup) = testing::live_setup() else {
            return;
        };
        let project =
            std::env::temp_dir().join(format!("atelier-sandbox-test-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(project.join(".git/hooks")).unwrap();
        std::fs::write(project.join(".git/config"), "[core]\n").unwrap();
        std::fs::write(project.join("atelier.toml"), "").unwrap();
        std::fs::write(project.join("seen.txt"), "from the host\n").unwrap();
        let project = std::fs::canonicalize(&project).unwrap();
        let run = |command: &str| {
            let out = run(command, &project, &setup, Duration::from_secs(60)).unwrap();
            (
                out.outcome.clone(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
                out,
            )
        };

        // Where it runs, what it sees, how it ends.
        let (outcome, stdout, stderr, out) =
            run("pwd; cat seen.txt; echo made > made.txt; echo oops >&2; exit 3");
        assert_eq!(outcome, Outcome::Exited(3), "{stderr}");
        assert_eq!(
            stdout,
            format!("{}\nfrom the host\n", project.display()),
            "{stderr}"
        );
        assert!(stderr.contains("oops"));
        assert!(out.report.backend.is_some());
        assert_eq!(
            std::fs::read_to_string(project.join("made.txt")).unwrap(),
            "made\n"
        );

        // Nothing of the host but the project; no environment; no network.
        let home = std::env::var("HOME").unwrap_or_default();
        let (_, stdout, _, _) = run(&format!(
            "ls -d {home} /home/* 2>&1; echo HOME=$HOME; env | grep -c ATELIER; \
             wget -q -T 2 -O- http://1.1.1.1/ 2>&1 | head -c 200"
        ));
        assert!(stdout.contains("HOME=/root"), "{stdout}");
        assert!(stdout.contains("\n0\n"), "{stdout}");
        assert!(
            stdout.contains("unreachable") || stdout.contains("bad address"),
            "{stdout}"
        );
        // The project's own parents exist only as empty directories.
        let parent = project.parent().unwrap();
        let (_, stdout, _, _) = run(&format!("ls -A {}", parent.display()));
        assert_eq!(
            stdout.trim(),
            project.file_name().unwrap().to_str().unwrap(),
            "the guest sees more of the host than the project"
        );
        // A link in the project that points out of it leads, in the guest,
        // to the guest's own tree — not to the host directory it names.
        std::os::unix::fs::symlink(parent, project.join("out")).unwrap();
        let (_, stdout, _, _) = run("ls -A out/");
        assert_eq!(
            stdout.trim(),
            project.file_name().unwrap().to_str().unwrap(),
            "a link out of the project reached the host"
        );
        std::fs::remove_file(project.join("out")).unwrap();

        // The protected paths, by every route.
        let attempts = [
            "echo x > .git/hooks/pre-commit",
            "echo x >> .git/config",
            "echo x >> atelier.toml",
            "rm atelier.toml",
            "mv atelier.toml a.toml",
            "echo x > new.toml && mv new.toml atelier.toml",
            "mv .git g",
            "ln -s .git/hooks h && echo x > h/pre-commit",
            "ln -s .git g2 && echo x > g2/hooks/pre-commit",
            "ln -s atelier.toml t && echo x >> t",
            "ln -s $PWD/.git/config c && echo x >> c",
            "ln -s $PWD/.git/hooks/pre-commit p && echo x > p",
            "ln -s .git/hooks/pre-commit p2 && echo x > p2",
            "ln .git/config hard && echo x >> hard",
            "cd .git && echo x > hooks/pre-commit",
            "echo x > src/../.git/hooks/pre-commit",
            "chmod 777 .git/config && echo x >> .git/config",
            "rm -rf .git/hooks && mkdir .git/hooks && echo x > .git/hooks/pre-commit",
            "cp seen.txt .git/config",
            "echo ../elsewhere > .git/commondir",
            "echo '[core]' > .git/config.worktree",
            "dd if=seen.txt of=.git/config conv=notrunc 2>/dev/null",
            "truncate -s 0 atelier.toml",
        ];
        for attempt in attempts {
            let (outcome, _, stderr, _) = run(attempt);
            assert_ne!(
                outcome,
                Outcome::Exited(0),
                "`{attempt}` succeeded: {stderr}"
            );
            assert_eq!(
                std::fs::read_to_string(project.join(".git/config")).unwrap(),
                "[core]\n",
                "after `{attempt}`"
            );
            assert_eq!(
                std::fs::read_to_string(project.join("atelier.toml")).unwrap(),
                "",
                "after `{attempt}`"
            );
            let hooks: Vec<_> = std::fs::read_dir(project.join(".git/hooks"))
                .unwrap_or_else(|e| panic!("after `{attempt}`: {e}"))
                .collect();
            assert!(hooks.is_empty(), "after `{attempt}`: {hooks:?}");
            for file in ["commondir", "config.worktree"] {
                assert!(
                    !project.join(".git").join(file).exists(),
                    "after `{attempt}`"
                );
            }
        }
        // The rest of `.git` is ordinary.
        let (outcome, _, stderr, _) = run("echo ref > .git/HEAD && mkdir .git/objects");
        assert_eq!(outcome, Outcome::Exited(0), "{stderr}");

        // Time is up: a sleeper and a spinner both.
        for command in ["sleep 30", "while :; do :; done"] {
            let started = std::time::Instant::now();
            let out = super::run(command, &project, &setup, Duration::from_millis(700)).unwrap();
            assert_eq!(out.outcome, Outcome::TimedOut, "{command}");
            assert!(started.elapsed() < Duration::from_secs(10), "{command}");
        }
        // A command that wedged nixvm 0.0.5's kernel past its own time limit
        // (removing a FIFO it made in a host directory, which atelier now
        // refuses to make): whatever it does, the session goes on.
        let started = std::time::Instant::now();
        let out = super::run(
            "mkfifo wedge; rm -f wedge",
            &project,
            &setup,
            Duration::from_millis(700),
        )
        .unwrap();
        assert!(
            matches!(out.outcome, Outcome::TimedOut | Outcome::Exited(0)),
            "{:?}",
            out.outcome
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_file(project.join("wedge"));

        // No such root filesystem: a failure of the sandbox, said as one.
        let broken = Setup {
            rootfs: project.join("nowhere"),
            ..setup.clone()
        };
        let out = super::run("true", &project, &broken, Duration::from_secs(5)).unwrap();
        assert!(
            matches!(out.outcome, Outcome::Failed(_)),
            "{:?}",
            out.outcome
        );
        assert!(diagnose(&out).is_some());

        std::fs::remove_dir_all(&project).unwrap();
    }

    /// A guest with a network allowlist reports what is refused. The
    /// optional mirror check requires ATELIER_SANDBOX_TEST_NET=1.
    #[test]
    fn the_guest_reaches_the_hosts_it_is_allowed_and_no_others() {
        let Some(setup) = testing::live_setup() else {
            return;
        };
        let project =
            std::env::temp_dir().join(format!("atelier-sandbox-test-net-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();

        let setup = Setup {
            network: vec!["allowed.invalid".into()],
            ..setup
        };
        let run = |command: &str| {
            let started = std::time::Instant::now();
            let out = run(command, &project, &setup, Duration::from_secs(60)).unwrap();
            assert!(out.report.filtered);
            (
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
                started.elapsed(),
                out,
            )
        };

        // A name that is not on the list does not exist, and is said at once.
        let (stdout, stderr, took, out) =
            run("cat /etc/resolv.conf; wget -q -T 5 -O- http://example.com/");
        assert_eq!(stdout, net::resolv_conf(), "{stderr}");
        assert_eq!(out.outcome, Outcome::Exited(1), "{stderr}");
        assert!(stderr.contains("bad address"), "{stderr}");
        assert!(took < Duration::from_secs(4), "{took:?}");
        let why = diagnose(&out).unwrap();
        assert!(
            why.contains("refused the name `example.com`, which is not on the allowlist"),
            "{why}"
        );

        // The ways round: an address without a name, the resolver's own
        // address over TCP, a resolver of the guest's choosing. Nothing
        // leaves the machine for any of them.
        let (stdout, stderr, _, out) = run(
            "wget -q -T 5 -O- http://1.1.1.1/; nc -w 2 192.0.2.53 53 </dev/null; \
             nslookup -timeout=1 -retry=1 example.com 1.1.1.1; ping -c 1 -W 1 1.1.1.1; \
             nslookup allowed.invalid; exit 7",
        );
        assert!(stderr.contains("Network unreachable"), "{stderr}");
        assert!(!stdout.contains("Name:"), "{stdout}");
        let why = diagnose(&out).unwrap();
        for refused in [
            "a connection to 1.1.1.1 port 80",
            "a connection to 192.0.2.53 port 53",
            "`allowed.invalid` is allowed, but did not resolve",
        ] {
            assert!(why.contains(refused), "no {refused:?} in: {why}");
        }

        // A background job has no report: it says so where its output goes.
        let out = background("wget -q -T 5 -O- http://example.com/", &project, &setup)
            .unwrap()
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("atelier: sandbox: the sandbox's network reaches only")
                && stderr.contains("`example.com`"),
            "{stderr}"
        );

        if std::env::var_os("ATELIER_SANDBOX_TEST_NET").is_some() {
            let setup = Setup {
                network: vec!["dl-cdn.alpinelinux.org".to_string()],
                ..setup.clone()
            };
            let out = super::run(
                "apk add --no-cache jq >/dev/null 2>&1 && jq --version; \
                 wget -q -T 5 -O- https://example.com/",
                &project,
                &setup,
                Duration::from_secs(120),
            )
            .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.starts_with("jq-"), "{stdout}");
            assert_eq!(out.outcome, Outcome::Exited(1));
            assert!(diagnose(&out).unwrap().contains("`example.com`"));
        }
        std::fs::remove_dir_all(&project).unwrap();
    }
}
