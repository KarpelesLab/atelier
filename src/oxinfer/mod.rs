//! oxinfer servers among the providers: what atelier uses of them beyond
//! chat.
//!
//! [oxinfer](https://github.com/KarpelesLab/oxinfer) serves the OpenAI API
//! and much besides: image generation and editing, speech and
//! transcription, embeddings, OCR, depth, voice isolation, video, and a
//! cluster of machines sharing models. Any provider can be one — a
//! `[[provider]]`, the `env` endpoint, or the server `--local` runs — and
//! it is recognized by asking it: `GET /api/web/info` answers
//! `{"oxinfer": true, ...}` ([`detect`], remembered per endpoint for the
//! process). `[oxinfer] provider` picks one when several are.
//!
//! The rest of atelier asks [`server`] for the server and then makes its
//! requests through [`Server`]: JSON in and out ([`Server::get`],
//! [`Server::post_json`]), or any body with its content type
//! ([`Server::request`], [`multipart`] for the endpoints that take files).
//! The key is the provider's, sent as `Authorization: Bearer` only.
//!
//! [`Server::model_for`] picks the model of a [`Kind`] a request runs on:
//! the one `[oxinfer]` names for it, else the server's best of that kind —
//! loaded somewhere in its cluster, else being loaded, else on a member's
//! disk. It never picks a model nobody has: one that would be downloaded
//! is only ever run because the user named it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::provider::Provider;
use crate::settings::OxinferSettings;

pub mod audio;
pub mod call;
pub mod cluster;
pub mod command;
pub mod embed;
pub mod image;
pub mod progress;
pub mod running;
pub mod tools;
pub mod video;

/// How long [`detect`] waits for a connection, and for the answer: short,
/// as startup waits on it (see [`spawn_detect`]). A server on this machine
/// or the local network answers in milliseconds.
const DETECT_CONNECT: Duration = Duration::from_millis(700);
const DETECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Connect timeout of every other request.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a plain request may take: status and model lists.
pub const QUICK: Duration = Duration::from_secs(30);

/// What a model does, as oxinfer's `kind` says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Chat,
    Embedding,
    Image,
    Transcription,
    Speech,
    Video,
    Depth,
    Isolation,
    Ocr,
}

impl Kind {
    pub const ALL: [Kind; 9] = [
        Kind::Chat,
        Kind::Embedding,
        Kind::Image,
        Kind::Transcription,
        Kind::Speech,
        Kind::Video,
        Kind::Depth,
        Kind::Isolation,
        Kind::Ocr,
    ];

    /// oxinfer's name, also the `[oxinfer]` key.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Chat => "chat",
            Kind::Embedding => "embedding",
            Kind::Image => "image",
            Kind::Transcription => "transcription",
            Kind::Speech => "speech",
            Kind::Video => "video",
            Kind::Depth => "depth",
            Kind::Isolation => "isolation",
            Kind::Ocr => "ocr",
        }
    }

    pub fn parse(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == name)
    }
}

/// The providers of the session, kept here for the tools, which are built
/// before the configuration and run without it (see [`set_providers`]).
fn providers() -> &'static Mutex<Vec<Arc<Provider>>> {
    static P: OnceLock<Mutex<Vec<Arc<Provider>>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(Vec::new()))
}

/// What [`detect`] found, by base URL: the `/api/web/info` answer, or
/// `None` for an endpoint that is not oxinfer (or did not answer).
fn detected() -> &'static Mutex<HashMap<String, Option<Value>>> {
    static D: OnceLock<Mutex<HashMap<String, Option<Value>>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record the session's providers. Called whenever the configuration's
/// list changes (startup, `--local` starting its server).
pub fn set_providers(list: &[Arc<Provider>]) {
    *lock(providers()) = list.to_vec();
}

/// An oxinfer server, reached through a provider.
#[derive(Clone)]
pub struct Server {
    pub provider: Arc<Provider>,
    /// The server's root: the provider's base URL without `/v1`.
    pub root: String,
    /// `GET /api/web/info`: `version`, `hostname`, `role`, `admin`,
    /// `features`.
    pub info: Value,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("provider", &self.provider.name)
            .field("root", &self.root)
            .finish()
    }
}

