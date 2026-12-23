//! The video tools: `video_generate` starts a job on the server, and
//! `video_job` follows it — its status, a wait for it to end, cancelling
//! it, and its file downloaded into the project.
//!
//! A video takes minutes to hours, so the generation is oxinfer's job
//! (`/v1/videos`, OpenAI's videos API) and not a call that blocks: as
//! with `bash`'s background jobs and `bash_output`, the agent starts it,
//! goes on, and comes back to it (`wait` blocks up to a bound). The server
//! keeps a finished job's files for an hour.
//!
//! Video models are tens of gigabytes: one is never picked unless the
//! cluster has it, and one named that it does not have asks first (see
//! [`super::call`]).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};

use super::call::{self, Target};
use super::{Kind, Server};
use crate::tools::{Tool, ToolCtx, ToolSpec};

/// How long `wait` waits by default, and at most.
const WAIT_DEFAULT: u64 = 600;
const WAIT_MAX: u64 = 3600;
/// How often `wait` asks.
const POLL: Duration = Duration::from_secs(5);

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

// -------------------------------------------------------- video_generate

pub struct VideoGenerateTool;

impl Tool for VideoGenerateTool {
    fn name(&self) -> &str {
        "video_generate"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Start generating a video (with its soundtrack) on the oxinfer \
                server, from a prompt and optionally a first and last frame. It runs in the \
                background for minutes to hours: this returns the job's id at once; follow it \
                with video_job (action wait or status), then download it into the project with \
                video_job action download."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "What the video shows (and sounds like)."},
                    "seconds": {"type": "number", "description": "Length (default the model's, about 5 s)."},
                    "size": {"type": "string", "description": "WIDTHxHEIGHT, multiples of 32 (e.g. 768x432)."},
                    "first_frame": {"type": "string", "description": "An image of the project to start from."},
                    "last_frame": {"type": "string", "description": "An image of the project to end on."},
                    "format": {"type": "string", "enum": ["mp4", "webm", "avi"], "description": "The file (default mp4)."},
                    "seed": {"type": "integer"},
                    "steps": {"type": "integer", "description": "Denoising steps (default the model's)."},
                    "model": {"type": "string", "description": "A video model id (a Hugging Face repo). Leave unset unless the user named one: the configured or loaded one is used."}
                },
                "required": ["prompt"]
            }),
        }
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Video, root, args)
    }

    // Writes nothing in the project, but sets the server to work.

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        if str_arg(&args, "prompt").is_none() {
            bail!("missing required argument 'prompt'");
        }
        let Target { server, model, .. } = call::ready(ctx, Kind::Video, &args)?;
        generate(ctx, &server, &model, &args)
    }
}

/// `video_generate` on `model` of `server`.
fn generate(ctx: &ToolCtx, server: &Server, model: &str, args: &Value) -> Result<String> {
    let body = generate_body(ctx, model, args)?;
    let job = server.post_json("/v1/videos", &body, call::LONG)?;
    let id = job["id"]
        .as_str()
        .ok_or_else(|| anyhow!("the server's answer has no job id"))?;
    Ok(format!(
        "started {}\nIt runs on the server: video_job {{\"id\": \"{id}\", \"action\": \"wait\"}} \
         to wait for it (or \"status\" to look), then \"download\" to save it in the project.",
        render_job(&job)
    ))
}

/// The body of `POST /v1/videos`: frames as `data:` URLs.
fn generate_body(ctx: &ToolCtx, model: &str, args: &Value) -> Result<Value> {
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert(
        "prompt".into(),
        json!(str_arg(args, "prompt").unwrap_or_default()),
    );
    for key in ["seconds", "seed", "steps"] {
        if let Some(v) = args.get(key).filter(|v| v.is_number()) {
            body.insert(key.into(), v.clone());
        }
    }
    if let Some(size) = str_arg(args, "size") {
        body.insert("size".into(), json!(size));
    }
    if let Some(format) = str_arg(args, "format") {
        if !["mp4", "webm", "avi"].contains(&format) {
            bail!("format {format:?}: expected mp4, webm or avi");
        }
        body.insert("response_format".into(), json!(format));
    }
    for (arg, field) in [
        ("first_frame", "input_reference"),
        ("last_frame", "last_frame"),
    ] {
        if let Some(path) = str_arg(args, arg) {
            let image = call::upload(ctx, path)?;
            if !image.content_type.starts_with("image/") {
                bail!("{arg}: {path} is not an image (png, jpeg, webp)");
            }
            let url = format!(
                "data:{};base64,{}",
                image.content_type,
                crate::tools::base64_encode(&image.data)
            );
            body.insert(field.into(), json!(url));
        }
    }
    Ok(Value::Object(body))
}

