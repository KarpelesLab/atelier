//! In-process Azusa jobs. The last copy of a registry's worker tools stops
//! its own guests. A background thread never holds the registry itself.
//! Job IDs refer to runs. Only successful edits produce a durable Git ref.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::rpc::lock;
use crate::tools::bash::Audience;

const MAX_HISTORY: usize = 64;
const PROGRESS_BYTES: usize = 4096;
const POLL: Duration = Duration::from_millis(100);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

static NEXT: AtomicU64 = AtomicU64::new(1);
static JOBS: Mutex<Vec<Arc<Job>>> = Mutex::new(Vec::new());

pub(super) struct Supervisor {
    owner: u64,
    max_background: usize,
}

pub(super) struct Request {
    pub project: PathBuf,
    pub root: PathBuf,
    pub kind: String,
    pub task: String,
    pub from: Option<String>,
}

struct Job {
    owner: u64,
    project: PathBuf,
    background: bool,
    started: Instant,
    state: Mutex<Snapshot>,
    done: Condvar,
}

struct Snapshot {
    id: String,
    kind: String,
    from: Option<String>,
    task: String,
    status: &'static str,
    elapsed: Duration,
    progress: String,
    report: Option<String>,
    worker_id: Option<String>,
    told: Option<Audience>,
}

impl Snapshot {
    fn summary(&self) -> String {
        let mut text = format!(
            "{} {} {} {}s",
            self.id,
            self.status,
            self.kind,
            self.elapsed.as_secs()
        );
        if let Some(id) = &self.from {
            text.push_str(&format!(" from {id}"));
        }
        if let Some(id) = &self.worker_id {
            text.push_str(&format!(" worker {id}"));
        }
        text
    }

    fn preview(&self) -> String {
        format!("{}  {}", self.summary(), self.task)
    }

    fn detail(&self) -> String {
        let output = self.report.as_ref().unwrap_or(&self.progress);
        format!("{}\n{output}", self.preview())
    }
}

impl Supervisor {
    pub(super) fn new(max_background: usize) -> Self {
        Self {
            owner: NEXT.fetch_add(1, Ordering::Relaxed),
            max_background,
        }
    }

    pub(super) fn submit(
        &self,
        request: Request,
        background: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<String> {
        ensure!(!stop(), "worker cancelled");
        let id = format!(
            "job-{:016x}{:016x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let job = Arc::new(Job {
            owner: self.owner,
            project: request.project.clone(),
            background,
            started: Instant::now(),
            state: Mutex::new(Snapshot {
                id: id.clone(),
                kind: request.kind.clone(),
                from: request.from.clone(),
                task: request
                    .task
                    .chars()
                    .take(120)
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect(),
                status: "running",
                elapsed: Duration::ZERO,
                progress: String::new(),
                report: None,
                worker_id: None,
                told: None,
            }),
            done: Condvar::new(),
        });
        {
            let mut jobs = lock(&JOBS);
            let mine = |j: &&Arc<Job>| j.owner == self.owner;
            if background {
                let running = jobs
                    .iter()
                    .filter(mine)
                    .filter(|j| j.background && j.running())
                    .count();
                ensure!(
                    running < self.max_background,
                    "Azusa background job limit reached ({}). Use vm_git jobs, wait or cancel, or run in the foreground.",
                    self.max_background
                );
            }
            // Keep the most recent finished jobs for inspection. Never prune
            // a running job or revoke a Git result when its report expires.
            if jobs.iter().filter(mine).count() >= MAX_HISTORY
                && let Some(i) = jobs
                    .iter()
                    .position(|j| j.owner == self.owner && !j.running())
            {
                jobs.remove(i);
            }
            jobs.push(job.clone());
        }
        if !background {
            return job.execute(request, stop);
        }

        let worker = job.clone();
        let spawn = std::thread::Builder::new().name(id.clone()).spawn(move || {
            let _ = worker.execute(request, &mut || false);
        });
        if let Err(error) = spawn {
            lock(&JOBS).retain(|j| !Arc::ptr_eq(j, &job));
            return Err(error).context("starting Azusa worker thread");
        }
        Ok(format!(
            "{id} started. Use vm_git jobs, wait or cancel with this job id. Review any returned worker id separately."
        ))
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        stop_matching(|job| job.owner == self.owner);
    }
}

impl Job {
    fn running(&self) -> bool {
        lock(&self.state).report.is_none()
    }

    fn describe(&self, render: fn(&Snapshot) -> String) -> String {
        let mut state = lock(&self.state);
        if state.report.is_none() {
            state.elapsed = self.started.elapsed();
        }
        render(&state)
    }

    fn cancel(&self) {
        let mut state = lock(&self.state);
        if state.report.is_none() {
            state.status = "cancelling";
        }
    }

    fn wait(&self, timeout: Duration, stop: &mut dyn FnMut() -> bool) -> Result<()> {
        let start = Instant::now();
        while self.running() && start.elapsed() < timeout {
            ensure!(
                !stop(),
                "wait interrupted, use vm_git cancel to stop the job"
            );
            let delay = POLL.min(timeout.saturating_sub(start.elapsed()));
            drop(
                self.done
                    .wait_timeout_while(lock(&self.state), delay, |s| s.report.is_none()),
            );
        }
        Ok(())
    }