/// The server's root for a provider's base URL (`…/v1` → `…`).
pub fn root_of(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base).to_string()
}

/// Whether `provider` is an oxinfer server, asking it once per process.
pub fn detect(provider: &Arc<Provider>) -> Option<Server> {
    let root = root_of(&provider.base_url);
    let known = lock(detected()).get(&root).cloned();
    let info = match known {
        Some(info) => info,
        None => {
            let info = ask_info(provider, &root);
            lock(detected()).insert(root.clone(), info.clone());
            info
        }
    }?;
    Some(Server {
        provider: Arc::clone(provider),
        root,
        info,
    })
}

fn ask_info(provider: &Provider, root: &str) -> Option<Value> {
    let reply = send(
        provider,
        "GET",
        &format!("{root}/api/web/info"),
        None,
        Vec::new(),
        DETECT_CONNECT,
        DETECT_TIMEOUT,
    )
    .ok()?;
    let info: Value = serde_json::from_slice(&reply.body).ok()?;
    (reply.status == 200 && info["oxinfer"] == true).then_some(info)
}

/// Whether `provider` is known to be an oxinfer server: found so by an
/// earlier [`detect`], never asking it now. What the chat request asks of
/// it rests on this (see [`progress`]): a provider nobody looked at yet is
/// sent exactly what any other provider is.
pub fn known(provider: &Provider) -> bool {
    let root = root_of(&provider.base_url);
    matches!(lock(detected()).get(&root), Some(Some(_)))
}

/// Have the server at `root` taken for oxinfer, as [`detect`] would once it
/// answered.
#[cfg(test)]
pub fn mark_known(root: &str) {
    let info = serde_json::json!({"oxinfer": true});
    lock(detected()).insert(root.to_string(), Some(info));
}

/// The oxinfer server to use: the provider `[oxinfer] provider` names, else
/// the first of the session's providers that is one.
pub fn server(settings: &OxinferSettings) -> Result<Server> {
    let list = lock(providers()).clone();
    if let Some(name) = settings.provider.as_deref() {
        let provider = list
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| anyhow!("[oxinfer] provider = {name:?} names no configured provider"))?;
        return detect(provider).ok_or_else(|| {
            anyhow!(
                "provider '{name}' ({}) is not an oxinfer server, or does not answer",
                provider.base_url
            )
        });
    }
    list.iter().find_map(detect).ok_or_else(|| {
        anyhow!(
            "no oxinfer server among the providers: add one as a [[provider]] in atelier.toml \
             (base_url = \"http://HOST:PORT/v1\"), or run one with `atelier --local`"
        )
    })
}

/// Look for an oxinfer server among the providers in the background, for
/// startup to go on meanwhile; the handle answers whether there is one
/// (as [`server`] would find it). An endpoint that does not answer costs
/// the detection's timeout, never the startup's.
pub fn spawn_detect(settings: OxinferSettings) -> std::thread::JoinHandle<bool> {
    std::thread::spawn(move || {
        let list = lock(providers()).clone();
        match settings.provider.as_deref() {
            Some(_) => server(&settings).is_ok(),
            // All at once: each may take the timeout.
            None => std::thread::scope(|s| {
                let found: Vec<_> = list
                    .iter()
                    .map(|p| s.spawn(move || detect(p).is_some()))
                    .collect();
                found.into_iter().any(|h| h.join().unwrap_or(false))
            }),
        }
    })
}

/// An answer: status, content type and body.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Result<Value> {
        serde_json::from_slice(&self.body).context("the server's answer is not JSON")
    }
}

impl Server {
    /// A display name: the host oxinfer runs on, with its version.
    pub fn label(&self) -> String {
        let host = self.info["hostname"].as_str().unwrap_or("?");
        let version = self.info["version"].as_str().unwrap_or("?");
        format!("oxinfer {version} on {host} ({})", self.provider.name)
    }

    /// Whether the key may manage the server (load, unload, download).
    pub fn admin(&self) -> bool {
        self.info["admin"] == true
    }

