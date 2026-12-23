use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use super::*;
use crate::provider::Provider;
use crate::tools::FileState;

/// The head of a PNG of `w` x `h` (enough for [`png_size`]).
fn png(w: u32, h: u32) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    out.extend_from_slice(&w.to_be_bytes());
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(b"\x08\x02\0\0\0");
    out
}

fn tempdir(name: &str) -> PathBuf {
    let dir = crate::testdir::root().join(format!(
        "atelier-oxinfer-{name}-{}-{}",
        std::process::id(),
        crate::claude::new_uuid()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A request the mock received: its head and body.
struct Seen {
    head: String,
    body: Vec<u8>,
}

/// A server answering each request it gets with the next of `answers`
/// (status, content type, body), handing back what it received.
fn serve(
    answers: Vec<(u16, &'static str, Vec<u8>)>,
) -> (String, std::thread::JoinHandle<Vec<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, content_type, body) in answers {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 65536];
            let (head, length) = loop {
                let n = stream.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..end]).to_string();
                    let length = head
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:").map(str::to_string))
                        .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                    if request.len() >= end + 4 + length {
                        break (head, end + 4);
                    }
                }
                assert!(n > 0, "the client went away");
            };
            seen.push(Seen {
                head,
                body: request[length..].to_vec(),
            });
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        }
        seen
    });
    (base, handle)
}

fn target(base: &str, model: &str, admin: bool) -> Target {
    let provider = Arc::new(Provider::from_env(
        format!("{base}/v1"),
        Some("k".to_string()),
    ));
    Target {
        server: Server {
            provider,
            root: base.to_string(),
            info: json!({"oxinfer": true, "version": "0.0.27", "hostname": "h", "admin": admin}),
        },
        model: model.to_string(),
        timeout: Duration::from_secs(10),
    }
}

fn json_answer(v: Value) -> (u16, &'static str, Vec<u8>) {
    (200, "application/json", v.to_string().into_bytes())
}

#[test]
fn generation_requests_carry_the_options_given() {
    let body = generation_body(
        "kromoss-dmd2",
        "a fox",
        2,
        &json!({"size": "512x512", "seed": 7, "steps": 8, "guidance": 1.5,
                "negative_prompt": "blur", "strength": 0.5, "model": "x"}),
    );
    assert_eq!(
        body,
        json!({"model": "kromoss-dmd2", "prompt": "a fox", "n": 2,
               "response_format": "b64_json", "size": "512x512", "seed": 7, "steps": 8,
               "guidance": 1.5, "negative_prompt": "blur"})
    );
    // Wrong types are left out, for the server's defaults.
    let body = generation_body("m", "p", 1, &json!({"seed": "7", "size": 512}));
    assert!(body.get("seed").is_none() && body.get("size").is_none());
}

#[test]
fn arguments_are_checked() {
    assert!(validate_size(&json!({"size": "512x768"})).is_ok());
    assert!(validate_size(&json!({})).is_ok());
    assert!(validate_size(&json!({"size": "big"})).is_err());
    assert_eq!(n_of(&json!({})).unwrap(), 1);
    assert!(n_of(&json!({"n": 0})).is_err());
    assert!(n_of(&json!({"n": 99})).is_err());
    assert_eq!(image_paths(&json!({"image": "a.png"})).unwrap(), ["a.png"]);
    assert_eq!(
        image_paths(&json!({"image": ["a.png", "b.png"]})).unwrap(),
        ["a.png", "b.png"]
    );
    assert!(image_paths(&json!({"image": []})).is_err());
}

#[test]
fn images_come_out_of_b64_json_and_data_urls() {
    let a = png(4, 3);
    let answer = json!({"created": 1, "data": [
        {"b64_json": base64_encode(&a)},
        {"url": format!("data:image/png;base64,{}", base64_encode(&a))},
    ]});
    let images = images_of(&answer).unwrap();
    assert_eq!(images, vec![a.clone(), a]);
    assert!(images_of(&json!({"data": []})).is_err());
    assert!(images_of(&json!({"error": "x"})).is_err());
    assert!(images_of(&json!({"data": [{"url": "https://x/y.png"}]})).is_err());
}