/// A job in a line or two: `video_… (model): in_progress, generating 45%
/// (step 23/50), 1m20s`.
fn render_job(job: &Value) -> String {
    let id = job["id"].as_str().unwrap_or("?");
    let status = job["status"].as_str().unwrap_or("?");
    let mut line = id.to_string();
    if let Some(model) = job["model"].as_str() {
        line.push_str(&format!(" ({model})"));
    }
    line.push_str(&format!(": {status}"));
    let running = matches!(status, "queued" | "in_progress");
    if running {
        if let Some(stage) = job["stage"].as_str().filter(|s| *s != status) {
            line.push_str(&format!(", {stage}"));
        }
        if let Some(p) = job["progress"].as_u64() {
            line.push_str(&format!(" {p}%"));
        }
        if let (Some(step), Some(steps)) = (job["step"].as_u64(), job["steps"].as_u64()) {
            line.push_str(&format!(" (step {step}/{steps})"));
        }
        let dl = &job["download"];
        if let (Some(done), Some(total)) = (dl["done"].as_u64(), dl["total"].as_u64()) {
            let file = dl["file"].as_str().unwrap_or("the model");
            line.push_str(&format!(
                " — downloading {file}: {} of {}",
                super::size(done),
                super::size(total)
            ));
        }
    }
    if let Some(secs) = job["elapsed"].as_f64() {
        line.push_str(&format!(", {} elapsed", duration(secs)));
    }
    let mut what = Vec::new();
    match &job["seconds"] {
        Value::String(s) => what.push(format!("{s} s")),
        Value::Number(n) => what.push(format!("{n} s")),
        _ => {}
    }
    if let Some(size) = job["size"].as_str() {
        what.push(size.to_string());
    }
    if job["has_audio"] == true {
        what.push("with sound".to_string());
    }
    if !what.is_empty() {
        line.push_str(&format!("; {}", what.join(", ")));
    }
    if let Some(msg) = job["error"]["message"].as_str() {
        line.push_str(&format!("\nerror: {msg}"));
    }
    if status == "completed" {
        let variants: Vec<String> = job["variants"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some(format!("{k} {}", super::size(v.as_u64()?))))
            .collect();
        if !variants.is_empty() {
            line.push_str(&format!("\nready to download: {}", variants.join(", ")));
        }
    }
    line
}

fn duration(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s / 60 % 60),
    }
}

fn finished(job: &Value) -> bool {
    matches!(
        job["status"].as_str(),
        Some("completed" | "failed" | "cancelled")
    )
}

// ------------------------------------------------------------- video_job

pub struct VideoJobTool;

impl Tool for VideoJobTool {
    fn name(&self) -> &str {
        "video_job"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Follow the video jobs video_generate started on the oxinfer server. \
                action: status (default), wait (block until it ends, up to `timeout` seconds), \
                download (save the finished video, or its audio or thumbnail, in the project), \
                cancel, delete, list."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["status", "wait", "download", "cancel", "delete", "list"]},
                    "id": {"type": "string", "description": "The job's id (video_...)."},
                    "timeout": {"type": "integer", "description": "wait: seconds at most (default 600, up to 3600)."},
                    "path": {"type": "string", "description": "download: the file to write, in the project (default <id>.mp4 at the root)."},
                    "variant": {"type": "string", "enum": ["video", "audio", "thumbnail"], "description": "download: which file (default video; audio is WAV, thumbnail PNG)."}
                }
            }),
        }
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn mutates(&self, args: &Value) -> bool {
        matches!(
            str_arg(args, "action"),
            Some("download" | "cancel" | "delete")
        )
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        let server = super::server(&call::settings(ctx.project_root))?;
        job(ctx, &server, &args, POLL)
    }
}

