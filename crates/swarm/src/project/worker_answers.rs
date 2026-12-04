use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokn_session_storage::{read_private_json, try_acquire_private_lock, update_private_json};
use uuid::Uuid;

use crate::dispatch;
use crate::managed::{
  ActionResult, ActionStatus, Answer, AnswerFingerprint, Attention, Managed, Receipt, verify_receipt,
};
use crate::runs::{ManagedRun, Run};

use super::Credential;
use super::local_job::{LocalJobReader, NotLocalRunner};

const VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 4 * 1024;
const MISSING: &str = "No private answer matches this request and worker";

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Intent {
  job: Uuid,
  runner_id: Uuid,
  daemon_request_id: Uuid,
  session_digest: [u8; 32],
  fingerprint: AnswerFingerprint,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
  version: u32,
  request_id: Uuid,
  intent: Intent,
  status: ActionStatus,
}

impl Record {
  fn verify_worker(&self, job: Uuid, runner_id: Uuid, binding: &ManagedRun) -> Result<()> {
    ensure!(
      self.intent.job == job
        && self.intent.runner_id == runner_id
        && self.intent.daemon_request_id == binding.daemon_request_id,
      MISSING
    );
    if let Some(saved) = &binding.receipt
      && let Some(digest) = session_digest(saved, self.intent.fingerprint)
    {
      ensure!(self.intent.session_digest == digest, MISSING);
    }
    Ok(())
  }

  fn settled(&self) -> bool {
    matches!(self.status, ActionStatus::Accepted | ActionStatus::NotSent)
  }
}

pub(super) struct WorkerAnswers {
  directory: PathBuf,
}

pub(super) struct AnswerPreview {
  receipt: Receipt,
  pub(super) attention: Attention,
}

impl WorkerAnswers {
  pub(super) fn new(root: &Path, credential: &Credential) -> Self {
    Self {
      directory: root
        .join("worker-answers")
        .join(credential.project_id.to_string())
        .join(credential.member_id.to_string()),
    }
  }

  pub(super) async fn preview(local: &LocalJobReader<'_>, job: Uuid) -> Result<AnswerPreview> {
    let (_, run) = local.load(job).await.map_err(local_access_error)?;
    let binding = run.managed.as_ref().context(MISSING)?;
    let (daemon, receipt) = current_worker(binding)
      .await
      .context("The local daemon has no verified receipt for this worker")?;
    let attention = daemon.answer_attention(&receipt).await?;
    local.recheck(&run).await.map_err(local_access_error)?;
    Ok(AnswerPreview { receipt, attention })
  }

  pub(super) async fn submit(
    &self,
    local: &LocalJobReader<'_>,
    job: Uuid,
    answer: Answer,
    presented: Option<&AnswerPreview>,
  ) -> Result<ActionResult> {
    let request_id = answer.request_id();
    verify_request_id(request_id)?;
    let (admission, run) = local.load(job).await.map_err(local_access_error)?;
    let binding = run.managed.as_ref().context(MISSING)?;
    let fingerprint = answer.fingerprint()?;
    let operation = try_acquire_private_lock(&self.path(request_id).with_extension("operation.lock"))
      .map_err(|_| anyhow!("Could not lock the private worker answer"))?;
    if let Some(record) = self.read(request_id)? {
      record.verify_worker(job, admission.runner_id, binding)?;
      ensure!(
        record.intent.fingerprint == fingerprint,
        "This answer request ID belongs to a different interaction or response"
      );
      return self.recover(local, &run, record).await;
    }
    ensure!(
      operation.is_some(),
      "This answer is being prepared. Inspect its status shortly"
    );

    let (daemon, receipt) = current_worker(binding)
      .await
      .context("The local daemon has no verified receipt for this worker")?;
    if let Some(preview) = presented {
      verify_receipt(&preview.receipt, &receipt)
        .context("The displayed worker session changed; reopen it before answering")?;
      daemon
        .answer_attention(&receipt)
        .await?
        .verify_presented_request(&preview.attention, &answer)?;
    } else {
      daemon.validate_answer(&receipt, &answer).await?;
    }
    let record = Record {
      version: VERSION,
      request_id,
      intent: Intent {
        job,
        runner_id: admission.runner_id,
        daemon_request_id: binding.daemon_request_id,
        session_digest: session_digest(&receipt, fingerprint).context("The worker has no verified native session")?,
        fingerprint,
      },
      status: ActionStatus::Unknown,
    };
    // Persist the attempt before handing input to the daemon. Any later use
    // of this ID is a receipt lookup, including after interruption or expiry.
    local.recheck(&run).await.map_err(local_access_error)?;
    self.reserve(&record)?;
    if presented.is_some() {
      eprintln!("Swarm worker answer request {request_id}");
    }
    let result = daemon.submit_answer(&receipt, answer).await?;
    let result = self.retain_evidence(&record, result.status)?;
    local.recheck(&run).await.map_err(local_access_error)?;
    Ok(result)
  }