#[test]
fn names_come_from_the_prompt_and_never_overwrite() {
    assert_eq!(
        slug("A red fox, sitting in SNOW — watercolor!"),
        "a-red-fox-sitting-in-snow-watercolor"
    );
    assert_eq!(slug("!!!"), "image");
    assert!(slug(&"word ".repeat(40)).len() <= 40);

    let root = tempdir("names");
    let mut fstate = FileState::new();
    let ctx = ToolCtx {
        project_root: &root,
        fstate: &mut fstate,
        approved: true,
    };
    let dir = root.join("images");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("fox.png"), b"x").unwrap();
    let paths = output_paths(&ctx, None, &dir, "fox", "png", 1).unwrap();
    assert_eq!(paths, vec![dir.join("fox-2.png")]);
    let paths = output_paths(&ctx, None, &dir, "fox", "png", 2).unwrap();
    assert_eq!(paths, vec![dir.join("fox-1.png"), dir.join("fox-2.png")]);
    // A named path is the caller's: as given (an extension added), numbered
    // when there are several, and confined to the project.
    let paths = output_paths(&ctx, Some("art/logo"), &dir, "fox", "png", 1).unwrap();
    assert_eq!(paths, vec![root.join("art/logo.png")]);
    let paths = output_paths(&ctx, Some("art/logo.png"), &dir, "fox", "png", 2).unwrap();
    assert_eq!(
        paths,
        vec![root.join("art/logo-1.png"), root.join("art/logo-2.png")]
    );
    assert!(output_paths(&ctx, Some("../out.png"), &dir, "fox", "png", 1).is_err());
}

#[test]
fn generate_writes_the_images_and_shows_them() {
    let image = png(512, 512);
    let (base, server) = serve(vec![json_answer(json!({
        "created": 1796124413,
        "data": [{"b64_json": base64_encode(&image)}]
    }))]);
    let root = tempdir("generate");
    let mut fstate = FileState::new();
    let mut ctx = ToolCtx {
        project_root: &root,
        fstate: &mut fstate,
        approved: true,
    };
    let t = target(&base, "lodestones/Kromoss", false);
    let args = json!({"prompt": "a red fox", "size": "512x512", "steps": 12, "seed": 7});
    let out = generate(&mut ctx, &t, "a red fox", 1, None, &args).unwrap();

    let seen = server.join().unwrap();
    assert!(seen[0].head.starts_with("POST /v1/images/generations "));
    assert!(
        seen[0]
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer k")
    );
    let sent: Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(sent["model"], "lodestones/Kromoss");
    assert_eq!(sent["steps"], 12);
    assert_eq!(sent["response_format"], "b64_json");

    let path = root.join("images/a-red-fox.png");
    assert_eq!(std::fs::read(&path).unwrap(), image);
    assert!(
        out.text
            .starts_with("generated 1 image with lodestones/Kromoss in ")
    );
    assert!(
        out.text.contains("- images/a-red-fox.png (512x512, "),
        "{}",
        out.text
    );
    assert_eq!(out.images.len(), 1);
    assert_eq!(out.images[0].data, base64_encode(&image));
    let changes = fstate.take_changes();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, path);
}

#[test]
fn server_errors_say_what_failed() {
    let (base, server) = serve(vec![(
        404,
        "application/json",
        br#"{"error":{"message":"no such model: nope/x","code":"model_not_found"}}"#.to_vec(),
    )]);
    let root = tempdir("error");
    let mut fstate = FileState::new();
    let mut ctx = ToolCtx {
        project_root: &root,
        fstate: &mut fstate,
        approved: true,
    };
    let t = target(&base, "nope/x", false);
    let err = generate(&mut ctx, &t, "p", 1, None, &json!({})).unwrap_err();
    server.join().unwrap();
    let text = format!("{err:#}");
    assert!(
        text.contains("generating with nope/x on oxinfer 0.0.27 on h"),
        "{text}"
    );
    assert!(text.contains("HTTP 404: no such model: nope/x"), "{text}");
    assert!(!root.join("images").exists());
}

