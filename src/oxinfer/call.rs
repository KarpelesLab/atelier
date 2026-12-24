//! What the oxinfer tools share: the server and model a call runs on, the
//! approval a download needs, and the files they read and write in the
//! project.
//!
//! A call's model is the one its `model` argument names, else
//! [`Server::model_for`]'s — which only ever picks a model the cluster has.
//! So a download happens only for a model somebody named; such a call asks
//! first ([`needs_download`]), and its prompt says which model and how big
//! ([`signal`]). A call that runs without the approval ([`ready`]) is
//! refused, so calling the tool directly cannot skip the prompt.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use super::{Kind, Server};
use crate::settings::{OxinferSettings, Settings};
use crate::tools::ToolCtx;
use crate::tools::change::Side;

/// How long a request that runs a model may take: a long recording to
/// transcribe, or a model to download and load first.
pub const LONG: Duration = Duration::from_secs(30 * 60);

/// The largest file a tool sends to the server.
pub const MAX_UPLOAD: u64 = 512 * 1024 * 1024;

/// `[oxinfer]` as it applies in the project at `root`: the project's
/// table, when the project is trusted and has one, else the user's.
pub fn settings(root: &Path) -> OxinferSettings {
    // A broken atelier.toml was reported at startup; here it is no table.
    let project = Settings::load(root).unwrap_or_default();
    let store = crate::trust::Store::from_env();
    let trust = crate::trust::Trust::load(root, &project, store);
    let user = Settings::load_user().unwrap_or_default();
    trust.layered(&project, &user).oxinfer
}

/// The server and model a call runs on.
pub struct Target {
    pub server: Server,
    pub model: String,
    /// Some member of the cluster has the model: no download.
    pub present: bool,
}

/// The `model` argument, when there is one.
pub fn model_arg(args: &Value) -> Option<&str> {
    args.get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

/// Resolve the server and the model of `kind` for a call with `args`.
pub fn target(root: &Path, kind: Kind, args: &Value) -> Result<Target> {
    let settings = settings(root);
    let server = super::server(&settings)?;
    let model = match model_arg(args) {
        Some(model) => model.to_string(),
        None => server.model_for(kind, &settings)?,
    };
    let present = server.has_model(&model)?;
    Ok(Target {
        server,
        model,
        present,
    })
}

/// Whether the call would download its model: what a tool's
/// `requires_approval_in` answers. When it would, what the prompt should
/// say is kept for [`signal`]. A call that cannot resolve its model asks
/// nothing — it fails, saying why, when it runs; so does one with a key
/// that may not download (see [`ready`]).
pub fn needs_download(tool: &str, kind: Kind, root: &Path, args: &Value) -> bool {
    let Ok(target) = target(root, kind, args) else {
        return false;
    };
    if target.present || !target.server.admin() {
        return false;
    }
    let size = download_size(&target.server, &target.model);
    // A catalog preset whose files are all cached: nothing to fetch.
    if size.is_some_and(|gb| gb <= 0.0) {
        return false;
    }
    let note = format!(
        "{} is not on {} yet: this downloads it{}",
        target.model,
        target.server.label(),
        size.map(|gb| format!(" ({gb:.1} GB)"))
            .unwrap_or_else(|| " (a size the catalog does not know)".to_string())
    );
    let mut notes = lock_notes();
    // Only the last few calls matter: the prompt follows right after.
    if notes.len() >= 16 {
        notes.clear();
    }
    notes.insert(note_key(tool, args), note);
    true
}

/// The target of a call about to run: refused when it would download its
/// model without the user's approval, or with a key that may not.
pub fn ready(ctx: &ToolCtx, kind: Kind, args: &Value) -> Result<Target> {
    let target = target(ctx.project_root, kind, args)?;
    if !target.present {
        if !target.server.admin() {
            bail!(
                "{} is not on {}, and this key may not download models: name one it has, \
                 or ask its administrator",
                target.model,
                target.server.label()
            );
        }
        if !ctx.approved {
            bail!(
                "{} is not on {} yet; running it downloads it, which needs the user's approval",
                target.model,
                target.server.label()
            );
        }
    }
    Ok(target)
}

/// The line the approval prompt of `tool` called with `arguments` shows:
/// the model it downloads and its size (see [`needs_download`]).
pub fn signal(tool: &str, arguments: &str) -> Option<String> {
    let args: Value = serde_json::from_str(arguments).ok()?;
    // Not taken: several places show a prompt's signals (the prompt, the
    // reviewer, an interface's own view of it).
    lock_notes().get(&note_key(tool, &args)).cloned()
}

fn notes() -> &'static Mutex<HashMap<String, String>> {
    static N: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    N.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_notes() -> std::sync::MutexGuard<'static, HashMap<String, String>> {
    notes().lock().unwrap_or_else(|e| e.into_inner())
}

