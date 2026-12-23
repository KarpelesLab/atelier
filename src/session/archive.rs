//! Indexed conversations. Keep immutable message and file contents by hash so
//! recording a checkpoint never copies all preceding turns again.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::provider::Message;

pub(crate) mod rewind;
pub(crate) mod worktree;
use rewind::Edit;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Position {
    /// Content address of the native message list and summary.
    pub native: Option<String>,
    /// External session id and inclusive last turn/message id.
    pub thread: Option<String>,
    pub through: Option<String>,
    /// The first prompt must open a separate copy in the vendor store.
    pub fork: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Checkpoint {
    pub prompt: String,
    pub before: Position,
    pub edits: Vec<Edit>,
    #[serde(default)]
    pub incomplete: bool,
    /// A bounded observation could cover only part of the worktree.
    #[serde(default)]
    pub partial: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Info {
    pub id: String,
    pub title: String,
    pub backend: String,
    pub updated_ms: u64,
    pub parent: Option<String>,
    pub turns: usize,
}

impl Info {
    pub fn line(&self) -> String {
        format!(
            "{}  {:<7}  {:>3} turns  {}",
            self.id,
            self.backend,
            self.turns,
            clean(&self.title)
        )
    }
}

pub fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(100).collect()
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Book {
    pub info: Info,
    pub position: Position,
    pub points: Vec<Checkpoint>,
}

fn id() -> String {
    crate::cli_bridge::new_uuid().replace('-', "")[..16].to_owned()
}

impl Book {
    pub fn new(backend: &str, title: &str) -> Self {
        Self {
            info: Info {
                id: id(),
                title: clean(title),
                backend: backend.into(),
                updated_ms: 0,
                parent: None,
                turns: 0,
            },
            position: Position::default(),
            points: vec![],
        }
    }

    pub fn branch(&mut self, title: &str) {
        self.info.parent = Some(std::mem::replace(&mut self.info.id, id()));
        self.info.title = clean(&format!("{title} · {}", self.info.title));
        self.position.fork = self.position.thread.is_some();
    }
}

#[derive(Serialize, Deserialize)]
struct Native {
    summary: Option<String>,
    messages: Vec<String>,
}

pub(crate) struct Archive(PathBuf);

fn digest(bytes: &[u8]) -> String {
    crate::update::hex(&purecrypto::hash::sha256(bytes))
}

fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing archive directory")?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let tmp = dir.join(format!(".{}.tmp", id()));
    let mut file = fs::File::create_new(&tmp)?;
    file.write_all(bytes)
        .and_then(|_| fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(tmp);
        })
        .with_context(|| format!("writing {}", path.display()))
}

impl Archive {
    pub fn at(root: &Path) -> Result<Self> {
        let dir = crate::state::dir(root).context(super::NOWHERE)?;
        // Distinguish project paths that map to the same legacy slug.
        let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let key = digest(root.as_os_str().as_encoded_bytes());
        Ok(Self(dir.join("conversations").join(&key[..16])))
    }

    fn put(&self, bytes: &[u8]) -> Result<String> {
        let key = digest(bytes);
        let path = self.0.join("objects").join(&key);
        if !path.is_file() {
            atomic(&path, bytes)?;
        }
        Ok(key)
    }

    fn get(&self, key: &str) -> Result<Vec<u8>> {
        ensure!(valid(key, 64), "invalid conversation object");
        let bytes = fs::read(self.0.join("objects").join(key))
            .with_context(|| format!("reading conversation object {key}"))?;
        ensure!(digest(&bytes) == key, "damaged conversation object {key}");
        Ok(bytes)
    }

    pub fn store_native(&self, summary: Option<String>, history: &[Message]) -> Result<String> {
        let messages = history
            .iter()
            .map(|m| self.put(&serde_json::to_vec(m)?))
            .collect::<Result<_>>()?;
        self.put(&serde_json::to_vec(&Native { summary, messages })?)
    }

    pub fn native(&self, key: &str) -> Result<super::SessionData> {
        let stored: Native = serde_json::from_slice(&self.get(key)?)?;
        let messages = stored
            .messages
            .iter()
            .map(|m| Ok(serde_json::from_slice(&self.get(m)?)?))
            .collect::<Result<_>>()?;
        Ok(super::SessionData {
            summary: stored.summary,
            messages,
        })
    }

    fn current(&self, backend: &str) -> PathBuf {
        self.0.join(match backend {
            "claude" => "current-claude",
            "codex" => "current-codex",
            "local" => "current-local",
            _ => "current-native",
        })
    }

    pub fn latest(&self, backend: &str) -> Result<Option<String>> {
        match fs::read_to_string(self.current(backend)) {
            Ok(id) => Ok(Some(id)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("reading the current conversation ID"),
        }
    }

    pub fn reset(&self, backend: &str) -> Result<()> {
        match fs::remove_file(self.current(backend)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => Ok(result?),
        }
    }

    pub fn save(&self, book: &mut Book) -> Result<()> {
        book.info.turns = book.points.len();
        book.info.updated_ms = std::time::UNIX_EPOCH.elapsed()?.as_millis() as u64;
        ensure!(valid(&book.info.id, 16), "invalid session id");
        let file = self.0.join(format!("{}.json", book.info.id));
        atomic(&file, &serde_json::to_vec(book)?)?;
        atomic(&self.current(&book.info.backend), book.info.id.as_bytes())
    }

    pub fn load(&self, id: &str) -> Result<Book> {
        ensure!(valid(id, 16), "use a session ID from /sessions");
        let path = self.0.join(format!("{id}.json"));
        let book: Book = serde_json::from_slice(
            &fs::read(path).with_context(|| format!("cannot open session {id}"))?,
        )?;
        ensure!(book.info.id == id, "saved session ID mismatch");
        Ok(book)
    }

    /// Forget conversation `id`: it is no longer listed, and can no longer
    /// be resumed. `false` when there was none. Where it was the one a
    /// backend would continue, that backend has none to continue. The
    /// messages and file contents it referred to stay in the store, which
    /// conversations share (a fork holds its parent's).
    pub fn remove(&self, id: &str) -> Result<bool> {
        ensure!(valid(id, 16), "use a session ID from /sessions");
        match fs::remove_file(self.0.join(format!("{id}.json"))) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            result => result.with_context(|| format!("removing session {id}"))?,
        }
        // One name per file of `current`.
        for backend in ["claude", "codex", "local", "openai"] {
            if self.latest(backend)?.as_deref() == Some(id) {
                self.reset(backend)?;
            }
        }
        Ok(true)
    }

    pub fn list(&self) -> Result<Vec<Info>> {
        let mut entries = vec![];
        let dir = match fs::read_dir(&self.0) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
            dir => dir?,
        };
        for file in dir {
            let name = file?.file_name();
            if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".json"))
                && let Ok(book) = self.load(id)
            {
                entries.push(book.info);
            }
        }
        entries.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
        Ok(entries)
    }
}

fn valid(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn list_command(args: &[String]) -> Result<u8> {
    let sessions = Archive::at(&std::env::current_dir()?)?.list()?;
    match args {
        [] => {
            for session in sessions {
                println!("{}", session.line());
            }
        }
        [flag] if flag == "--json" => println!("{}", serde_json::to_string(&sessions)?),
        [flag] if matches!(flag.as_str(), "-h" | "--help") => {
            println!("atelier sessions [--json]\natelier --resume ID | --fork ID")
        }
        _ => anyhow::bail!("usage: atelier sessions [--json]"),
    }
    Ok(0)
}