#[test]
fn edit_sends_the_images_mask_and_fields_as_a_form() {
    let root = tempdir("edit");
    std::fs::write(root.join("cat.png"), png(8, 8)).unwrap();
    std::fs::write(root.join("dog.jpg"), b"JFIF").unwrap();
    std::fs::write(root.join("mask.png"), png(8, 8)).unwrap();
    let result = png(8, 8);
    let (base, server) = serve(vec![json_answer(json!({
        "data": [{"b64_json": base64_encode(&result)}]
    }))]);
    let mut fstate = FileState::new();
    let mut ctx = ToolCtx {
        project_root: &root,
        fstate: &mut fstate,
        approved: true,
    };
    let t = target(&base, "Qwen/Qwen-Image-Edit-2511", false);
    let args = json!({"strength": 0.4, "seed": 3});
    let inputs = vec!["cat.png".to_string(), "dog.jpg".to_string()];
    let uploads = vec![
        call::upload(&ctx, "cat.png").unwrap(),
        call::upload(&ctx, "dog.jpg").unwrap(),
    ];
    let mask = Some(call::upload(&ctx, "mask.png").unwrap());
    let out = edit(
        &mut ctx, &t, "together", &inputs, uploads, mask, None, &args,
    )
    .unwrap();
    let seen = server.join().unwrap();
    assert!(seen[0].head.starts_with("POST /v1/images/edits "));
    assert!(
        seen[0]
            .head
            .to_ascii_lowercase()
            .contains("content-type: multipart/form-data; boundary=")
    );
    let body = String::from_utf8_lossy(&seen[0].body);
    assert!(body.contains("name=\"model\"\r\n\r\nQwen/Qwen-Image-Edit-2511\r\n"));
    assert!(body.contains("name=\"prompt\"\r\n\r\ntogether\r\n"));
    assert!(body.contains("name=\"strength\"\r\n\r\n0.4\r\n"));
    assert!(body.contains("name=\"seed\"\r\n\r\n3\r\n"));
    assert!(body.contains("name=\"image[]\"; filename=\"cat.png\"\r\nContent-Type: image/png"));
    assert!(body.contains("name=\"image[]\"; filename=\"dog.jpg\"\r\nContent-Type: image/jpeg"));
    assert!(body.contains("name=\"mask\"; filename=\"mask.png\""));
    assert_eq!(std::fs::read(root.join("cat-edited.png")).unwrap(), result);
    assert!(out.text.contains("- cat-edited.png (8x8, "), "{}", out.text);
}

#[test]
fn ocr_returns_the_text_and_lists_an_unlisted_model_on_an_admin_server() {
    let root = tempdir("ocr");
    std::fs::write(root.join("scan.png"), png(900, 300)).unwrap();
    let text = "Invoice 2026-12-01\nTotal due: 1,234.56 EUR\nThank you for your order.";
    let unlisted = br#"{"error":{"message":"the model \"llamaindex/OCRia-nano-1\" is not listed, and cannot be fetched: llamaindex/OCRia-nano-1: no safetensors or pytorch_model.bin weights found","type":"not_found_error","param":"model","code":"model_not_found"}}"#;
    let (base, server) = serve(vec![
        (404, "application/json", unlisted.to_vec()),
        json_answer(json!({"id": "llamaindex/OCRia-nano-1", "load": {"state": "queued"}})),
        (200, "text/plain", text.as_bytes().to_vec()),
    ]);
    let mut fstate = FileState::new();
    let ctx = ToolCtx {
        project_root: &root,
        fstate: &mut fstate,
        approved: true,
    };
    let t = target(&base, "llamaindex/OCRia-nano-1", true);
    let file = call::upload(&ctx, "scan.png").unwrap();
    let out = ocr(&t, "scan.png", "text", file).unwrap();
    assert_eq!(out, text);
    let seen = server.join().unwrap();
    assert!(seen[0].head.starts_with("POST /v1/ocr "));
    assert!(seen[1].head.starts_with("POST /api/web/models/load "));
    let load: Value = serde_json::from_slice(&seen[1].body).unwrap();
    assert_eq!(load, json!({"model": "llamaindex/OCRia-nano-1"}));
    assert!(seen[2].head.starts_with("POST /v1/ocr "));
    let body = String::from_utf8_lossy(&seen[2].body);
    assert!(body.contains("name=\"response_format\"\r\n\r\ntext\r\n"));
    assert!(body.contains("name=\"file\"; filename=\"scan.png\""));

    // Not an admin: the server's message, as it is.
    let (base, server) = serve(vec![(404, "application/json", unlisted.to_vec())]);
    let t = target(&base, "llamaindex/OCRia-nano-1", false);
    let file = call::upload(&ctx, "scan.png").unwrap();
    let err = ocr(&t, "scan.png", "text", file).unwrap_err();
    assert_eq!(server.join().unwrap().len(), 1);
    assert!(format!("{err:#}").contains("is not listed, and cannot be fetched"));
}

