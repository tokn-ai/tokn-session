//! Read-only discovery and historical normalization of WorkBuddy sessions.

mod normalize;
mod session_source;

pub use session_source::{WorkBuddyDecoder, WorkBuddySessionSource};
