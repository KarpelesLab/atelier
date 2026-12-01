//! Images and vision on an oxinfer server: `image_generate`, `image_edit`,
//! `ocr` and `depth`.
//!
//! Each tool is one request to the server ([`super::Server`]) on the model
//! of its kind — the one the call names, else `[oxinfer]`'s, else the
//! server's best ([`super::Server::model_for`]) — and what comes back is
//! written into the project, confined like every file tool
//! ([`ToolCtx::resolve`]). A picture the tool made is also returned as an
//! image, so a model that sees images sees what it made (up to the size
//! `read` returns, [`MAX_IMAGE_BYTES`]).
//!
//! They run unprompted — they only write inside the project — except when
//! the model would first have to be downloaded ([`call::needs_download`]).
//!
//! A request waits for its answer whole: a tool call has no way to report
//! progress while it runs, so the server's per-step progress stream is not
//! used. The timeouts are generous: loading a large image model onto the
//! GPU takes minutes, downloading it longer.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};

use super::call::{self, Upload, shown};
use super::{Kind, Part, Server, multipart};
use crate::tools::{
    MAX_IMAGE_BYTES, Tool, ToolCtx, ToolImage, ToolOutput, ToolSpec, base64_encode, path_arg,
};

/// How long a request may take when its model is on a disk of the cluster:
/// loading it, then running (50 steps of a large image model at 1024x1024
/// can take most of an hour on a modest GPU).
const RUN_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// … and when it is downloaded first.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(3 * 60 * 60);
/// The most images of one `image_generate` call.
const MAX_N: u64 = 8;
/// OCR text returned past this is cut (bytes).
const MAX_TEXT: usize = 100_000;
/// Where generated images go when the call names no path.
const DEFAULT_DIR: &str = "images";

/// Add the image and vision tools to `reg`.
pub fn register(reg: &mut crate::tools::ToolRegistry) {
    reg.register(Box::new(ImageGenerateTool));
    reg.register(Box::new(ImageEditTool));
    reg.register(Box::new(OcrTool));
    reg.register(Box::new(DepthTool));
}

/// The server and the model a call runs on, and how long it may take.
struct Target {
    server: Server,
    model: String,
    timeout: Duration,
}

/// The target of a call about to run (see [`call::ready`]: refused when it
/// would download its model unapproved).
fn ready(ctx: &ToolCtx, kind: Kind, args: &Value) -> Result<Target> {
    let t = call::ready(ctx, kind, args)?;
    Ok(Target {
        timeout: if t.present {
            RUN_TIMEOUT
        } else {
            DOWNLOAD_TIMEOUT
        },
        server: t.server,
        model: t.model,
    })
}

/// The common optional fields of generation and editing, as they are
/// sent: `(name, value)`, numbers as their JSON text.
fn image_options(args: &Value) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    for (name, number) in [
        ("size", false),
        ("seed", true),
        ("steps", true),
        ("guidance", true),
        ("negative_prompt", false),
        ("strength", true),
    ] {
        let v = &args[name];
        let ok = if number { v.is_number() } else { v.is_string() };
        if ok {
            out.push((name, v.clone()));
        }
    }
    out
}

fn validate_size(args: &Value) -> Result<()> {
    if let Some(size) = args["size"].as_str() {
        let ok = size
            .split_once('x')
            .is_some_and(|(w, h)| w.parse::<u32>().is_ok() && h.parse::<u32>().is_ok());
        if !ok {
            bail!("size must be WIDTHxHEIGHT, e.g. 1024x1024 (got {size:?})");
        }
    }
    Ok(())
}

fn n_of(args: &Value) -> Result<u64> {
    let n = args["n"].as_u64().unwrap_or(1);
    if n == 0 || n > MAX_N {
        bail!("n must be between 1 and {MAX_N}");
    }
    Ok(n)
}

/// The `/v1/images/generations` body.
fn generation_body(model: &str, prompt: &str, n: u64, args: &Value) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("prompt".into(), json!(prompt));
    body.insert("n".into(), json!(n));
    body.insert("response_format".into(), json!("b64_json"));
    for (name, value) in image_options(args) {
        // `strength` is an edit's.
        if name != "strength" {
            body.insert(name.into(), value);
        }
    }
    Value::Object(body)
}

