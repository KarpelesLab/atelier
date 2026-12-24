//! The session shared with remotes, as the interface that owns it sees it:
//! [`hub`](super::hub)'s front side, for this process's ownership. Every
//! function except the explicit opt-in [`enable_requests`] is a no-op in a
//! process that owns no session.
//!
//! In the order an interface meets them: [`serve`] once it is up;
//! [`publish`] whenever the session comes to rest changed; [`inbox`]
//! wherever it waits for its own input; [`begin_turn`], [`event`] and
//! [`end_turn`] around what it shows of a turn; [`request`] and [`settle`]
//! around what it asks its user.

// Called by the terminal interface, which not every build has.
#![cfg_attr(not(tui), allow(dead_code, unused_imports))]

use std::sync::Arc;

use serde_json::Value;

use super::hub::Hub;
pub(crate) use super::hub::{Answered, Asked, Held, Inbound, Replaced, Snapshot, origin};
use crate::rpc::{Failure, Id};
use crate::tools::terminal::{CommandEvent, CommandInput};

fn hub() -> Option<&'static Arc<Hub>> {
    super::imp::owner()
}

/// Let Manager answer requests without sharing control of a program's session.
pub fn enable_requests() -> anyhow::Result<()> {
    hub()
        .ok_or_else(|| anyhow::anyhow!("--manager-requests needs a session with a coordinator"))?
        .enable_requests()
}

/// Take remotes from now on. Whether there is anything to take them on:
/// `false` in a process that does not own a session.
pub fn serve() -> bool {
    hub().is_some_and(|hub| {
        hub.serve_remotes();
        true
    })
}

pub fn closing() -> bool {
    hub().is_some_and(|hub| hub.closing())
}

/// Start the session again in the process that hosts it, for the front end
/// `by` (`None`: the session's own interface): see `session/restart`.
/// Asked by the session's own loop, in the command that asks. The error
/// says why not — nothing here can, or something would be interrupted and
/// `force` is not given.
pub fn restart(by: Option<u64>, force: bool) -> Result<(), Failure> {
    match hub() {
        Some(hub) => hub.restart(&origin(by), force, true, || ()),
        None => Err(Failure::new(
            crate::rpc::code::METHOD_NOT_FOUND,
            "this process owns no session",
        )),
    }
}

/// `text` stays true of the session: tell every terminal on it, now and
/// as each attaches.
pub fn standing(text: &str) {
    if let Some(hub) = hub() {
        hub.standing(text);
    }
}

/// `[session] idle_exit` is `after`, and `standing` says whether something
/// of the session's own waits to go on: whether the session is to end by
/// itself now, nobody having been on it and nothing having gone on in it
/// for that long. Called while the session is idle, by an interface that
/// has no terminal; the session is then on its way out as one that was
/// asked to end is ([`crate::own::yielding`]).
pub fn unattended(after: Option<std::time::Duration>, standing: bool) -> bool {
    hub().is_some_and(|hub| hub.unattended(after, standing))
}

/// How many remotes are attached.
pub fn attached() -> usize {
    hub().map_or(0, |hub| hub.remotes())
}

/// How many of them show the session as a terminal does, to somebody.
pub fn viewers() -> usize {
    hub().map_or(0, |hub| hub.viewers())
}

/// Whether the user of an attached remote is in the middle of a line (or
/// of a screen): the session starts no turn of its own meanwhile, as it
/// starts none while a line is being typed at its own terminal.
pub fn typing() -> bool {
    hub().is_some_and(|hub| hub.typing())
}

/// Leave the session as it is now, for what remotes are answered without
/// it (`session/status`, `session/history`, `initialize`).
pub fn publish(snapshot: impl FnOnce() -> Snapshot) {
    if let Some(hub) = hub() {
        hub.publish(snapshot());
    }
}

/// What remotes asked for since last looked.
pub fn inbox() -> Vec<Inbound> {
    hub().map_or_else(Vec::new, |hub| hub.inbox())
}

/// A message a remote sent to the turn is in the front end's queue.
pub fn steer_placed() {
    if let Some(hub) = hub() {
        hub.steer_placed();
    }
}

/// Whether every message a remote was told is queued for the turn is in
/// the front end's queue (see [`Hub::steers_placed`]).
pub fn steers_placed() -> bool {
    hub().is_none_or(|hub| hub.steers_placed())
}

pub fn respond(remote: u64, id: &Id, result: Value) {
    if let Some(hub) = hub() {
        hub.respond(remote, id, result);
    }
}

pub fn fail(remote: u64, id: &Id, failure: Failure) {
    if let Some(hub) = hub() {
        hub.fail(remote, id, failure);
    }
}

/// Refuse a request that found the session busy.
pub fn fail_busy(remote: u64, id: &Id) {
    if let Some(hub) = hub() {
        hub.fail_busy(remote, id);
    }
}

/// What a remote asked for is done, and it was not a turn.
pub fn release() {
    if let Some(hub) = hub() {
        hub.release();
    }
}

/// A turn starts: see [`Hub::begin_turn`]. Returns its id among the
/// session's turns as remotes count them (0 without a hub).
pub fn begin_turn(text: &str, by: Option<u64>, answer: Option<(&Id, Value)>) -> u64 {
    hub().map_or(0, |hub| hub.begin_turn(text, by, answer))
}

/// The turn is over; `ended` is `turn/ended`'s params.
pub fn end_turn(ended: impl FnOnce() -> (Value, Snapshot)) {
    if let Some(hub) = hub() {
        let (ended, snapshot) = ended();
        hub.end_turn(ended, snapshot);
    }
}

/// Something the session reports, for every remote.
pub fn event(kind: &str, params: impl FnOnce() -> Value) {
    if let Some(hub) = hub() {
        hub.event(kind, params(), false);
    }
}

/// Put a request to every remote; `None` when there is nobody to put it
/// to and never will be.
pub fn request(method: &str, params: impl FnOnce() -> Value) -> Option<Asked> {
    hub().map(|hub| hub.request(method, params()))
}

/// A request has its answer, from `by` (`None`: the owner's terminal).
pub fn settle(id: u64, by: Option<u64>, how: Value) {
    if let Some(hub) = hub() {
        hub.settle(id, by, how);
    }
}

/// What the running command has to tell.
pub fn command_event(event: &CommandEvent) {
    if let Some(hub) = hub() {
        hub.command_event(event);
    }
}

/// `local` — the owner's own keys for the running command — with what
/// remotes typed.
pub fn command_input(local: Vec<CommandInput>) -> Vec<CommandInput> {
    match hub() {
        Some(hub) => hub.command_input(local),
        None => local,
    }
}