    /// `method path` with `body` (of `content_type`), within `timeout`.
    /// An error status is an error carrying the server's message.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Reply> {
        let url = format!("{}{path}", self.root);
        let reply = send(
            &self.provider,
            method,
            &url,
            content_type,
            body,
            CONNECT_TIMEOUT,
            timeout,
        )?;
        if !(200..300).contains(&reply.status) {
            bail!("{} {path}: {}", method, error_message(&reply));
        }
        Ok(reply)
    }

    /// `GET path`, as JSON.
    pub fn get(&self, path: &str) -> Result<Value> {
        self.request("GET", path, None, Vec::new(), QUICK)?.json()
    }

    /// `POST path` with a JSON body, as JSON.
    pub fn post_json(&self, path: &str, body: &Value, timeout: Duration) -> Result<Value> {
        let bytes = serde_json::to_vec(body).context("serializing the request")?;
        self.request("POST", path, Some("application/json"), bytes, timeout)?
            .json()
    }

    /// Every model the server (its whole cluster, when it is in one) has:
    /// `GET /v1/cluster/models`'s `models`, or, from a server too old for
    /// it, `GET /v1/models`'s list.
    pub fn models(&self) -> Result<Vec<Value>> {
        match self.get("/v1/cluster/models") {
            Ok(list) => Ok(array(&list["models"])),
            Err(_) => Ok(array(&self.get("/v1/models")?["data"])),
        }
    }

    /// Whether a member of the cluster has `model` — loaded, loading, or
    /// its files on a disk — so that a request for it runs without a
    /// download. A model it does not know of at all is `false`.
    pub fn has_model(&self, model: &str) -> Result<bool> {
        Ok(self.models()?.iter().any(|m| {
            m["id"] == model
                && match m["state"].as_str() {
                    Some(state) => state != "listed",
                    // `/v1/models`: listed there means it is configured.
                    None => true,
                }
        }))
    }

    /// The model a request of `kind` runs on: `[oxinfer]`'s for the kind,
    /// else [`pick`] over [`models`](Self::models).
    pub fn model_for(&self, kind: Kind, settings: &OxinferSettings) -> Result<String> {
        if let Some(model) = settings.models.get(kind.name()) {
            return Ok(model.clone());
        }
        let models = self.models()?;
        pick(kind, &models).ok_or_else(|| {
            let mut msg = format!(
                "{} has no {} model loaded or on disk; name one with `model`, or set \
                 [oxinfer] {} = \"...\" in atelier.toml",
                self.label(),
                kind.name(),
                kind.name()
            );
            if let Some(hint) = self.suggestions(kind) {
                msg.push_str(&format!(" (the catalog has: {hint})"));
            }
            anyhow!(msg)
        })
    }

    /// A few of the catalog's models of `kind`, smallest download first.
    fn suggestions(&self, kind: Kind) -> Option<String> {
        let catalog = self.get("/api/web/catalog").ok()?;
        let mut of_kind: Vec<(f64, String)> = array(&catalog["models"])
            .iter()
            .filter(|m| m["kind"] == kind.name() || m["server_kind"] == kind.name())
            .filter_map(|m| {
                let id = m["model"].as_str()?;
                let gb = m["download_gb"].as_f64().unwrap_or(f64::MAX);
                Some((gb, format!("{id} ({gb:.1} GB)")))
            })
            .collect();
        of_kind.sort_by(|a, b| a.0.total_cmp(&b.0));
        let names: Vec<String> = of_kind.into_iter().take(4).map(|(_, n)| n).collect();
        (!names.is_empty()).then(|| names.join(", "))
    }
}

