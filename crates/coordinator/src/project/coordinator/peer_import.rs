use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::managed::{ActionStatus, Delivery, Managed, Receipt, SessionStatus};
use crate::{print_json, print_line};

use super::{
  Binding, BrokerContext, Operation, digest, existing_receipt, load, ready_for_follow_up, remember_receipt, tool_broker,
};
use crate::project::Credential;
use crate::project::peer_cli;
use crate::project::peer_exchange::{PeerRequest, PeerState};
use crate::project::transport::Client;

const VERSION: u32 = 1;
const MAX_IMPORT_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
  Claimed,
  Delivered,
  NotSent,
  Uncertain,
}

impl Status {
  fn unresolved(self) -> bool {
    matches!(self, Self::Claimed | Self::Uncertain)
  }

  fn confirmed(status: ActionStatus) -> Option<Self> {
    match status {
      ActionStatus::Accepted => Some(Self::Delivered),
      ActionStatus::NotSent => Some(Self::NotSent),
      ActionStatus::Pending | ActionStatus::Unknown => None,
    }
  }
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
  #[serde(default, skip_serializing_if = "Option::is_none")]
  input: Option<ImportInput>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ImportInput {
  prompt: String,
  routed: bool,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  delivery_mode: Option<RouteDeliveryMode>,
}

impl ImportInput {
  fn delivery(&self) -> Option<Delivery> {
    self.routed.then_some(match self.delivery_mode {
      Some(RouteDeliveryMode::Queue) => Delivery::Queue,
      Some(RouteDeliveryMode::Prompt) | None => Delivery::Prompt,
    })
  }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RouteDeliveryMode {
  Prompt,
  Queue,
}

pub(super) fn routed_mode(provider: &str) -> Option<RouteDeliveryMode> {
  match provider {
    "grok" => Some(RouteDeliveryMode::Prompt),
    "opencode" => Some(RouteDeliveryMode::Queue),
    _ => None,
  }
}

impl ImportRecord {
  fn set_status(&mut self, status: Status) {
    self.status = status;
    if !status.unresolved() {
      self.input = None;
    }
  }

  fn match_request(&self, revision: u64, prompt: &str) -> Result<()> {
    ensure!(
      self.peer_revision == revision && self.message_digest == digest(prompt),
      "This peer request already has a different delivery record"
    );
    Ok(())
  }

