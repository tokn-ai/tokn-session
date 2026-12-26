//! Projects committed session windows for the Viewer and manages local runtime controls.
pub mod background;
pub mod codex_mcp;
pub mod grok_project_override;
pub mod images;
mod indexer;
mod input;
pub mod interactions;
pub mod live_output;
pub(crate) mod managed_sessions;
pub mod model;
pub mod models;
pub mod opencode_extensions;
pub mod projects;
#[cfg(test)]
mod questions;
pub mod relay;
pub mod relay_settings;
mod repository;
pub mod rpc_profiles;
pub mod rpc_runtime;
pub mod runtime;
pub mod runtimes;
pub mod service;
pub mod session_list;
mod session_ownership;
pub mod session_supervisor;
pub mod settings;
mod updates;
pub mod workspace;
pub use service::ViewerService;
pub use tokn_codex_adapter::{
  HumanCommandApproval as CodexHumanCommandApproval, HumanCommandCancellation as CodexHumanCommandCancellation,
  HumanCommandDecision as CodexHumanCommandDecision, HumanCommandReviewer as CodexHumanCommandReviewer,
};