/// The PNGs of an images answer: `data[].b64_json`, or `data[].url` as a
/// data URL.
fn images_of(answer: &Value) -> Result<Vec<Vec<u8>>> {
    let data = answer["data"]
        .as_array()
        .ok_or_else(|| anyhow!("the server's answer has no images: {}", clip(answer)))?;
    let mut out = Vec::new();
    for item in data {
        let b64 = match (item["b64_json"].as_str(), item["url"].as_str()) {
            (Some(b), _) => b,
            (None, Some(url)) => url
                .split_once(";base64,")
                .map(|(_, b)| b)
                .ok_or_else(|| anyhow!("an image came back as a URL, not data: {url}"))?,
            _ => bail!("an image of the answer has no data: {}", clip(item)),
        };
        out.push(decode(b64)?);
    }
    if out.is_empty() {
        bail!("the server answered with no image");
    }
    Ok(out)
}

fn decode(b64: &str) -> Result<Vec<u8>> {
    crate::js::encoding::base64_decode(b64).map_err(|e| anyhow!("the image's base64: {e}"))
}

fn clip(v: &Value) -> String {
    let text = v.to_string();
    crate::events::truncate(&text, 300).0.to_string()
}

/// A file name from a prompt's first words: `a-red-fox-in-snow`.
fn slug(prompt: &str) -> String {
    let mut out = String::new();
    for word in prompt
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if out.len() + word.len() > 40 {
            break;
        }
        if !out.is_empty() {
            out.push('-');
        }
        out.extend(word.chars().flat_map(char::to_lowercase));
    }
    if out.is_empty() {
        "image".to_string()
    } else {
        out
    }
}

