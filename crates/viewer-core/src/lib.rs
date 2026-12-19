//! Shared viewer domain and runtime. Both Tauri and HTTP adapters consume
//! this crate; core owns snapshots and semantic delivery, while standalone
//! Relay supplies provider feeds.
pub mod background;
pub mod codex_mcp;
pub mod delivery;
mod display_session;
pub mod grok_project_override;
pub mod images;
mod index_queries;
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
pub mod service_client;
mod service_history;
mod service_metadata;
pub mod service_protocol;
pub mod service_server;
mod service_source;
pub mod session_list;
mod session_ownership;
pub mod session_supervisor;
pub mod settings;
mod timing;
pub mod updates;
mod watcher;
pub mod workspace;
pub use service::ViewerService;
pub use tokn_codex_adapter::{
  HumanCommandApproval as CodexHumanCommandApproval, HumanCommandCancellation as CodexHumanCommandCancellation,
  HumanCommandDecision as CodexHumanCommandDecision, HumanCommandReviewer as CodexHumanCommandReviewer,
};
use tokn_session_relay::{RelayConfig, RelayRecord};
