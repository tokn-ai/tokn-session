//! Private daemon reads for the local terminal. A fresh owner token fences
//! every request, including page seeks. No executable, native method, path or
//! resume instruction can be supplied by the caller.
use super::managed_codex::{ThreadHistoryContext, ThreadTurnsPage};
use serde::{Deserialize, Serialize};
pub use tokn_session_source::identity::encode_session_key;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
  pub session_key: String,
  pub read: Read,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Read {
  Owner,
  Events {
    stream: String,
    after: Option<u64>,
  },
  Turns {
    stream: String,
    cursor: Option<String>,
    limit: usize,
  },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
  Unowned,
  Owner {
    stream: String,
    revision: u64,
  },
  Events {
    context: Option<ThreadHistoryContext>,
    revision: u64,
    requires_page: bool,
    events: Vec<String>,
  },
  Turns {
    page: ThreadTurnsPage,
  },
}
