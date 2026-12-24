//! `semantic_search`: the project's files ranked against a question by
//! meaning, with the oxinfer server's embedding model.
//!
//! Vectors as such are no use to the agent; what they buy is a search that
//! finds "where are retries handled" in code that never says "retry". The
//! files under the paths given (the project by default, `.gitignore`
//! respected) are cut into chunks of a few dozen lines, each chunk is
//! embedded once — the vectors are kept on disk in the project's state
//! directory ([`crate::state`]), by model and by the chunk's text, so a
//! later search embeds only what changed — and the query's vector ranks
//! them by cosine similarity.
//!
//! Small embedding models are fast (all-MiniLM-L6-v2: 0.1 GB, thousands
//! of chunks a second on a GPU); the first search of a large tree is the
//! one that costs.

use std::collections::{HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use super::call::{self, Target};
use super::{Kind, Server};
use crate::permissions::screen::Screen;
use crate::tools::{Tool, ToolCtx, ToolSpec};

/// A chunk is at most this many lines, and this many bytes.
const CHUNK_LINES: usize = 40;
const CHUNK_BYTES: usize = 1500;
/// Files over this are skipped (generated, data).
const MAX_FILE: u64 = 512 * 1024;
/// The most chunks one search embeds and ranks.
const MAX_CHUNKS: usize = 20_000;
/// Texts per embeddings request.
const BATCH: usize = 64;
/// The most vectors a model's cache keeps.
const MAX_CACHE: usize = 200_000;
const DEFAULT_TOP: usize = 8;
const MAX_TOP: usize = 30;

const MAGIC: &[u8; 8] = b"ATEMB01\n";

pub struct SemanticSearchTool;

impl Tool for SemanticSearchTool {
    fn name(&self) -> &str {
        "semantic_search"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Find the parts of the project's files that are about something, by \
                meaning rather than by words (an embedding model on the oxinfer server): e.g. \
                \"where are failed requests retried\". Returns the best-matching chunks as \
                path:lines with a score and their first lines. Use grep for exact names; this \
                for concepts. The first search of a large tree takes longer; later ones reuse \
                what was embedded."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "What you are looking for, in plain words."},
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Files or directories to search (default: the whole project)."},
                    "glob": {"type": "string", "description": "Only files whose name matches (e.g. '*.rs')."},
                    "top_k": {"type": "integer", "description": "How many chunks to return (default 8, at most 30)."},
                    "model": {"type": "string", "description": "An embedding model id (a Hugging Face repo). Leave unset unless the user named one: the configured or loaded one is used."}
                },
                "required": ["query"]
            }),
        }
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Embedding, root, args)
    }

    // Reads the project; what it keeps is atelier's own cache.
    fn mutates(&self, _args: &Value) -> bool {
        false
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        query_of(&args)?;
        let Target { server, model, .. } = call::ready(ctx, Kind::Embedding, &args)?;
        let cache = crate::state::shared(ctx.project_root).map(|d| d.join("embeddings"));
        search(ctx, &server, &model, &args, cache.as_deref())
    }
}

fn query_of(args: &Value) -> Result<&str> {
    args.get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| anyhow!("missing required argument 'query'"))
}

/// A piece of a file.
#[derive(Debug, Clone, PartialEq)]
struct Chunk {
    /// The file, relative to the project.
    path: String,
    /// Its lines, 1-based and inclusive.
    start: usize,
    end: usize,
    text: String,
}

impl Chunk {
    /// What is embedded: the text under its file's name.
    fn embedded(&self) -> String {
        format!("{}\n{}", self.path, self.text)
    }
}

