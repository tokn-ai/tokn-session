use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::{print_line, terminal_text};

use super::{
  AttemptFile, GitCommit, MergeOutcome, Outcome, Phase, Pull, ReviewAuth, ReviewJobs, SharedReviewLink, forge_link,
  merged_commit, reviewed_parent, validate_commit,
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

#[derive(Clone, Copy)]
struct PendingAttempt {
  request_id: Uuid,
  outcome: Outcome,
}

impl ReviewJobs<'_> {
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
    let (forge, admission) = observe_forge(&link, &reviewed_base, &reviewed_head, pending)
      .await
      .unwrap_or((Verification::Unavailable, pending.map(|_| Admission::Unavailable)));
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
  let status = match attempt.phase {
    Phase::Submitting => LocalAttempt::SubmissionUnconfirmed,
    Phase::Pending { request_id, outcome } => {
      ensure!(!request_id.is_nil(), "Invalid saved merge request");
      return Ok((LocalAttempt::Pending, Some(PendingAttempt { request_id, outcome })));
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
) -> Result<(Verification, Option<Admission>)> {
  let auth = ReviewAuth::connect().await?;
  let mut link = forge_link(shared);
  let repository = auth.repository(&link.repository.full_name).await?;
  ensure!(
    repository.id == link.repository.id,
    "The linked GitHub repository identity changed"
  );
  link.repository = repository;
  let pull = auth.pull(&link.repository, link.number).await?;
  link.verify(&pull)?;
  let read_admission = async {
    let attempt = pending?;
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
  Ok(tokio::join!(
    verify_pr(pull, base, head, async |sha| auth.commit(&link.repository, sha).await),
    read_admission,
  ))
}

async fn verify_pr(
  pull: Pull,
  base: &str,
  head: &str,
  load_commit: impl AsyncFn(&str) -> Result<GitCommit>,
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
    let commit = match load_commit(&merge_commit).await {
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
    file.save(Phase::Pending {
      request_id,
      outcome: Outcome::Squashed,
    })?;
    let before = std::fs::read(&file.path)?;
    let (local, pending) = local_status(&file)?;
    assert!(matches!(local, LocalAttempt::Pending));
    assert_eq!(pending.unwrap().request_id, request_id);
    let next_head = "c".repeat(40);
    let next = AttemptFile::new(&state_dir, &profile, &link, &base, &next_head)?;
    assert!(matches!(
      local_status(&next)?,
      (LocalAttempt::OtherRevision { base_sha, head_sha }, None) if base_sha == base && head_sha == head
    ));
    assert_eq!(std::fs::read(&file.path)?, before);
    assert!(!file.path.with_extension("operation.lock").exists());
    file.save(Phase::Queued)?;
    assert!(matches!(local_status(&file)?, (LocalAttempt::Queued, None)));
    let other = Credential::generate(profile.project_id, Uuid::new_v4());
    let other = AttemptFile::new(&state_dir, &other, &link, &base, &head)?;
    assert!(matches!(local_status(&other)?, (LocalAttempt::None, None)));
    assert!(!other.path.parent().unwrap().exists());
    Ok(())
  }

  #[tokio::test]
  async fn open_closed_and_changed_revisions_do_not_read_a_merge_commit() {
    let base = "a".repeat(40);
    let head = "b".repeat(40);
    let moved = "c".repeat(40);
    let load = async |_: &str| -> Result<GitCommit> { panic!("an unmerged PR has no merge commit to check") };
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
    let exact = verify_pr(merged(), &base, &head, async |sha| {
      assert_eq!(sha, merge);
      Ok(GitCommit {
        sha: sha.to_owned(),
        parents: vec![base.clone()],
      })
    })
    .await;
    assert_eq!(
      exact,
      Verification::Verified {
        merge_commit: merge.clone(),
        merge_parent: base.clone()
      }
    );
    let wrong = verify_pr(merged(), &base, &head, async |sha| {
      Ok(GitCommit {
        sha: sha.to_owned(),
        parents: vec![moved.clone(), base.clone()],
      })
    })
    .await;
    assert_eq!(
      wrong,
      Verification::WrongParent {
        merge_commit: merge.clone(),
        parents: vec![moved.clone(), base.clone()]
      }
    );
    let unavailable = verify_pr(merged(), &base, &head, async |_| {
      anyhow::bail!("fixture could not read parent")
    })
    .await;
    assert_eq!(
      unavailable,
      Verification::ParentUnavailable {
        merge_commit: merge.clone()
      }
    );
    let load = async |_: &str| -> Result<GitCommit> { panic!("a different head cannot verify the selected pair") };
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