#[test]
fn ocr_text_is_compacted_and_cut() {
    assert_eq!(ocr_text(b"  \n", "text"), "[no text found]");
    assert_eq!(ocr_text(b"{\n  \"a\": 1\n}", "json"), r#"{"a":1}"#);
    let long = "x".repeat(MAX_TEXT + 10);
    assert!(ocr_text(long.as_bytes(), "text").ends_with("[cut at 100000 bytes]"));
}

/// `/v1/images/depth`'s answer, as oxinfer 0.0.27 gave it for a 512x512
/// image (the PNGs replaced).
fn depth_answer(png: &[u8]) -> Value {
    json!({
        "object": "image.depth", "model": "apple/DepthPro2-S", "width": 512, "height": 512,
        "focal_px": 4175.3056640625, "focal_source": "estimated",
        "fov_deg": [7.028303146362305, 7.017153739929199],
        "depth_p05": 2.679863691329956, "depth_p95": 6.071542263031006, "far_fraction": 0.0,
        "png16_meters_numerator": 122681.0703125, "seconds": 9.704280529,
        "png": base64_encode(png), "png16": base64_encode(b"16")
    })
}

#[test]
fn depth_answers_read_as_figures() {
    let map = png(512, 512);
    let (png_out, summary) = depth_parts(&depth_answer(&map)).unwrap();
    assert_eq!(png_out, map);
    assert_eq!(
        summary,
        "focal length 4175 px (estimated), field of view 7.0° x 7.0°, \
         depth 2.68 m to 6.07 m (5th to 95th percentile)"
    );
    let mut far = depth_answer(&map);
    far["far_fraction"] = json!(0.25);
    assert!(
        depth_parts(&far)
            .unwrap()
            .1
            .ends_with(", 25% infinitely far")
    );
    assert!(depth_parts(&json!({"object": "image.depth"})).is_err());
}

#[test]
fn depth_writes_the_map_beside_the_image() {
    let root = tempdir("depth");
    std::fs::create_dir_all(root.join("photos")).unwrap();
    std::fs::write(root.join("photos/room.jpg"), b"JFIF").unwrap();
    let map = png(512, 512);
    let (base, server) = serve(vec![json_answer(depth_answer(&map))]);
    let mut fstate = FileState::new();
    let mut ctx = ToolCtx {
        project_root: &root,
        fstate: &mut fstate,
        approved: true,
    };
    let t = target(&base, "apple/DepthPro2-S", false);
    let file = call::upload(&ctx, "photos/room.jpg").unwrap();
    let args = json!({"focal_px": 1200});
    let out = depth(&mut ctx, &t, "photos/room.jpg", file, None, &args).unwrap();
    let seen = server.join().unwrap();
    assert!(seen[0].head.starts_with("POST /v1/images/depth "));
    let body = String::from_utf8_lossy(&seen[0].body);
    assert!(body.contains("name=\"focal_px\"\r\n\r\n1200\r\n"));
    assert!(body.contains("name=\"response_format\"\r\n\r\njson\r\n"));
    assert_eq!(
        std::fs::read(root.join("photos/room-depth.png")).unwrap(),
        map
    );
    assert!(out.text.contains("depth 2.68 m to 6.07 m"), "{}", out.text);
    assert_eq!(out.images.len(), 1);
}

#[test]
fn video_depth_is_an_mp4() {
    let root = tempdir("video");
    std::fs::write(root.join("clip.mp4"), b"....ftyp").unwrap();
    let (base, server) = serve(vec![(200, "video/mp4", b"MP4DATA".to_vec())]);
    let mut fstate = FileState::new();
    let mut ctx = ToolCtx {
        project_root: &root,
        fstate: &mut fstate,
        approved: true,
    };
    let t = target(&base, "apple/DepthPro2-S", false);
    let file = call::upload(&ctx, "clip.mp4").unwrap();
    let out = depth(&mut ctx, &t, "clip.mp4", file, None, &json!({})).unwrap();
    let seen = server.join().unwrap();
    assert!(seen[0].head.starts_with("POST /v1/videos/depth "));
    assert!(String::from_utf8_lossy(&seen[0].body).contains("Content-Type: video/mp4"));
    assert_eq!(
        std::fs::read(root.join("clip-depth.mp4")).unwrap(),
        b"MP4DATA"
    );
    assert!(out.text.contains("wrote clip-depth.mp4"), "{}", out.text);
    assert!(out.images.is_empty());
}

#[test]
fn large_images_are_written_but_not_shown() {
    let root = tempdir("large");
    let mut fstate = FileState::new();
    let ctx = ToolCtx {
        project_root: &root,
        fstate: &mut fstate,
        approved: true,
    };
    let mut big = png(4096, 4096);
    big.resize(MAX_IMAGE_BYTES as usize + 1, 0);
    let out = image_output(&ctx, "h:".into(), &[(root.join("big.png"), big)]);
    assert!(out.images.is_empty());
    assert!(
        out.text
            .contains("big.png (4096x4096, 4 MB) — too large to show here")
    );
}

#[test]
fn the_tools_write_but_ocr_only_reads() {
    let args = json!({});
    assert!(ImageGenerateTool.mutates(&args));
    assert!(ImageEditTool.mutates(&args));
    assert!(DepthTool.mutates(&args));
    assert!(!OcrTool.mutates(&args));
    let mut reg = crate::tools::ToolRegistry::new();
    register(&mut reg);
    let names: Vec<String> = reg.specs().into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["image_generate", "image_edit", "ocr", "depth"]);
}