/// `semantic_search` on `model` of `server`, its vectors kept in `cache`.
fn search(
    ctx: &ToolCtx,
    server: &Server,
    model: &str,
    args: &Value,
    cache: Option<&Path>,
) -> Result<String> {
    let query = query_of(args)?;
    let top = args
        .get("top_k")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_TOP, |n| (n as usize).clamp(1, MAX_TOP));
    // What `read` may not open is neither quoted nor sent to the model:
    // the files the rules name are left out before any is read.
    let kept = crate::tools::kept(ctx.project_root);
    let (chunks, files, cut) = collect(ctx, args, kept.clone())?;
    if chunks.is_empty() {
        let none = "no text files to search there".to_string();
        bail!("{}", crate::tools::with_left_out(none, kept.as_deref()));
    }

    let cache_file =
        cache.map(|dir| dir.join(format!("{}.bin", crate::state::slug(Path::new(model)))));
    let mut store = cache_file.as_deref().map(load).unwrap_or_default();
    let keys: Vec<u64> = chunks
        .iter()
        .map(|c| fnv1a(c.embedded().as_bytes()))
        .collect();
    let mut missing: Vec<usize> = Vec::new();
    let mut queued = HashSet::new();
    for (i, key) in keys.iter().enumerate() {
        if !store.contains_key(key) && queued.insert(*key) {
            missing.push(i);
        }
    }
    let fresh = missing.len();
    for batch in missing.chunks(BATCH) {
        let texts: Vec<String> = batch.iter().map(|&i| chunks[i].embedded()).collect();
        let vectors = embed(server, model, &texts)?;
        for (&i, v) in batch.iter().zip(vectors) {
            store.insert(keys[i], v);
        }
    }
    let q = embed(server, model, &[query.to_string()])?
        .pop()
        .ok_or_else(|| anyhow!("no vector for the query"))?;
    if store.values().next().is_some_and(|v| v.len() != q.len()) {
        // A cache of another shape (the model changed under its name).
        bail!(
            "the cached vectors do not match the model's: remove {}",
            cache_file
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        );
    }

    let mut scored: Vec<(f32, usize)> = keys
        .iter()
        .enumerate()
        .filter_map(|(i, k)| Some((dot(&q, store.get(k)?), i)))
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.truncate(top);

    if let Some(file) = &cache_file {
        // Best effort: a cache that cannot be written is a slower next time.
        let _ = save(file, &store, &keys);
    }

    let mut out = format!(
        "{} chunks of {files} files, by {model} ({fresh} embedded now)",
        chunks.len()
    );
    if cut {
        out.push_str(&format!(
            "; stopped at {MAX_CHUNKS} chunks: narrow `paths` or `glob` to search the rest"
        ));
    }
    for (score, i) in scored {
        let c = &chunks[i];
        out.push_str(&format!(
            "\n\n{}:{}-{} ({score:.2})",
            c.path, c.start, c.end
        ));
        for line in c.text.lines().filter(|l| !l.trim().is_empty()).take(3) {
            out.push_str(&format!(
                "\n    {}",
                crate::events::truncate(line.trim_end(), 120).0
            ));
        }
    }
    Ok(crate::tools::with_left_out(out, kept.as_deref()))
}

/// The chunks of the files under `paths`, how many files, and whether
/// [`MAX_CHUNKS`] cut them short. What `kept` hides is not read.
fn collect(
    ctx: &ToolCtx,
    args: &Value,
    kept: Option<Arc<Screen>>,
) -> Result<(Vec<Chunk>, usize, bool)> {
    let paths: Vec<&str> = match args.get("paths").and_then(Value::as_array) {
        Some(list) if !list.is_empty() => list.iter().filter_map(Value::as_str).collect(),
        _ => vec!["."],
    };
    let matcher = match args.get("glob").and_then(Value::as_str) {
        Some(g) => Some(
            globset::Glob::new(g)
                .with_context(|| format!("invalid glob {g:?}"))?
                .compile_matcher(),
        ),
        None => None,
    };
    let mut chunks = Vec::new();
    let mut seen = HashSet::new();
    let mut files = 0;
    for path in paths {
        let start = ctx.resolve(path)?;
        if !start.exists() {
            bail!("{path} does not exist");
        }
        // The walk does not ask about where it starts.
        if let Some(why) = (kept.as_ref()).and_then(|kept| kept.refusal(&start, "a search")) {
            bail!("{path} is {why}");
        }
        let walk = ignore::WalkBuilder::new(&start)
            .filter_entry(crate::tools::walk_filter(ctx.project_root, kept.clone()))
            .build();
        for entry in walk.flatten() {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let file = entry.path();
            if let Some(m) = &matcher
                && !file.file_name().is_some_and(|n| m.is_match(n))
            {
                continue;
            }
            if !seen.insert(file.to_path_buf()) {
                continue;
            }
            if entry.metadata().map_or(true, |m| m.len() > MAX_FILE) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            if text.contains('\0') {
                continue;
            }
            let rel = file
                .strip_prefix(ctx.project_root)
                .unwrap_or(file)
                .display()
                .to_string();
            let before = chunks.len();
            chunk(&rel, &text, &mut chunks);
            if chunks.len() > before {
                files += 1;
            }
            if chunks.len() >= MAX_CHUNKS {
                chunks.truncate(MAX_CHUNKS);
                return Ok((chunks, files, true));
            }
        }
    }
    Ok((chunks, files, false))
}