  fn routed_delivery(&self) -> RoutedDelivery {
    RoutedDelivery {
      action_id: self.action_id,
      status: self.status,
    }
  }
}

pub(super) struct RoutedDelivery {
  pub(super) action_id: Uuid,
  pub(super) status: Status,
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
  let _operation = Operation::acquire(path)?;
  let binding = load(path)?;
  let record_path = record_path(path, request.id);
  if let Some(record) = read(&record_path, binding.request_id, request.id)? {
    record.match_request(expected_revision, &prompt)?;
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
  let record = claim(
    &record_path,
    &binding,
    &request,
    ImportInput {
      prompt,
      routed: false,
      delivery_mode: None,
    },
  )?;
  let record = submit(&record_path, &managed, &receipt, record).await?;
  display_delivery(&record, json)
}

pub(super) async fn deliver_routed<G>(
  path: &Path,
  context: &BrokerContext<'_>,
  request: &PeerRequest,
  coordinator: Uuid,
  authorize: impl FnOnce() -> Result<G>,
) -> Result<RoutedDelivery> {
  let credential = context.credential;
  ensure!(
    request.recipient == credential.member_id
      && request.sender != credential.member_id
      && request.state == PeerState::Pending,
    "Automatic delivery requires a pending incoming peer request"
  );
  let prompt = message(credential.member_id, request)?;
  let _operation = Operation::acquire(path)?;
  let (binding, mode) = route_binding(path, coordinator)?;
  let record_path = record_path(path, request.id);
  if let Some(mut record) = read(&record_path, coordinator, request.id)? {
    record.match_request(request.revision, &prompt)?;
    if record.status.unresolved() && record.input.is_none() {
      // Legacy records were submitted through manual import with default delivery.
      record.input = Some(ImportInput {
        prompt,
        routed: false,
        delivery_mode: None,
      });
      save(&record_path, &record)?;
    }
    return recover_record(&record_path, &binding, record).await;
  }

  let managed = Managed::existing().await?.context("The local Tokn daemon is offline")?;
  tool_broker::ensure(path, &binding, context).await?;
  let receipt = ready_for_follow_up(&managed, &binding).await?;
  let (live, attention) = tokio::try_join!(managed.live(&receipt), managed.attention(&receipt))?;
  ensure!(
    receipt.status == SessionStatus::Idle
      && live.is_some_and(|state| state.available && state.is_running == Some(false))
      && attention.unavailable_reason.is_none()
      && attention.interactions.is_empty()
      && attention.pi_dialog.is_none(),
    "Wait for the original coordinator to be idle and free of pending input"
  );
  let current = peer_cli::routed(context.client, credential, request.sender, &request.task).await?;
  ensure!(
    current.iter().any(|candidate| candidate == request),
    "The authorized peer request changed before delivery"
  );
  let record = {
    let _authorization = authorize()?;
    // Absent mode is the original on-disk encoding for a Grok routed prompt.
    let delivery_mode = (mode != RouteDeliveryMode::Prompt).then_some(mode);
    claim(
      &record_path,
      &binding,
      request,
      ImportInput {
        prompt,
        routed: true,
        delivery_mode,
      },
    )?
  };
  Ok(
    submit(&record_path, &managed, &receipt, record)
      .await?
      .routed_delivery(),
  )
}

pub(super) async fn recover_routed(
  path: &Path,
  coordinator: Uuid,
  request: Uuid,
  revision: u64,
) -> Result<Option<RoutedDelivery>> {
  let _operation = Operation::acquire(path)?;
  let (binding, _) = route_binding(path, coordinator)?;
  let record_path = record_path(path, request);
  let Some(record) = read(&record_path, coordinator, request)? else {
    return Ok(None);
  };
  ensure!(
    record.peer_revision == revision,
    "This peer request already has a different delivery record"
  );
  recover_record(&record_path, &binding, record).await.map(Some)
}

fn route_binding(path: &Path, coordinator: Uuid) -> Result<(Binding, RouteDeliveryMode)> {
  let binding = load(path)?;
  ensure!(
    binding.request_id == coordinator
      && binding
        .observed
        .as_ref()
        .is_some_and(|identity| identity.session_key_digest.is_some()),
    "The route requires the original verified coordinator"
  );
  let mode = routed_mode(&binding.source).context("Automatic peer delivery requires a Grok or OpenCode coordinator")?;
  Ok((binding, mode))
}

fn claim(path: &Path, binding: &Binding, request: &PeerRequest, input: ImportInput) -> Result<ImportRecord> {
  let record = ImportRecord {
    version: VERSION,
    coordinator: binding.request_id,
    peer_request: request.id,
    peer_revision: request.revision,
    message_digest: digest(&input.prompt),
    action_id: Uuid::new_v4(),
    status: Status::Claimed,
    input: Some(input),
  };
  save(path, &record)?;
  Ok(record)
}

async fn submit(path: &Path, managed: &Managed, receipt: &Receipt, mut record: ImportRecord) -> Result<ImportRecord> {
  let input = record
    .input
    .as_ref()
    .context("The peer import claim is missing its input")?;
  let status = managed
    .send(receipt, record.action_id, &input.prompt, input.delivery())
    .await
    .ok()
    .and_then(|result| Status::confirmed(result.status))
    .unwrap_or(Status::Uncertain);
  record.set_status(status);
  save(path, &record).context("Inspect the native conversation before attempting any delivery again")?;
  Ok(record)
}

async fn recover_record(path: &Path, binding: &Binding, mut record: ImportRecord) -> Result<RoutedDelivery> {
  if !record.status.unresolved() {
    return Ok(record.routed_delivery());
  }
  let Some(input) = &record.input else {
    return Ok(record.routed_delivery());
  };
  let retained = async {
    let managed = Managed::existing().await?.context("The local Tokn daemon is offline")?;
    let receipt = existing_receipt(&managed, binding).await?;
    managed
      .input_receipt(&receipt, record.action_id, &input.prompt, input.delivery())
      .await
  };
  if let Ok(result) = retained.await
    && let Some(status) = Status::confirmed(result.status)
  {
    record.set_status(status);
    save(path, &record)?;
  }
  Ok(record.routed_delivery())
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
      record.status.unresolved(),
      "This delivery already has a recorded outcome"
    );
    record.set_status(status);
    save(&record_path, &record)?;
  }
  display(&record, json)
}

fn message(actor: Uuid, request: &PeerRequest) -> Result<String> {
  let mut payload = if request.recipient == actor && request.state == PeerState::Pending {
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
  if let Some(review) = &request.pinned_review {
    payload["pinned_review"] = serde_json::to_value(review)?;
  }
  // The delivery receipt checks a fingerprint of this exact message.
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
    ensure!(
      record.peer_revision != 0
        && !record.action_id.is_nil()
        && record.input.as_ref().is_none_or(|input| {
          record.status.unresolved()
            && digest(&input.prompt) == record.message_digest
            && (input.routed || input.delivery_mode.is_none())
        }),
      "Invalid private peer import record"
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
    return print_json(&json!({
      "version": record.version,
      "coordinator": record.coordinator,
      "peer_request": record.peer_request,
      "peer_revision": record.peer_revision,
      "message_digest": record.message_digest,
      "action_id": record.action_id,
      "status": record.status,
    }));
  }
  print_line(format_args!(
    "Peer request {}  action {}  {:?}",
    record.peer_request, record.action_id, record.status
  ))?;
  if record.status.unresolved() {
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
  use crate::project::peer_exchange::{PeerRequestKind, PeerResult, PinnedPeerReview};
  use crate::project::reviews::SharedReviewLink;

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
      pinned_review: None,
    };
    assert!(message(sender, &request).is_err());
    assert!(message(Uuid::new_v4(), &request).is_err());
    let input = message(recipient, &request).unwrap();
    assert!(input.contains(&request.note));
    assert!(!input.contains(&sender.to_string()));
    assert!(!input.contains(&recipient.to_string()));
    let pin = PinnedPeerReview {
      job: Uuid::new_v4(),
      epoch: 3,
      base_sha: "a".repeat(40),
      head_sha: "b".repeat(40),
      link: SharedReviewLink {
        repository_id: 42,
        repository: "fixture/reviews".into(),
        number: 7,
        base_branch: "dev".into(),
        head_branch: "worker".into(),
      },
    };
    assert!(!input.contains("pinned_review"));
    request.pinned_review = Some(pin.clone());
    let pinned = message(recipient, &request).unwrap();
    let payload: serde_json::Value = serde_json::from_str(pinned.split_once("\n\n").unwrap().1).unwrap();
    assert_eq!(payload["pinned_review"], serde_json::to_value(&pin).unwrap());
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
    assert!(reply.contains(&pin.head_sha));
  }

  #[test]
  fn both_delivery_modes_share_the_same_claim_and_remove_resolved_input() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("conversation.json");
    let binding = super::super::reserve(&path, "grok", temp.path(), "first message", "brief", false)?;
    let request = PeerRequest {
      id: Uuid::new_v4(),
      sender: Uuid::new_v4(),
      recipient: Uuid::new_v4(),
      task: "calendar".into(),
      kind: PeerRequestKind::Verify,
      note: "Inspect this exact PR".into(),
      revision: 1,
      state: PeerState::Pending,
      pinned_review: None,
    };
    let prompt = message(request.recipient, &request)?;
    let path = record_path(&path, request.id);
    let claimed = claim(
      &path,
      &binding,
      &request,
      ImportInput {
        prompt: prompt.clone(),
        routed: true,
        delivery_mode: None,
      },
    )?;
    let mut saved = read(&path, binding.request_id, request.id)?.unwrap();
    saved.match_request(request.revision, &prompt)?;
    assert!(saved.match_request(2, &prompt).is_err());
    assert_eq!(saved.action_id, claimed.action_id);
    assert_eq!(saved.status, Status::Claimed);
    let exact = saved.input.as_ref().unwrap();
    assert_eq!(exact.prompt, prompt);
    assert!(matches!(exact.delivery(), Some(Delivery::Prompt)));

    saved.set_status(Status::Delivered);
    save(&path, &saved)?;
    let delivered = read(&path, binding.request_id, request.id)?.unwrap();
    delivered.match_request(request.revision, &prompt)?;
    assert_eq!(delivered.routed_delivery().action_id, claimed.action_id);
    assert_eq!(delivered.routed_delivery().status, Status::Delivered);
    assert!(delivered.input.is_none());
    assert!(!std::fs::read_to_string(path)?.contains(&request.note));
    Ok(())
  }

