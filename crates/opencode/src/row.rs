use serde::Serialize;
use serde_json::Value;
use tokn_opencode_protocol::rollout::v1::{MessageData, PartData, SessionModel};

#[derive(Clone, Debug, Serialize)]
pub struct OpenCodeSessionRow {
  pub id: String,
  pub parent_id: Option<String>,
  pub directory: Option<String>,
  pub title: Option<String>,
  pub model: Option<SessionModel>,
  pub time_created: Option<i64>,
  pub time_updated: Option<i64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub task_type: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenCodeMessageRow {
  pub id: String,
  pub time_created: Option<i64>,
  pub data: MessageData,
  pub parts: Vec<OpenCodePartRow>,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenCodePartRow {
  pub id: String,
  pub time_created: Option<i64>,
  pub data: PartData,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenCodeSessionEntryRow {
  pub id: String,
  pub native_type: String,
  pub time_created: Option<i64>,
  pub data: Value,
}
