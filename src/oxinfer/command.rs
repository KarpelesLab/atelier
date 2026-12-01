//! `/oxinfer` in a session, and `atelier oxinfer` from a shell: the server
//! and its cluster, its models and the catalog, and — with an admin key —
//! loading, unloading, downloading and cancelling.
//!
//! What is shown is [`super::cluster`]'s. A download of a gigabyte or more
//! (by the server's own plan) is never started without the user's yes,
//! asked as `/local` asks; nor is a load that would fetch the model first.
//! Load and download are followed until they end, with a line at each
//! step; a download goes on when nobody follows it any more.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use super::cluster::{self, Query};
use super::{QUICK, Server};
use crate::agent::Ui;
use crate::settings::OxinferSettings;
use crate::tools::ask::{Answer, Choice, Question};

/// From this many bytes a download needs the user's yes.
const CONFIRM_BYTES: u64 = 1_000_000_000;
/// How often a load or a download is looked at while it is followed.
const POLL: Duration = Duration::from_secs(1);
/// How long a load is followed at most (a large model on a slow disk).
const LOAD_LIMIT: Duration = Duration::from_secs(30 * 60);
/// A line at least this often while a download goes on.
const DOWNLOAD_QUIET: Duration = Duration::from_secs(30);

pub const USAGE: &[&str] = &[
    "/oxinfer [status]                  the server, its cluster's members, loads, downloads",
    "/oxinfer models [kind]             every model the cluster has, and where",
    "/oxinfer catalog [kind]            the models oxinfer can fetch, with their sizes",
    "/oxinfer requests                  the requests in flight",
    "/oxinfer load <model> [member]     load a model (admin)",
    "/oxinfer unload <model>            unload it everywhere (admin)",
    "/oxinfer download <model> [member] fetch a model's files (admin; asks first)",
    "/oxinfer cancel <req-N|dl-N|model> cancel a request or a download (admin)",
];

/// `/oxinfer …`, its output through `ui`.
pub fn run(settings: &OxinferSettings, args: &[&str], ui: &mut dyn Ui) {
    if let Err(e) = dispatch(settings, args, ui) {
        ui.info(&format!("error: {e:#}"));
    }
}

fn dispatch(settings: &OxinferSettings, args: &[&str], ui: &mut dyn Ui) -> Result<()> {
    let say = |ui: &mut dyn Ui, lines: Vec<String>| {
        for l in lines {
            ui.info(&l);
        }
    };
    match args {
        [] | ["status"] => {
            let server = super::server(settings)?;
            say(ui, cluster::status_lines(&cluster::status(&server)));
        }
        ["models"] | ["models", _] => {
            let kind = args.get(1).copied();
            let server = super::server(settings)?;
            say(
                ui,
                cluster::models_lines(&cluster::models(&server, kind)?, kind),
            );
        }
        ["catalog"] | ["catalog", _] => {
            let kind = args.get(1).copied();
            let server = super::server(settings)?;
            say(
                ui,
                cluster::catalog_lines(&cluster::catalog(&server, kind)?, kind),
            );
        }
        ["requests"] => {
            let server = super::server(settings)?;
            let v = json!({"requests": server.get("/api/web/requests")?["data"]});
            say(ui, cluster::requests_lines(&v));
        }
        ["load", model] | ["load", model, _] => {
            let server = admin_server(settings)?;
            load(&server, model, args.get(2).copied(), ui)?;
        }
        ["unload", model] => {
            let server = admin_server(settings)?;
            unload(&server, model, ui)?;
        }
        ["download", model] | ["download", model, _] => {
            let server = admin_server(settings)?;
            download(&server, model, args.get(2).copied(), ui)?;
        }
        ["cancel", what] => {
            let server = admin_server(settings)?;
            cancel(&server, what, ui)?;
        }
        _ => {
            ui.info(&format!("not an /oxinfer command: {}", args.join(" ")));
            ui.info("usage:");
            for l in USAGE {
                ui.info(&format!("  {l}"));
            }
        }
    }
    Ok(())
}