  #[test]
  fn routed_input_readback_preserves_open_code_queue_and_legacy_delivery() -> Result<()> {
    let action = Uuid::new_v4();
    let prompt = "Inspect the linked PR";
    let queued = ImportInput {
      prompt: prompt.into(),
      routed: true,
      delivery_mode: routed_mode("opencode"),
    };
    let serialized = serde_json::to_value(&queued)?;
    assert_eq!(serialized["delivery_mode"], "queue");
    let recovered: ImportInput = serde_json::from_value(serialized)?;
    assert!(matches!(recovered.delivery(), Some(Delivery::Queue)));
    let fingerprint = |input: &ImportInput| {
      crate::managed::follow_up_fingerprints(action, &input.prompt, input.delivery())
        .map(|fingerprints| fingerprints.daemon)
    };
    assert_eq!(fingerprint(&queued)?, fingerprint(&recovered)?);

    let grok: ImportInput = serde_json::from_value(json!({ "prompt": prompt, "routed": true }))?;
    assert!(matches!(grok.delivery(), Some(Delivery::Prompt)));
    assert!(matches!(routed_mode("grok"), Some(RouteDeliveryMode::Prompt)));
    let manual: ImportInput = serde_json::from_value(json!({ "prompt": prompt, "routed": false }))?;
    assert!(manual.delivery().is_none());
    assert_ne!(fingerprint(&recovered)?, fingerprint(&grok)?);
    assert_ne!(fingerprint(&recovered)?, fingerprint(&manual)?);
    assert!(routed_mode("pi").is_none());
    Ok(())
  }