fn note_key(tool: &str, args: &Value) -> String {
    format!("{tool}\0{args}")
}

/// The download size of `model` in gigabytes, as the server's catalog
/// knows it (a GGUF repository's `org/name:QUANT` by its repository).
pub fn download_size(server: &Server, model: &str) -> Option<f64> {
    let catalog = server.get("/api/web/catalog").ok()?;
    catalog_size(&catalog, model)
}

fn catalog_size(catalog: &Value, model: &str) -> Option<f64> {
    let models = catalog["models"].as_array()?;
    let gb = |id: &str| {
        models
            .iter()
            .find(|m| m["model"] == id)
            .and_then(|m| m["download_gb"].as_f64())
    };
    gb(model)
        .or_else(|| gb(model.split_once(':')?.0))
        .or_else(|| preset_size(catalog, model, &gb))
}

/// A catalog preset's download (`kromoss-dmd2`: a LoRA over a base model):
/// its own files, and its base unless that is cached. The server cannot
/// tell whether the preset's own files are cached already, so they count.
fn preset_size(catalog: &Value, id: &str, gb: &dyn Fn(&str) -> Option<f64>) -> Option<f64> {
    let preset = catalog["presets"]
        .as_array()?
        .iter()
        .find(|p| p["id"] == id)?;
    let extra = preset["extra_download_gb"].as_f64().unwrap_or(0.0);
    let base = match preset["base_cached"] == true {
        true => 0.0,
        false => gb(preset["base"].as_str()?)?,
    };
    Some(extra + base)
}

/// A file of the project to send: its path, bytes and content type.
pub struct Upload {
    pub path: PathBuf,
    pub name: String,
    pub data: Vec<u8>,
    pub content_type: &'static str,
}

/// Read the project file `path` to send it. Refused for a file the
/// permission rules keep from the call (see [`crate::tools::kept`]).
pub fn upload(ctx: &ToolCtx, path: &str) -> Result<Upload> {
    let resolved = ctx.resolve(path)?;
    // A file `read` may not open is not sent to a model either, whose
    // answer would say what is in it: asked before the file is opened.
    let kept = crate::tools::kept(ctx.project_root);
    if let Some(why) = kept.and_then(|kept| kept.refusal(&resolved, "this tool")) {
        bail!("{path} is {why}");
    }
    let meta = std::fs::metadata(&resolved).with_context(|| format!("{path}: no such file"))?;
    if !meta.is_file() {
        bail!("{path} is not a file");
    }
    if meta.len() > MAX_UPLOAD {
        bail!(
            "{path} is {}, more than the {} a tool sends",
            super::size(meta.len()),
            super::size(MAX_UPLOAD)
        );
    }
    let data = std::fs::read(&resolved).with_context(|| format!("reading {path}"))?;
    let name = resolved
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    Ok(Upload {
        content_type: content_type(&resolved),
        path: resolved,
        name,
        data,
    })
}