fn admin_server(settings: &OxinferSettings) -> Result<Server> {
    let server = super::server(settings)?;
    cluster::require_admin(&server)?;
    Ok(server)
}

/// Put a yes-or-no about fetching `what` to the user: `true` only for a
/// clear yes. Nobody to ask is a no.
fn agree(ui: &mut dyn Ui, question: String) -> bool {
    let answer = ui.ask_user(&Question {
        question,
        options: vec![
            Choice {
                label: "Download".into(),
                description: Some("it can take a while; progress is shown".into()),
            },
            Choice {
                label: "Not now".into(),
                description: None,
            },
        ],
        multi_select: false,
        allow_other: false,
    });
    matches!(answer, Some(Answer::Labels(labels)) if labels == ["Download"])
}

/// What the user is told when they said no, or could not be asked.
const NOT_FETCHED: &str =
    "not downloaded: a download of a gigabyte or more is only started on your yes";

/// `/oxinfer load`: where the cluster would put it first (asking when that
/// means a download), then the load, followed until the model is ready.
fn load(server: &Server, model: &str, member: Option<&str>, ui: &mut dyn Ui) -> Result<()> {
    let mut body = json!({ "model": model });
    if let Some(member) = member {
        body["member"] = json!(member);
    }
    let place = server.post_json("/v1/cluster/models/place", &body, QUICK)?;
    let places = place["load"].as_array().cloned().unwrap_or_default();
    let chosen = match member {
        Some(m) => places.iter().find(|p| names(p, m)).or(places.first()),
        None => places.first(),
    };
    if let Some(p) = chosen {
        match p["how"].as_str() {
            Some("missing") => bail!(
                "{model} cannot be loaded: {}",
                p["why"].as_str().unwrap_or("no member has its files")
            ),
            Some("download") => {
                let total = place["download"]["total"].as_u64();
                let what = match total {
                    Some(t) => format!("{model} ({})", super::size(t)),
                    None => format!("{model} (size unknown)"),
                };
                let on = p["name"].as_str().unwrap_or("a member");
                if total.is_none_or(|t| t >= CONFIRM_BYTES)
                    && !agree(
                        ui,
                        format!("Loading it downloads {what} to {on} first. Go ahead?"),
                    )
                {
                    bail!(NOT_FETCHED);
                }
            }
            _ => {}
        }
    }
    let answer = server.post_json("/v1/cluster/models/load", &body, QUICK)?;
    let id = answer["id"].as_str().unwrap_or(model).to_string();
    let on = answer["member"]["name"].as_str().unwrap_or("?");
    let mut line = format!("loading {id} on {on}");
    if let Some(why) = answer["why"].as_str() {
        line.push_str(&format!(": {why}"));
    }
    ui.info(&line);
    follow_load(server, &id, ui)
}

/// Whether place `p` is the member `wanted` names: its name, or the start
/// of its id.
fn names(p: &Value, wanted: &str) -> bool {
    p["name"] == wanted
        || (wanted == "self" && p["self"] == true)
        || p["id"].as_str().is_some_and(|id| id.starts_with(wanted))
}