  #[test]
  fn open_code_route_requires_its_original_verified_coordinator() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conversation = temp.path().join("conversation.json");
    let binding = super::super::reserve(&conversation, "opencode", temp.path(), "first message", "brief", false)?;
    let request = binding.request_id;
    assert!(route_binding(&conversation, request).is_err());
    tokn_session_storage::update_private_json(&conversation, MAX_IMPORT_BYTES, |existing: Option<Binding>| {
      let mut binding = existing.unwrap();
      binding.observed = Some(super::super::ReceiptIdentity {
        project_id: "fixture".into(),
        session_key_digest: Some(digest("fixture coordinator")),
      });
      Ok(binding)
    })
    .map_err(anyhow::Error::msg)?;
    assert!(matches!(
      route_binding(&conversation, request)?,
      (_, RouteDeliveryMode::Queue)
    ));
    assert!(route_binding(&conversation, Uuid::new_v4()).is_err());
    Ok(())
  }

  #[tokio::test]
  async fn legacy_unknown_receipt_is_never_treated_as_not_sent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conversation = temp.path().join("conversation.json");
    let binding = super::super::reserve(&conversation, "grok", temp.path(), "first message", "brief", false)?;
    let request = Uuid::new_v4();
    let action = Uuid::new_v4();
    let path = record_path(&conversation, request);
    let value = json!({
      "version": VERSION,
      "coordinator": binding.request_id,
      "peer_request": request,
      "peer_revision": 1,
      "message_digest": digest("original input"),
      "action_id": action,
      "status": "uncertain",
    });
    tokn_session_storage::update_private_json(&path, MAX_IMPORT_BYTES, |_: Option<serde_json::Value>| Ok(value))
      .map_err(anyhow::Error::msg)?;
    let record = read(&path, binding.request_id, request)?.unwrap();
    let delivery = recover_record(&path, &binding, record).await?;
    assert_eq!(delivery.action_id, action);
    assert_eq!(delivery.status, Status::Uncertain);
    Ok(())
  }
}
