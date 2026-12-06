//! Metadata-only wire projections for the native loaded child roster.
use serde::{Deserialize, Deserializer, Serialize};

pub const THREAD_LOADED_LIST: &str = "thread/loaded/list";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedThreadListParams<'a> {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub cursor: Option<&'a str>,
  pub limit: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedThreadListPage {
  pub data: Vec<String>,
  #[serde(deserialize_with = "required_nullable")]
  pub next_cursor: Option<String>,
}

#[derive(Deserialize)]
pub struct ThreadRosterMetadataResponse {
  pub thread: ThreadRosterMetadata,
}

/// Raw previews, working directories, source payloads and turns are discarded.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadRosterMetadata {
  pub id: String,
  #[serde(deserialize_with = "required_nullable")]
  pub parent_thread_id: Option<String>,
  pub status: ThreadRosterStatus,
  pub ephemeral: bool,
  pub agent_nickname: Option<String>,
  pub agent_role: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ThreadRosterStatus {
  NotLoaded,
  Idle,
  SystemError,
  Active { active_flags: Vec<ThreadActiveFlag> },
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum ThreadActiveFlag {
  WaitingOnApproval,
  WaitingOnUserInput,
  #[serde(other)]
  Other,
}

fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
  D: Deserializer<'de>,
  T: Deserialize<'de>,
{
  Option::<T>::deserialize(deserializer)
}