    fn execute(&self, req: Request, stop: &mut dyn FnMut() -> bool) -> Result<String> {
        let task = match req.kind.as_str() {
            "claude" | "codex" => format!(
                "Work in the local Git copy. Do not fetch, pull, push or add remotes. Commit your changes and report the tests run and any limitations.\n\n{}",
                req.task
            ),
            _ => req.task,
        };
        let mut cancelled = || {
            if stop() {
                self.cancel();
            }
            lock(&self.state).status == "cancelling"
        };
        let mut progress = |chunk: &str| {
            let mut state = lock(&self.state);
            let tail = &mut state.progress;
            if !tail.is_empty() && !tail.ends_with('\n') {
                tail.push('\n');
            }
            tail.push_str(chunk);
            if tail.len() > PROGRESS_BYTES {
                tail.drain(..tail.ceil_char_boundary(tail.len() - PROGRESS_BYTES));
            }
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            super::launch(
                &req.project,
                &req.root,
                &req.kind,
                &task,
                req.from.as_deref(),
                &mut cancelled,
                &mut progress,
            )
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Azusa worker thread panicked")));
        let mut state = lock(&self.state);
        state.elapsed = self.started.elapsed();
        let report = match result {
            Ok(result) => {
                state.status = "completed";
                state.worker_id = result.worker_id;
                state.report = Some(result.report.clone());
                Ok(result.report)
            }
            Err(error) => {
                state.status = if state.status == "cancelling" {
                    "cancelled"
                } else {
                    "failed"
                };
                state.report = Some(format!("{error:#}"));
                Err(error)
            }
        };
        self.done.notify_all();
        report
    }
}

fn stop_matching(matches: impl Fn(&Job) -> bool) {
    let jobs: Vec<_> = lock(&JOBS).extract_if(.., |j| matches(j)).collect();
    for job in &jobs {
        job.cancel();
    }
    let start = Instant::now();
    for job in jobs {
        let remaining = SHUTDOWN_GRACE.saturating_sub(start.elapsed());
        let _ = job.wait(remaining, &mut || false);
    }
}

/// Process exit paths, including watchdogs which skip normal destructors.
pub(crate) fn shutdown() {
    stop_matching(|_| true);
}

/// Lightweight count for the idle prompt and exit warning.
pub(crate) fn active(project: &Path) -> usize {
    let path = project.canonicalize().ok();
    lock(&JOBS)
        .iter()
        .filter(|j| j.project == path.as_deref().unwrap_or(project) && j.running())
        .count()
}

fn find(project: &Path, id: &str) -> Result<Arc<Job>> {
    lock(&JOBS)
        .iter()
        .find(|job| job.project == project && lock(&job.state).id == id)
        .cloned()
        .context("unknown or expired job id in this project, use vm_git jobs")
}

pub(super) fn inspect(
    project: &Path,
    action: &str,
    id: Option<&str>,
    wait_ms: Option<u64>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<String> {
    if action == "jobs" && id.is_none() {
        let rows: Vec<_> = lock(&JOBS)
            .iter()
            .rev()
            .filter(|j| j.project == project)
            .map(|j| j.describe(Snapshot::preview))
            .collect();
        return Ok(if rows.is_empty() {
            "No Azusa jobs in this project.".into()
        } else {
            rows.join("\n")
        });
    }
    let job = find(project, id.context("expected job id")?)?;
    match action {
        "jobs" => {}
        "cancel" => job.cancel(),
        "wait" => {
            let ms = wait_ms.unwrap_or(10_000);
            ensure!(ms <= 120_000, "wait_ms cannot exceed 120000");
            job.wait(Duration::from_millis(ms), stop)?;
        }
        _ => bail!("unknown worker job action"),
    }
    Ok(job.describe(Snapshot::detail))
}

/// One notice per audience. Guest output is untrusted and only read via the
/// normal tool gate, never injected into the next prompt as a user message.
pub(crate) fn notices(project: &Path, audience: Audience) -> Vec<(String, bool)> {
    let path = project.canonicalize().ok();
    let jobs = lock(&JOBS);
    let mut notices = Vec::new();
    for job in jobs
        .iter()
        .filter(|j| j.background && j.project == path.as_deref().unwrap_or(project))
    {
        let mut state = lock(&job.state);
        if state.report.is_none()
            || state.told == Some(Audience::Model)
            || state.told == Some(audience)
        {
            continue;
        }
        notices.push((state.summary(), state.told.is_some()));
        state.told = Some(audience);
    }
    notices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_and_reports_are_project_scoped_and_discarded_with_the_session() {
        let supervisor = Supervisor::new(1);
        let project = std::env::temp_dir().join("atelier-worker-notice");
        let unrelated = project.join("other");
        let started = supervisor
            .submit(
                Request {
                    project: project.clone(),
                    // A repository at the filesystem root is rejected before
                    // spawning a VM. No external software or login is required.
                    root: PathBuf::from("/"),
                    kind: "test".into(),
                    task: "sensitive-command".into(),
                    from: None,
                },
                true,
                &mut || false,
            )
            .unwrap();
        let id = started.split_whitespace().next().unwrap();
        let report = inspect(&project, "wait", Some(id), None, &mut || false).unwrap();
        assert!(report.contains(" failed test ") && report.contains("sensitive-command"));
        assert!(inspect(&unrelated, "cancel", Some(id), None, &mut || false).is_err());
        assert!(notices(&unrelated, Audience::Model).is_empty());
        let shown = notices(&project, Audience::User);
        assert_eq!(shown.len(), 1);
        assert!(!shown[0].1);
        assert!(shown[0].0.contains(id));
        assert!(!shown[0].0.contains("sensitive-command"));
        assert!(notices(&project, Audience::User).is_empty());
        let told = notices(&project, Audience::Model);
        assert_eq!(told, [(shown[0].0.clone(), true)]);
        assert!(notices(&project, Audience::Model).is_empty());
        drop(supervisor);
        assert!(find(&project, id).is_err());
    }
}