/// `video_job` against `server`, `wait` asking every `poll`.
fn job(ctx: &mut ToolCtx, server: &Server, args: &Value, poll: Duration) -> Result<String> {
    let action = str_arg(args, "action").unwrap_or("status");
    if action == "list" {
        let list = server.get("/v1/videos")?;
        let jobs = list["data"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if jobs.is_empty() {
            return Ok("no video jobs on the server".to_string());
        }
        return Ok(jobs.iter().map(render_job).collect::<Vec<_>>().join("\n"));
    }
    let id = str_arg(args, "id").ok_or_else(|| anyhow!("missing required argument 'id'"))?;
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("{id:?} is not a video job id");
    }
    let at = format!("/v1/videos/{id}");
    match action {
        "status" => Ok(render_job(&server.get(&at)?)),
        "wait" => {
            let secs = args
                .get("timeout")
                .and_then(Value::as_u64)
                .unwrap_or(WAIT_DEFAULT)
                .min(WAIT_MAX);
            let deadline = Instant::now() + Duration::from_secs(secs);
            loop {
                let job = server.get(&at)?;
                if finished(&job) {
                    return Ok(render_job(&job));
                }
                if Instant::now() + poll > deadline {
                    return Ok(format!(
                        "{}\nstill running after {secs} s: wait again, or come back to it later",
                        render_job(&job)
                    ));
                }
                std::thread::sleep(poll);
            }
        }
        "cancel" => {
            let job = server.post_json(&format!("{at}/cancel"), &json!({}), super::QUICK)?;
            Ok(render_job(&job))
        }
        "delete" => {
            server.request("DELETE", &at, None, Vec::new(), super::QUICK)?;
            Ok(format!("deleted {id}"))
        }
        "download" => {
            let job = server.get(&at)?;
            if job["status"] != "completed" {
                bail!("not finished: {}", render_job(&job));
            }
            let variant = str_arg(args, "variant").unwrap_or("video");
            if !["video", "audio", "thumbnail"].contains(&variant) {
                bail!("variant {variant:?}: expected video, audio or thumbnail");
            }
            let reply = server.request(
                "GET",
                &format!("{at}/content?variant={variant}"),
                None,
                Vec::new(),
                call::LONG,
            )?;
            let ext = extension(variant, reply.content_type.as_deref());
            let stem = match variant {
                "video" => id.to_string(),
                v => format!("{id}.{v}"),
            };
            let path = call::output_path(ctx, str_arg(args, "path"), ctx.project_root, &stem, ext)?;
            call::write(ctx, &path, &reply.body)?;
            Ok(format!(
                "wrote {} ({})",
                call::shown(ctx, &path),
                super::size(reply.body.len() as u64)
            ))
        }
        other => bail!("action {other:?}: expected status, wait, download, cancel, delete or list"),
    }
}