  pub(super) async fn status(&self, local: &LocalJobReader<'_>, job: Uuid, request_id: Uuid) -> Result<ActionResult> {
    verify_request_id(request_id)?;
    let (admission, run) = local.load(job).await.map_err(local_access_error)?;
    let binding = run.managed.as_ref().context(MISSING)?;
    let record = self.read(request_id)?.context(MISSING)?;
    record.verify_worker(job, admission.runner_id, binding)?;
    self.recover(local, &run, record).await
  }

  async fn recover(&self, local: &LocalJobReader<'_>, run: &Run, record: Record) -> Result<ActionResult> {
    if record.settled() || matches!(record.intent.fingerprint, AnswerFingerprint::Pi(_)) {
      return Ok(ActionResult {
        request_id: record.request_id,
        status: record.status,
      });
    }
    let binding = run.managed.as_ref().context(MISSING)?;
    let status = match current_worker(binding).await {
      Some((daemon, receipt))
        if session_digest(&receipt, record.intent.fingerprint) == Some(record.intent.session_digest) =>
      {
        daemon
          .lookup_answer_receipt(&receipt, record.request_id, record.intent.fingerprint)
          .await
          .map_or(ActionStatus::Unknown, |result| result.status)
      }
      _ => ActionStatus::Unknown,
    };
    local.recheck(run).await.map_err(local_access_error)?;
    self.retain_evidence(&record, status)
  }

  fn path(&self, request_id: Uuid) -> PathBuf {
    self.directory.join(format!("{request_id}.json"))
  }

  fn read(&self, request_id: Uuid) -> Result<Option<Record>> {
    let record: Option<Record> = read_private_json(&self.path(request_id), MAX_RECORD_BYTES)
      .map_err(|_| anyhow!("Could not read the private worker answer"))?;
    ensure!(
      record
        .as_ref()
        .is_none_or(|record| record.version == VERSION && record.request_id == request_id),
      "The private worker answer does not match its request"
    );
    Ok(record)
  }

  fn reserve(&self, record: &Record) -> Result<()> {
    update_private_json(
      &self.path(record.request_id),
      MAX_RECORD_BYTES,
      |current: Option<Record>| {
        if current.is_some() {
          return Err("Answer request already reserved".into());
        }
        Ok(Record {
          intent: record.intent.clone(),
          ..*record
        })
      },
    )
    .map_err(|_| anyhow!("Could not reserve the private answer before submission"))?;
    Ok(())
  }

  fn retain_evidence(&self, record: &Record, status: ActionStatus) -> Result<ActionResult> {
    let request_id = record.request_id;
    if !matches!(status, ActionStatus::Accepted | ActionStatus::NotSent) {
      let saved = self
        .read(request_id)?
        .filter(|saved| saved.intent == record.intent && saved.settled());
      return Ok(ActionResult {
        request_id,
        status: saved.map_or(status, |saved| saved.status),
      });
    }
    // Keep confirmed local evidence even after the daemon's receipt expires.
    let saved = update_private_json(&self.path(request_id), MAX_RECORD_BYTES, |current: Option<Record>| {
      let mut current = current
        .filter(|current| {
          current.version == VERSION && current.request_id == request_id && current.intent == record.intent
        })
        .ok_or("The original private answer record changed")?;
      if !current.settled() {
        current.status = status;
      }
      Ok(current)
    })
    .map_err(|_| anyhow!("Could not retain the worker answer result. Inspect answer request {request_id}"))?;
    Ok(ActionResult {
      request_id,
      status: saved.status,
    })
  }
}

fn verify_request_id(request_id: Uuid) -> Result<()> {
  ensure!(
    request_id.get_version_num() == 4,
    "Use a version 4 UUID for the response request ID"
  );
  Ok(())
}

fn local_access_error(error: anyhow::Error) -> anyhow::Error {
  if error.downcast_ref::<NotLocalRunner>().is_some() {
    NotLocalRunner.into()
  } else {
    anyhow!("Could not verify the worker's original local runner")
  }
}