/// Where the `n` images of a call go. A path the call names is used as it
/// is (numbered `-1`, `-2`, … when there are several); else free names
/// from `default_stem` in `default_dir`.
fn output_paths(
    ctx: &ToolCtx,
    named: Option<&str>,
    default_dir: &Path,
    default_stem: &str,
    ext: &str,
    n: usize,
) -> Result<Vec<PathBuf>> {
    if let Some(named) = named {
        let mut path = ctx.resolve(named)?;
        if path.extension().is_none() {
            path.set_extension(ext);
        }
        if n == 1 {
            return Ok(vec![path]);
        }
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = path
            .extension()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        return Ok((1..=n)
            .map(|i| dir.join(format!("{stem}-{i}.{ext}")))
            .collect());
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for i in 1..=n {
        let stem = if n == 1 {
            default_stem.to_string()
        } else {
            format!("{default_stem}-{i}")
        };
        out.push(call::output_path(ctx, None, default_dir, &stem, ext)?);
    }
    Ok(out)
}

fn is_video(path: &str) -> bool {
    call::content_type(Path::new(path)).starts_with("video/")
}

/// A multipart form of text fields and files, owned.
#[derive(Default)]
struct Form {
    texts: Vec<(String, String)>,
    files: Vec<(String, Upload)>,
}

impl Form {
    fn text(&mut self, name: &str, value: impl Into<String>) {
        self.texts.push((name.to_string(), value.into()));
    }

    fn file(&mut self, name: &str, upload: Upload) {
        self.files.push((name.to_string(), upload));
    }

    /// A JSON value as a form field: strings as they are, numbers as text.
    fn value(&mut self, name: &str, value: &Value) {
        match value {
            Value::String(s) => self.text(name, s.clone()),
            other => self.text(name, other.to_string()),
        }
    }

    fn encode(&self) -> (String, Vec<u8>) {
        let mut fields: Vec<(&str, Part)> = Vec::new();
        for (name, value) in &self.texts {
            fields.push((name, Part::Text(value)));
        }
        for (name, u) in &self.files {
            let part = Part::File {
                name: &u.name,
                content_type: u.content_type,
                data: &u.data,
            };
            fields.push((name, part));
        }
        multipart(&fields)
    }
}

fn post_form(t: &Target, path: &str, form: &Form) -> Result<super::Reply> {
    let (content_type, body) = form.encode();
    let send = |body| {
        t.server
            .request("POST", path, Some(&content_type), body, t.timeout)
    };
    match send(body.clone()) {
        Err(e) if unlisted(&e) && t.server.admin() => {
            // Some models (OCRia's ONNX files) are fetched only once the
            // server lists them: list it, which loads it, and ask again.
            // The call was approved for the download (see `call`).
            t.server
                .post_json(
                    "/api/web/models/load",
                    &json!({"model": t.model}),
                    super::QUICK,
                )
                .with_context(|| format!("{e:#}; listing {} on the server failed", t.model))?;
            send(body)
        }
        other => other,
    }
}

/// Whether a request failed because the server does not list its model
/// and cannot fetch it on demand.
fn unlisted(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("is not listed, and cannot be fetched")
}

/// What a call that wrote images returns: the paths, and the images
/// themselves while they fit.
fn image_output(ctx: &ToolCtx, header: String, written: &[(PathBuf, Vec<u8>)]) -> ToolOutput {
    let mut text = header;
    let mut images = Vec::new();
    for (path, data) in written {
        let (w, h) = png_size(data).unwrap_or((0, 0));
        let dims = if w > 0 {
            format!("{w}x{h}, ")
        } else {
            String::new()
        };
        text.push_str(&format!(
            "\n- {} ({dims}{})",
            shown(ctx, path),
            super::size(data.len() as u64)
        ));
        if (data.len() as u64) <= MAX_IMAGE_BYTES {
            images.push(ToolImage {
                mime: "image/png".to_string(),
                data: base64_encode(data),
            });
        } else {
            text.push_str(" — too large to show here");
        }
    }
    ToolOutput { text, images }
}

/// A PNG's width and height, from its header.
fn png_size(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 24 || &data[..8] != b"\x89PNG\r\n\x1a\n" || &data[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(data[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(data[20..24].try_into().ok()?);
    Some((w, h))
}

fn secs(start: Instant) -> String {
    format!("{:.1} s", start.elapsed().as_secs_f64())
}

fn model_property(what: &str) -> Value {
    json!({
        "type": "string",
        "description": format!(
            "The {what} model to run (a model id, Hugging Face repository or catalog preset). \
             Default: [oxinfer] in atelier.toml, else the server's best one loaded or on disk."
        )
    })
}

// ---- image_generate ----

pub struct ImageGenerateTool;

impl Tool for ImageGenerateTool {
    fn name(&self) -> &str {
        "image_generate"
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Image, root, args)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Generate images from a text prompt with the oxinfer server's image \
                model, written as PNG files into the project; you are shown the result. \
                Generation takes seconds to minutes (loading the model the first time, longer)."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "What to draw."},
                    "path": {"type": "string", "description": format!(
                        "Where to write the PNG, in the project (several images: numbered -1, -2, ...). \
                         Default: {DEFAULT_DIR}/<words of the prompt>.png, never overwriting.")},
                    "size": {"type": "string", "description": "WIDTHxHEIGHT, e.g. 1024x1024 (default: the model's)."},
                    "n": {"type": "integer", "description": format!("How many images (1-{MAX_N}, default 1).")},
                    "seed": {"type": "integer", "description": "Seed, for a reproducible image."},
                    "steps": {"type": "integer", "description": "Denoising steps (default: the model's)."},
                    "guidance": {"type": "number", "description": "Guidance scale (default: the model's)."},
                    "negative_prompt": {"type": "string", "description": "What to keep out of the image."},
                    "model": model_property("image"),
                },
                "required": ["prompt"],
            }),
        }
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        self.call_output(ctx, args).map(|o| o.text)
    }

    fn call_output(&self, ctx: &mut ToolCtx, args: Value) -> Result<ToolOutput> {
        let prompt = args["prompt"]
            .as_str()
            .filter(|p| !p.trim().is_empty())
            .ok_or_else(|| anyhow!("missing required argument 'prompt'"))?;
        validate_size(&args)?;
        let n = n_of(&args)?;
        let named = args["path"].as_str().filter(|p| !p.trim().is_empty());
        // Checked before the server is asked anything.
        if let Some(p) = named {
            ctx.resolve(p)?;
        }
        let t = ready(ctx, Kind::Image, &args)?;
        generate(ctx, &t, prompt, n, named, &args)
    }
}

