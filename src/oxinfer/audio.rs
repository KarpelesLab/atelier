//! The audio tools: `speech` (text to a WAV file), `transcribe` (a
//! recording to text, or subtitles) and `isolate_voice` (a recording split
//! into its voice and its background).
//!
//! Each reads and writes files of the project only, so it runs without
//! asking — unless its model would be downloaded first (see [`super::call`]).

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};

use super::call::{self, Target};
use super::{Kind, Part, Server, multipart};
use crate::tools::{Tool, ToolCtx, ToolSpec};

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn flag(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

// ---------------------------------------------------------------- speech

pub struct SpeechTool;

impl Tool for SpeechTool {
    fn name(&self) -> &str {
        "speech"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Speak a text aloud with the oxinfer server's text-to-speech model, \
                into a WAV file in the project. `list_voices: true` lists the model's voices \
                instead (do so when unsure of a voice name: a wrong one fails)."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "What to say."},
                    "path": {"type": "string", "description": "The WAV file to write, in the project (default: speech.wav at the root, numbered past existing files)."},
                    "voice": {"type": "string", "description": "A voice of the model (default: its own)."},
                    "list_voices": {"type": "boolean", "description": "List the model's voices; nothing is spoken."},
                    "model": {"type": "string", "description": "A speech model id (a Hugging Face repo). Leave unset unless the user named one: the configured or loaded one is used."},
                    "seed": {"type": "integer", "description": "Sampling seed, for a repeatable reading."},
                    "temperature": {"type": "number", "description": "Sampling temperature."}
                }
            }),
        }
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Speech, root, args)
    }

    fn mutates(&self, args: &Value) -> bool {
        !flag(args, "list_voices")
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        if !flag(&args, "list_voices") && str_arg(&args, "text").is_none() {
            bail!("missing required argument 'text' (or list_voices: true)");
        }
        let Target { server, model, .. } = call::ready(ctx, Kind::Speech, &args)?;
        speak(ctx, &server, &model, &args)
    }
}

/// `speech` on `model` of `server`.
fn speak(ctx: &mut ToolCtx, server: &Server, model: &str, args: &Value) -> Result<String> {
    let list = flag(args, "list_voices");
    let text = str_arg(args, "text");
    if list {
        return Ok(render_voices(&voices(server, model)?));
    }
    let text = text.unwrap_or_default();
    let voice = str_arg(args, "voice");
    let body = speech_body(model, text, voice, args);
    let bytes = serde_json::to_vec(&body)?;
    let reply = server.request(
        "POST",
        "/v1/audio/speech",
        Some("application/json"),
        bytes,
        call::LONG,
    );
    let reply = match reply {
        Ok(reply) => reply,
        // A wrong voice: say which there are.
        Err(e) if voice.is_some() && format!("{e:#}").contains("voice") => {
            let known = voices(server, model)
                .map(|v| format!("\n{}", render_voices(&v)))
                .unwrap_or_default();
            return Err(anyhow!("{e:#}{known}"));
        }
        Err(e) => return Err(e),
    };
    let path = call::output_path(
        ctx,
        str_arg(args, "path"),
        ctx.project_root,
        "speech",
        "wav",
    )?;
    call::write(ctx, &path, &reply.body)?;
    Ok(format!(
        "wrote {} ({}; {model}, voice {})",
        call::shown(ctx, &path),
        call::describe_audio(&reply.body),
        voice.unwrap_or("default")
    ))
}

/// The body of `POST /v1/audio/speech`.
fn speech_body(model: &str, text: &str, voice: Option<&str>, args: &Value) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), json!(text));
    body.insert("response_format".into(), json!("wav"));
    if let Some(voice) = voice {
        body.insert("voice".into(), json!(voice));
    }
    for key in ["seed", "temperature"] {
        if let Some(v) = args.get(key).filter(|v| v.is_number()) {
            body.insert(key.into(), v.clone());
        }
    }
    Value::Object(body)
}

/// `GET /v1/audio/voices` for `model` (which loads it).
fn voices(server: &Server, model: &str) -> Result<Value> {
    let path = format!(
        "/v1/audio/voices?model={}",
        crate::oauth::percent_encode(model)
    );
    server
        .request("GET", &path, None, Vec::new(), call::LONG)?
        .json()
}

