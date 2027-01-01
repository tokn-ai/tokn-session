//! Session access for a host. Observation and explicit actions share the same
//! identity and access scope. Only actions consult the interaction host.
pub mod interaction;
mod service;
pub use service::{Publication, SessionService};
pub mod activity;
mod journal;
pub mod live_output;
mod reader;
pub use reader::HistoryResolver;
pub mod cursor;
pub mod delivery;
mod publication;
mod window;
#[cfg(feature = "test-support")]
pub mod testing {
  pub use crate::interaction::callbacks::interaction_control_request;
  pub use crate::{journal::History, publication::Subscription, window::WindowSource};
}
pub mod index;
pub mod local;
pub mod model;
pub mod protocol;
pub mod reading;
pub mod replica;
pub mod server;
pub mod subscription;

use tokn_session_source::{SourceConfig, SourceRecord};
