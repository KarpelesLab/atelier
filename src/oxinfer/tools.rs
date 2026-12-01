//! The tools atelier offers when an oxinfer server is among the providers:
//! what the server does besides chat, for the agent to use.
//!
//! They are registered only when a server was found at startup
//! ([`super::spawn_detect`]), so a session without one is not offered
//! tools that could only fail. Each resolves the server and its model at
//! call time ([`super::server`], [`super::Server::model_for`]), and asks
//! for approval when the model it would run is nowhere in the cluster yet
//! ([`super::Server::has_model`]): a download of gigabytes is the user's
//! call.

use crate::tools::ToolRegistry;

/// Add the oxinfer tools to `reg`.
pub fn register(reg: &mut ToolRegistry) {
    let _ = reg;
}
