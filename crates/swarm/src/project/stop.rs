use std::fs::File;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokn_session_storage::{read_private_json, try_acquire_private_lock, update_private_json};
use uuid::Uuid;

use crate::managed::{ActionStatus, ControlResult, Managed, Receipt};

use super::Credential;
use super::follow_up::{Access, session_identity};

const VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 4 * 1024;
const MISSING: &str = "No private Stop matches this request and target";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum StopTarget {
  Worker { job: Uuid, runner_id: Uuid, creation: Uuid },
  Coordinator { creation: Uuid },
}

impl StopTarget {
  fn creation(self) -> Uuid {
    match self {
      Self::Worker { creation, .. } | Self::Coordinator { creation } => creation,
    }
  }

  fn valid(self) -> bool {
    !self.creation().is_nil()
      && match self {
        Self::Worker { job, runner_id, .. } => !job.is_nil() && !runner_id.is_nil(),
        Self::Coordinator { .. } => true,
      }
  }
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StopScope {
  Native { digest: [u8; 32] },
  Creation { digest: [u8; 32] },
}

impl StopScope {
  fn from_receipt(receipt: &Receipt) -> Result<Self> {
    if receipt.session_key.is_some() {
      return Ok(Self::Native {
        digest: session_identity(receipt)?,
      });
    }
    let identity = serde_json::to_vec(&(receipt.request_id, &receipt.project_id, &receipt.provider))?;
    Ok(Self::Creation {
      digest: blake3::derive_key("tokn swarm Stop creation identity v1", &identity),
    })
  }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
  version: u32,
  request_id: Uuid,
  target: StopTarget,
  scope: StopScope,
  status: ActionStatus,
}

impl Record {
  fn new(request_id: Uuid, target: StopTarget, receipt: &Receipt) -> Result<Self> {
    ensure!(
      target.creation() == receipt.request_id,
      "The daemon receipt belongs to a different creation request"
    );
    Ok(Self {
      version: VERSION,
      request_id,
      target,
      scope: StopScope::from_receipt(receipt)?,
      status: ActionStatus::Unknown,
    })
  }

  fn verify_target(&self, target: StopTarget) -> Result<()> {
    ensure!(self.target == target, MISSING);
    Ok(())
  }

  fn needs_readback(&self) -> bool {
    !definite(self.status) && matches!(self.scope, StopScope::Native { .. })
  }

  fn same_intent(&self, previous: &Self) -> bool {
    self.version == VERSION
      && self.request_id == previous.request_id
      && self.target == previous.target
      && self.scope == previous.scope
  }

  fn result(&self, status: ActionStatus) -> ControlResult {
    let message = match status {
      ActionStatus::Accepted => "The original Stop was acknowledged.",
      ActionStatus::NotSent => "The daemon reported that the original Stop was not sent.",
      ActionStatus::Pending => "The original Stop is pending.",
      ActionStatus::Unknown => {
        "The original Stop is unconfirmed. Inspect the original session before requesting another Stop."
      }
    };
    ControlResult {
      request_id: self.request_id,
      status,
      message: message.into(),
    }
  }
}

struct Operation(File);

impl Drop for Operation {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

pub(super) struct Stops {
  directory: PathBuf,
}

impl Stops {
  pub(super) fn new(root: &Path, credential: &Credential) -> Self {
    Self {
      directory: root
        .join("stops")
        .join(credential.project_id.to_string())
        .join(credential.member_id.to_string()),
    }
  }