fn render_voices(list: &Value) -> String {
    let model = list["model"].as_str().unwrap_or("the model");
    let default = list["default"].as_str();
    let names: Vec<String> = list["data"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|v| {
            let id = v["id"].as_str()?;
            let mut line = id.to_string();
            let extra: Vec<&str> = ["label", "language"]
                .iter()
                .filter_map(|k| v[*k].as_str())
                .filter(|s| *s != id)
                .collect();
            if !extra.is_empty() {
                line.push_str(&format!(" ({})", extra.join(", ")));
            }
            if Some(id) == default {
                line.push_str(" [default]");
            }
            Some(line)
        })
        .collect();
    let mut out = format!("voices of {model}: ");
    if names.is_empty() {
        out.push_str("none listed");
    } else {
        out.push_str(&names.join(", "));
    }
    if list["accepts_any"] == true {
        out.push_str("\nany other name is accepted too");
    }
    if let Some(aliases) = list["aliases"].as_array().filter(|a| !a.is_empty()) {
        let aliases: Vec<&str> = aliases.iter().filter_map(Value::as_str).collect();
        out.push_str(&format!(
            "\nOpenAI's names ({}) take the default",
            aliases.join(", ")
        ));
    }
    if let Some(note) = list["note"].as_str() {
        out.push_str(&format!("\n{note}"));
    }
    out
}

// ------------------------------------------------------------ transcribe

pub struct TranscribeTool;

/// What `transcribe` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Segments,
    Srt,
    Vtt,
}

impl Format {
    fn parse(name: Option<&str>) -> Result<Format> {
        Ok(match name.unwrap_or("text") {
            "text" | "json" => Format::Text,
            "segments" | "verbose_json" | "timestamps" => Format::Segments,
            "srt" => Format::Srt,
            "vtt" => Format::Vtt,
            other => bail!("format {other:?}: expected text, segments, srt or vtt"),
        })
    }

    /// The `response_format` asked of the server.
    fn request(self) -> &'static str {
        match self {
            Format::Text => "json",
            Format::Segments => "verbose_json",
            Format::Srt => "srt",
            Format::Vtt => "vtt",
        }
    }
}

impl Tool for TranscribeTool {
    fn name(&self) -> &str {
        "transcribe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Transcribe speech in an audio or video file of the project with the \
                oxinfer server's speech-to-text model (Whisper). `format`: text (default), \
                segments (timestamped lines), srt or vtt subtitles. `translate: true` gives \
                English whatever the language spoken. `output` saves the result to a file."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "The audio or video file, in the project."},
                    "format": {"type": "string", "enum": ["text", "segments", "srt", "vtt"], "description": "What to return (default text)."},
                    "translate": {"type": "boolean", "description": "Translate into English."},
                    "language": {"type": "string", "description": "The language spoken, as a code (en, fr, ja...); default: detected."},
                    "prompt": {"type": "string", "description": "Text the speech follows on from: names, spellings, style."},
                    "output": {"type": "string", "description": "Also write the result to this file in the project (e.g. talk.srt)."},
                    "model": {"type": "string", "description": "A transcription model id (a Hugging Face repo). Leave unset unless the user named one: the configured or loaded one is used."}
                },
                "required": ["path"]
            }),
        }
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Transcription, root, args)
    }

    fn mutates(&self, args: &Value) -> bool {
        str_arg(args, "output").is_some()
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        crate::tools::path_arg(&args)?;
        let Target { server, model, .. } = call::ready(ctx, Kind::Transcription, &args)?;
        transcribe(ctx, &server, &model, &args)
    }
}

/// `transcribe` on `model` of `server`.
fn transcribe(ctx: &mut ToolCtx, server: &Server, model: &str, args: &Value) -> Result<String> {
    let path = crate::tools::path_arg(args)?;
    let format = Format::parse(str_arg(args, "format"))?;
    let translate = flag(args, "translate");
    let output = str_arg(args, "output")
        .map(|p| ctx.resolve(p))
        .transpose()?;
    let input = call::upload(ctx, path)?;
    let (content_type, body) = transcription_form(
        model,
        &input,
        format,
        str_arg(args, "language"),
        str_arg(args, "prompt"),
    );
    let endpoint = match translate {
        true => "/v1/audio/translations",
        false => "/v1/audio/transcriptions",
    };
    let reply = server.request("POST", endpoint, Some(&content_type), body, call::LONG)?;
    let text = render_transcript(format, &reply.body)?;
    match output {
        Some(out) => {
            call::write(ctx, &out, text.as_bytes())?;
            let lines = text.lines().count();
            Ok(format!(
                "wrote {} ({lines} lines; {model})\n\n{}",
                call::shown(ctx, &out),
                crate::events::truncate(&text, 2000).0
            ))
        }
        None => Ok(text),
    }
}

