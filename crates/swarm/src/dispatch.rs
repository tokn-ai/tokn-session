use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::managed::{Attention, Live, Managed, Receipt};
use crate::runs::{ManagedRun, Outcome, Run, TaskRuns};
use crate::worktree::{self, WorktreeTarget};

#[derive(Clone)]
pub(crate) struct Submission<'a> {
  pub(crate) task: &'a str,
  pub(crate) request_id: Uuid,
  pub(crate) provider: &'a str,
  pub(crate) target: WorktreeTarget,
  pub(crate) prompt: &'a str,
}

pub(crate) async fn submit(executable: &Path, history: &TaskRuns, submission: Submission<'_>) -> Result<Run> {
  submit_checked(executable, history, submission, |_| Ok(())).await
}

pub(crate) async fn submit_checked(
  executable: &Path,
  history: &TaskRuns,
  submission: Submission<'_>,
  check: impl FnOnce(&WorktreeTarget) -> Result<()>,
) -> Result<Run> {
  let mut record = prepare(history, &submission)?;
  let binding = record
    .managed
    .as_mut()
    .context("dispatch record has no managed session binding")?;
  if binding.receipt.is_some() {
    return Ok(record);
  }

  let result = async {
    let daemon = Managed::connect(executable).await?;
    daemon
      .dispatch(
        binding.daemon_request_id,
        &binding.provider,
        &binding.target,
        submission.prompt,
        check,
      )
      .await
  }
  .await;
  match result {
    Ok(receipt) => {
      record.session_id.clone_from(&receipt.session_id);
      record.outcome = Outcome::Managed;
      record.error = None;
      binding.receipt = Some(receipt);
    }
    Err(error) => {
      record.error = Some(format!("{error:#}"));
      history.save(&record)?;
      return Err(error).context("dispatch receipt unavailable; inspect this request before retrying");
    }
  }
  history.save(&record)?;
  Ok(record)
}

pub(crate) fn prepare(history: &TaskRuns, submission: &Submission<'_>) -> Result<Run> {
  let prompt_digest = blake3::hash(submission.prompt.as_bytes()).to_hex().to_string();
  if let Some(existing) = history.managed(Some(submission.request_id))? {
    let binding = existing
      .managed
      .as_ref()
      .context("dispatch record has no managed session binding")?;
    ensure!(
      binding.provider == submission.provider
        && binding.target.same_anchors(&submission.target)
        && binding.prompt_digest == prompt_digest,
      "this request already belongs to a different target or prompt; use job to inspect the original request"
    );
    return Ok(existing);
  }

  let previous = history.latest()?;
  history.begin_managed(
    submission.task,
    previous.as_ref(),
    ManagedRun {
      request_id: submission.request_id,
      // The caller's key belongs to this task. The daemon key has its own namespace.
      daemon_request_id: Uuid::new_v4(),
      provider: submission.provider.to_owned(),
      target: submission.target.clone(),
      prompt_digest,
      receipt: None,
      review: None,
    },
  )
}

#[derive(Serialize)]
pub(crate) struct Observation {
  pub(crate) run: Run,
  pub(crate) receipt: Option<Receipt>,
  pub(crate) daemon_error: Option<String>,
  pub(crate) live: Option<Live>,
  pub(crate) live_error: Option<String>,
  pub(crate) attention: Option<Attention>,
  pub(crate) attention_error: Option<String>,
  pub(crate) worktree: Option<WorktreeTarget>,
  pub(crate) worktree_error: Option<String>,
}

pub(crate) async fn current_receipt(daemon: &Managed, binding: &ManagedRun) -> Result<Option<Receipt>> {
  let receipt = daemon.status(binding.daemon_request_id).await?;
  if let Some(receipt) = &receipt {
    ensure!(
      receipt.request_id == binding.daemon_request_id
        && receipt.provider == binding.provider
        && binding
          .receipt
          .as_ref()
          .is_none_or(|saved| saved.project_id == receipt.project_id),
      "daemon reported a different job"
    );
  }
  Ok(receipt)
}

pub(crate) async fn observe(executable: &Path, record: Run) -> Result<Observation> {
  observe_with(record, Managed::connect(executable)).await
}

