use std::{
  fs::{self, File},
  future::Future,
  io::{self, Read, Write},
  path::{Path, PathBuf},
  time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokn_interaction_core::admission::MAX_INPUT_LENGTH;
use tokn_session_storage::{acquire_private_lock, read_private_json, try_acquire_private_lock, update_private_json};
use uuid::Uuid;

use crate::managed::{
  ActionStatus, ControlResult, Delivery, FollowUpFingerprints, Managed, Receipt, follow_up_fingerprints,
  is_incompatible_daemon,
};
use crate::{print_json, print_line};

use super::coordinator::TaskIntakeError;
use super::{Credential, cli};

const PLAIN_VERSION: u32 = 1;
const TASK_INTAKE_VERSION: u32 = 2;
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
  // Existing records retain the original intent digest. New admissions use
  // the SDK protocol's digest when reading back the daemon receipt.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  daemon_fingerprint: Option<[u8; 32]>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  task_intake: Option<[u8; 32]>,
  session: [u8; 32],
  status: ActionStatus,
}

impl Record {
  fn pending(
    target: Target,
    request_id: Uuid,
    fingerprints: FollowUpFingerprints,
    task_intake: Option<[u8; 32]>,
    receipt: &Receipt,
  ) -> Result<Self> {
    let version = if task_intake.is_some() {
      TASK_INTAKE_VERSION
    } else {
      PLAIN_VERSION
    };
    Ok(Self {
      version,
      request_id,
      target,
      created_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
      fingerprint: fingerprints.intent,
      daemon_fingerprint: Some(fingerprints.daemon),
      task_intake,
      session: session_identity(receipt)?,
      status: ActionStatus::Unknown,
    })
  }

  fn valid_format(&self) -> bool {
    matches!(
      (self.version, self.task_intake, self.target),
      (PLAIN_VERSION, None, _) | (TASK_INTAKE_VERSION, Some(_), Target::Coordinator { .. })
    )
  }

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

  pub(super) fn verify_scope(&self) -> Result<()> {
    ensure!(
      cli::private_path(&self.directory)? == self.directory,
      "The original local follow-up directory moved"
    );
    Ok(())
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
    let fingerprints = follow_up_fingerprints(request_id, text, delivery)?;
    let _operation = Operation(acquire_private_lock(&self.lock_path(request_id)).map_err(anyhow::Error::msg)?);
    if let Some(record) = self.read(request_id)? {
      record.verify_target(target)?;
      ensure!(
        record.task_intake.is_none() && record.fingerprint == fingerprints.intent,
        "This follow-up request already has different input or delivery"
      );
      return self.recover(record, || access(Access::Recover)).await;
    }

    let (daemon, receipt) = access(Access::Submit).await?;
    let record = Record::pending(target, request_id, fingerprints, None, &receipt)?;
    self.submit(&record, &daemon, &receipt, text, delivery).await
  }

  pub(super) async fn send_task<T, F, R>(
    &self,
    coordinator: Uuid,
    request_id: Option<Uuid>,
    selector: &T,
    outcome: &str,
    prepare: impl FnOnce() -> F,
    recover: impl FnOnce() -> R,
  ) -> Result<ControlResult>
  where
    T: Serialize + ?Sized,
    F: Future<Output = Result<(String, Managed, Receipt)>>,
    R: Future<Output = Result<(Managed, Receipt)>>,
  {
    let request_id = request_id.unwrap_or_else(Uuid::new_v4);
    ensure!(!request_id.is_nil(), TaskIntakeError::RequestUnavailable);
    let target = Target::Coordinator { coordinator };
    let task_intake = task_intake_fingerprint(request_id, selector, outcome)?;
    let lock_path = self.lock_path(request_id);
    let _operation = tokio::task::spawn_blocking(move || acquire_private_lock(&lock_path).map(Operation))
      .await
      .map_err(|_| TaskIntakeError::Unconfirmed)?
      .map_err(|_| TaskIntakeError::Unconfirmed)?;
    if let Some(record) = self.read(request_id).map_err(|_| TaskIntakeError::RequestUnavailable)? {
      ensure!(record.target == target, TaskIntakeError::RequestUnavailable);
      ensure!(record.task_intake == Some(task_intake), TaskIntakeError::IntentChanged);
      return self
        .recover(record, recover)
        .await
        .map_err(task_intake_submission_error);
    }

    let (text, daemon, receipt) = prepare().await?;
    let fingerprints = follow_up_fingerprints(request_id, &text, None)
      .map_err(|_| anyhow!("The composed task intake exceeds the coordinator's input limit or is invalid"))?;
    let record = Record::pending(target, request_id, fingerprints, Some(task_intake), &receipt)?;
    self
      .submit(&record, &daemon, &receipt, &text, None)
      .await
      .map_err(task_intake_submission_error)
  }