async fn current_worker(binding: &ManagedRun) -> Option<(Managed, Receipt)> {
  let daemon = Managed::existing().await.ok().flatten()?;
  let receipt = dispatch::current_receipt(&daemon, binding).await.ok().flatten()?;
  if receipt.request_id != binding.daemon_request_id
    || binding
      .receipt
      .as_ref()
      .is_some_and(|saved| verify_receipt(saved, &receipt).is_err())
  {
    return None;
  }
  Some((daemon, receipt))
}

fn session_digest(receipt: &Receipt, fingerprint: AnswerFingerprint) -> Option<[u8; 32]> {
  let native = match fingerprint {
    AnswerFingerprint::Rpc(_) => Some(receipt.session_key.as_deref().filter(|key| !key.is_empty())?),
    // Pi may ask during creation before it has saved a history key. Its
    // native dialog response is fenced by the exact creation and dialog IDs.
    AnswerFingerprint::Pi(_) => None,
  };
  let scope = serde_json::to_vec(&(receipt.request_id, &receipt.project_id, &receipt.provider, native)).ok()?;
  Some(blake3::derive_key("tokn swarm worker answer session v1", &scope))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::managed::SessionStatus;
  use serde_json::json;

  fn answer(request_id: Uuid, interaction: &str, text: &str) -> Answer {
    serde_json::from_value(json!({
      "type": "rpc",
      "request_id": request_id,
      "runtime_id": "runtime",
      "instance_id": "instance",
      "interaction_id": interaction,
      "response": {"type": "answers", "answers": [{"question_id": "index-0", "answers": [], "custom": text}]}
    }))
    .unwrap()
  }

  #[test]
  fn persists_answer_intent_and_terminal_evidence_without_the_response() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let answers = WorkerAnswers::new(root.path(), &credential);
    let request_id = Uuid::new_v4();
    let fingerprint = answer(request_id, "question-one", "private written answer").fingerprint()?;
    let record = Record {
      version: VERSION,
      request_id,
      intent: Intent {
        job: Uuid::new_v4(),
        runner_id: Uuid::new_v4(),
        daemon_request_id: Uuid::new_v4(),
        session_digest: [1; 32],
        fingerprint,
      },
      status: ActionStatus::Unknown,
    };
    answers.reserve(&record)?;
    assert!(answers.reserve(&record).is_err());
    assert!(answers.read(request_id)?.unwrap().intent.fingerprint == fingerprint);
    assert!(fingerprint != answer(request_id, "question-two", "private written answer").fingerprint()?);
    assert!(fingerprint != answer(request_id, "question-one", "different answer").fingerprint()?);
    assert_eq!(
      answers.retain_evidence(&record, ActionStatus::Pending)?.status,
      ActionStatus::Pending
    );
    assert_eq!(answers.read(request_id)?.unwrap().status, ActionStatus::Unknown);
    assert_eq!(
      answers.retain_evidence(&record, ActionStatus::Accepted)?.status,
      ActionStatus::Accepted
    );
    assert_eq!(
      answers.retain_evidence(&record, ActionStatus::Unknown)?.status,
      ActionStatus::Accepted
    );
    let peer = Credential::generate(credential.project_id, Uuid::new_v4());
    assert!(WorkerAnswers::new(root.path(), &peer).read(request_id)?.is_none());
    let encoded = std::fs::read_to_string(answers.path(request_id))?;
    assert!(!encoded.contains("private written answer"));
    assert!(!encoded.contains("question-one"));
    Ok(())
  }

  #[test]
  fn only_pi_accepts_pending_dialogs_before_a_history_key_exists() {
    let mut receipt = Receipt {
      revision: 1,
      request_id: Uuid::new_v4(),
      project_id: "local-fixture".into(),
      provider: "pi".into(),
      status: SessionStatus::Running,
      session_id: None,
      session_key: None,
      creation_phase: None,
      creation_input_state: None,
      message: None,
      last_turn_error: None,
    };
    let pi = AnswerFingerprint::Pi([0; 32]);
    let rpc = AnswerFingerprint::Rpc([0; 32]);
    let pi_session = session_digest(&receipt, pi).unwrap();
    assert!(session_digest(&receipt, rpc).is_none());
    receipt.session_key = Some("verified history key".into());
    assert_eq!(session_digest(&receipt, pi), Some(pi_session));
    let rpc_session = session_digest(&receipt, rpc).unwrap();
    receipt.session_key = Some("different history key".into());
    assert_ne!(session_digest(&receipt, rpc), Some(rpc_session));
    receipt.request_id = Uuid::new_v4();
    assert_ne!(session_digest(&receipt, pi), Some(pi_session));
  }
}