/// `image_generate` on its server and model, the arguments checked.
fn generate(
    ctx: &mut ToolCtx,
    t: &Target,
    prompt: &str,
    n: u64,
    named: Option<&str>,
    args: &Value,
) -> Result<ToolOutput> {
    let start = Instant::now();
    let answer = t
        .server
        .post_json(
            "/v1/images/generations",
            &generation_body(&t.model, prompt, n, args),
            t.timeout,
        )
        .with_context(|| format!("generating with {} on {}", t.model, t.server.label()))?;
    let pngs = images_of(&answer)?;
    let dir = ctx.project_root.join(DEFAULT_DIR);
    let paths = output_paths(ctx, named, &dir, &slug(prompt), "png", pngs.len())?;
    let mut written = Vec::new();
    for (path, data) in paths.into_iter().zip(pngs) {
        call::write(ctx, &path, &data)?;
        written.push((path, data));
    }
    let header = format!(
        "generated {} image{} with {} in {}:",
        written.len(),
        if written.len() == 1 { "" } else { "s" },
        t.model,
        secs(start)
    );
    Ok(image_output(ctx, header, &written))
}

// ---- image_edit ----

pub struct ImageEditTool;

/// The `image` argument: one path or several.
fn image_paths(args: &Value) -> Result<Vec<String>> {
    let list: Vec<String> = match &args["image"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    let list: Vec<String> = list.into_iter().filter(|p| !p.trim().is_empty()).collect();
    if list.is_empty() {
        bail!("missing required argument 'image' (a path, or a list of paths)");
    }
    Ok(list)
}

/// The `/v1/images/edits` form, without the files.
fn edit_form(model: &str, prompt: &str, args: &Value) -> Form {
    let mut form = Form::default();
    form.text("model", model);
    form.text("prompt", prompt);
    form.text("response_format", "b64_json");
    if let Some(n) = args["n"].as_u64() {
        form.text("n", n.to_string());
    }
    for (name, value) in image_options(args) {
        form.value(name, &value);
    }
    form
}

impl Tool for ImageEditTool {
    fn name(&self) -> &str {
        "image_edit"
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Image, root, args)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Edit images of the project with the oxinfer server's image model, \
                following a prompt: the result is written as a PNG and you are shown it. \
                Several input images are for models that combine them (Qwen-Image-Edit, \
                OmniGen2); `mask` (white = repaint) is for inpainting models; `strength` (0-1) \
                is how far image-to-image strays from the input."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "image": {
                        "description": "The image to edit (a path in the project), or a list of them.",
                        "anyOf": [
                            {"type": "string"},
                            {"type": "array", "items": {"type": "string"}}
                        ]
                    },
                    "prompt": {"type": "string", "description": "The edit to make."},
                    "path": {"type": "string", "description":
                        "Where to write the result, in the project. Default: <image>-edited.png beside the first image, never overwriting."},
                    "mask": {"type": "string", "description": "A mask image (path in the project): white where to repaint."},
                    "strength": {"type": "number", "description": "Image to image: how much to change (0-1)."},
                    "size": {"type": "string", "description": "WIDTHxHEIGHT of the result (default: the input's or the model's)."},
                    "n": {"type": "integer", "description": format!("How many results (1-{MAX_N}, default 1).")},
                    "seed": {"type": "integer"},
                    "steps": {"type": "integer"},
                    "guidance": {"type": "number"},
                    "negative_prompt": {"type": "string"},
                    "model": model_property("image"),
                },
                "required": ["image", "prompt"],
            }),
        }
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        self.call_output(ctx, args).map(|o| o.text)
    }

    fn call_output(&self, ctx: &mut ToolCtx, args: Value) -> Result<ToolOutput> {
        let inputs = image_paths(&args)?;
        let prompt = args["prompt"]
            .as_str()
            .filter(|p| !p.trim().is_empty())
            .ok_or_else(|| anyhow!("missing required argument 'prompt'"))?;
        validate_size(&args)?;
        n_of(&args)?;
        let named = args["path"].as_str().filter(|p| !p.trim().is_empty());
        if let Some(p) = named {
            ctx.resolve(p)?;
        }
        let uploads = inputs
            .iter()
            .map(|p| call::upload(ctx, p))
            .collect::<Result<Vec<_>>>()?;
        let mask = match args["mask"].as_str().filter(|p| !p.trim().is_empty()) {
            Some(m) => Some(call::upload(ctx, m)?),
            None => None,
        };
        let t = ready(ctx, Kind::Image, &args)?;
        edit(ctx, &t, prompt, &inputs, uploads, mask, named, &args)
    }
}

