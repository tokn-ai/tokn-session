use std::{
  fs::{self, File},
  future::Future,
  io::{self, Read, Write},
  path::{Path, PathBuf},
  time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::admission::MAX_INPUT_LENGTH;
use tokn_session_storage::{acquire_private_lock, read_private_json, try_acquire_private_lock, update_private_json};
use uuid::Uuid;

use crate::managed::{ActionStatus, ControlResult, Delivery, Managed, Receipt, follow_up_fingerprint};
use crate::{print_json, print_line};

use super::Credential;

const VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 8 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Target {
  Worker { job: Uuid },
  Coordinator { coordinator: Uuid },
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Access {
  Submit,
  Recover,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
  version: u32,
  request_id: Uuid,
  target: Target,
  created_at: u64,
  fingerprint: [u8; 32],
  session: [u8; 32],
  status: ActionStatus,
}

impl Record {
  fn result(&self) -> ControlResult {
    let message = match self.status {
      ActionStatus::Accepted => "The original follow-up was accepted.",
      ActionStatus::NotSent => "The daemon reported that the original follow-up was not sent.",
      ActionStatus::Pending => "The original follow-up is pending.",
      ActionStatus::Unknown => "Delivery is unconfirmed. Inspect the original session before sending another message.",
    };
    ControlResult {
      request_id: self.request_id,
      status: self.status,
      message: message.into(),
    }
  }

  fn verify_target(&self, target: Target) -> Result<()> {
    ensure!(
      self.target == target,
      "No private follow-up matches this request and target"
    );
    Ok(())
  }

  fn settled(&self) -> bool {
    matches!(self.status, ActionStatus::Accepted | ActionStatus::NotSent)
  }
}

#[derive(Serialize)]
struct Summary {
  request_id: Uuid,
  created_at: u64,
  status: ActionStatus,
}

struct Operation(File);

impl Drop for Operation {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

pub(super) struct FollowUps {
  directory: PathBuf,
}

impl FollowUps {
  pub(super) fn new(root: &Path, credential: &Credential) -> Self {
    Self {
      directory: root
        .join("follow-ups")
        .join(credential.project_id.to_string())
        .join(credential.member_id.to_string()),
    }
  }

  pub(super) async fn send<F>(
    &self,
    target: Target,
    request_id: Option<Uuid>,
    text: &str,
    delivery: Option<Delivery>,
    access: impl FnOnce(Access) -> F,
  ) -> Result<ControlResult>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
  {
    let request_id = request_id.unwrap_or_else(Uuid::new_v4);
    ensure!(!request_id.is_nil(), "A follow-up request ID cannot be nil");
    let fingerprint = follow_up_fingerprint(request_id, text, delivery)?;
    let _operation = Operation(acquire_private_lock(&self.lock_path(request_id)).map_err(anyhow::Error::msg)?);
    if let Some(record) = self.read(request_id)? {
      record.verify_target(target)?;
      ensure!(
        record.fingerprint == fingerprint,
        "This follow-up request already has different input or delivery"
      );
      return self.recover(record, || access(Access::Recover)).await;
    }

    let (daemon, receipt) = access(Access::Submit).await?;
    let record = Record {
      version: VERSION,
      request_id,
      target,
      created_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
      fingerprint,
      session: session_identity(&receipt)?,
      status: ActionStatus::Unknown,
    };
    self.save(None, &record)?;
    let _ = writeln!(io::stderr().lock(), "Follow-up request {request_id}");
    // A saved record authorizes only readback, even if the client dies before
    // submission or the daemon restarts and loses its bounded receipt cache.
    let result = daemon.send(&receipt, request_id, text, delivery).await?;
    self
      .record_status(&record, result.status)
      .with_context(|| format!("Inspect follow-up {request_id} before sending again"))?;
    Ok(result)
  }

  pub(super) async fn status<F>(
    &self,
    target: Target,
    request_id: Option<Uuid>,
    access: impl FnOnce() -> F,
    json: bool,
  ) -> Result<()>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
  {
    let Some(request_id) = request_id else {
      let records = self.list(target)?;
      return if json {
        print_json(&records)
      } else if records.is_empty() {
        print_line(format_args!("No private follow-ups recorded for this target"))
      } else {
        for record in records {
          print_line(format_args!("{}  {:?}", record.request_id, record.status))?;
        }
        Ok(())
      };
    };

    ensure!(!request_id.is_nil(), "A follow-up request ID cannot be nil");
    let find = || {
      let record = self
        .read(request_id)?
        .context("No private follow-up matches this request and target")?;
      record.verify_target(target)?;
      Ok::<_, anyhow::Error>(record)
    };
    let record = find()?;
    let result = if record.settled() {
      record.result()
    } else if let Some(lock) = try_acquire_private_lock(&self.lock_path(request_id)).map_err(anyhow::Error::msg)? {
      let _operation = Operation(lock);
      self.recover(find()?, access).await?
    } else {
      // The submitting client still owns the record. A status read can show
      // the last saved result without waiting for that client to finish.
      record.result()
    };
    if json {
      print_json(&result)
    } else {
      print_line(format_args!(
        "{}  {:?}  {}",
        result.request_id, result.status, result.message
      ))
    }
  }

  async fn recover<F>(&self, record: Record, access: impl FnOnce() -> F) -> Result<ControlResult>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
  {
    if record.settled() {
      return Ok(record.result());
    }
    let status = match access().await {
      Ok((daemon, receipt)) if session_identity(&receipt).is_ok_and(|identity| identity == record.session) => daemon
        .lookup_input_receipt(&receipt, record.request_id, record.fingerprint)
        .await
        .map_or(ActionStatus::Unknown, |result| result.status),
      _ => ActionStatus::Unknown,
    };
    Ok(self.record_status(&record, status)?.result())
  }

  fn record_status(&self, previous: &Record, status: ActionStatus) -> Result<Record> {
    let mut record = previous.clone();
    if status != record.status {
      record.status = status;
      self.save(Some(previous), &record)?;
    }
    Ok(record)
  }

  fn list(&self, target: Target) -> Result<Vec<Summary>> {
    let entries = match fs::read_dir(&self.directory) {
      Ok(entries) => entries,
      Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
      Err(error) => return Err(error.into()),
    };
    let mut results = Vec::new();
    for entry in entries {
      let path = entry?.path();
      if path.extension().is_some_and(|extension| extension == "json")
        && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
        && let Ok(id) = Uuid::parse_str(name)
        && let Some(record) = self.read(id)?
        && record.target == target
      {
        results.push(Summary {
          request_id: id,
          created_at: record.created_at,
          status: record.status,
        });
      }
    }
    results.sort_unstable_by_key(|entry| std::cmp::Reverse((entry.created_at, entry.request_id)));
    Ok(results)
  }

  fn record_path(&self, request_id: Uuid) -> PathBuf {
    self.directory.join(format!("{request_id}.json"))
  }

  fn lock_path(&self, request_id: Uuid) -> PathBuf {
    self.record_path(request_id).with_extension("operation.lock")
  }

  fn read(&self, request_id: Uuid) -> Result<Option<Record>> {
    let record: Option<Record> =
      read_private_json(&self.record_path(request_id), MAX_RECORD_BYTES).map_err(anyhow::Error::msg)?;
    ensure!(
      record
        .as_ref()
        .is_none_or(|record| record.version == VERSION && record.request_id == request_id),
      "The private follow-up record does not match its request"
    );
    Ok(record)
  }

  fn save(&self, previous: Option<&Record>, record: &Record) -> Result<()> {
    update_private_json(
      &self.record_path(record.request_id),
      MAX_RECORD_BYTES,
      |current: Option<Record>| {
        if current.as_ref() != previous {
          return Err("The private follow-up record changed during this operation".into());
        }
        Ok(record.clone())
      },
    )
    .map(|_| ())
    .map_err(anyhow::Error::msg)
  }
}

fn session_identity(receipt: &Receipt) -> Result<[u8; 32]> {
  let key = receipt
    .session_key
    .as_deref()
    .filter(|key| !key.is_empty())
    .context("The daemon has no verified native session yet")?;
  let identity = serde_json::to_vec(&(receipt.request_id, &receipt.project_id, &receipt.provider, key))?;
  Ok(blake3::derive_key(
    "tokn swarm follow-up session identity v1",
    &identity,
  ))
}

pub(super) fn read_prompt(input: impl Read) -> Result<String> {
  const MAX_BYTES: usize = 4 * MAX_INPUT_LENGTH;
  let mut bytes = Vec::new();
  input.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
  ensure!(bytes.len() <= MAX_BYTES, "Follow-up input is too long");
  String::from_utf8(bytes).context("Follow-up input on stdin must be UTF-8")
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::managed::SessionStatus;

  const PRIVATE_INPUT: &str = "SWARM_TEST_PRIVATE_FOLLOW_UP";

  fn record(target: Target, status: ActionStatus) -> Record {
    let request_id = Uuid::new_v4();
    Record {
      version: VERSION,
      request_id,
      target,
      created_at: 1,
      fingerprint: follow_up_fingerprint(request_id, PRIVATE_INPUT, None).unwrap(),
      session: [7; 32],
      status,
    }
  }

  #[tokio::test]
  async fn settled_follow_up_checks_input_and_target_without_contacting_the_daemon() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let ledger = FollowUps::new(root.path(), &credential);
    let target = Target::Worker { job: Uuid::new_v4() };
    let accepted = record(target, ActionStatus::Accepted);
    ledger.save(None, &accepted)?;
    let never_connect =
      |_| -> std::future::Ready<Result<(Managed, Receipt)>> { panic!("A saved result must not contact the daemon") };
    let result = ledger
      .send(target, Some(accepted.request_id), PRIVATE_INPUT, None, never_connect)
      .await?;
    assert_eq!(result.status, ActionStatus::Accepted);
    for (target, text, delivery) in [
      (target, "changed input", None),
      (target, PRIVATE_INPUT, Some(Delivery::Prompt)),
      (
        Target::Coordinator {
          coordinator: Uuid::new_v4(),
        },
        PRIVATE_INPUT,
        None,
      ),
    ] {
      assert!(
        ledger
          .send(target, Some(accepted.request_id), text, delivery, never_connect)
          .await
          .is_err()
      );
    }
    assert!(ledger.read(accepted.request_id)?.is_some());
    assert_eq!(ledger.list(target)?[0].request_id, accepted.request_id);
    let other_member = Credential::generate(credential.project_id, Uuid::new_v4());
    assert!(
      FollowUps::new(root.path(), &other_member)
        .read(accepted.request_id)?
        .is_none()
    );
    let stored = fs::read_to_string(ledger.record_path(accepted.request_id))?;
    assert!(!stored.contains(PRIVATE_INPUT));
    Ok(())
  }

  #[tokio::test]
  async fn unresolved_follow_up_only_recovers_and_missing_daemon_receipt_becomes_unknown() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let ledger = FollowUps::new(root.path(), &credential);
    let target = Target::Coordinator {
      coordinator: Uuid::new_v4(),
    };
    let pending = record(target, ActionStatus::Pending);
    ledger.save(None, &pending)?;

    let result = ledger
      .send(
        target,
        Some(pending.request_id),
        PRIVATE_INPUT,
        None,
        |mode| async move {
          assert!(mode == Access::Recover);
          anyhow::bail!("The daemon no longer has that receipt")
        },
      )
      .await?;
    assert_eq!(result.status, ActionStatus::Unknown);
    assert_eq!(ledger.read(pending.request_id)?.unwrap().status, ActionStatus::Unknown);
    assert_eq!(ledger.list(target)?[0].status, ActionStatus::Unknown);
    assert!(ledger.list(Target::Worker { job: Uuid::new_v4() })?.is_empty());
    Ok(())
  }

  #[test]
  fn original_session_identity_pins_the_verified_session_key() -> Result<()> {
    let mut receipt = Receipt {
      revision: 2,
      request_id: Uuid::new_v4(),
      project_id: "fixture-project".into(),
      provider: "grok".into(),
      status: SessionStatus::Idle,
      session_id: Some("fixture-native-id".into()),
      session_key: Some("fixture-original-key".into()),
      creation_phase: None,
      creation_input_state: None,
      message: None,
      last_turn_error: None,
    };
    let original = session_identity(&receipt)?;
    receipt.revision += 1;
    receipt.status = SessionStatus::Running;
    assert_eq!(original, session_identity(&receipt)?);
    receipt.session_key = Some("fixture-different-key".into());
    assert_ne!(original, session_identity(&receipt)?);
    receipt.session_key = None;
    assert!(session_identity(&receipt).is_err());
    Ok(())
  }
}
