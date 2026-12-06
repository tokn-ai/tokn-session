use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::project::workspace::workspace_review_auth;
use crate::{print_line, terminal_text};

use super::{
  Attempt, AttemptFile, GitCommit, MergeOutcome, Outcome, Phase, Pull, ReviewActionSelection, ReviewAuth, ReviewJobs,
  ReviewReadError, SharedReviewLink, merged_commit, read_review_pull, resolve_review_link, reviewed_parent,
  validate_commit,
};

#[derive(Serialize)]
pub(in crate::project) struct Status {
  job: Uuid,
  link: SharedReviewLink,
  reviewed_base: String,
  reviewed_head: String,
  local_attempt: LocalAttempt,
  #[serde(skip_serializing_if = "Option::is_none")]
  admission: Option<Admission>,
  forge: Verification,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum LocalAttempt {
  None,
  Unavailable,
  OtherRevision { base_sha: String, head_sha: String },
  SubmissionUnconfirmed,
  Pending,
  Queued,
  ReportedMerged { merge_commit: String },
  Rejected,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Admission {
  Pending,
  Queued,
  ReportedMerged { merge_commit: String },
  Failed,
  OriginalAccountRequired,
  OriginalAccountUnknown,
  Unavailable,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Verification {
  Open {
    base_sha: String,
    head_sha: String,
    draft: bool,
  },
  Closed {
    base_sha: String,
    head_sha: String,
  },
  RevisionChanged {
    base_sha: String,
    head_sha: String,
    merged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_commit: Option<String>,
  },
  Verified {
    merge_commit: String,
    merge_parent: String,
  },
  WrongParent {
    merge_commit: String,
    parents: Vec<String>,
  },
  ParentUnavailable {
    merge_commit: String,
  },
  Unavailable,
}

pub(in crate::project) enum WorkspaceMergeResult {
  Unknown,
  NotSent,
  Pending,
  Queued,
  Merged { commit: String, parent: String },
  WrongParent { commit: String, parent: Option<String> },
}

#[derive(Clone, Copy)]
struct PendingAttempt {
  author: Option<u64>,
  request_id: Uuid,
  outcome: Outcome,
}

impl PendingAttempt {
  fn for_account(self, active_author: Option<u64>) -> std::result::Result<Self, Admission> {
    match (self.author, active_author) {
      (None, _) => Err(Admission::OriginalAccountUnknown),
      (Some(original), Some(active)) if original == active => Ok(self),
      (Some(_), Some(_)) => Err(Admission::OriginalAccountRequired),
      (Some(_), None) => Err(Admission::Unavailable),
    }
  }
}

impl ReviewJobs<'_> {
  pub(in crate::project) async fn pinned_merge_status(
    &self,
    state_dir: &Path,
    selection: ReviewActionSelection<'_>,
    request: Option<Uuid>,
  ) -> Result<Option<(Uuid, WorkspaceMergeResult)>> {
    let file = AttemptFile::new(
      state_dir,
      self.credential,
      selection.link,
      selection.base,
      selection.head,
    )?;
    let Some(attempt) = file.load()?.filter(|attempt| file.same_review(attempt)) else {
      return Ok(None);
    };
    let Some(intent) = attempt.workspace.filter(|intent| {
      intent.job == selection.job
        && intent.epoch == selection.epoch
        && intent.profile_scope == selection.profile_scope
        && request.is_none_or(|id| id == intent.id)
    }) else {
      return Ok(None);
    };
    let auth = workspace_review_auth()
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    if attempt.author != Some(auth.author_id()) {
      if request.is_some() {
        return Err(super::super::ReviewActionAccountChanged.into());
      }
      return Ok(None);
    }
    let (local, pending) = local_attempt_status(attempt)?;
    let (forge, admission) =
      observe_forge_using(selection.link, selection.base, selection.head, pending, Some(&auth)).await;
    let status = match (forge, admission, local) {
      (
        Verification::Verified {
          merge_commit,
          merge_parent,
        },
        _,
        _,
      ) => WorkspaceMergeResult::Merged {
        commit: merge_commit,
        parent: merge_parent,
      },
      (
        Verification::WrongParent {
          merge_commit,
          mut parents,
        },
        _,
        _,
      ) => WorkspaceMergeResult::WrongParent {
        commit: merge_commit,
        parent: if parents.len() == 1 { parents.pop() } else { None },
      },
      (_, Some(Admission::Failed), _) | (_, _, LocalAttempt::Rejected) => WorkspaceMergeResult::NotSent,
      (_, Some(Admission::Queued), _) | (_, _, LocalAttempt::Queued) => WorkspaceMergeResult::Queued,
      (_, _, LocalAttempt::Pending) => WorkspaceMergeResult::Pending,
      _ => WorkspaceMergeResult::Unknown,
    };
    Ok(Some((intent.id, status)))
  }

  pub(in crate::project) async fn merge_status(
    &self,
    state_dir: &Path,
    job: Uuid,
    expected_base: &str,
    expected_head: &str,
  ) -> Result<Status> {
    validate_commit(expected_base).context("Use the full base SHA from the selected PR review")?;
    validate_commit(expected_head).context("Use the full head SHA from the selected PR review")?;
    let reviewed_base = expected_base.to_ascii_lowercase();
    let reviewed_head = expected_head.to_ascii_lowercase();
    let link = self.current(job).await?.link;
    let (local_attempt, pending) = AttemptFile::new(state_dir, self.credential, &link, &reviewed_base, &reviewed_head)
      .and_then(|file| local_status(&file))
      .unwrap_or((LocalAttempt::Unavailable, None));
    let (forge, admission) = observe_forge(&link, &reviewed_base, &reviewed_head, pending).await;
    ensure!(
      self.current(job).await?.link == link,
      "The linked PR changed while checking merge status"
    );
    Ok(Status {
      job,
      link,
      reviewed_base,
      reviewed_head,
      local_attempt,
      admission,
      forge,
    })
  }
}

fn local_status(file: &AttemptFile<'_>) -> Result<(LocalAttempt, Option<PendingAttempt>)> {
  let Some(attempt) = file.load()? else {
    return Ok((LocalAttempt::None, None));
  };
  validate_commit(&attempt.base)?;
  validate_commit(&attempt.head)?;
  if !file.same_review(&attempt) {
    return Ok((
      LocalAttempt::OtherRevision {
        base_sha: attempt.base,
        head_sha: attempt.head,
      },
      None,
    ));
  }
  local_attempt_status(attempt)
}

fn local_attempt_status(attempt: Attempt) -> Result<(LocalAttempt, Option<PendingAttempt>)> {
  let status = match attempt.phase {
    Phase::Submitting => LocalAttempt::SubmissionUnconfirmed,
    Phase::Pending { request_id, outcome } => {
      ensure!(!request_id.is_nil(), "Invalid saved merge request");
      return Ok((
        LocalAttempt::Pending,
        Some(PendingAttempt {
          author: attempt.author,
          request_id,
          outcome,
        }),
      ));
    }
    Phase::Queued => LocalAttempt::Queued,
    Phase::Merged { commit, .. } => {
      validate_commit(&commit)?;
      LocalAttempt::ReportedMerged { merge_commit: commit }
    }
    Phase::Rejected => LocalAttempt::Rejected,
  };
  Ok((status, None))
}

async fn observe_forge(
  shared: &SharedReviewLink,
  base: &str,
  head: &str,
  pending: Option<PendingAttempt>,
) -> (Verification, Option<Admission>) {
  let auth = ReviewAuth::connect().await.ok();
  observe_forge_using(shared, base, head, pending, auth.as_ref()).await
}

async fn observe_forge_using(
  shared: &SharedReviewLink,
  base: &str,
  head: &str,
  pending: Option<PendingAttempt>,
  auth: Option<&ReviewAuth>,
) -> (Verification, Option<Admission>) {
  let admission_access = pending.map(|attempt| attempt.for_account(auth.map(ReviewAuth::author_id)));
  let checked = async {
    let auth = auth?;
    let link = resolve_review_link(auth, shared).await.ok()?;
    let pull = read_review_pull(auth, &link).await.ok()?;
    Some((auth, link, pull))
  }
  .await;
  let Some((auth, link, pull)) = checked else {
    return (
      Verification::Unavailable,
      admission_access.map(|access| access.err().unwrap_or(Admission::Unavailable)),
    );
  };
  let read_admission = async {
    let attempt = match admission_access? {
      Ok(attempt) => attempt,
      Err(blocked) => return Some(blocked),
    };
    let observed = auth
      .merge_status(
        &link.repository,
        link.number,
        attempt.outcome.expected_head(head),
        attempt.request_id,
      )
      .await;
    Some(match observed {
      Ok(None) => Admission::Pending,
      Ok(Some(MergeOutcome::Merged(merge_commit))) => Admission::ReportedMerged { merge_commit },
      Ok(Some(MergeOutcome::Failed)) => Admission::Failed,
      Ok(Some(MergeOutcome::Enqueued)) => Admission::Queued,
      Err(_) => Admission::Unavailable,
    })
  };
  let repository = &link.repository;
  tokio::join!(
    verify_pr(
      pull,
      base,
      head,
      |sha| async move { auth.commit(repository, &sha).await }
    ),
    read_admission,
  )
}

async fn verify_pr<F: Future<Output = Result<GitCommit>> + Send>(
  pull: Pull,
  base: &str,
  head: &str,
  load_commit: impl FnOnce(String) -> F + Send,
) -> Verification {
  if !matches!(pull.state.as_str(), "open" | "closed")
    || validate_commit(&pull.base.sha).is_err()
    || validate_commit(&pull.head.sha).is_err()
  {
    return Verification::Unavailable;
  }
  let base_sha = pull.base.sha.to_ascii_lowercase();
  let head_sha = pull.head.sha.to_ascii_lowercase();
  let merge_commit = if pull.merged {
    match merged_commit(&pull, &pull.head.sha) {
      Ok(sha) => Some(sha),
      Err(_) => return Verification::Unavailable,
    }
  } else {
    None
  };
  if head_sha != head || (merge_commit.is_none() && base_sha != base) {
    return Verification::RevisionChanged {
      base_sha,
      head_sha,
      merged: pull.merged,
      merge_commit,
    };
  }
  if let Some(merge_commit) = merge_commit {
    let commit = match load_commit(merge_commit.clone()).await {
      Ok(commit) if commit.sha == merge_commit => commit,
      _ => return Verification::ParentUnavailable { merge_commit },
    };
    return match reviewed_parent(&commit, base) {
      Ok(merge_parent) => Verification::Verified {
        merge_commit,
        merge_parent,
      },
      Err(_) => Verification::WrongParent {
        merge_commit,
        parents: commit.parents,
      },
    };
  }
  if pull.state == "closed" {
    Verification::Closed { base_sha, head_sha }
  } else {
    Verification::Open {
      base_sha,
      head_sha,
      draft: pull.draft,
    }
  }
}

impl Status {
  pub(in crate::project) fn display(&self) -> Result<()> {
    print_line(format_args!(
      "{} #{}  job {}",
      terminal_text(&self.link.repository),
      self.link.number,
      self.job
    ))?;
    print_line(format_args!("Selected base {}", self.reviewed_base))?;
    print_line(format_args!("Selected head {}", self.reviewed_head))?;
    match &self.local_attempt {
      LocalAttempt::None => print_line(format_args!("Saved attempt  None on this client")),
      LocalAttempt::Unavailable => print_line(format_args!("Saved attempt  Unavailable")),
      LocalAttempt::OtherRevision { base_sha, head_sha } => print_line(format_args!(
        "Saved attempt  Different revision  base {base_sha}  head {head_sha}"
      )),
      LocalAttempt::SubmissionUnconfirmed => print_line(format_args!("Saved attempt  Submission unconfirmed")),
      LocalAttempt::Pending => print_line(format_args!("Saved attempt  Pending")),
      LocalAttempt::Queued => print_line(format_args!("Saved attempt  Queued")),
      LocalAttempt::ReportedMerged { merge_commit } => {
        print_line(format_args!("Saved attempt  Reported merge {merge_commit}"))
      }
      LocalAttempt::Rejected => print_line(format_args!("Saved attempt  Rejected")),
    }?;
    if let Some(admission) = &self.admission {
      match admission {
        Admission::Pending => print_line(format_args!("GitHub request  Pending")),
        Admission::Queued => print_line(format_args!("GitHub request  Queued")),
        Admission::ReportedMerged { merge_commit } => {
          print_line(format_args!("GitHub request  Reported merge {merge_commit}"))
        }
        Admission::Failed => print_line(format_args!("GitHub request  Failed")),
        Admission::OriginalAccountRequired => print_line(format_args!(
          "GitHub request  Switch to the original GitHub account to check this request"
        )),
        Admission::OriginalAccountUnknown => print_line(format_args!(
          "GitHub request  Original GitHub account unknown for this saved request"
        )),
        Admission::Unavailable => print_line(format_args!("GitHub request  Unavailable")),
      }?;
    }
    match &self.forge {
      Verification::Open { draft, .. } => print_line(format_args!(
        "GitHub PR  {}",
        if *draft { "Open draft" } else { "Open" }
      )),
      Verification::Closed { .. } => print_line(format_args!("GitHub PR  Closed without merge")),
      Verification::RevisionChanged {
        base_sha,
        head_sha,
        merge_commit,
        ..
      } => {
        print_line(format_args!(
          "GitHub PR  Different revision  base {base_sha}  head {head_sha}"
        ))?;
        if let Some(commit) = merge_commit {
          print_line(format_args!("GitHub PR  Reported merge {commit}"))?;
        }
        Ok(())
      }
      Verification::Verified {
        merge_commit,
        merge_parent,
      } => print_line(format_args!(
        "GitHub PR  Verified merge {merge_commit}  parent {merge_parent}"
      )),
      Verification::WrongParent { merge_commit, parents } => {
        print_line(format_args!("GitHub PR  Merge {merge_commit} has different ancestry"))?;
        for parent in parents {
          print_line(format_args!("  Parent {parent}"))?;
        }
        Ok(())
      }
      Verification::ParentUnavailable { merge_commit } => print_line(format_args!(
        "GitHub PR  Reported merge {merge_commit}  Parent unavailable"
      )),
      Verification::Unavailable => print_line(format_args!("GitHub PR  Unavailable")),
    }
  }
}

#[cfg(test)]
mod tests {
  use crate::forge::PullRef;
  use crate::project::Credential;

  use super::*;

  fn link() -> SharedReviewLink {
    SharedReviewLink {
      repository_id: 42,
      repository: "fixture/review".into(),
      number: 7,
      base_branch: "dev".into(),
      head_branch: "worker".into(),
    }
  }

  fn pull(base: &str, head: &str) -> Pull {
    Pull {
      number: 7,
      title: "Fixture".into(),
      html_url: "https://github.com/fixture/review/pull/7".into(),
      state: "open".into(),
      draft: false,
      merged: false,
      merge_commit_sha: None,
      base: PullRef {
        reference: "dev".into(),
        sha: base.into(),
        repo: None,
      },
      head: PullRef {
        reference: "worker".into(),
        sha: head.into(),
        repo: None,
      },
    }
  }

  #[test]
  fn local_status_is_passive_and_never_polls_a_different_revision() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let state_dir = temp.path().join("not-created");
    let profile = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let link = link();
    let base = "a".repeat(40);
    let head = "b".repeat(40);
    let file = AttemptFile::new(&state_dir, &profile, &link, &base, &head)?;
    assert!(matches!(local_status(&file)?, (LocalAttempt::None, None)));
    assert!(!state_dir.exists());

    let request_id = Uuid::new_v4();
    file.save(
      71,
      Phase::Pending {
        request_id,
        outcome: Outcome::Squashed,
      },
    )?;
    let before = std::fs::read(&file.path)?;
    let (local, pending) = local_status(&file)?;
    assert!(matches!(local, LocalAttempt::Pending));
    assert!(matches!(pending, Some(attempt) if attempt.request_id == request_id && attempt.author == Some(71)));
    let next_head = "c".repeat(40);
    let next = AttemptFile::new(&state_dir, &profile, &link, &base, &next_head)?;
    assert!(matches!(
      local_status(&next)?,
      (LocalAttempt::OtherRevision { base_sha, head_sha }, None) if base_sha == base && head_sha == head
    ));
    assert_eq!(std::fs::read(&file.path)?, before);
    assert!(!file.path.with_extension("operation.lock").exists());
    file.save(71, Phase::Queued)?;
    assert!(matches!(local_status(&file)?, (LocalAttempt::Queued, None)));
    let other = Credential::generate(profile.project_id, Uuid::new_v4());
    let other = AttemptFile::new(&state_dir, &other, &link, &base, &head)?;
    assert!(matches!(local_status(&other)?, (LocalAttempt::None, None)));
    assert!(!other.path.parent().unwrap().exists());
    Ok(())
  }

  #[test]
  fn pending_admission_requires_its_saved_github_account() -> Result<()> {
    let request_id = Uuid::new_v4();
    let pending = PendingAttempt {
      author: Some(71),
      request_id,
      outcome: Outcome::Squashed,
    };
    assert!(matches!(pending.for_account(Some(71)), Ok(attempt) if attempt.request_id == request_id));
    assert!(matches!(pending.for_account(None), Err(Admission::Unavailable)));
    let blocked = pending
      .for_account(Some(72))
      .err()
      .expect("another account must be blocked");
    let legacy = PendingAttempt {
      author: None,
      ..pending
    }
    .for_account(Some(71))
    .err()
    .expect("an attempt without a recorded account must be blocked");
    assert_eq!(
      serde_json::to_value(blocked)?,
      serde_json::json!({"state": "original_account_required"})
    );
    assert_eq!(
      serde_json::to_value(legacy)?,
      serde_json::json!({"state": "original_account_unknown"})
    );
    Ok(())
  }

  #[tokio::test]
  async fn open_closed_and_changed_revisions_do_not_read_a_merge_commit() {
    let base = "a".repeat(40);
    let head = "b".repeat(40);
    let moved = "c".repeat(40);
    async fn load(_: String) -> Result<GitCommit> {
      panic!("an unmerged PR has no merge commit to check")
    }
    let current = pull(&base, &head);
    assert!(matches!(
      verify_pr(current, &base, &head, load).await,
      Verification::Open { draft: false, .. }
    ));
    let mut closed = pull(&base, &head);
    closed.state = "closed".into();
    assert!(matches!(
      verify_pr(closed, &base, &head, load).await,
      Verification::Closed { .. }
    ));
    assert_eq!(
      verify_pr(pull(&base, &moved), &base, &head, load).await,
      Verification::RevisionChanged {
        base_sha: base,
        head_sha: moved,
        merged: false,
        merge_commit: None
      }
    );
  }

  #[tokio::test]
  async fn checks_the_immutable_merge_parent_even_after_the_base_tip_advances() {
    let base = "a".repeat(40);
    let head = "b".repeat(40);
    let merge = "c".repeat(40);
    let moved = "d".repeat(40);
    let merged = || {
      let mut pull = pull(&moved, &head);
      pull.state = "closed".into();
      pull.merged = true;
      pull.merge_commit_sha = Some(merge.clone());
      pull
    };
    let exact = verify_pr(merged(), &base, &head, |sha| {
      assert_eq!(sha, merge);
      std::future::ready(Ok(GitCommit {
        sha,
        parents: vec![base.clone()],
      }))
    })
    .await;
    assert_eq!(
      exact,
      Verification::Verified {
        merge_commit: merge.clone(),
        merge_parent: base.clone()
      }
    );
    let wrong = verify_pr(merged(), &base, &head, |sha| {
      std::future::ready(Ok(GitCommit {
        sha,
        parents: vec![moved.clone(), base.clone()],
      }))
    })
    .await;
    assert_eq!(
      wrong,
      Verification::WrongParent {
        merge_commit: merge.clone(),
        parents: vec![moved.clone(), base.clone()]
      }
    );
    let unavailable = verify_pr(merged(), &base, &head, |_| async {
      anyhow::bail!("fixture could not read parent")
    })
    .await;
    assert_eq!(
      unavailable,
      Verification::ParentUnavailable {
        merge_commit: merge.clone()
      }
    );
    async fn load(_: String) -> Result<GitCommit> {
      panic!("a different head cannot verify the selected pair")
    }
    assert_eq!(
      verify_pr(merged(), &base, &moved, load).await,
      Verification::RevisionChanged {
        base_sha: moved,
        head_sha: head,
        merged: true,
        merge_commit: Some(merge)
      }
    );
  }
}