  async fn submit(
    &self,
    record: &Record,
    daemon: &Managed,
    receipt: &Receipt,
    text: &str,
    delivery: Option<Delivery>,
  ) -> Result<ControlResult> {
    let request_id = record.request_id;
    self.save(None, record)?;
    let _ = writeln!(io::stderr().lock(), "Follow-up request {request_id}");
    // A saved record authorizes only readback, even if the client dies before
    // submission or the daemon restarts and loses its bounded receipt cache.
    let result = daemon.send(receipt, request_id, text, delivery).await?;
    let saved = self
      .record_status(record, result.status)
      .with_context(|| format!("Inspect follow-up {request_id} before sending again"))?;
    if record.task_intake.is_some() {
      return Ok(saved.result());
    }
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

    let result = self
      .lookup(target, request_id, false, access)
      .await?
      .context("No private follow-up matches this request and target")?;
    if json {
      print_json(&result)
    } else {
      print_line(format_args!(
        "{}  {:?}  {}",
        result.request_id, result.status, result.message
      ))
    }
  }

  pub(super) async fn task_status<F>(
    &self,
    coordinator: Uuid,
    request_id: Uuid,
    access: impl FnOnce() -> F,
  ) -> Result<Option<ControlResult>>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
  {
    self
      .lookup(Target::Coordinator { coordinator }, request_id, true, access)
      .await
  }

