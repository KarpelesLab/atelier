//! The tools atelier offers when an oxinfer server is among the providers:
//! what the server does besides chat, for the agent to use.
//!
//! They are registered only when a server was found at startup
//! ([`super::spawn_detect`]), so a session without one is not offered
//! tools that could only fail. Each resolves the server and its model at
//! call time ([`super::server`], [`super::Server::model_for`]), and asks
//! for approval when the model it would run is nowhere in the cluster yet
//! ([`super::Server::has_model`]): a download of gigabytes is the user's
//! call (see [`super::call`]).
//!
//! Audio, video and embeddings: `speech`, `transcribe`, `isolate_voice`
//! ([`super::audio`]), `video_generate` and `video_job` ([`super::video`]),
//! `semantic_search` ([`super::embed`]).

use crate::tools::ToolRegistry;

/// Add the oxinfer tools to `reg`.
pub fn register(reg: &mut ToolRegistry) {
    super::image::register(reg);
    reg.register(Box::new(super::audio::SpeechTool));
    reg.register(Box::new(super::audio::TranscribeTool));
    reg.register(Box::new(super::audio::IsolateVoiceTool));
    reg.register(Box::new(super::video::VideoGenerateTool));
    reg.register(Box::new(super::video::VideoJobTool));
    reg.register(Box::new(super::embed::SemanticSearchTool));
}

/// The line an approval prompt shows for a call of one of these tools:
/// the model it would download, and how big (see [`super::call::signal`]).
pub fn signal(tool: &str, arguments: &str) -> Option<String> {
    super::call::signal(tool, arguments)
}