pub(crate) async fn observe_existing(record: Run) -> Result<Observation> {
  observe_with(record, async {
    Managed::existing()
      .await?
      .context("The local Tokn daemon is unavailable")
  })
  .await
}

async fn observe_with(record: Run, daemon: impl Future<Output = Result<Managed>>) -> Result<Observation> {
  let binding = record
    .managed
    .as_ref()
    .context("job requires a managed dispatch record")?;
  let remote = async {
    let daemon = daemon.await?;
    let receipt = current_receipt(&daemon, binding).await?;
    let (live, attention) = if let Some(receipt) = &receipt {
      tokio::join!(daemon.live(receipt), async {
        daemon.attention(receipt).await.map(Some)
      })
    } else {
      (Ok(None), Ok(None))
    };
    Ok::<_, anyhow::Error>((receipt, live, attention))
  }
  .await;
  let (receipt, daemon_error, live, attention) = match remote {
    Ok((receipt, live, attention)) => (receipt, None, live, attention),
    Err(error) => (None, Some(format!("{error:#}")), Ok(None), Ok(None)),
  };
  let (live, live_error) = observed(live);
  let (attention, attention_error) = observed(attention);
  let (worktree, worktree_error) = match worktree::inspect(&binding.target.worktree, &binding.target.base_ref) {
    Ok(current)
      if current.worktree == binding.target.worktree && current.git_common_dir == binding.target.git_common_dir =>
    {
      (Some(current), None)
    }
    Ok(_) => (
      None,
      Some("the saved worktree path now resolves to a different checkout".into()),
    ),
    Err(error) => (None, Some(format!("{error:#}"))),
  };
  Ok(Observation {
    run: record,
    receipt,
    daemon_error,
    live,
    live_error,
    attention,
    attention_error,
    worktree,
    worktree_error,
  })
}

fn observed<T>(result: Result<Option<T>>) -> (Option<T>, Option<String>) {
  match result {
    Ok(value) => (value, None),
    Err(error) => (None, Some(format!("{error:#}"))),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::runs::Runs;

  #[test]
  fn retry_reuses_the_daemon_request_only_for_the_same_task_and_input() -> Result<()> {
    let root = tempfile::tempdir()?;
    let worktree = root.path().canonicalize()?;
    let project = Uuid::new_v4();
    let state = worktree.join("private");
    let board = worktree.join("board");
    let runs = Runs::open(&state, project, &board, "alex")?;
    let task = "review";
    let history = runs.lock(task)?;
    let request_id = Uuid::new_v4();
    let target = WorktreeTarget {
      git_common_dir: worktree.join(".git"),
      worktree,
      branch: Some("work".into()),
      head: "1".repeat(40),
      base_ref: "refs/heads/dev".into(),
      base_head: "2".repeat(40),
      dirty: false,
    };
    let submission = Submission {
      task,
      request_id,
      provider: "pi",
      target,
      prompt: "Check the example.",
    };
    let first = prepare(&history, &submission)?;
    drop(history);

    assert_eq!(runs.list()?[0].outcome, Outcome::Dispatching);
    let reopened = Runs::open(&state, project, &board, "alex")?;
    let history = reopened.lock(task)?;
    let repeated = prepare(&history, &submission)?;
    let daemon_id = first.managed.context("expected a managed request")?.daemon_request_id;
    assert_eq!(
      repeated
        .managed
        .context("expected the repeated request")?
        .daemon_request_id,
      daemon_id
    );
    assert_eq!(first.attempt, repeated.attempt);

    let moved = WorktreeTarget {
      worktree: submission.target.worktree.join("moved"),
      ..submission.target.clone()
    };
    assert!(
      prepare(
        &history,
        &Submission {
          target: moved,
          ..submission.clone()
        }
      )
      .is_err()
    );
    assert!(
      prepare(
        &history,
        &Submission {
          prompt: "Change the task.",
          ..submission.clone()
        }
      )
      .is_err()
    );
    let other_history = reopened.lock("other-task")?;
    let other = prepare(
      &other_history,
      &Submission {
        task: "other-task",
        ..submission
      },
    )?;
    assert_ne!(
      other
        .managed
        .context("expected a separate daemon request")?
        .daemon_request_id,
      daemon_id
    );
    Ok(())
  }
}