/// The multipart body of a transcription: its content type and bytes.
fn transcription_form(
    model: &str,
    input: &call::Upload,
    format: Format,
    language: Option<&str>,
    prompt: Option<&str>,
) -> (String, Vec<u8>) {
    let mut fields = vec![
        ("model", Part::Text(model)),
        (
            "file",
            Part::File {
                name: &input.name,
                content_type: input.content_type,
                data: &input.data,
            },
        ),
        ("response_format", Part::Text(format.request())),
    ];
    if let Some(language) = language {
        fields.push(("language", Part::Text(language)));
    }
    if let Some(prompt) = prompt {
        fields.push(("prompt", Part::Text(prompt)));
    }
    multipart(&fields)
}

/// The answer of a transcription as the tool returns it.
fn render_transcript(format: Format, body: &[u8]) -> Result<String> {
    match format {
        Format::Srt | Format::Vtt => Ok(String::from_utf8_lossy(body).trim_end().to_string()),
        Format::Text => {
            let v: Value = serde_json::from_slice(body).context("the transcript is not JSON")?;
            Ok(v["text"].as_str().unwrap_or_default().trim().to_string())
        }
        Format::Segments => {
            let v: Value = serde_json::from_slice(body).context("the transcript is not JSON")?;
            Ok(render_segments(&v))
        }
    }
}

/// `verbose_json` as lines: `[0:01.20 → 0:03.60] text`, after the language
/// and the length.
fn render_segments(v: &Value) -> String {
    let mut head = Vec::new();
    if let Some(lang) = v["language"].as_str() {
        head.push(format!("language {lang}"));
    }
    if let Some(d) = v["duration"].as_f64() {
        head.push(format!("{} long", clock(d)));
    }
    let mut out = head.join(", ");
    let segments = v["segments"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    for s in segments {
        let (Some(start), Some(end)) = (s["start"].as_f64(), s["end"].as_f64()) else {
            continue;
        };
        let text = s["text"].as_str().unwrap_or_default().trim();
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("[{} → {}] {text}", clock(start), clock(end)));
    }
    if segments.is_empty() {
        let text = v["text"].as_str().unwrap_or_default().trim();
        out.push_str(&format!("\n{text}"));
    }
    out
}

/// Seconds as `m:ss.ss`, or `h:mm:ss.ss`.
fn clock(secs: f64) -> String {
    let secs = secs.max(0.0);
    let whole = secs as u64;
    let frac = secs - whole as f64;
    let (h, m, s) = (whole / 3600, whole / 60 % 60, whole % 60);
    let s = format!("{:05.2}", s as f64 + frac);
    match h {
        0 => format!("{m}:{s}"),
        h => format!("{h}:{m:02}:{s}"),
    }
}

// --------------------------------------------------------- isolate_voice

pub struct IsolateVoiceTool;

impl Tool for IsolateVoiceTool {
    fn name(&self) -> &str {
        "isolate_voice"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Split a recording of the project (audio or video) into the voice and \
                the background (music, noise), with the oxinfer server's voice isolation model. \
                Writes 48 kHz WAV files beside the input (<name>.voice.wav, \
                <name>.background.wav) unless paths are given; `keep` writes only one."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "The recording, in the project."},
                    "keep": {"type": "string", "enum": ["both", "voice", "background"], "description": "Which to write (default both)."},
                    "voice_path": {"type": "string", "description": "Where to write the voice."},
                    "background_path": {"type": "string", "description": "Where to write the background."},
                    "model": {"type": "string", "description": "An isolation model id (a Hugging Face repo). Leave unset unless the user named one: the configured or loaded one is used."}
                },
                "required": ["path"]
            }),
        }
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval_in(&self, args: &Value, root: &Path) -> bool {
        call::needs_download(self.name(), Kind::Isolation, root, args)
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        crate::tools::path_arg(&args)?;
        let Target { server, model, .. } = call::ready(ctx, Kind::Isolation, &args)?;
        isolate(ctx, &server, &model, &args)
    }
}