  pub(super) async fn submit<F, R>(
    &self,
    target: StopTarget,
    request_id: Option<Uuid>,
    access: impl FnOnce(Access) -> F,
    recheck: impl FnOnce() -> R,
  ) -> Result<ControlResult>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
    R: Future<Output = Result<()>>,
  {
    let request_id = request_id.unwrap_or_else(Uuid::new_v4);
    Self::verify_request(request_id, target)?;
    let operation = self.try_operation(request_id)?;
    if let Some(record) = self.read(request_id)? {
      record.verify_target(target)?;
      return if operation.is_some() {
        self.recover(record, || access(Access::Recover)).await
      } else {
        Ok(record.result(record.status))
      };
    }
    ensure!(
      operation.is_some(),
      "This Stop is being prepared. Inspect its status shortly"
    );

    let (daemon, receipt) = access(Access::Submit).await?;
    let record = Record::new(request_id, target, &receipt)?;
    daemon.validate_stop(&receipt).await?;
    recheck().await?;

    // Any saved ID allows only readback, even if the client exits before the
    // request reaches the daemon or the native target later becomes active.
    self.reserve(&record)?;
    let _ = writeln!(io::stderr().lock(), "Swarm Stop request {request_id}");
    let result = daemon.submit_stop(&receipt, request_id).await?;
    ensure!(
      result.request_id == request_id,
      "The daemon replied for a different Stop"
    );
    self.retain_evidence(&record, result.status)
  }

  pub(super) async fn status<F>(
    &self,
    target: StopTarget,
    request_id: Uuid,
    access: impl FnOnce() -> F,
  ) -> Result<ControlResult>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
  {
    Self::verify_request(request_id, target)?;
    let find = || {
      let record = self.read(request_id)?.context(MISSING)?;
      record.verify_target(target)?;
      Ok::<_, anyhow::Error>(record)
    };
    let record = find()?;
    if record.needs_readback()
      && let Some(_operation) = self.try_operation(request_id)?
    {
      return self.recover(find()?, access).await;
    }
    Ok(record.result(record.status))
  }

  async fn recover<F>(&self, record: Record, access: impl FnOnce() -> F) -> Result<ControlResult>
  where
    F: Future<Output = Result<(Managed, Receipt)>>,
  {
    // Startup Stop uses the creation command, which has no attributable
    // readback after a lost reply. Idle or stopped creation state is not proof.
    if !record.needs_readback() {
      return Ok(record.result(record.status));
    }
    let status = match access().await {
      Ok((daemon, receipt))
        if receipt.request_id == record.target.creation()
          && StopScope::from_receipt(&receipt).is_ok_and(|scope| scope == record.scope) =>
      {
        daemon
          .lookup_stop_receipt(&receipt, record.request_id)
          .await
          .ok()
          .filter(|result| result.request_id == record.request_id)
          .map_or(ActionStatus::Unknown, |result| result.status)
      }
      _ => ActionStatus::Unknown,
    };
    self.retain_evidence(&record, status)
  }

  fn verify_request(request_id: Uuid, target: StopTarget) -> Result<()> {
    ensure!(!request_id.is_nil(), "A Stop request ID cannot be nil");
    ensure!(target.valid(), "Invalid Stop target");
    Ok(())
  }

  fn path(&self, request_id: Uuid) -> PathBuf {
    self.directory.join(format!("{request_id}.json"))
  }

  fn try_operation(&self, request_id: Uuid) -> Result<Option<Operation>> {
    try_acquire_private_lock(&self.path(request_id).with_extension("operation.lock"))
      .map(|file| file.map(Operation))
      .map_err(|_| anyhow!("Could not lock the private Stop request"))
  }

  fn read(&self, request_id: Uuid) -> Result<Option<Record>> {
    let record: Option<Record> = read_private_json(&self.path(request_id), MAX_RECORD_BYTES)
      .map_err(|_| anyhow!("Could not read the private Stop request"))?;
    ensure!(
      record
        .as_ref()
        .is_none_or(|record| record.version == VERSION && record.request_id == request_id && record.target.valid()),
      "The private Stop record does not match its request"
    );
    Ok(record)
  }

  fn reserve(&self, record: &Record) -> Result<()> {
    update_private_json(
      &self.path(record.request_id),
      MAX_RECORD_BYTES,
      |current: Option<Record>| {
        if current.is_some() {
          return Err("Stop request already reserved".into());
        }
        Ok(record.clone())
      },
    )
    .map_err(|_| anyhow!("Could not reserve the private Stop before submission"))?;
    Ok(())
  }

