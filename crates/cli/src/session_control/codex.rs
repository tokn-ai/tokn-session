use std::path::{Path, PathBuf};
use tokn_codex_adapter::{CodexAdapter, EndpointOptions};
use tokn_interaction_core::InteractionAdapter;
use tokn_session_codex::{history_header, resolve_rollout_path};
use tokn_session_core::SessionRef;
use uuid::Uuid;

pub(super) async fn steer(
  session: &SessionRef,
  request_id: Uuid,
  endpoint: &str,
  text: String,
) -> Result<String, String> {
  let saved = SavedThread::verify(session)?;
  let adapter = CodexAdapter::connect(EndpointOptions::new("tokn-cli-codex"), endpoint, None)
    .await
    .map_err(|error| error.to_string())?;
  let result = async {
    let thread = adapter
      .inspect_active_thread(&session.id)
      .await
      .map_err(|error| error.to_string())?;
    saved.verify_location(thread.history_path(), thread.working_directory())?;
    adapter
      .steer_active_thread(thread, request_id.to_string(), text)
      .await
      .map_err(|error| error.to_string())?;
    Ok("Message accepted as steering for the active turn.".into())
  }
  .await;
  // An attached adapter only closes its connection. A confirmed receipt
  // remains confirmed even if disconnect itself fails.
  let _ = adapter.close().await;
  result
}

struct SavedThread {
  rollout: PathBuf,
  directory: Option<PathBuf>,
}

impl SavedThread {
  fn verify(session: &SessionRef) -> Result<Self, String> {
    if session.parent_session_id.is_some()
      || session
        .agent_path
        .as_deref()
        .is_some_and(|path| !matches!(path, "" | "/root"))
    {
      return Err("Control Codex subagents through their parent thread".into());
    }
    let rollout = resolve_rollout_path(&session.path)
      .canonicalize()
      .map_err(|_| "Could not open the selected Codex rollout")?;
    let header = history_header(&rollout).map_err(|_| "Could not verify the selected Codex rollout")?;
    let native = &header.native()["payload"];
    if native["id"].as_str() != Some(session.id.as_str()) {
      return Err("The selected rollout no longer matches the Codex thread".into());
    }
    let directory = native["cwd"]
      .as_str()
      .map(PathBuf::from)
      .filter(|path| path.is_absolute());
    Ok(Self { rollout, directory })
  }

  fn verify_location(&self, history: Option<&Path>, directory: Option<&Path>) -> Result<(), String> {
    let history = history
      .filter(|path| path.is_absolute())
      .ok_or("Codex did not identify the active thread's rollout")?;
    if resolve_rollout_path(history).canonicalize().ok().as_deref() != Some(self.rollout.as_path()) {
      return Err("The connected Codex thread uses a different rollout".into());
    }
    if let (Some(saved), Some(live)) = (self.directory.as_deref(), directory)
      && (!live.is_absolute()
        || (saved != live
          && saved
            .canonicalize()
            .ok()
            .zip(live.canonicalize().ok())
            .is_none_or(|(a, b)| a != b)))
    {
      return Err("The connected Codex thread uses a different working directory".into());
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn active_thread_location_must_match_the_verified_local_rollout() {
    let directory = tempfile::tempdir().unwrap();
    let rollout = directory.path().join("rollout.jsonl");
    std::fs::write(
      &rollout,
      format!(
        "{}\n",
        json!({"type":"session_meta","payload":{"id":"thread-one","cwd":directory.path(),"timestamp":"2026-06-01T00:00:00Z"}})
      ),
    )
    .unwrap();
    let session: SessionRef =
      serde_json::from_value(json!({"id":"thread-one","path":rollout,"message_count":1})).unwrap();
    let saved = SavedThread::verify(&session).unwrap();
    assert!(saved.verify_location(Some(&rollout), Some(directory.path())).is_ok());
    assert!(saved.verify_location(None, None).is_err());
    assert!(saved.verify_location(Some(Path::new("rollout.jsonl")), None).is_err());
    assert!(
      saved
        .verify_location(Some(&directory.path().join("other.jsonl")), None)
        .is_err()
    );
    assert!(
      saved
        .verify_location(Some(&rollout), Some(&directory.path().join("other")))
        .is_err()
    );
    assert!(
      SavedThread::verify(&SessionRef {
        id: "other".into(),
        ..session
      })
      .is_err()
    );
  }
}