/// Cut `text` into chunks of at most [`CHUNK_LINES`] lines and about
/// [`CHUNK_BYTES`] bytes (a longer line is a chunk of its own, cut).
fn chunk(path: &str, text: &str, out: &mut Vec<Chunk>) {
    let mut start = 0;
    let mut body = String::new();
    let mut lines = 0;
    let mut flush = |start: usize, end: usize, body: &mut String| {
        if !body.trim().is_empty() {
            out.push(Chunk {
                path: path.to_string(),
                start: start + 1,
                end,
                text: std::mem::take(body),
            });
        }
        body.clear();
    };
    for (i, line) in text.lines().enumerate() {
        let line = crate::events::truncate(line, CHUNK_BYTES).0;
        if lines > 0 && (lines == CHUNK_LINES || body.len() + line.len() > CHUNK_BYTES) {
            flush(start, i, &mut body);
            start = i;
            lines = 0;
        }
        body.push_str(line);
        body.push('\n');
        lines += 1;
    }
    let total = text.lines().count();
    flush(start, total, &mut body);
}

/// `POST /v1/embeddings`: one unit vector per text.
fn embed(server: &Server, model: &str, texts: &[String]) -> Result<Vec<Vec<f32>>> {
    let body = json!({"model": model, "input": texts, "encoding_format": "base64"});
    let reply = server.post_json("/v1/embeddings", &body, call::LONG)?;
    let mut data = reply["data"]
        .as_array()
        .cloned()
        .ok_or_else(|| anyhow!("the embeddings answer has no data"))?;
    if data.len() != texts.len() {
        bail!("{} vectors for {} texts", data.len(), texts.len());
    }
    data.sort_by_key(|d| d["index"].as_u64().unwrap_or(0));
    data.iter().map(|d| vector(&d["embedding"])).collect()
}