/// The best model of `kind` among `models` (`GET /v1/cluster/models`'s
/// entries, or `/v1/models`'s): loaded first, then loading, then on this
/// member's disk, then on another's; only ones a request can name
/// (`usable`, when said). `None` when nobody has one.
pub fn pick(kind: Kind, models: &[Value]) -> Option<String> {
    let rank = |m: &Value| match m["state"].as_str() {
        Some("loaded_here") => Some(0),
        Some("loaded") | Some("split") => Some(1),
        Some("loading") => Some(2),
        Some("disk_here") => Some(3),
        Some("disk") => Some(4),
        // `/v1/models`: listed, loaded or not.
        None if m["loaded"] == true => Some(0),
        None => Some(3),
        // `listed`: its files are nowhere yet.
        _ => None,
    };
    models
        .iter()
        .filter(|m| m["kind"] == kind.name())
        .filter(|m| m["usable"] != false)
        .filter_map(|m| Some((rank(m)?, m["id"].as_str()?)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, id)| id.to_string())
}

fn array(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

/// The message of an error answer: OpenAI's `error.message`, Anthropic's,
/// or the start of the body.
pub fn error_message(reply: &Reply) -> String {
    let parsed: Option<Value> = serde_json::from_slice(&reply.body).ok();
    let message = parsed.as_ref().and_then(|v| {
        v["error"]["message"]
            .as_str()
            .or_else(|| v["error"].as_str())
            .or_else(|| v["message"].as_str())
            .map(str::to_string)
    });
    let message = message.unwrap_or_else(|| {
        let text = String::from_utf8_lossy(&reply.body);
        crate::events::truncate(text.trim(), 300).0.to_string()
    });
    format!("HTTP {}: {message}", reply.status)
}

/// One request, with the provider's key and headers. The key never appears
/// in an error.
fn send(
    provider: &Provider,
    method: &str,
    url: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
    connect: Duration,
    total: Duration,
) -> Result<Reply> {
    let key = provider.key()?;
    let mut req = rsurl::Request::new(method, url)
        .context("building request")?
        .connect_timeout(connect)
        .max_time(total)
        // A server loading a model, or generating an image, says nothing
        // for minutes: the whole request's limit is the only one (rsurl
        // would otherwise give up after a minute without a byte).
        .read_timeout(Some(total))
        // rsurl 0.1.22 sets a socket's read timeout when it connects and
        // not when a later request reuses it from its pool: a request may
        // only reuse the connections made with its own timeout.
        .partition(&format!("atelier-oxinfer-{}", total.as_millis()));
    for (name, value) in &provider.headers {
        req = req.header(name, value);
    }
    if let Some(key) = &key {
        req = req.header("authorization", &format!("Bearer {key}"));
    }
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    if !body.is_empty() || method == "POST" {
        req = req.body(body);
    }
    let resp = req.send().map_err(|e| {
        let text = format!("{e:#}");
        let text = match &key {
            Some(k) if !k.is_empty() => text.replace(k.as_str(), "[key]"),
            _ => text,
        };
        anyhow!("{method} {url}: {text}")
    })?;
    Ok(Reply {
        status: resp.status,
        content_type: resp.header("content-type").map(str::to_string),
        body: resp.body,
    })
}

/// One part of a multipart form: a field's text, or a file.
pub enum Part<'a> {
    Text(&'a str),
    File {
        name: &'a str,
        content_type: &'a str,
        data: &'a [u8],
    },
}

/// A `multipart/form-data` body: its content type (with the boundary) and
/// its bytes.
pub fn multipart(fields: &[(&str, Part)]) -> (String, Vec<u8>) {
    let boundary = format!("atelier-{}", crate::claude::new_uuid().replace('-', ""));
    let mut body = Vec::new();
    for (field, part) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match part {
            Part::Text(text) => {
                body.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{field}\"\r\n\r\n").as_bytes(),
                );
                body.extend_from_slice(text.as_bytes());
            }
            Part::File {
                name,
                content_type,
                data,
            } => {
                let name = name.replace(['"', '\r', '\n'], "_");
                body.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\n\
                         Content-Type: {content_type}\r\n\r\n"
                    )
                    .as_bytes(),
                );
                body.extend_from_slice(data);
            }
        }
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