/// `isolate_voice` on `model` of `server`.
fn isolate(ctx: &mut ToolCtx, server: &Server, model: &str, args: &Value) -> Result<String> {
    let path = crate::tools::path_arg(args)?;
    let keep = str_arg(args, "keep").unwrap_or("both");
    let wanted: &[&str] = match keep {
        "both" => &["voice", "background"],
        "voice" => &["voice"],
        "background" => &["background"],
        other => bail!("keep {other:?}: expected both, voice or background"),
    };
    let input = call::upload(ctx, path)?;
    // Where each goes, settled before the work.
    let dir = input
        .path
        .parent()
        .unwrap_or(ctx.project_root)
        .to_path_buf();
    let stem = input
        .path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "audio".to_string());
    let mut outputs = Vec::new();
    for part in wanted {
        let given = str_arg(args, &format!("{part}_path"));
        let stem = format!("{stem}.{part}");
        outputs.push((*part, call::output_path(ctx, given, &dir, &stem, "wav")?));
    }
    let (content_type, body) = isolation_form(model, &input, keep);
    let reply = server.request(
        "POST",
        "/v1/audio/isolations",
        Some(&content_type),
        body,
        call::LONG,
    )?;
    let files: Vec<(&str, Vec<u8>)> = match keep {
        "both" => {
            let v = reply.json()?;
            let mut files = Vec::new();
            for part in wanted {
                let b64 = v[*part]
                    .as_str()
                    .ok_or_else(|| anyhow!("the server's answer has no {part}"))?;
                let data = crate::js::encoding::base64_decode(b64)
                    .map_err(|e| anyhow!("the server's {part}: {e}"))?;
                files.push((*part, data));
            }
            files
        }
        _ => vec![(wanted[0], reply.body)],
    };
    let mut lines = Vec::new();
    for ((part, data), (_, path)) in files.iter().zip(&outputs) {
        call::write(ctx, path, data)?;
        lines.push(format!(
            "{part}: {} ({})",
            call::shown(ctx, path),
            call::describe_audio(data)
        ));
    }
    Ok(format!("{}\n({model})", lines.join("\n")))
}