/// An embedding, base64 of little-endian `f32`s or a list of numbers,
/// scaled to unit length.
fn vector(v: &Value) -> Result<Vec<f32>> {
    let mut out: Vec<f32> = match v {
        Value::String(b64) => {
            let bytes = crate::js::encoding::base64_decode(b64)
                .map_err(|e| anyhow!("an embedding: {e}"))?;
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect()
        }
        Value::Array(list) => list
            .iter()
            .map(|x| x.as_f64().map(|x| x as f32))
            .collect::<Option<_>>()
            .ok_or_else(|| anyhow!("an embedding holds something else than numbers"))?,
        _ => bail!("an embedding is neither base64 nor a list"),
    };
    if out.is_empty() {
        bail!("an empty embedding");
    }
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        out.iter_mut().for_each(|x| *x /= norm);
    }
    Ok(out)
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// FNV-1a, 64 bits: the same key for the same text in every build.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// A model's cache: its vectors by the key of their text. A file that is
/// missing, or not one, is an empty cache.
fn load(file: &Path) -> HashMap<u64, Vec<f32>> {
    let read = || -> Option<HashMap<u64, Vec<f32>>> {
        let mut r = BufReader::new(std::fs::File::open(file).ok()?);
        let mut head = [0u8; 12];
        r.read_exact(&mut head).ok()?;
        if &head[..8] != MAGIC {
            return None;
        }
        let dims = u32::from_le_bytes(head[8..12].try_into().ok()?) as usize;
        let mut map = HashMap::new();
        let mut record = vec![0u8; 8 + dims * 4];
        while r.read_exact(&mut record).is_ok() {
            let key = u64::from_le_bytes(record[..8].try_into().ok()?);
            let v = record[8..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            map.insert(key, v);
        }
        Some(map)
    };
    read().unwrap_or_default()
}

/// Write the cache: the vectors of this search's chunks (`used`) first,
/// then the others, up to [`MAX_CACHE`].
fn save(file: &Path, store: &HashMap<u64, Vec<f32>>, used: &[u64]) -> Result<()> {
    let Some(dims) = store.values().next().map(Vec::len) else {
        return Ok(());
    };
    let dir = file.parent().ok_or_else(|| anyhow!("no directory"))?;
    std::fs::create_dir_all(dir)?;
    let tmp: PathBuf = file.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut w = BufWriter::new(std::fs::File::create(&tmp)?);
        w.write_all(MAGIC)?;
        w.write_all(&(dims as u32).to_le_bytes())?;
        let mut written = HashSet::new();
        let order = used.iter().chain(store.keys());
        for key in order {
            if written.len() >= MAX_CACHE {
                break;
            }
            let Some(v) = store.get(key).filter(|v| v.len() == dims) else {
                continue;
            };
            if !written.insert(*key) {
                continue;
            }
            w.write_all(&key.to_le_bytes())?;
            for x in v {
                w.write_all(&x.to_le_bytes())?;
            }
        }
        w.flush()?;
    }
    std::fs::rename(&tmp, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oxinfer::call::fake;
    use crate::tools::FileState;

    #[test]
    fn files_are_cut_into_chunks_of_lines() {
        let text: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let mut out = Vec::new();
        chunk("a.rs", &text, &mut out);
        let spans: Vec<(usize, usize)> = out.iter().map(|c| (c.start, c.end)).collect();
        assert_eq!(spans, vec![(1, 40), (41, 80), (81, 100)]);
        assert!(out[0].text.starts_with("line 1\n"));
        assert!(out[2].text.ends_with("line 100\n"));
        assert!(out[0].embedded().starts_with("a.rs\nline 1\n"));

        // Long lines: a chunk stops before it would pass the byte bound.
        let long = format!(
            "{}\n{}\n{}\n",
            "a".repeat(1000),
            "b".repeat(1000),
            "c".repeat(9000)
        );
        let mut out = Vec::new();
        chunk("b.txt", &long, &mut out);
        let spans: Vec<(usize, usize)> = out.iter().map(|c| (c.start, c.end)).collect();
        assert_eq!(spans, vec![(1, 1), (2, 2), (3, 3)]);
        assert!(out[2].text.len() <= CHUNK_BYTES + 1);

        let mut none = Vec::new();
        chunk("c", "\n  \n", &mut none);
        assert!(none.is_empty());
    }

    #[test]
    fn vectors_come_as_base64_or_numbers_and_are_unit() {
        let b64 = crate::tools::base64_encode(
            &[3.0f32, 4.0]
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .collect::<Vec<_>>(),
        );
        assert_eq!(vector(&json!(b64)).unwrap(), vec![0.6, 0.8]);
        assert_eq!(vector(&json!([0.0, 2.0])).unwrap(), vec![0.0, 1.0]);
        assert!(vector(&json!({})).is_err());
        assert!(vector(&json!([])).is_err());
    }

    #[test]
    fn the_cache_round_trips_and_keeps_what_was_used() {
        let dir = crate::testdir::root().join(format!("atelier-emb-{}", std::process::id()));
        let file = dir.join("m.bin");
        let mut store = HashMap::new();
        store.insert(1u64, vec![1.0f32, 0.0]);
        store.insert(2u64, vec![0.0f32, 1.0]);
        save(&file, &store, &[2]).unwrap();
        assert_eq!(load(&file), store);
        assert!(load(&dir.join("missing.bin")).is_empty());
        std::fs::write(&file, b"garbage").unwrap();
        assert!(load(&file).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fake model that puts each text on the axis of the first of its
    /// words it knows.
    fn fake_vector(text: &str) -> Vec<f32> {
        let words = ["retry", "parse", "render"];
        let mut v = vec![0.01f32; words.len()];
        if let Some(i) = words.iter().position(|w| text.contains(w)) {
            v[i] = 1.0;
        }
        v
    }

    #[test]
    fn chunks_are_ranked_by_meaning_and_embedded_once() {
        let (server, seen) = fake::serve(Box::new(|req| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let data: Vec<Value> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, t)| json!({"index": i, "embedding": fake_vector(t.as_str().unwrap())}))
                .collect();
            fake::json(200, json!({"data": data}))
        }));
        let root = crate::testdir::root().join(format!("atelier-sem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/net.rs"),
            "fn send() {\n    // retry on failure\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/text.rs"), "fn parse() {}\n").unwrap();
        std::fs::write(root.join("README.md"), "render the page\n").unwrap();
        std::fs::write(root.join("blob.bin"), b"\0\x01\x02").unwrap();
        let cache = root.join(".cache");
        let mut fstate = FileState::new();
        let ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };

        let args = json!({"query": "where do we retry", "top_k": 2});
        let out = search(&ctx, &server, "mini", &args, Some(&cache)).unwrap();
        let mut lines = out.lines();
        assert_eq!(
            lines.next(),
            Some("3 chunks of 3 files, by mini (3 embedded now)")
        );
        assert_eq!(lines.nth(1), Some("src/net.rs:1-3 (1.00)"));
        assert_eq!(lines.next(), Some("    fn send() {"));
        let requests = seen.lock().unwrap().len();
        assert_eq!(requests, 2, "the chunks in one batch, then the query");

        // Again: only the query is embedded.
        let args = json!({"query": "parse", "paths": ["src"], "glob": "*.rs"});
        let out = search(&ctx, &server, "mini", &args, Some(&cache)).unwrap();
        assert!(
            out.starts_with("2 chunks of 2 files, by mini (0 embedded now)"),
            "{out}"
        );
        assert!(
            out.contains("\n\nsrc/text.rs:1-1 (1.00)\n    fn parse() {}"),
            "{out}"
        );
        assert_eq!(seen.lock().unwrap().len(), requests + 1);

        assert!(
            search(
                &ctx,
                &server,
                "mini",
                &json!({"query": "x", "paths": ["../"]}),
                None
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file `read` may not open is not found by meaning either: it is
    /// not read, so nothing of it is sent to the embedding model or quoted
    /// in the result, which says what was left out.
    #[test]
    fn what_read_may_not_open_is_neither_embedded_nor_quoted() {
        use crate::permissions::Mode;
        use crate::permissions::screen::testing::{Project, policy};

        let (server, seen) = fake::serve(Box::new(|req| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let data: Vec<Value> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, t)| json!({"index": i, "embedding": fake_vector(t.as_str().unwrap())}))
                .collect();
            fake::json(200, json!({"data": data}))
        }));
        let project = Project::with(
            "sem-kept",
            &[
                ("src/net.rs", "fn send() {\n    // retry on failure\n}\n"),
                ("secrets/plan.md", "retry with the token KEPT-BACK\n"),
                ("keys/a.key", "retry KEPT-BACK-TOO\n"),
            ],
        );
        let root = &project.0;
        let mut fstate = FileState::new();
        let ctx = ToolCtx {
            project_root: root,
            fstate: &mut fstate,
            approved: false,
        };
        let rules = policy(&["read(*.key)"], &["read(secrets/**)"]);
        // The call as a session runs it: under the screen of its rules.
        let under = |args: Value| {
            let screen = rules.screen("semantic_search", &args, root, Mode::AutoEdit);
            let _lent = crate::tools::lend(screen.map(Arc::new));
            search(&ctx, &server, "mini", &args, None).map_err(|e| format!("{e:#}"))
        };
        let from = format!("(project, {})", root.join("atelier.toml").display());

        let out = under(json!({"query": "where do we retry"})).unwrap();
        assert!(out.starts_with("1 chunks of 1 files, by mini"), "{out}");
        assert!(out.contains("src/net.rs:1-3"), "{out}");
        assert!(!out.contains("KEPT-BACK"), "{out}");
        assert!(
            out.contains(&format!(
                "\n[1 path left out by the permission rule `read(secrets/**)` {from}. The \
                 user has ruled them out: do not go after them another way.]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "\n[1 path left out: the permission rule `read(*.key)` {from} asks before \
                 they are read, and a search asks nobody."
            )),
            "{out}"
        );
        // Nothing of either file went to the model.
        let sent: String = seen.lock().unwrap().iter().map(|r| r.text()).collect();
        assert!(sent.contains("retry on failure"), "{sent}");
        assert!(!sent.contains("KEPT-BACK"), "{sent}");

        // Pointed at such a path, it reads nothing: a directory's files
        // are all left out, and a file is refused.
        let none = under(json!({"query": "retry", "paths": ["secrets"]})).unwrap_err();
        assert!(
            none.starts_with("no text files to search there\n[1 path left out"),
            "{none}"
        );
        let refused = under(json!({"query": "retry", "paths": ["src", "secrets/plan.md"]}));
        assert_eq!(
            refused.unwrap_err(),
            format!(
                "secrets/plan.md is left out by the permission rule `read(secrets/**)` {from}. \
                 The user has ruled it out: do not go after it another way."
            )
        );
        // A file the user was asked about, and said yes to, is searched.
        let out = under(json!({"query": "retry", "paths": ["keys/a.key"]})).unwrap();
        assert!(out.contains("keys/a.key:1-1"), "{out}");
        let sent: String = seen.lock().unwrap().iter().map(|r| r.text()).collect();
        assert!(sent.contains("KEPT-BACK-TOO") && !sent.contains("token KEPT-BACK"));
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::oxinfer::call::live::{self as l, server};
    use crate::tools::FileState;

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn finds_the_file_about_the_question() {
        let Some(server) = server() else { return };
        let root = l::project("semantic");
        let files = [
            (
                "net.rs",
                "/// Send the request again after a delay when the server fails.\n\
                 fn backoff_and_resend(req: &Request) {}\n",
            ),
            (
                "color.rs",
                "/// Mix two colors of the palette.\nfn blend(a: Rgb, b: Rgb) -> Rgb {}\n",
            ),
            (
                "auth.rs",
                "/// Check the user's password against the stored hash.\n\
                 fn login(user: &str, password: &str) {}\n",
            ),
        ];
        for (name, text) in files {
            std::fs::write(root.join(name), text).unwrap();
        }
        let cache = root.join(".cache");
        let mut fstate = FileState::new();
        let ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: true,
        };
        let args = json!({"query": "where are failed requests retried", "top_k": 3});
        let out = search(&ctx, &server, l::EMBEDDING, &args, Some(&cache)).unwrap();
        eprintln!("{out}");
        assert!(out.contains("(3 embedded now)"), "{out}");
        assert!(
            out.lines().nth(2).unwrap().starts_with("net.rs:1-2 "),
            "{out}"
        );
        let args = json!({"query": "sign in with a password"});
        let out = search(&ctx, &server, l::EMBEDDING, &args, Some(&cache)).unwrap();
        eprintln!("{out}");
        assert!(out.contains("(0 embedded now)"), "{out}");
        assert!(
            out.lines().nth(2).unwrap().starts_with("auth.rs:1-2 "),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