  fn retain_evidence(&self, record: &Record, status: ActionStatus) -> Result<ControlResult> {
    let request_id = record.request_id;
    if !definite(status) {
      let saved = self
        .read(request_id)?
        .filter(|saved| saved.same_intent(record))
        .context("The private Stop record changed")?;
      return Ok(saved.result(if definite(saved.status) { saved.status } else { status }));
    }
    // Pending and unknown are observations of the daemon, not durable
    // confirmations. Keep the first definite result after the daemon exits.
    let saved = update_private_json(&self.path(request_id), MAX_RECORD_BYTES, |current: Option<Record>| {
      let mut current = current
        .filter(|current| current.same_intent(record))
        .ok_or("The private Stop record changed")?;
      if !definite(current.status) {
        current.status = status;
      }
      Ok(current)
    })
    .map_err(|_| anyhow!("Could not retain the Stop result. Inspect Stop request {request_id}"))?;
    Ok(saved.result(saved.status))
  }
}

fn definite(status: ActionStatus) -> bool {
  matches!(status, ActionStatus::Accepted | ActionStatus::NotSent)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::managed::SessionStatus;
  use serde_json::json;

  const PRIVATE_KEY: &str = "fixture private session key";
  const PRIVATE_MESSAGE: &str = "fixture private provider diagnostics";

  fn worker() -> StopTarget {
    StopTarget::Worker {
      job: Uuid::new_v4(),
      runner_id: Uuid::new_v4(),
      creation: Uuid::new_v4(),
    }
  }

  fn receipt(target: StopTarget, key: Option<&str>) -> Receipt {
    Receipt {
      revision: 1,
      request_id: target.creation(),
      project_id: "fixture registered project".into(),
      provider: "grok".into(),
      status: SessionStatus::Running,
      session_id: key.map(|_| "fixture private native ID".into()),
      session_key: key.map(str::to_owned),
      message: Some(PRIVATE_MESSAGE.into()),
      creation_phase: None,
      creation_input_state: None,
      last_turn_error: None,
    }
  }

  async fn no_daemon() -> Result<(Managed, Receipt)> {
    panic!("A saved result must not contact the daemon")
  }

  async fn no_fresh_stop() -> Result<()> {
    panic!("The original Stop ID must not submit again")
  }

  #[tokio::test]
  async fn unresolved_native_stop_only_recovers_and_keeps_a_missing_receipt_unknown() -> Result<()> {
    let root = tempfile::tempdir()?;
    let profile = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let ledger = Stops::new(root.path(), &profile);
    let target = worker();
    let request_id = Uuid::new_v4();
    ledger.reserve(&Record::new(request_id, target, &receipt(target, Some(PRIVATE_KEY)))?)?;

    let result = ledger
      .submit(
        target,
        Some(request_id),
        |access| async move {
          assert!(access == Access::Recover);
          anyhow::bail!("The daemon has no current receipt")
        },
        no_fresh_stop,
      )
      .await?;
    assert_eq!(result.request_id, request_id);
    assert_eq!(result.status, ActionStatus::Unknown);
    assert_eq!(ledger.read(request_id)?.unwrap().status, ActionStatus::Unknown);
    Ok(())
  }

  #[tokio::test]
  async fn saved_stop_is_bound_to_the_original_profile_runner_and_creation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let profile = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let ledger = Stops::new(root.path(), &profile);
    let target = worker();
    let StopTarget::Worker {
      job,
      runner_id,
      creation,
    } = target
    else {
      unreachable!();
    };
    let request_id = Uuid::new_v4();
    let record = Record::new(request_id, target, &receipt(target, Some(PRIVATE_KEY)))?;
    ledger.reserve(&record)?;
    ledger.retain_evidence(&record, ActionStatus::Accepted)?;

    let result = ledger
      .submit(target, Some(request_id), |_| no_daemon(), no_fresh_stop)
      .await?;
    assert_eq!(
      serde_json::to_value(result)?,
      json!({"request_id": request_id, "status": "accepted", "message": "The original Stop was acknowledged."})
    );
    for wrong_target in [
      StopTarget::Worker {
        job: Uuid::new_v4(),
        runner_id,
        creation,
      },
      StopTarget::Worker {
        job,
        runner_id: Uuid::new_v4(),
        creation,
      },
      StopTarget::Worker {
        job,
        runner_id,
        creation: Uuid::new_v4(),
      },
      StopTarget::Coordinator { creation },
    ] {
      assert!(ledger.status(wrong_target, request_id, no_daemon).await.is_err());
      assert!(
        ledger
          .submit(wrong_target, Some(request_id), |_| no_daemon(), no_fresh_stop)
          .await
          .is_err()
      );
    }
    assert!(ledger.status(target, Uuid::nil(), no_daemon).await.is_err());
    for other in [
      Credential::generate(profile.project_id, Uuid::new_v4()),
      Credential::generate(Uuid::new_v4(), profile.member_id),
    ] {
      let foreign = Stops::new(root.path(), &other);
      assert!(foreign.status(target, request_id, no_daemon).await.is_err());
      assert!(!foreign.directory.exists());
    }

    let stored = std::fs::read_to_string(ledger.path(request_id))?;
    for private in [
      PRIVATE_KEY,
      PRIVATE_MESSAGE,
      "fixture private native ID",
      "fixture registered project",
    ] {
      assert!(!stored.contains(private));
    }
    Ok(())
  }

