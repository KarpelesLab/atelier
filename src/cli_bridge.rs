//! Line-oriented child processes and the tool relay shared by CLI backends.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::agent::Ui;
use crate::permissions;

#[cfg(unixlike)]
pub mod host;

/// Keep this much of the child's stderr for error messages.
const STDERR_TAIL: usize = 4096;

/// What the bridge's event loop receives.
pub enum Incoming {
    /// One line of the child's stdout.
    Line(String),
    /// The child's stdout closed: it exited.
    Closed,
    /// The CLI called one of atelier's tools.
    #[cfg(unixlike)]
    Call(host::ToolRequest),
}

/// Runs atelier's tools for a CLI: the session's tool registry and approval
/// policy, driven with the interface of whichever loop receives the call.
pub trait ToolHost {
    /// Whether a call the CLI wants to make with one of its own tools may
    /// run, under the session's permission rules and mode — asking the user
    /// when they say to. `Err` is the reason given to the CLI.
    fn permit(&mut self, req: permissions::Request, ui: &mut dyn Ui) -> Result<(), String>;
    /// Run tool `name` (asking approval if its policy says so), returning
    /// its output and whether it succeeded.
    fn call(
        &mut self,
        name: &str,
        arguments: Value,
        ui: &mut dyn Ui,
    ) -> (crate::tools::ToolOutput, bool);
}

pub struct Process {
    pub child: Child,
    name: &'static str,
    stdin: Option<ChildStdin>,
    pub incoming: Receiver<Incoming>,
    stderr: Arc<Mutex<String>>,
}

impl Process {
    pub fn spawn(
        cmd: &mut Command,
        name: &'static str,
        tx: Sender<Incoming>,
        incoming: Receiver<Incoming>,
    ) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().context("missing child stdout")?);
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { break };
                if tx.send(Incoming::Line(line)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Incoming::Closed);
        });
        // Drain stderr in the background so the child can't block on a full
        // pipe; keep the tail for error reports.
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let sink = Arc::clone(&stderr);
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut s = sink.lock().unwrap_or_else(|e| e.into_inner());
                    s.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if s.len() > STDERR_TAIL {
                        let cut = s.len() - STDERR_TAIL;
                        let cut = (cut..s.len()).find(|&i| s.is_char_boundary(i)).unwrap_or(0);
                        s.drain(..cut);
                    }
                }
            });
        }
        Ok(Self {
            child,
            name,
            stdin,
            incoming,
            stderr,
        })
    }

    pub fn write(&mut self, v: &Value) -> Result<()> {
        let stdin = self.stdin.as_mut().context("child stdin closed")?;
        stdin
            .write_all(format!("{v}\n").as_bytes())
            .and_then(|_| stdin.flush())
            .with_context(|| format!("writing to {}{}", self.name, self.stderr_note()))
    }

    /// Closing stdin gives a server a chance to flush its transcript and
    /// release the thread for an immediate resume. Drop still reaps a
    /// child that ignores EOF.
    pub fn close(&mut self) {
        self.stdin.take();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    pub fn stderr_note(&self) -> String {
        let s = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        let s = s.trim();
        if s.is_empty() {
            String::new()
        } else {
            format!(": {s}")
        }
    }
}

impl Drop for Process {
    /// The backend decides when it is safe to end its child process.
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A random (v4-format) uuid, without pulling in a crate: std's per-instance
/// random hasher keys, mixed with a counter and the clock.
pub(crate) fn new_uuid() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let word = || {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        h.write_u128(nanos);
        h.finish()
    };
    let n = (u128::from(word()) << 64) | u128::from(word());
    // Version 4, RFC 4122 variant.
    let n = (n & !(0xf << 76) | (0x4 << 76)) & !(0x3 << 62) | (0x2 << 62);
    let h = format!("{n:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}