/// A content type by extension, for the media the tools send.
pub fn content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("wav") => "audio/wav",
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("ogg" | "oga" | "opus") => "audio/ogg",
        Some("m4a") => "audio/mp4",
        Some("aac") => "audio/aac",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        _ => "application/octet-stream",
    }
}

/// The project path a tool writes its result to: `path` when given, else
/// `stem.ext` in `dir` (the project's root, or beside the input), numbered
/// past the files already there.
pub fn output_path(
    ctx: &ToolCtx,
    path: Option<&str>,
    dir: &Path,
    stem: &str,
    ext: &str,
) -> Result<PathBuf> {
    if let Some(path) = path.map(str::trim).filter(|p| !p.is_empty()) {
        return ctx.resolve(path);
    }
    let candidate = |n: u32| match n {
        1 => dir.join(format!("{stem}.{ext}")),
        n => dir.join(format!("{stem}-{n}.{ext}")),
    };
    (1..10_000)
        .map(candidate)
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .ok_or_else(|| anyhow!("no free name for {stem}.{ext}"))
}

/// Write `data` at the project path `path` (from [`output_path`]),
/// creating its directory, and note the change.
pub fn write(ctx: &mut ToolCtx, path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let before = Side::of(path);
    std::fs::write(path, data).with_context(|| format!("writing {}", path.display()))?;
    ctx.fstate.changed(path, before, Side::of(path));
    Ok(())
}

/// `path` as the project knows it: relative to its root.
pub fn shown(ctx: &ToolCtx, path: &Path) -> String {
    path.strip_prefix(ctx.project_root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// The length in seconds of a WAV file, from its header.
pub fn wav_seconds(data: &[u8]) -> Option<f64> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return None;
    }
    let u32_at = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let mut at = 12;
    let mut byte_rate = None;
    while at + 8 <= data.len() {
        let id = &data[at..at + 4];
        let len = u32_at(at + 4)? as usize;
        let body = at + 8;
        if id == b"fmt " {
            byte_rate = u32_at(body + 8);
        } else if id == b"data" {
            let rate = f64::from(byte_rate.filter(|r| *r > 0)?);
            // A streamed WAV says 0 or the most there is; the file knows.
            let len = match len {
                0 | 0xFFFF_FFFF => data.len() - body,
                len => len.min(data.len() - body),
            };
            return Some(len as f64 / rate);
        }
        at = body + len + (len & 1);
    }
    None
}

/// A short description of a written audio file: `3.9 s, 188 kB`.
pub fn describe_audio(data: &[u8]) -> String {
    let size = super::size(data.len() as u64);
    match wav_seconds(data) {
        Some(secs) => format!("{secs:.1} s, {size}"),
        None => size,
    }
}

/// A fake oxinfer server for the tools' tests: answers each request with
/// what `route` says, and keeps the requests.
#[cfg(test)]
pub mod fake {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use crate::oxinfer::Server;
    use crate::provider::Provider;

    /// A request as the server saw it.
    #[derive(Debug, Clone)]
    pub struct Seen {
        pub method: String,
        pub path: String,
        pub content_type: String,
        pub body: Vec<u8>,
    }

    impl Seen {
        pub fn text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }

    pub type Route = dyn Fn(&Seen) -> (u16, &'static str, Vec<u8>) + Send + Sync;

    /// Serve `route` on a port of localhost: the [`Server`] to reach it,
    /// and what it was asked.
    pub fn serve(route: Box<Route>) -> (Server, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let (mut len, mut content_type) = (0usize, String::new());
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                        break;
                    }
                    let (name, value) = header.split_once(':').unwrap_or((&header, ""));
                    match name.trim().to_ascii_lowercase().as_str() {
                        "content-length" => len = value.trim().parse().unwrap_or(0),
                        "content-type" => content_type = value.trim().to_string(),
                        _ => {}
                    }
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let req = Seen {
                    method,
                    path,
                    content_type,
                    body,
                };
                let (status, ct, out) = route(&req);
                log.lock().unwrap().push(req);
                let mut stream = stream;
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: {ct}\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n",
                    out.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&out);
            }
        });
        let provider = Provider::from_env(format!("http://127.0.0.1:{port}/v1"), None);
        let server = Server {
            provider: Arc::new(provider),
            root: format!("http://127.0.0.1:{port}"),
            info: json!({"oxinfer": true, "version": "0.0.0", "hostname": "fake", "admin": true}),
        };
        (server, seen)
    }

    /// A JSON answer.
    pub fn json(status: u16, value: serde_json::Value) -> (u16, &'static str, Vec<u8>) {
        (status, "application/json", value.to_string().into_bytes())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    /// A 16-bit mono WAV of `samples` samples at `rate`.
    pub fn wav(rate: u32, samples: usize) -> Vec<u8> {
        let data_len = (samples * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.resize(out.len() + samples * 2, 0);
        out
    }

    /// A file `read` may not open is not sent to a model: the tool that
    /// was handed it is told which rule, and the file is not opened.
    #[test]
    fn a_file_read_may_not_open_is_not_sent() {
        use crate::permissions::Mode;
        use crate::permissions::screen::testing::{Project, policy};
        use std::sync::Arc;

        let project = Project::with(
            "upload-kept",
            &[
                ("scans/id.png", "x"),
                ("calls/a.mp3", "x"),
                ("art/a.png", "x"),
            ],
        );
        let root = &project.0;
        let mut fstate = crate::tools::FileState::new();
        let ctx = ToolCtx {
            project_root: root,
            fstate: &mut fstate,
            approved: true,
        };
        let rules = policy(&["read(calls/**)"], &["read(scans/**)"]);
        // The upload of `path` in a call of `tool` with `args`, as a
        // session runs it: under the screen of its rules.
        let sent = |tool: &str, args: Value, path: &str| {
            let screen = rules.screen(tool, &args, root, Mode::AutoEdit);
            let _lent = crate::tools::lend(screen.map(Arc::new));
            upload(&ctx, path)
                .map(|file| file.name)
                .map_err(|e| format!("{e:#}"))
        };
        let refused = sent("ocr", json!({"path": "scans/id.png"}), "scans/id.png");
        assert!(
            refused.as_ref().is_err_and(|why| why.starts_with(
                "scans/id.png is left out by the permission rule `read(scans/**)` (project, "
            )),
            "{refused:?}"
        );
        // A file an ask rule names: sent when it is the one the call was
        // pointed at — the user was asked — and no other.
        let asked = json!({"path": "calls/a.mp3"});
        assert_eq!(
            sent("transcribe", asked.clone(), "calls/a.mp3").unwrap(),
            "a.mp3"
        );
        let other = sent("transcribe", json!({"path": "art/a.png"}), "calls/a.mp3");
        assert!(other.is_err_and(|why| why.contains("asks before it is read")));
        assert_eq!(
            sent("ocr", json!({"path": "art/a.png"}), "art/a.png").unwrap(),
            "a.png"
        );
    }

    #[test]
    fn wav_length_comes_from_the_header() {
        let secs = wav_seconds(&wav(24_000, 36_000)).unwrap();
        assert!((secs - 1.5).abs() < 1e-9, "{secs}");
        assert_eq!(describe_audio(&wav(24_000, 24_000)), "1.0 s, 48 kB");
        assert_eq!(wav_seconds(b"not a wav at all"), None);
        // Streamed: the data chunk's length unknown.
        let mut streamed = wav(24_000, 12_000);
        streamed[40..44].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        assert!((wav_seconds(&streamed).unwrap() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn catalog_sizes_by_model_or_repository() {
        let catalog = json!({"models": [
            {"model": "openai/whisper-tiny", "download_gb": 0.15},
            {"model": "isaiahbjork/orpheus-GGUF", "download_gb": 2.5},
        ]});
        assert_eq!(catalog_size(&catalog, "openai/whisper-tiny"), Some(0.15));
        assert_eq!(
            catalog_size(&catalog, "isaiahbjork/orpheus-GGUF:Q4_K_M"),
            Some(2.5)
        );
        assert_eq!(catalog_size(&catalog, "nobody/knows"), None);
        // Presets: their own files, and their base when it is not cached.
        let catalog = json!({
            "models": [{"model": "big/base", "download_gb": 12.0}],
            "presets": [
                {"id": "turbo", "base": "big/base", "extra_download_gb": 1.2, "base_cached": true},
                {"id": "fresh", "base": "big/base", "extra_download_gb": 0.5, "base_cached": false},
                {"id": "plain", "base": "big/base", "extra_download_gb": 0.0, "base_cached": true},
            ]
        });
        assert_eq!(catalog_size(&catalog, "turbo"), Some(1.2));
        assert_eq!(catalog_size(&catalog, "fresh"), Some(12.5));
        assert_eq!(catalog_size(&catalog, "plain"), Some(0.0));
    }

    #[test]
    fn a_note_is_said_for_its_call() {
        let args = json!({"text": "hi", "model": "x/y"});
        lock_notes().insert(note_key("speech", &args), "x/y is big".into());
        let arguments = serde_json::to_string(&args).unwrap();
        assert_eq!(signal("speech", &arguments).as_deref(), Some("x/y is big"));
        assert_eq!(signal("speech", &arguments).as_deref(), Some("x/y is big"));
        assert_eq!(signal("speech", "{\"text\": \"hi\"}"), None);
        assert_eq!(signal("transcribe", &arguments), None);
    }

    #[test]
    fn outputs_are_numbered_past_existing_files() {
        let root = crate::testdir::root().join(format!("atelier-oxcall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut fstate = crate::tools::FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let first = output_path(&ctx, None, &root, "speech", "wav").unwrap();
        assert_eq!(first, root.join("speech.wav"));
        write(&mut ctx, &first, b"RIFF").unwrap();
        let second = output_path(&ctx, None, &root, "speech", "wav").unwrap();
        assert_eq!(second, root.join("speech-2.wav"));
        assert_eq!(ctx.fstate.take_changes().len(), 1);
        assert!(output_path(&ctx, Some("../out.wav"), &root, "speech", "wav").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Against a real server (see `super::live`): run with `--ignored` and
/// `ATELIER_OXINFER_TEST_URL`, `ATELIER_OXINFER_TEST_KEY`. They use small
/// models — whisper-tiny (0.15 GB), Orpheus Q4 (2.5 GB), all-MiniLM-L6-v2
/// (0.1 GB) — downloading those the server does not have yet.
#[cfg(test)]
pub mod live {
    use std::path::PathBuf;

    pub const SPEECH: &str = "isaiahbjork/orpheus-3b-0.1-ft-Q4_K_M-GGUF:Q4_K_M";
    pub const TRANSCRIPTION: &str = "openai/whisper-tiny";
    pub const EMBEDDING: &str = "sentence-transformers/all-MiniLM-L6-v2";

    pub use crate::oxinfer::live::server;

    /// An empty project directory of the test's own.
    pub fn project(name: &str) -> PathBuf {
        let dir =
            crate::testdir::root().join(format!("atelier-live-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn knows_what_the_server_has_and_what_a_download_weighs() {
        let Some(server) = server() else { return };
        // The catalog's sizes, by model or by GGUF repository.
        let gb = super::download_size(&server, "openai/whisper-large-v3").unwrap();
        assert!(gb > 1.0, "{gb}");
        assert!(super::download_size(&server, SPEECH).is_some());
        assert!(!server.has_model("nobody/no-such-model").unwrap());
    }
}
