#![doc = include_str!("../README.md")]

pub mod rpc;

/// Persisted messages and parts in ZCode's OpenCode-compatible SQLite format.
pub use tokn_opencode_protocol::rollout::v1 as rollout;