  #[tokio::test]
  async fn unresolved_startup_and_contended_submission_have_passive_status() -> Result<()> {
    let root = tempfile::tempdir()?;
    let profile = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let ledger = Stops::new(root.path(), &profile);
    let target = StopTarget::Coordinator {
      creation: Uuid::new_v4(),
    };
    let startup = Uuid::new_v4();
    ledger.reserve(&Record::new(startup, target, &receipt(target, None))?)?;

    for result in [
      ledger.status(target, startup, no_daemon).await?,
      ledger
        .submit(target, Some(startup), |_| no_daemon(), no_fresh_stop)
        .await?,
    ] {
      assert_eq!(result.status, ActionStatus::Unknown);
    }

    let active = Uuid::new_v4();
    let _operation = ledger
      .try_operation(active)?
      .context("Could not hold the fixture operation lock")?;
    ledger.reserve(&Record::new(active, target, &receipt(target, Some(PRIVATE_KEY)))?)?;
    for result in [
      ledger.status(target, active, no_daemon).await?,
      ledger
        .submit(target, Some(active), |_| no_daemon(), no_fresh_stop)
        .await?,
    ] {
      assert_eq!(result.status, ActionStatus::Unknown);
    }
    Ok(())
  }

  #[test]
  fn a_stop_retains_first_definite_evidence_and_never_stores_a_pending_observation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let profile = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let ledger = Stops::new(root.path(), &profile);
    let target = worker();
    for confirmed in [ActionStatus::Accepted, ActionStatus::NotSent] {
      let request_id = Uuid::new_v4();
      let record = Record::new(request_id, target, &receipt(target, Some(PRIVATE_KEY)))?;
      ledger.reserve(&record)?;
      assert_eq!(
        ledger.retain_evidence(&record, ActionStatus::Pending)?.status,
        ActionStatus::Pending
      );
      assert_eq!(ledger.read(request_id)?.unwrap().status, ActionStatus::Unknown);
      ledger.retain_evidence(&record, confirmed)?;
      let reopened = Stops::new(root.path(), &profile);
      for later in [
        ActionStatus::Unknown,
        ActionStatus::Pending,
        ActionStatus::Accepted,
        ActionStatus::NotSent,
      ] {
        assert_eq!(reopened.retain_evidence(&record, later)?.status, confirmed);
      }
      assert_eq!(reopened.read(request_id)?.unwrap().status, confirmed);
    }
    Ok(())
  }
}