  async fn lookup<F>(
    &self,
    target: Target,
    request_id: Uuid,
    task_only: bool,
    access: impl FnOnce() -> F,
  ) -> Result<Option<ControlResult>>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
  {
    ensure!(!request_id.is_nil(), "A follow-up request ID cannot be nil");
    let find = || {
      let Some(record) = self.read(request_id)? else {
        return Ok(None);
      };
      if task_only {
        return Ok((record.target == target && record.task_intake.is_some()).then_some(record));
      }
      record.verify_target(target)?;
      Ok::<_, anyhow::Error>(Some(record))
    };
    let record = find()?;
    if record.as_ref().is_some_and(Record::settled) || (!task_only && record.is_none()) {
      return Ok(record.as_ref().map(Record::result));
    }
    let lock_path = self.lock_path(request_id);
    if record.is_none() && !lock_path.try_exists()? {
      return Ok(None);
    }
    if let Some(lock) = try_acquire_private_lock(&lock_path).map_err(anyhow::Error::msg)? {
      let _operation = Operation(lock);
      return match find()? {
        Some(record) => self.recover(record, access).await.map(Some),
        None => Ok(None),
      };
    }
    // Without a ledger record yet, a concurrent submission may still be in preparation.
    ensure!(record.is_some(), TaskIntakeError::Unconfirmed);
    Ok(record.as_ref().map(Record::result))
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
        .lookup_input_receipt(
          &receipt,
          record.request_id,
          record.daemon_fingerprint.unwrap_or(record.fingerprint),
        )
        .await
        .map_or(ActionStatus::Unknown, |result| result.status),
      Err(error) if is_incompatible_daemon(&error) => return Err(error),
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
        .is_none_or(|record| record.valid_format() && record.request_id == request_id),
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

fn task_intake_submission_error(error: anyhow::Error) -> anyhow::Error {
  if is_incompatible_daemon(&error) {
    error
  } else {
    TaskIntakeError::Unconfirmed.into()
  }
}

fn task_intake_fingerprint<T: Serialize + ?Sized>(request_id: Uuid, selector: &T, outcome: &str) -> Result<[u8; 32]> {
  let intent = serde_json::to_vec(&(request_id, selector, outcome))
    .map_err(|_| anyhow!("Could not encode the task intake selection"))?;
  Ok(blake3::derive_key("tokn swarm task intake intent v1", &intent))
}

pub(super) fn session_identity(receipt: &Receipt) -> Result<[u8; 32]> {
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
      version: PLAIN_VERSION,
      request_id,
      target,
      created_at: 1,
      fingerprint: follow_up_fingerprints(request_id, PRIVATE_INPUT, None).unwrap().intent,
      daemon_fingerprint: None,
      task_intake: None,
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

  #[tokio::test]
  async fn task_intake_recovery_reports_incompatible_daemon_without_changing_its_receipt() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let ledger = FollowUps::new(root.path(), &credential);
    let coordinator = Uuid::new_v4();
    let mut pending = record(Target::Coordinator { coordinator }, ActionStatus::Pending);
    let task = ("selected-task", 1_u64);
    pending.version = TASK_INTAKE_VERSION;
    pending.task_intake = Some(task_intake_fingerprint(pending.request_id, &task, PRIVATE_INPUT)?);
    ledger.save(None, &pending)?;
    let mismatched_daemon = || async {
      Err(
        tokn_session_sdk::Error::IncompatibleDaemon {
          expected: 36,
          actual: None,
        }
        .into(),
      )
    };

    let status_error = ledger
      .task_status(coordinator, pending.request_id, mismatched_daemon)
      .await
      .err()
      .expect("A mismatched daemon cannot confirm intake status");
    assert!(is_incompatible_daemon(&status_error));
    let replay_error = ledger
      .send_task(
        coordinator,
        Some(pending.request_id),
        &task,
        PRIVATE_INPUT,
        || -> std::future::Ready<Result<(String, Managed, Receipt)>> { panic!("Recovery attempted a new intake") },
        mismatched_daemon,
      )
      .await
      .err()
      .expect("A mismatched daemon cannot recover intake");
    assert!(is_incompatible_daemon(&replay_error));
    assert_eq!(ledger.read(pending.request_id)?.unwrap().status, ActionStatus::Pending);
    Ok(())
  }

  #[tokio::test]
  async fn task_intake_replays_exactly_and_cannot_mix_with_plain_follow_ups() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let ledger = FollowUps::new(root.path(), &credential);
    let coordinator = Uuid::new_v4();
    let target = Target::Coordinator { coordinator };
    let selector = ("selected-fixture-task", 7_u64);
    let outcome = "private outcome";
    let text = "private composed prompt";
    let mut intake = record(target, ActionStatus::Pending);
    let request_id = intake.request_id;
    intake.version = TASK_INTAKE_VERSION;
    intake.fingerprint = follow_up_fingerprints(request_id, text, None)?.intent;
    intake.task_intake = Some(task_intake_fingerprint(request_id, &selector, outcome)?);
    ledger.save(None, &intake)?;

    let never_prepare = || -> std::future::Ready<Result<(String, Managed, Receipt)>> {
      panic!("A saved task intake must not read and render project context again")
    };
    let never_connect = || -> std::future::Ready<Result<(Managed, Receipt)>> {
      panic!("A settled or mismatched request must not contact the daemon")
    };
    let unresolved = ledger
      .send_task(
        coordinator,
        Some(request_id),
        &selector,
        outcome,
        never_prepare,
        || async { anyhow::bail!("The daemon no longer has that receipt") },
      )
      .await?;
    assert_eq!(unresolved.status, ActionStatus::Unknown);
    let saved = ledger.read(request_id)?.unwrap();
    ledger.record_status(&saved, ActionStatus::Accepted)?;
    let accepted = ledger
      .send_task(
        coordinator,
        Some(request_id),
        &selector,
        outcome,
        never_prepare,
        never_connect,
      )
      .await?;
    assert_eq!(accepted.status, ActionStatus::Accepted);

    for (changed_selector, changed_outcome) in [
      (("another-fixture-task", selector.1), outcome),
      ((selector.0, selector.1 + 1), outcome),
      (selector, "different private outcome"),
    ] {
      assert!(
        ledger
          .send_task(
            coordinator,
            Some(request_id),
            &changed_selector,
            changed_outcome,
            never_prepare,
            never_connect,
          )
          .await
          .is_err()
      );
    }
    let plain_access = |_| never_connect();
    assert!(
      ledger
        .send(target, Some(request_id), text, None, plain_access)
        .await
        .is_err()
    );

    let plain = record(target, ActionStatus::Accepted);
    ledger.save(None, &plain)?;
    let legacy = fs::read_to_string(ledger.record_path(plain.request_id))?;
    assert!(!legacy.contains("task_intake"));
    assert_eq!(ledger.read(plain.request_id)?.unwrap().version, PLAIN_VERSION);
    assert!(
      ledger
        .send_task(
          coordinator,
          Some(plain.request_id),
          &selector,
          outcome,
          never_prepare,
          never_connect
        )
        .await
        .is_err()
    );
    assert_eq!(ledger.list(target)?.len(), 2);
    let stored = fs::read_to_string(ledger.record_path(request_id))?;
    for private in [selector.0, outcome, text] {
      assert!(!stored.contains(private));
    }
    let saved = ledger.read(request_id)?.unwrap();
    assert_eq!(saved.fingerprint, intake.fingerprint);
    assert_eq!(saved.task_intake, intake.task_intake);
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

  #[tokio::test]
  async fn task_intake_status_distinguishes_an_active_submission_from_no_private_record() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let other = Credential::generate(credential.project_id, Uuid::new_v4());
    let ledger = FollowUps::new(root.path(), &credential);
    let other_ledger = FollowUps::new(root.path(), &other);
    let coordinator = Uuid::new_v4();
    let target = Target::Coordinator { coordinator };
    let mut intake = record(target, ActionStatus::Pending);
    intake.version = TASK_INTAKE_VERSION;
    intake.task_intake = Some([1; 32]);
    let request_id = intake.request_id;
    let never_connect =
      || -> std::future::Ready<Result<(Managed, Receipt)>> { panic!("This receipt read must not contact the daemon") };

    let submitter = Operation(acquire_private_lock(&ledger.lock_path(request_id)).map_err(anyhow::Error::msg)?);
    let error = ledger
      .task_status(coordinator, request_id, never_connect)
      .await
      .err()
      .unwrap();
    assert!(matches!(
      error.downcast_ref::<TaskIntakeError>(),
      Some(TaskIntakeError::Unconfirmed)
    ));
    ledger.save(None, &intake)?;
    assert_eq!(
      ledger
        .task_status(coordinator, request_id, never_connect)
        .await?
        .unwrap()
        .status,
      ActionStatus::Pending
    );
    drop(submitter);
    ledger.record_status(&intake, ActionStatus::Accepted)?;
    assert_eq!(
      ledger
        .task_status(coordinator, request_id, never_connect)
        .await?
        .unwrap()
        .status,
      ActionStatus::Accepted
    );
    assert!(
      ledger
        .task_status(Uuid::new_v4(), request_id, never_connect)
        .await?
        .is_none()
    );
    assert!(
      other_ledger
        .task_status(coordinator, request_id, never_connect)
        .await?
        .is_none()
    );

    let plain = record(target, ActionStatus::Accepted);
    ledger.save(None, &plain)?;
    assert!(
      ledger
        .task_status(coordinator, plain.request_id, never_connect)
        .await?
        .is_none()
    );
    Ok(())
  }
}
