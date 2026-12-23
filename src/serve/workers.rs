//! `workers/list` and `workers/view`: what the terminal interface's
//! `/workers` screen reads (see `docs/worker-review.md`), for a client to
//! show a screen of its own — a program driving `atelier serve`, or a
//! remote of a [shared session](crate::own), where atelier's own remote
//! terminal is such a client.
//!
//! Read as the screen reads it: through the session's worker tools, so the
//! hooks run and what the rules ask about is asked (an `approval/request`)
//! before the answer comes.

use serde_json::{Value, json};

use crate::agent::{Session, Ui};
use crate::rpc::{self, Failure};

/// What a request asks to see: nothing for `workers/list`, the view and
/// the id for `workers/view`.
pub(crate) fn view(method: &str, params: &Value) -> Result<Option<(String, String)>, Failure> {
    if method != "workers/view" {
        return Ok(None);
    }
    let view = super::string_param(params, "view")?;
    if !matches!(view.as_str(), "job" | "review" | "log" | "diff") {
        return Err(Failure::params("\"view\" must be job, review, log or diff"));
    }
    Ok(Some((view, super::string_param(params, "id")?)))
}

/// The answer: the three sections of the list, or the text of a report.
pub(crate) fn read(
    session: &mut Session,
    view: Option<&(String, String)>,
    ui: &mut dyn Ui,
) -> Result<Value, Failure> {
    let read = match view {
        None => session.worker_overview(ui).map(
            |[status, jobs, results]| json!({ "status": status, "jobs": jobs, "results": results }),
        ),
        Some((view, id)) => session
            .worker_detail(view, id, ui)
            .map(|text| json!({ "text": text })),
    };
    // What a tool said may hold anything; the display is the client's.
    read.map_err(|e| {
        let why = format!("{e:#}").replace(char::is_control, " ");
        Failure::new(rpc::code::INTERNAL_ERROR, why)
    })
}