/// Against a real server (see `oxinfer::live`): `cargo test oxinfer::image
/// -- --ignored --nocapture` with `ATELIER_OXINFER_TEST_URL` and
/// `ATELIER_OXINFER_TEST_KEY`. The image model is
/// `ATELIER_OXINFER_TEST_IMAGE_MODEL`, else the server's pick: loading one
/// takes minutes. OCR and depth run `llamaindex/OCRia-nano-1` (14 MB) and
/// `apple/DepthPro2-S` (0.2 GB), downloaded when missing.
mod live {
    use super::*;

    fn live_target(kind: Kind, model: Option<String>) -> Option<Target> {
        let server = crate::oxinfer::live::server()?;
        let model = match model {
            Some(m) => m,
            None => server.model_for(kind, &Default::default()).unwrap(),
        };
        Some(Target {
            server,
            model,
            timeout: DOWNLOAD_TIMEOUT,
        })
    }

    const SAMPLE: &[u8] = include_bytes!("ocr-sample.png");

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL; loads an image model"]
    fn generates_an_image() {
        let model = std::env::var("ATELIER_OXINFER_TEST_IMAGE_MODEL").ok();
        let Some(t) = live_target(Kind::Image, model) else {
            return;
        };
        let root = tempdir("live-generate");
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: true,
        };
        let args = json!({"size": "512x512", "steps": 8, "seed": 7});
        let start = Instant::now();
        let out = generate(&mut ctx, &t, "a lighthouse at dusk", 1, None, &args).unwrap();
        eprintln!("{} ({})", out.text, secs(start));
        let data = std::fs::read(root.join("images/a-lighthouse-at-dusk.png")).unwrap();
        assert_eq!(png_size(&data), Some((512, 512)));
        assert_eq!(out.images.len(), 1);
    }

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn reads_text_and_depth() {
        let Some(t) = live_target(Kind::Ocr, Some("llamaindex/OCRia-nano-1".into())) else {
            return;
        };
        let root = tempdir("live-vision");
        std::fs::write(root.join("sample.png"), SAMPLE).unwrap();
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: &root,
            fstate: &mut fstate,
            approved: true,
        };
        let file = call::upload(&ctx, "sample.png").unwrap();
        let text = ocr(&t, "sample.png", "text", file).unwrap();
        eprintln!("ocr: {text}");
        assert!(text.contains("Total due: 1,234.56 EUR"), "{text}");
        let file = call::upload(&ctx, "sample.png").unwrap();
        let json_text = ocr(&t, "sample.png", "json", file).unwrap();
        assert!(serde_json::from_str::<Value>(&json_text).unwrap()["lines"].is_array());

        let t = live_target(Kind::Depth, Some("apple/DepthPro2-S".into())).unwrap();
        let file = call::upload(&ctx, "sample.png").unwrap();
        let out = depth(&mut ctx, &t, "sample.png", file, None, &json!({})).unwrap();
        eprintln!("depth: {}", out.text);
        let map = std::fs::read(root.join("sample-depth.png")).unwrap();
        assert_eq!(png_size(&map), Some((520, 90)));
        assert!(out.text.contains("focal length "), "{}", out.text);
    }

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn image_downloads_have_their_size() {
        let Some(server) = crate::oxinfer::live::server() else {
            return;
        };
        let depth = call::download_size(&server, "apple/DepthPro2-H").unwrap();
        assert!((depth - 3.6).abs() < 0.5, "{depth}");
        // A preset: its LoRA, the base being cached.
        let preset = call::download_size(&server, "kromoss-dmd2").unwrap();
        assert!((preset - 1.2).abs() < 0.5, "{preset}");
    }
}