/// Watch `id` in `/v1/cluster/models` until it is loaded somewhere, or its
/// load failed, telling each change of state.
fn follow_load(server: &Server, id: &str, ui: &mut dyn Ui) -> Result<()> {
    let started = Instant::now();
    let mut last = String::new();
    loop {
        let list = server.get("/v1/cluster/models")?;
        let model = list["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["id"] == id)
            .cloned()
            .unwrap_or(Value::Null);
        // The member doing the load says how it goes.
        let busy = model["members"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| !matches!(m["state"].as_str(), Some("disk" | "unloaded") | None))
            .cloned();
        let state = busy
            .as_ref()
            .and_then(|m| m["state"].as_str())
            .unwrap_or("queued")
            .to_string();
        if state == "error" {
            let why = busy
                .as_ref()
                .and_then(|m| m["load"]["error"].as_str().or(m["error"].as_str()))
                .unwrap_or("the server does not say why");
            bail!("loading {id} failed: {why}");
        }
        if matches!(
            model["state"].as_str(),
            Some("loaded_here" | "loaded" | "split")
        ) || matches!(state.as_str(), "ready" | "busy")
        {
            ui.info(&format!(
                "{id} is loaded ({:.0} s)",
                started.elapsed().as_secs_f64()
            ));
            return Ok(());
        }
        let mut line = format!("  {state}");
        if state == "downloading"
            && let Some(load) = busy.as_ref().map(|m| &m["load"])
            && let (Some(done), Some(total)) = (load["done"].as_u64(), load["total"].as_u64())
        {
            line.push_str(&format!(" {} of {}", super::size(done), super::size(total)));
        }
        if line != last {
            ui.info(&line);
            last = line;
        }
        if ui.interrupted() || started.elapsed() > LOAD_LIMIT {
            ui.info(&format!(
                "no longer following the load of {id}: /oxinfer status shows how it goes"
            ));
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

/// `/oxinfer unload`: on every member that has it loaded (or loading).
fn unload(server: &Server, model: &str, ui: &mut dyn Ui) -> Result<()> {
    let answer = server.post_json("/v1/cluster/models/unload", &json!({ "id": model }), QUICK)?;
    let members = answer["members"].as_array().cloned().unwrap_or_default();
    if members.is_empty() {
        ui.info(&format!("{model} was not loaded anywhere"));
    }
    for m in members {
        let name = m["name"].as_str().unwrap_or("?");
        let line = if let Some(e) = m["error"].as_str() {
            format!("{name}: {e}")
        } else if m["cancelling"] == true {
            format!("{name}: its load is being cancelled")
        } else if m["unloaded"] == true {
            format!("{name}: {model} unloaded")
        } else {
            format!("{name}: {model} was not loaded")
        };
        ui.info(&line);
    }
    Ok(())
}

/// `/oxinfer download`: what it takes (the server's plan), the user's yes
/// for a gigabyte or more, then the download, followed until it ends.
fn download(server: &Server, model: &str, member: Option<&str>, ui: &mut dyn Ui) -> Result<()> {
    let plan = server.post_json("/api/web/plan", &json!({ "model": model }), QUICK);
    let (total, missing) = match &plan {
        Ok(p) => (p["total"].as_u64(), p["missing"].as_u64()),
        Err(_) => (None, None),
    };
    // Only a download to this server can be known to be needless: another
    // member may lack what this one has.
    if member.is_none() && missing == Some(0) {
        ui.info(&format!("{model} is on this server's disk already"));
        return Ok(());
    }
    let fetch = missing.or(total);
    if fetch.is_none_or(|b| b >= CONFIRM_BYTES) {
        let what = match fetch {
            Some(b) => format!("{model} ({})", super::size(b)),
            None => format!("{model} (size unknown)"),
        };
        if !agree(ui, format!("Download {what}?")) {
            bail!(NOT_FETCHED);
        }
    }
    let mut body = json!({ "model": model });
    if let Some(t) = total {
        body["total"] = json!(t);
    }
    if let Some(m) = member {
        body["member"] = json!(m);
    }
    let answer = server.post_json("/v1/cluster/downloads", &body, QUICK)?;
    let id = answer["job"]["id"]
        .as_str()
        .ok_or_else(|| anyhow!("the server started no download: {answer}"))?
        .to_string();
    let on = answer["member"]["name"].as_str().unwrap_or("?");
    let mut line = format!("{id}: downloading {model} to {on}");
    if let Some(why) = answer["why"].as_str() {
        line.push_str(&format!(" ({why})"));
    }
    ui.info(&line);
    follow_download(server, &id, ui)
}

/// Watch download `id` until it ends: a line per tenth of it, and one every
/// [`DOWNLOAD_QUIET`] when it is slower than that.
fn follow_download(server: &Server, id: &str, ui: &mut dyn Ui) -> Result<()> {
    let mut tenth = None;
    let mut said = Instant::now();
    let mut gone = 0;
    loop {
        let list = server.get("/v1/cluster/downloads")?;
        let job = list["data"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|d| d["id"] == id)
            .cloned();
        let Some(job) = job else {
            gone += 1;
            if gone > 5 {
                bail!("download {id} is no longer listed");
            }
            std::thread::sleep(POLL);
            continue;
        };
        gone = 0;
        let status = job["status"].as_str().unwrap_or("?");
        if matches!(status, "done" | "error" | "cancelled") {
            ui.info(&cluster::download_line(&job));
            if status == "error" {
                bail!("download {id} failed");
            }
            return Ok(());
        }
        let now = match (job["done"].as_u64(), job["total"].as_u64()) {
            (Some(d), Some(t)) if t > 0 => Some(d.min(t) * 10 / t),
            _ => None,
        };
        if now != tenth || said.elapsed() >= DOWNLOAD_QUIET {
            ui.info(&format!("  {}", cluster::download_line(&job)));
            tenth = now;
            said = Instant::now();
        }
        if ui.interrupted() {
            ui.info(&format!(
                "no longer following {id}; it goes on (/oxinfer cancel {id} stops it)"
            ));
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

/// `/oxinfer cancel`: a request in flight (`req-N`, a video job), else a
/// running download, by its id or its model.
fn cancel(server: &Server, what: &str, ui: &mut dyn Ui) -> Result<()> {
    let downloads = server.get("/v1/cluster/downloads")?;
    let running = |d: &&Value| matches!(d["status"].as_str(), Some("planning" | "downloading"));
    let job = downloads["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(running)
        .find(|d| d["id"] == what || d["model"] == what)
        .cloned();
    if let Some(job) = job {
        let body = json!({ "member": job["member"]["id"], "id": job["id"] });
        server.post_json("/v1/cluster/downloads/cancel", &body, QUICK)?;
        ui.info(&format!(
            "cancelled {} ({})",
            job["id"].as_str().unwrap_or(what),
            job["model"].as_str().unwrap_or("?")
        ));
        return Ok(());
    }
    let path = format!("/api/web/requests/{}/cancel", path_segment(what));
    server
        .post_json(&path, &json!({}), QUICK)
        .with_context(|| format!("no running download is {what}, and as a request"))?;
    ui.info(&format!("cancelled {what}"));
    Ok(())
}

/// `what` as one segment of a path: anything but the characters of an id
/// percent-encoded.
fn path_segment(what: &str) -> String {
    what.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `atelier oxinfer [status|models [kind]|catalog [kind]|requests] [--json]`:
/// the read-only part, from a shell, with the providers a session here
/// would have. `--json` prints what the protocol's `oxinfer/*` queries
/// answer.
pub fn run_command(args: &[String]) -> Result<u8> {
    let json = args.iter().any(|a| a == "--json");
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--json")
        .collect();
    if words.iter().any(|a| *a == "--help" || *a == "-h") {
        println!("{CLI_USAGE}");
        return Ok(0);
    }
    let what = match words.as_slice() {
        [] | ["status"] => Query::Status,
        ["models"] => Query::Models(None),
        ["models", kind] => Query::Models(Some(kind)),
        ["catalog"] => Query::Catalog(None),
        ["catalog", kind] => Query::Catalog(Some(kind)),
        ["requests"] => Query::Status,
        _ => {
            eprintln!("atelier: oxinfer: {}\n\n{CLI_USAGE}", words.join(" "));
            return Ok(crate::headless::EXIT_USAGE);
        }
    };
    let settings = session_settings()?;
    let data = cluster::query(&settings, what);
    let found = !data["server"].is_null();
    if json {
        let data = match words.as_slice() {
            ["requests"] => {
                json!({"server": data["server"], "requests": data["requests"], "error": data["error"]})
            }
            _ => data,
        };
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else if let Some(e) = data["error"].as_str() {
        eprintln!("atelier: oxinfer: {e}");
    } else {
        let lines = match (words.as_slice(), what) {
            (["requests"], _) => cluster::requests_lines(&data),
            (_, Query::Status) => cluster::status_lines(&data),
            (_, Query::Models(kind)) => cluster::models_lines(&data, kind),
            (_, Query::Catalog(kind)) => cluster::catalog_lines(&data, kind),
        };
        for l in lines {
            println!("{l}");
        }
    }
    Ok(u8::from(!found))
}

const CLI_USAGE: &str = "\
usage: atelier oxinfer [status|models [KIND]|catalog [KIND]|requests] [--json]

The oxinfer server among the providers of this directory's atelier.toml
(and the user's, and ATELIER_BASE_URL): its cluster, its models, the
catalog, the requests in flight. --json prints the data as the serve
protocol's oxinfer/* queries answer it. Loading, unloading, downloading
and cancelling are /oxinfer's, in a session.";

/// The providers and `[oxinfer]` settings a session started here would
/// have (the project's file counting once it is trusted), the providers
/// recorded for [`super::server`] to find.
fn session_settings() -> Result<OxinferSettings> {
    use crate::settings::Settings;
    let root = std::env::current_dir().context("no current directory")?;
    let project = Settings::load(&root).unwrap_or_default();
    let user = Settings::load_user().unwrap_or_default();
    let trust = crate::trust::Trust::load(&root, &project, crate::trust::Store::from_env());
    let mut cfg = crate::config::Config::from_env(false);
    for warning in cfg.apply_settings(&trust.effective(&project), &user) {
        eprintln!("warning: {warning}");
    }
    Ok(trust.layered(&project, &user).oxinfer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_go_into_a_path_safely() {
        assert_eq!(path_segment("req-4"), "req-4");
        assert_eq!(path_segment("../x y"), "..%2Fx%20y");
    }

    #[test]
    fn a_member_is_named_by_name_id_or_self() {
        let p = json!({"id": "57fb1234", "name": "spark-1", "self": false});
        assert!(names(&p, "spark-1") && names(&p, "57fb") && !names(&p, "self"));
        assert!(names(&json!({"self": true}), "self"));
    }
}

/// Against a real server (see [`super::live`]). They load and unload only
/// a small model, and download only a small one, deleting it afterwards
/// when it was not there before.
#[cfg(test)]
mod live {
    use super::*;
    use crate::agent::Approval;
    use std::sync::Arc;

    /// The lines said, and the answer to give a question.
    struct Lines {
        said: Vec<String>,
        yes: bool,
        asked: usize,
    }

    impl Lines {
        fn new(yes: bool) -> Self {
            Lines {
                said: Vec::new(),
                yes,
                asked: 0,
            }
        }
    }

    impl Ui for Lines {
        fn reasoning(&mut self, _: &str) {}
        fn content(&mut self, _: &str) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &str, _: bool) {}
        fn info(&mut self, text: &str) {
            eprintln!("{text}");
            self.said.push(text.to_string());
        }
        fn ask_approval(&mut self, _: &str, _: &str) -> Approval {
            Approval::Deny
        }
        fn ask_user(&mut self, q: &Question) -> Option<Answer> {
            eprintln!("asked: {}", q.question);
            self.asked += 1;
            let label = if self.yes { "Download" } else { "Not now" };
            Some(Answer::Labels(vec![label.into()]))
        }
        fn notice(&mut self, text: &str) {
            self.info(text);
        }
    }

    /// A small chat model on the server's disk, not loaded: the tests load
    /// it, and so may unload it.
    const SMALL_CHAT: &str = "taobao-mnn/MNN-Pocket-0.3B";

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn status_models_and_catalog_render() {
        let Some(server) = super::super::live::server() else {
            return;
        };
        let status = cluster::status(&server);
        let lines = cluster::status_lines(&status);
        eprintln!("{}", lines.join("\n"));
        assert!(lines[0].starts_with("oxinfer "), "{lines:#?}");
        assert!(lines.iter().any(|l| l.starts_with("health: ")));
        assert!(lines.iter().any(|l| l.contains("(this server)")));
        assert_eq!(status["errors"], json!([]));
        let models = cluster::models(&server, Some("chat")).unwrap();
        let list = models["models"].as_array().unwrap();
        assert!(!list.is_empty() && list.iter().all(|m| m["kind"] == "chat"));
        eprintln!(
            "{}",
            cluster::models_lines(&models, Some("chat")).join("\n")
        );
        let catalog = cluster::catalog(&server, Some("ocr")).unwrap();
        let lines = cluster::catalog_lines(&catalog, Some("ocr"));
        eprintln!("{}", lines.join("\n"));
        assert!(lines[0].starts_with("catalog: "), "{lines:#?}");
    }

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn load_then_unload_a_small_model() {
        let Some(server) = super::super::live::server() else {
            return;
        };
        if !server.has_model(SMALL_CHAT).unwrap() {
            eprintln!("{SMALL_CHAT} is not on the server: skipped");
            return;
        }
        let mut ui = Lines::new(false);
        load(&server, SMALL_CHAT, None, &mut ui).unwrap();
        assert!(
            ui.said.last().unwrap().contains("is loaded"),
            "{:#?}",
            ui.said
        );
        assert_eq!(ui.asked, 0, "on disk: nothing to ask");
        unload(&server, SMALL_CHAT, &mut ui).unwrap();
        assert!(
            ui.said.last().unwrap().ends_with("unloaded"),
            "{:#?}",
            ui.said
        );
    }

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn a_small_download_is_followed_to_its_end() {
        let Some(server) = super::super::live::server() else {
            return;
        };
        let model = "BAAI/bge-small-en-v1.5";
        let cache = server.get("/api/web/cache").unwrap();
        let there = cache["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["repo"] == model);
        let mut ui = Lines::new(false);
        download(&server, model, None, &mut ui).unwrap();
        assert_eq!(ui.asked, 0, "130 MB: nothing to ask");
        if there {
            assert!(
                ui.said.last().unwrap().contains("already"),
                "{:#?}",
                ui.said
            );
            return;
        }
        assert!(
            ui.said.last().unwrap().contains(": done 100%"),
            "{:#?}",
            ui.said
        );
        server
            .post_json("/api/web/cache/delete", &json!({ "name": model }), QUICK)
            .unwrap();
    }

    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn a_large_download_is_not_started_without_a_yes() {
        let Some(server) = super::super::live::server() else {
            return;
        };
        let mut ui = Lines::new(false);
        let err = download(&server, "Qwen/Qwen3-235B-A22B", None, &mut ui).unwrap_err();
        assert_eq!(ui.asked, 1);
        assert!(format!("{err}").starts_with("not downloaded"), "{err}");
        let err = format!("{:#}", cancel(&server, "req-999999", &mut ui).unwrap_err());
        assert!(err.contains("no request"), "{err}");
    }

    /// A streamed chat to the server asks for its progress, and gets it
    /// before the first token: the model is loaded for it (and unloaded
    /// after).
    #[test]
    #[ignore = "needs ATELIER_OXINFER_TEST_URL"]
    fn a_chat_reports_the_load_before_the_answer() {
        use crate::provider::{Message, StreamEvent, Target, stream_chat};
        use std::ops::ControlFlow;
        let Some(server) = super::super::live::server() else {
            return;
        };
        if !server.has_model(SMALL_CHAT).unwrap() {
            eprintln!("{SMALL_CHAT} is not on the server: skipped");
            return;
        }
        let target = Target {
            provider: Arc::clone(&server.provider),
            model: SMALL_CHAT.into(),
            options: serde_json::from_value(json!({"max_tokens": 4})).unwrap(),
        };
        let mut stages = Vec::new();
        let mut first_text = None;
        let completion = stream_chat(&target, &[Message::user("Say hi.")], &[], |ev| {
            match ev {
                StreamEvent::Progress(p) => {
                    eprintln!("progress: {}", p.text());
                    stages.push(p.stage.clone());
                }
                StreamEvent::Content(_) | StreamEvent::Reasoning(_) => {
                    first_text.get_or_insert(stages.len());
                }
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        let mut ui = Lines::new(false);
        unload(&server, SMALL_CHAT, &mut ui).unwrap();
        eprintln!("answer: {:?}", completion.content);
        assert!(stages.iter().any(|s| s == "loading"), "{stages:?}");
        assert!(
            first_text.is_none_or(|n| n == stages.len()),
            "progress after the answer"
        );
    }
}