/// The multipart body of an isolation: both parts as JSON, or the one
/// wanted as a 16-bit WAV.
fn isolation_form(model: &str, input: &call::Upload, keep: &str) -> (String, Vec<u8>) {
    let mut fields = vec![
        ("model", Part::Text(model)),
        (
            "file",
            Part::File {
                name: &input.name,
                content_type: input.content_type,
                data: &input.data,
            },
        ),
    ];
    match keep {
        "both" => fields.push(("response_format", Part::Text("json"))),
        one => {
            fields.push(("response_format", Part::Text("wav16")));
            fields.push(("output", Part::Text(one)));
        }
    }
    multipart(&fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oxinfer::call::fake;
    use crate::oxinfer::call::tests::wav;
    use crate::tools::FileState;

    #[test]
    fn speech_bodies_carry_the_options_given() {
        let args = json!({"seed": 7, "temperature": 0.5, "text": "x"});
        let body = speech_body("orpheus", "hello", Some("tara"), &args);
        assert_eq!(
            body,
            json!({"model": "orpheus", "input": "hello", "response_format": "wav",
                   "voice": "tara", "seed": 7, "temperature": 0.5})
        );
        let plain = speech_body("m", "hi", None, &json!({"seed": "x"}));
        assert_eq!(
            plain,
            json!({"model": "m", "input": "hi", "response_format": "wav"})
        );
    }

    #[test]
    fn voices_read_well() {
        let orpheus = json!({"object":"list","model":"orpheus","default":"tara",
            "data":[{"id":"tara","name":"tara"},{"id":"leo","name":"leo"}],
            "aliases":["alloy","echo"],"accepts_any":false,"note":null});
        assert_eq!(
            render_voices(&orpheus),
            "voices of orpheus: tara [default], leo\nOpenAI's names (alloy, echo) take the default"
        );
        let zonos = json!({"model":"zonos","data":[{"id":"v1","label":"Calm","language":"en"}],
            "accepts_any": true});
        assert_eq!(
            render_voices(&zonos),
            "voices of zonos: v1 (Calm, en)\nany other name is accepted too"
        );
    }

    #[test]
    fn segments_have_timestamps() {
        let v = json!({"task":"transcribe","language":"en","duration":3.92,
            "text":"The quick brown fox jumps over the lazy dog.",
            "segments":[{"id":0,"start":0.0,"end":3.6,"text":" The quick brown fox jumps over the lazy dog.","tokens":[1,2]},
                        {"id":1,"start":63.25,"end":3725.5,"text":"Later."}]});
        assert_eq!(
            render_segments(&v),
            "language en, 0:03.92 long\n\
             [0:00.00 → 0:03.60] The quick brown fox jumps over the lazy dog.\n\
             [1:03.25 → 1:02:05.50] Later."
        );
        let text = br#"{"text":" hello ","usage":{}}"#;
        assert_eq!(render_transcript(Format::Text, text).unwrap(), "hello");
        let srt = b"1\n00:00:00,000 --> 00:00:03,600\nhi\n\n";
        assert_eq!(
            render_transcript(Format::Srt, srt).unwrap(),
            "1\n00:00:00,000 --> 00:00:03,600\nhi"
        );
        assert!(Format::parse(Some("mp3")).is_err());
    }

    fn upload(name: &str, data: &[u8]) -> call::Upload {
        call::Upload {
            path: name.into(),
            name: name.to_string(),
            data: data.to_vec(),
            content_type: call::content_type(Path::new(name)),
        }
    }

    #[test]
    fn transcription_forms_name_the_format_and_options() {
        let input = upload("talk.mp3", b"ID3");
        let (ct, body) =
            transcription_form("whisper", &input, Format::Srt, Some("fr"), Some("Atelier"));
        assert!(ct.starts_with("multipart/form-data; boundary="));
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("name=\"model\"\r\n\r\nwhisper\r\n"));
        assert!(body.contains("filename=\"talk.mp3\"\r\nContent-Type: audio/mpeg\r\n\r\nID3\r\n"));
        assert!(body.contains("name=\"response_format\"\r\n\r\nsrt\r\n"));
        assert!(body.contains("name=\"language\"\r\n\r\nfr\r\n"));
        assert!(body.contains("name=\"prompt\"\r\n\r\nAtelier\r\n"));

        let (_, one) = isolation_form("vi", &input, "background");
        let one = String::from_utf8_lossy(&one);
        assert!(one.contains("name=\"response_format\"\r\n\r\nwav16\r\n"));
        assert!(one.contains("name=\"output\"\r\n\r\nbackground\r\n"));
        let (_, both) = isolation_form("vi", &input, "both");
        assert!(String::from_utf8_lossy(&both).contains("\r\n\r\njson\r\n"));
    }

    fn project(name: &str) -> std::path::PathBuf {
        let dir = crate::testdir::root().join(format!("atelier-ox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The tools against a fake server: the requests they make and the
    /// files they write.
    #[test]
    fn audio_tools_against_a_fake_server() {
        let voice = wav(48_000, 48_000);
        let background = wav(48_000, 24_000);
        let answer = json!({"voice": crate::tools::base64_encode(&voice),
                            "background": crate::tools::base64_encode(&background)});
        let (server, seen) = fake::serve(Box::new(move |req| match req.path.as_str() {
            "/v1/audio/speech" if req.text().contains("\"voice\":\"bogus\"") => fake::json(
                400,
                json!({"error": {"message": "voice \"bogus\": this model's voices are tara"}}),
            ),
            "/v1/audio/speech" => (200, "audio/wav", wav(24_000, 48_000)),
            p if p.starts_with("/v1/audio/voices?model=") => fake::json(
                200,
                json!({"model": "tts", "default": "tara", "data": [{"id": "tara"}]}),
            ),
            "/v1/audio/transcriptions" => (
                200,
                "text/plain",
                b"1\n00:00:00,000 --> 00:00:01,000\nhi\n".to_vec(),
            ),
            "/v1/audio/translations" => fake::json(200, json!({"text": " hello "})),
            "/v1/audio/isolations" => fake::json(200, answer.clone()),
            p => fake::json(404, json!({"error": {"message": format!("no {p}")}})),
        }));
        let root = project("audio");
        std::fs::create_dir_all(root.join("rec")).unwrap();
        std::fs::write(root.join("rec/in.wav"), wav(16_000, 16_000)).unwrap();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: false,
        };
        let last = || seen.lock().unwrap().last().cloned().unwrap();

        let out = speak(&mut ctx, &server, "tts", &json!({"text": "hi", "seed": 1})).unwrap();
        assert_eq!(out, "wrote speech.wav (2.0 s, 96 kB; tts, voice default)");
        let sent = last();
        assert_eq!(sent.content_type, "application/json");
        assert_eq!(
            serde_json::from_slice::<Value>(&sent.body).unwrap(),
            json!({"model": "tts", "input": "hi", "response_format": "wav", "seed": 1})
        );
        assert!(root.join("speech.wav").exists());
        let out = speak(
            &mut ctx,
            &server,
            "tts",
            &json!({"text": "hi", "path": "out/a.wav"}),
        );
        assert!(out.unwrap().starts_with("wrote out/a.wav"));
        let err = speak(
            &mut ctx,
            &server,
            "tts",
            &json!({"text": "hi", "voice": "bogus"}),
        );
        let err = format!("{:#}", err.unwrap_err());
        assert!(err.contains("voices of tts: tara [default]"), "{err}");
        let list = speak(&mut ctx, &server, "tts", &json!({"list_voices": true})).unwrap();
        assert_eq!(list, "voices of tts: tara [default]");

        let args = json!({"path": "rec/in.wav", "format": "srt", "output": "rec/in.srt"});
        let out = transcribe(&mut ctx, &server, "whisper", &args).unwrap();
        assert!(
            out.starts_with("wrote rec/in.srt (3 lines; whisper)"),
            "{out}"
        );
        assert!(
            last()
                .text()
                .contains("name=\"response_format\"\r\n\r\nsrt\r\n")
        );
        let args = json!({"path": "rec/in.wav", "translate": true});
        assert_eq!(
            transcribe(&mut ctx, &server, "whisper", &args).unwrap(),
            "hello"
        );
        assert_eq!(last().path, "/v1/audio/translations");
        assert!(transcribe(&mut ctx, &server, "w", &json!({"path": "../x.wav"})).is_err());

        let out = isolate(&mut ctx, &server, "vi", &json!({"path": "rec/in.wav"})).unwrap();
        assert_eq!(
            out,
            "voice: rec/in.voice.wav (1.0 s, 96 kB)\n\
             background: rec/in.background.wav (0.5 s, 48 kB)\n(vi)"
        );
        assert_eq!(std::fs::read(root.join("rec/in.voice.wav")).unwrap(), voice);
        // Again: numbered, the first ones kept.
        isolate(&mut ctx, &server, "vi", &json!({"path": "rec/in.wav"})).unwrap();
        assert!(root.join("rec/in.background-2.wav").exists());
        let changes = ctx.fstate.take_changes();
        assert_eq!(changes.len(), 7, "{changes:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::oxinfer::call::live::{self as l, server};
    use crate::tools::FileState;

    /// Speech to a WAV, and the WAV back to the same words.
    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn speech_then_transcription_gives_back_the_text() {
        let Some(server) = server() else { return };
        let root = l::project("speech");
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: true,
        };
        let voices = speak(&mut ctx, &server, l::SPEECH, &json!({"list_voices": true})).unwrap();
        eprintln!("{voices}");
        assert!(voices.contains("[default]"), "{voices}");

        let text = "The quick brown fox jumps over the lazy dog.";
        let args = json!({"text": text, "path": "fox.wav", "voice": "leo", "seed": 1});
        let out = speak(&mut ctx, &server, l::SPEECH, &args).unwrap();
        eprintln!("{out}");
        assert!(out.starts_with("wrote fox.wav ("), "{out}");

        let err = speak(
            &mut ctx,
            &server,
            l::SPEECH,
            &json!({"text": "hi", "voice": "nobody"}),
        );
        let err = format!("{:#}", err.unwrap_err());
        assert!(err.contains("voices of"), "{err}");

        let heard = transcribe(
            &mut ctx,
            &server,
            l::TRANSCRIPTION,
            &json!({"path": "fox.wav"}),
        )
        .unwrap();
        eprintln!("{heard}");
        let words = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_alphanumeric() || c.is_whitespace())
                .collect::<String>()
                .to_lowercase()
        };
        assert_eq!(words(&heard), words(text));

        let args = json!({"path": "fox.wav", "format": "segments"});
        let timed = transcribe(&mut ctx, &server, l::TRANSCRIPTION, &args).unwrap();
        eprintln!("{timed}");
        assert!(timed.starts_with("language en"), "{timed}");
        assert!(timed.contains("[0:00.00 → "), "{timed}");
        let args = json!({"path": "fox.wav", "format": "vtt", "output": "fox.vtt"});
        let out = transcribe(&mut ctx, &server, l::TRANSCRIPTION, &args).unwrap();
        let vtt = std::fs::read_to_string(root.join("fox.vtt")).unwrap();
        assert!(vtt.starts_with("WEBVTT"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
