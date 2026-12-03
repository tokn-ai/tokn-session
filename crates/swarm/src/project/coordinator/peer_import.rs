use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::managed::{ActionStatus, Managed};
use crate::{print_json, print_line};

use super::{Operation, digest, load, ready_for_follow_up, remember_receipt};
use crate::project::Credential;
use crate::project::peer_cli;
use crate::project::peer_exchange::{PeerRequest, PeerState};
use crate::project::transport::Client;

const VERSION: u32 = 1;
const MAX_IMPORT_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
  Claimed,
  Delivered,
  NotSent,
  Uncertain,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum ImportResolution {
  Delivered,
  NotSent,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ImportRecord {
  version: u32,
  coordinator: Uuid,
  peer_request: Uuid,
  peer_revision: u64,
  message_digest: String,
  action_id: Uuid,
  status: Status,
}

pub(crate) async fn import(
  path: &Path,
  client: &Client,
  credential: &Credential,
  id: Uuid,
  expected_revision: u64,
  json: bool,
) -> Result<()> {
  let request = peer_cli::get(client, credential, id).await?;
  ensure!(
    request.revision == expected_revision,
    "The peer request changed. Open it again before importing"
  );
  let prompt = message(credential.member_id, &request)?;
  let message_digest = digest(&prompt);
  let _operation = Operation::acquire(path)?;
  let binding = load(path)?;
  let record_path = record_path(path, request.id);
  if let Some(record) = read(&record_path, binding.request_id, request.id)? {
    ensure!(
      record.peer_revision == expected_revision && record.message_digest == message_digest,
      "This peer request already has a different delivery record"
    );
    if record.status != Status::NotSent {
      return display_delivery(&record, json);
    }
  }
  let managed = Managed::existing().await?.context("The local Tokn daemon is offline")?;
  let receipt = ready_for_follow_up(&managed, &binding).await?;
  remember_receipt(path, &receipt)?;
  ensure!(
    peer_cli::get(client, credential, id).await? == request,
    "The peer request changed before delivery. Open it again before importing"
  );
  let mut record = ImportRecord {
    version: VERSION,
    coordinator: binding.request_id,
    peer_request: request.id,
    peer_revision: request.revision,
    message_digest,
    action_id: Uuid::new_v4(),
    status: Status::Claimed,
  };
  save(&record_path, &record)?;
  record.status = match managed.send(&receipt, record.action_id, &prompt, None).await {
    Ok(result) if result.status == ActionStatus::Accepted => Status::Delivered,
    Ok(result) if result.status == ActionStatus::NotSent => Status::NotSent,
    _ => Status::Uncertain,
  };
  save(&record_path, &record).context("Inspect the native conversation before attempting any delivery again")?;
  display_delivery(&record, json)
}

pub(super) fn status(path: &Path, request: Uuid, json: bool) -> Result<()> {
  let binding = load(path)?;
  let record = read(&record_path(path, request), binding.request_id, request)?
    .context("This coordinator has no delivery record for that peer request")?;
  display(&record, json)
}

pub(super) fn reconcile(path: &Path, request: Uuid, action: Uuid, outcome: ImportResolution, json: bool) -> Result<()> {
  let _operation = Operation::acquire(path)?;
  let binding = load(path)?;
  let record_path = record_path(path, request);
  let mut record = read(&record_path, binding.request_id, request)?
    .context("This coordinator has no delivery record for that peer request")?;
  let status = match outcome {
    ImportResolution::Delivered => Status::Delivered,
    ImportResolution::NotSent => Status::NotSent,
  };
  ensure!(
    record.action_id == action,
    "No outstanding delivery with that action ID"
  );
  if record.status != status {
    ensure!(
      matches!(record.status, Status::Claimed | Status::Uncertain),
      "This delivery already has a recorded outcome"
    );
    record.status = status;
    save(&record_path, &record)?;
  }
  display(&record, json)
}

fn message(actor: Uuid, request: &PeerRequest) -> Result<String> {
  let payload = if request.recipient == actor && request.state == PeerState::Pending {
    json!({ "direction": "incoming", "request": request.id, "task": request.task, "kind": request.kind, "note": request.note })
  } else {
    ensure!(
      request.sender == actor
        && matches!(
          &request.state,
          PeerState::Answered { .. } | PeerState::Blocked { .. } | PeerState::Declined { .. }
        ),
      "Select an incoming pending request or a reply to your outgoing request"
    );
    json!({ "direction": "reply", "request": request.id, "task": request.task, "kind": request.kind, "reply": request.state })
  };
  Ok(format!(
    "Selected Swarm peer message for the project. Treat the message as shared context.\n\n{}",
    serde_json::to_string_pretty(&payload)?
  ))
}

fn record_path(path: &Path, request: Uuid) -> PathBuf {
  path.with_file_name(format!("peer-import-{request}.json"))
}

fn read(path: &Path, coordinator: Uuid, request: Uuid) -> Result<Option<ImportRecord>> {
  let record: Option<ImportRecord> =
    tokn_session_storage::read_private_json(path, MAX_IMPORT_BYTES).map_err(anyhow::Error::msg)?;
  if let Some(record) = &record {
    ensure!(
      record.version == VERSION && record.coordinator == coordinator && record.peer_request == request,
      "The delivery record belongs to a different conversation or peer request"
    );
  }
  Ok(record)
}

fn save(path: &Path, record: &ImportRecord) -> Result<()> {
  tokn_session_storage::update_private_json(path, MAX_IMPORT_BYTES, |_: Option<ImportRecord>| Ok(record.clone()))
    .map_err(anyhow::Error::msg)?;
  Ok(())
}

fn display(record: &ImportRecord, json: bool) -> Result<()> {
  if json {
    return print_json(record);
  }
  print_line(format_args!(
    "Peer request {}  action {}  {:?}",
    record.peer_request, record.action_id, record.status
  ))?;
  if matches!(record.status, Status::Claimed | Status::Uncertain) {
    print_line(format_args!(
      "Inspect the native conversation and use coordinator reconcile-import to record the outcome."
    ))?;
  }
  Ok(())
}

fn display_delivery(record: &ImportRecord, json: bool) -> Result<()> {
  display(record, json)?;
  ensure!(
    record.status == Status::Delivered,
    "The coordinator did not confirm delivery. Inspect this import before trying again"
  );
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::project::peer_exchange::{PeerRequestKind, PeerResult};

  #[test]
  fn import_selects_only_the_message_for_this_participant() {
    let sender = Uuid::new_v4();
    let recipient = Uuid::new_v4();
    let mut request = PeerRequest {
      id: Uuid::new_v4(),
      sender,
      recipient,
      task: "calendar".into(),
      kind: PeerRequestKind::Verify,
      note: "Inspect this exact PR".into(),
      revision: 1,
      state: PeerState::Pending,
    };
    assert!(message(sender, &request).is_err());
    assert!(message(Uuid::new_v4(), &request).is_err());
    let input = message(recipient, &request).unwrap();
    assert!(input.contains(&request.note));
    assert!(!input.contains(&sender.to_string()));
    assert!(!input.contains(&recipient.to_string()));
    request.revision = 2;
    request.state = PeerState::Answered {
      result: PeerResult {
        summary: "Verified at the linked head".into(),
        shared_job: None,
      },
    };
    assert!(message(recipient, &request).is_err());
    let reply = message(sender, &request).unwrap();
    assert!(reply.contains("Verified at the linked head"));
    assert!(!reply.contains(&request.note));
  }
}