/// A short human size: `1.5 GB`, `340 MB`.
pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} kB", b / 1e3)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn root_drops_v1() {
        assert_eq!(root_of("http://h:1/v1"), "http://h:1");
        assert_eq!(root_of("http://h:1/v1/"), "http://h:1");
        assert_eq!(root_of("http://h:1"), "http://h:1");
    }

    #[test]
    fn kinds_round_trip() {
        for k in Kind::ALL {
            assert_eq!(Kind::parse(k.name()), Some(k));
        }
        assert_eq!(Kind::parse("nope"), None);
    }

    #[test]
    fn pick_prefers_loaded_then_disk_and_skips_what_nobody_has() {
        let models = vec![
            json!({"id": "far", "kind": "image", "state": "disk"}),
            json!({"id": "near", "kind": "image", "state": "disk_here"}),
            json!({"id": "chat", "kind": "chat", "state": "loaded_here"}),
            json!({"id": "nowhere", "kind": "image", "state": "listed"}),
            json!({"id": "path", "kind": "image", "state": "loaded", "usable": false}),
        ];
        assert_eq!(pick(Kind::Image, &models).as_deref(), Some("near"));
        let mut more = models.clone();
        more.push(json!({"id": "warm", "kind": "image", "state": "loaded"}));
        assert_eq!(pick(Kind::Image, &more).as_deref(), Some("warm"));
        assert_eq!(pick(Kind::Speech, &models), None);
        let only_listed = vec![json!({"id": "x", "kind": "ocr", "state": "listed"})];
        assert_eq!(pick(Kind::Ocr, &only_listed), None);
        // `/v1/models` entries: no state, `loaded`.
        let plain = vec![
            json!({"id": "a", "kind": "speech", "loaded": false}),
            json!({"id": "b", "kind": "speech", "loaded": true}),
        ];
        assert_eq!(pick(Kind::Speech, &plain).as_deref(), Some("b"));
    }

    #[test]
    fn multipart_has_fields_and_files() {
        let (ct, body) = multipart(&[
            ("model", Part::Text("whisper")),
            (
                "file",
                Part::File {
                    name: "a\"b.wav",
                    content_type: "audio/wav",
                    data: b"RIFF",
                },
            ),
        ]);
        let boundary = ct.strip_prefix("multipart/form-data; boundary=").unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with(&format!("--{boundary}\r\n")));
        assert!(text.contains("name=\"model\"\r\n\r\nwhisper\r\n"));
        assert!(text.contains("name=\"file\"; filename=\"a_b.wav\"\r\nContent-Type: audio/wav"));
        assert!(text.ends_with(&format!("--{boundary}--\r\n")));
    }

    #[test]
    fn error_messages_come_from_the_body() {
        let reply = |status, body: &str| Reply {
            status,
            content_type: None,
            body: body.as_bytes().to_vec(),
        };
        assert_eq!(
            error_message(&reply(404, r#"{"error":{"message":"no such model"}}"#)),
            "HTTP 404: no such model"
        );
        assert_eq!(error_message(&reply(500, "boom")), "HTTP 500: boom");
    }

    #[test]
    fn sizes_read_well() {
        assert_eq!(size(1_500_000_000), "1.5 GB");
        assert_eq!(size(340_000_000), "340 MB");
        assert_eq!(size(12), "12 B");
    }
}

/// Against a real server: `ATELIER_OXINFER_TEST_URL` (its `/v1` base) and
/// `ATELIER_OXINFER_TEST_KEY`.
#[cfg(test)]
mod live {
    use super::*;

    pub fn server() -> Option<Server> {
        let url = std::env::var("ATELIER_OXINFER_TEST_URL").ok()?;
        let key = std::env::var("ATELIER_OXINFER_TEST_KEY").ok();
        let provider = Arc::new(Provider::from_env(url, key));
        Some(detect(&provider).expect("the test server is not oxinfer"))
    }

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn detects_and_picks_a_model_per_kind() {
        let Some(server) = server() else { return };
        assert!(server.label().starts_with("oxinfer "), "{}", server.label());
        let models = server.models().unwrap();
        assert!(!models.is_empty());
        for kind in Kind::ALL {
            let chosen = server.model_for(kind, &OxinferSettings::default());
            eprintln!("{}: {chosen:?}", kind.name());
        }
    }
}