/// `image_edit` on its server and model, the arguments checked and the
/// files read.
#[allow(clippy::too_many_arguments)]
fn edit(
    ctx: &mut ToolCtx,
    t: &Target,
    prompt: &str,
    inputs: &[String],
    uploads: Vec<Upload>,
    mask: Option<Upload>,
    named: Option<&str>,
    args: &Value,
) -> Result<ToolOutput> {
    let mut form = edit_form(&t.model, prompt, args);
    let field = if uploads.len() > 1 {
        "image[]"
    } else {
        "image"
    };
    for u in uploads {
        form.file(field, u);
    }
    if let Some(mask) = mask {
        form.file("mask", mask);
    }
    let start = Instant::now();
    let answer = post_form(t, "/v1/images/edits", &form)
        .and_then(|r| r.json())
        .with_context(|| format!("editing with {} on {}", t.model, t.server.label()))?;
    let pngs = images_of(&answer)?;
    let first = ctx.resolve(&inputs[0])?;
    let dir = first.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = first
        .file_stem()
        .map(|s| format!("{}-edited", s.to_string_lossy()))
        .unwrap_or_else(|| "edited".to_string());
    let paths = output_paths(ctx, named, &dir, &stem, "png", pngs.len())?;
    let mut written = Vec::new();
    for (path, data) in paths.into_iter().zip(pngs) {
        call::write(ctx, &path, &data)?;
        written.push((path, data));
    }
    let header = format!("edited with {} in {}:", t.model, secs(start));
    Ok(image_output(ctx, header, &written))
}

// ---- ocr ----

pub struct OcrTool;

const OCR_FORMATS: [&str; 3] = ["text", "markdown", "json"];

impl Tool for OcrTool {
    fn name(&self) -> &str {
        "ocr"
    }

    // Reads an image of the project; writes nothing.
    fn mutates(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Ocr, root, args)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Read the text of an image in the project (a scan, a screenshot, a \
                photo of a page) with the oxinfer server's OCR model. `format`: `text` (the \
                default: the lines, in reading order), `markdown` (headings, lists and tables; \
                needs the model loaded with its layout network), or `json` (every line with its \
                box and confidence)."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "The image (PNG, JPEG, WebP, ...), in the project."},
                    "format": {"type": "string", "enum": OCR_FORMATS},
                    "model": model_property("OCR"),
                },
                "required": ["path"],
            }),
        }
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        let path = path_arg(&args)?;
        let format = args["format"].as_str().unwrap_or("text");
        if !OCR_FORMATS.contains(&format) {
            bail!("format must be one of {}", OCR_FORMATS.join(", "));
        }
        let file = call::upload(ctx, path)?;
        if !file.content_type.starts_with("image/") {
            bail!("{path:?} is not an image (PNG, JPEG, WebP, GIF, BMP or TIFF)");
        }
        let t = ready(ctx, Kind::Ocr, &args)?;
        ocr(&t, path, format, file)
    }
}

/// `ocr` on its server and model, the arguments checked and the file read.
fn ocr(t: &Target, path: &str, format: &str, file: Upload) -> Result<String> {
    let mut form = Form::default();
    form.text("model", &t.model);
    form.text("response_format", format);
    form.file("file", file);
    let reply = post_form(t, "/v1/ocr", &form)
        .with_context(|| format!("reading {path:?} with {} on {}", t.model, t.server.label()))?;
    Ok(ocr_text(&reply.body, format))
}

/// The answer of `/v1/ocr`, for the model: the text as it is, JSON
/// compacted, either cut at [`MAX_TEXT`].
fn ocr_text(body: &[u8], format: &str) -> String {
    let text = String::from_utf8_lossy(body);
    let text = match format {
        "json" => serde_json::from_str::<Value>(&text)
            .map(|v| v.to_string())
            .unwrap_or_else(|_| text.into_owned()),
        _ => text.into_owned(),
    };
    if text.trim().is_empty() {
        return "[no text found]".to_string();
    }
    let (cut, cut_off) = crate::events::truncate(&text, MAX_TEXT);
    if cut_off {
        format!("{cut}\n[cut at {MAX_TEXT} bytes]")
    } else {
        text
    }
}

// ---- depth ----

pub struct DepthTool;

