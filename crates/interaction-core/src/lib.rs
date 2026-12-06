//! Provider-independent live runtime contracts and orchestration.
#[cfg(feature = "acp-stdio")]
pub mod acp_stdio;
mod contract;
mod coordinator_tools;
mod hidden_tools;
pub mod managed_sessions;
mod mcp;
mod receipts;
mod service;

pub use contract::*;
pub use coordinator_tools::CoordinatorToolEndpoint;
pub use hidden_tools::HiddenTools;
pub use mcp::*;
pub use receipts::*;
pub use service::*;

pub mod admission;
pub mod app_tools;
pub mod mcp_forms;
pub mod session_ownership;
pub mod session_supervisor;

pub mod creation;
pub mod runtime;
pub mod runtime_plan;
