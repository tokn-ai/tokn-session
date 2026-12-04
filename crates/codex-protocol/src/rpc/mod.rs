//! Native Codex app-server wire contracts.
//!
//! Native app-server omits the JSON-RPC `jsonrpc` field. Unknown envelope fields,
//! methods, and notification payloads remain available for inspection.

mod envelope;
mod mcp;
mod roster;
mod subagents;
mod types;

pub use envelope::*;
pub use mcp::*;
pub use roster::*;
pub use subagents::*;
pub use types::*;