impl Tool for DepthTool {
    fn name(&self) -> &str {
        "depth"
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Depth, root, args)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Estimate metric depth for an image (or a video) of the project with \
                the oxinfer server's depth model (Depth Pro 2). An image gets a color depth map \
                PNG (near is warm, far is cool; you are shown it) and the focal length, fields of \
                view and depth range in meters; a video (MP4, MOV, MKV, WebM, AVI) gets its depth \
                preview as an MP4."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "The image or video, in the project."},
                    "out": {"type": "string", "description":
                        "Where to write the depth map, in the project. Default: <name>-depth.png (a video: .mp4) beside the input, never overwriting."},
                    "focal_px": {"type": "number", "description": "The focal length in pixels, when known (else EXIF, else estimated)."},
                    "model": model_property("depth"),
                },
                "required": ["path"],
            }),
        }
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        self.call_output(ctx, args).map(|o| o.text)
    }

    fn call_output(&self, ctx: &mut ToolCtx, args: Value) -> Result<ToolOutput> {
        let path = path_arg(&args)?.to_string();
        let video = is_video(&path);
        let file = call::upload(ctx, &path)?;
        if !video && !file.content_type.starts_with("image/") {
            bail!("{path:?} is neither an image nor a video");
        }
        let named = args["out"].as_str().filter(|p| !p.trim().is_empty());
        if let Some(p) = named {
            ctx.resolve(p)?;
        }
        let t = ready(ctx, Kind::Depth, &args)?;
        depth(ctx, &t, &path, file, named, &args)
    }
}

/// `depth` on its server and model, the arguments checked and the file
/// read.
fn depth(
    ctx: &mut ToolCtx,
    t: &Target,
    path: &str,
    file: Upload,
    named: Option<&str>,
    args: &Value,
) -> Result<ToolOutput> {
    let video = is_video(path);
    let mut form = Form::default();
    form.text("model", &t.model);
    if let Some(f) = args["focal_px"].as_f64() {
        form.text("focal_px", f.to_string());
    }
    form.text("response_format", if video { "mp4" } else { "json" });
    form.file("file", file);
    let endpoint = if video {
        "/v1/videos/depth"
    } else {
        "/v1/images/depth"
    };
    let start = Instant::now();
    let reply = post_form(t, endpoint, &form)
        .with_context(|| format!("depth of {path:?} with {} on {}", t.model, t.server.label()))?;
    let input = ctx.resolve(path)?;
    let dir = input.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = input
        .file_stem()
        .map(|s| format!("{}-depth", s.to_string_lossy()))
        .unwrap_or_else(|| "depth".to_string());
    let ext = if video { "mp4" } else { "png" };
    let out = output_paths(ctx, named, &dir, &stem, ext, 1)?.remove(0);
    if video {
        call::write(ctx, &out, &reply.body)?;
        return Ok(ToolOutput::text(format!(
            "depth of {path} with {} in {}: wrote {} ({})",
            t.model,
            secs(start),
            shown(ctx, &out),
            super::size(reply.body.len() as u64)
        )));
    }
    let answer = reply.json()?;
    let (png, summary) = depth_parts(&answer)?;
    call::write(ctx, &out, &png)?;
    let header = format!(
        "depth of {path} with {} in {}: {summary}",
        t.model,
        secs(start)
    );
    Ok(image_output(ctx, header, &[(out, png)]))
}

/// A `/v1/images/depth` JSON answer: the color map's PNG, and the figures
/// (focal length, fields of view, depth range) in words.
fn depth_parts(answer: &Value) -> Result<(Vec<u8>, String)> {
    let png = answer["png"]
        .as_str()
        .ok_or_else(|| anyhow!("the depth answer has no png: {}", clip(answer)))?;
    let png = decode(png)?;
    let f = |key: &str| answer[key].as_f64();
    let mut parts = Vec::new();
    if let Some(focal) = f("focal_px") {
        let source = answer["focal_source"]
            .as_str()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        parts.push(format!("focal length {focal:.0} px{source}"));
    }
    if let Some([h, v]) = answer["fov_deg"].as_array().map(Vec::as_slice)
        && let (Some(h), Some(v)) = (h.as_f64(), v.as_f64())
    {
        parts.push(format!("field of view {h:.1}° x {v:.1}°"));
    }
    if let (Some(near), Some(far)) = (f("depth_p05"), f("depth_p95")) {
        parts.push(format!(
            "depth {near:.2} m to {far:.2} m (5th to 95th percentile)"
        ));
    }
    if let Some(inf) = f("far_fraction").filter(|x| *x > 0.0) {
        parts.push(format!("{:.0}% infinitely far", inf * 100.0));
    }
    Ok((png, parts.join(", ")))
}

#[cfg(test)]
mod tests;