/// The file extension of a downloaded variant.
fn extension(variant: &str, content_type: Option<&str>) -> &'static str {
    let ct = content_type.unwrap_or("");
    match variant {
        "audio" => "wav",
        "thumbnail" => "png",
        _ if ct.contains("webm") => "webm",
        _ if ct.contains("avi") || ct.contains("msvideo") => "avi",
        _ => "mp4",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oxinfer::call::fake;
    use crate::tools::FileState;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn jobs_read_well() {
        let running = json!({"id": "video_1", "model": "h3", "status": "in_progress",
            "stage": "generating", "progress": 45, "step": 23, "steps": 50,
            "elapsed": 80.4, "seconds": "5.2", "size": "768x432"});
        assert_eq!(
            render_job(&running),
            "video_1 (h3): in_progress, generating 45% (step 23/50), 1m20s elapsed; 5.2 s, 768x432"
        );
        let downloading = json!({"id": "video_2", "status": "queued", "stage": "downloading",
            "progress": 0, "download": {"file": "a.safetensors", "done": 1_500_000_000u64,
            "total": 40_000_000_000u64}});
        assert_eq!(
            render_job(&downloading),
            "video_2: queued, downloading 0% — downloading a.safetensors: 1.5 GB of 40.0 GB"
        );
        let done = json!({"id": "video_3", "status": "completed", "progress": 100,
            "has_audio": true, "seconds": "5", "variants": {"video": 2_000_000, "audio": null}});
        assert_eq!(
            render_job(&done),
            "video_3: completed; 5 s, with sound\nready to download: video 2 MB"
        );
        let failed = json!({"id": "video_4", "status": "failed",
            "error": {"code": "generation_failed", "message": "out of memory"}});
        assert_eq!(render_job(&failed), "video_4: failed\nerror: out of memory");
        assert_eq!(duration(4000.0), "1h06m");
    }

    fn project(name: &str) -> std::path::PathBuf {
        let dir = crate::testdir::root().join(format!("atelier-ox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A whole job against a fake server: started, waited for while it
    /// runs, downloaded; cancelled and deleted.
    #[test]
    fn a_job_from_start_to_download() {
        let polls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&polls);
        let (server, seen) = fake::serve(Box::new(move |req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/v1/videos") => fake::json(
                    200,
                    json!({"id": "video_abc", "object": "video", "model": "h3",
                           "status": "queued", "progress": 0}),
                ),
                ("GET", "/v1/videos/video_abc") => {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    let status = if n < 2 { "in_progress" } else { "completed" };
                    fake::json(
                        200,
                        json!({"id": "video_abc", "status": status, "progress": n * 50,
                               "variants": {"video": 4}}),
                    )
                }
                ("GET", "/v1/videos/video_abc/content?variant=video") => {
                    (200, "video/webm", b"WEBM".to_vec())
                }
                ("POST", "/v1/videos/video_abc/cancel") => {
                    fake::json(200, json!({"id": "video_abc", "status": "cancelled"}))
                }
                ("DELETE", "/v1/videos/video_abc") => fake::json(200, json!({"deleted": true})),
                ("GET", "/v1/videos") => fake::json(
                    200,
                    json!({"data": [{"id": "video_abc", "status": "completed"}]}),
                ),
                _ => fake::json(404, json!({"error": {"message": "no such video"}})),
            }
        }));
        let root = project("video");
        std::fs::write(root.join("first.png"), b"\x89PNG").unwrap();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let args = json!({"prompt": "a fox", "seconds": 5, "first_frame": "first.png",
                          "format": "webm"});
        let out = generate(&ctx, &server, "h3", &args).unwrap();
        assert!(
            out.starts_with("started video_abc (h3): queued 0%"),
            "{out}"
        );
        let sent: Value = serde_json::from_slice(&seen.lock().unwrap()[0].body).unwrap();
        assert_eq!(
            sent,
            json!({"model": "h3", "prompt": "a fox", "seconds": 5, "response_format": "webm",
                   "input_reference": "data:image/png;base64,iVBORw=="})
        );
        let bad = json!({"prompt": "x", "first_frame": "missing.png"});
        assert!(generate(&ctx, &server, "h3", &bad).is_err());

        let poll = Duration::from_millis(10);
        // Not done yet: download refuses, a short wait says it still runs.
        let early = job(
            &mut ctx,
            &server,
            &json!({"id": "video_abc", "action": "download"}),
            poll,
        );
        assert!(format!("{:#}", early.unwrap_err()).contains("not finished"));
        let waited = job(
            &mut ctx,
            &server,
            &json!({"id": "video_abc", "action": "wait", "timeout": 60}),
            poll,
        )
        .unwrap();
        assert_eq!(waited, "video_abc: completed\nready to download: video 4 B");
        let out = job(
            &mut ctx,
            &server,
            &json!({"id": "video_abc", "action": "download"}),
            poll,
        );
        assert_eq!(out.unwrap(), "wrote video_abc.webm (4 B)");
        assert_eq!(std::fs::read(root.join("video_abc.webm")).unwrap(), b"WEBM");

        let cancel = json!({"id": "video_abc", "action": "cancel"});
        assert_eq!(
            job(&mut ctx, &server, &cancel, poll).unwrap(),
            "video_abc: cancelled"
        );
        let delete = json!({"id": "video_abc", "action": "delete"});
        assert_eq!(
            job(&mut ctx, &server, &delete, poll).unwrap(),
            "deleted video_abc"
        );
        let list = job(&mut ctx, &server, &json!({"action": "list"}), poll).unwrap();
        assert_eq!(list, "video_abc: completed");
        let gone = job(&mut ctx, &server, &json!({"id": "video_x"}), poll).unwrap_err();
        assert!(format!("{gone:#}").contains("no such video"));
        assert!(job(&mut ctx, &server, &json!({"id": "../x"}), poll).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_some_actions_change_anything() {
        let tool = VideoJobTool;
        assert!(!tool.mutates(&json!({"action": "wait"})));
        assert!(!tool.mutates(&json!({})));
        assert!(tool.mutates(&json!({"action": "download"})));
        assert!(tool.mutates(&json!({"action": "cancel"})));
        assert!(!tool.requires_approval_in(&json!({"action": "download"}), Path::new("/")));
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::oxinfer::call::live::{self as l, server};
    use crate::tools::FileState;

    /// Only what needs no video model: the list, and a job that is not.
    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn lists_jobs_and_says_when_one_is_not() {
        let Some(server) = server() else { return };
        let root = l::project("video");
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let list = job(&mut ctx, &server, &json!({"action": "list"}), POLL).unwrap();
        eprintln!("{list}");
        let none = job(&mut ctx, &server, &json!({"id": "video_nope"}), POLL).unwrap_err();
        assert!(format!("{none:#}").contains("video_nope"), "{none:#}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
