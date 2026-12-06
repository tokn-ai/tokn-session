use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::Serialize;
use uuid::Uuid;

use crate::forge::{CiAttempt, CiAttemptDetail, CiAttemptKind, CiAttempts, Pull, ReviewAuth, validate_commit};
use crate::{print_json, print_line, terminal_text};

use super::Credential;
use super::review_history::{ReviewHistoryJobs, ReviewReadError, confirm_repository_name, verify_repository};
use super::review_job::forge_link;
use super::reviews::{ReviewHistory, SharedReviewLink};
use super::transport::Client;

#[derive(Args)]
pub(super) struct InspectArgs {
  /// Job with a linked pull request.
  job: Uuid,
  /// Retained review epoch from project attention or review-history.
  #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
  epoch: u64,
  /// Full base SHA from the selected review epoch.
  #[arg(long, value_parser = parse_full_sha)]
  expect_base: String,
  /// Full head SHA from the selected review epoch.
  #[arg(long, value_parser = parse_full_sha)]
  expect_head: String,
  /// Open a check run by its exact ID from an inspection list.
  #[arg(long, conflicts_with = "status_id", value_parser = clap::value_parser!(u64).range(1..))]
  check_run: Option<u64>,
  /// Open a commit status by its exact ID from an inspection list.
  #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
  status_id: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Position {
  Current,
  Historical,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum InspectionResult {
  List(CiAttempts),
  Detail(CiAttemptDetail),
}

#[derive(Serialize)]
struct Inspection {
  job: Uuid,
  link: SharedReviewLink,
  epoch: u64,
  base_sha: String,
  head_sha: String,
  position: Position,
  result: InspectionResult,
}

impl InspectArgs {
  pub(super) async fn run(self, client: &Client, credential: &Credential, json: bool) -> Result<()> {
    let jobs = ReviewHistoryJobs::new(client, credential);
    let history = jobs.list(self.job).await?;
    self.verify_revision(&history)?;

    let auth = ReviewAuth::connect().await.context(ReviewReadError::ForgeUnavailable)?;
    let mut forge = forge_link(&history.link);
    let repository = auth
      .repository(&history.link.repository)
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    forge.repository = verify_repository(&history.link, repository).context(ReviewReadError::Changed)?;
    let before = auth
      .pull(&forge.repository, forge.number)
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    forge.verify(&before).context(ReviewReadError::Changed)?;

    let selector = self
      .check_run
      .map(|id| (CiAttemptKind::CheckRun, id))
      .or_else(|| self.status_id.map(|id| (CiAttemptKind::CommitStatus, id)));
    let result = match selector {
      Some((kind, id)) => {
        InspectionResult::Detail(auth.ci_attempt(&forge.repository, &self.expect_head, kind, id).await?)
      }
      None => InspectionResult::List(auth.ci_attempts(&forge.repository, &self.expect_head).await?),
    };

    // The attempt was read from an immutable head. An advancing PR may
    // change the position, but only continued retention permits disclosure.
    let after = auth
      .pull(&forge.repository, forge.number)
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    forge.verify(&after).context(ReviewReadError::Changed)?;
    let repository = auth
      .repository(&history.link.repository)
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    let repository = verify_repository(&history.link, repository).context(ReviewReadError::Changed)?;
    confirm_repository_name(&forge.repository, &repository).context(ReviewReadError::Changed)?;

    // Let the host recheck project membership immediately before output.
    let latest = jobs.list(self.job).await?;
    ensure!(latest.link == history.link, ReviewReadError::Changed);
    self.verify_revision(&latest)?;
    let position = self.position(&latest, &after);
    let inspection = Inspection {
      job: self.job,
      link: history.link,
      epoch: self.epoch,
      base_sha: self.expect_base,
      head_sha: self.expect_head,
      position,
      result,
    };
    if json {
      print_json(&inspection)
    } else {
      inspection.display()
    }
  }

  fn verify_revision(&self, history: &ReviewHistory) -> Result<()> {
    ensure!(
      history.revisions.iter().any(|revision| revision.epoch == self.epoch
        && revision.evidence.base_sha == self.expect_base
        && revision.evidence.head_sha == self.expect_head),
      ReviewReadError::Changed
    );
    Ok(())
  }

  fn position(&self, history: &ReviewHistory, pull: &Pull) -> Position {
    if history.current_epoch == self.epoch
      && pull.base.sha.eq_ignore_ascii_case(&self.expect_base)
      && pull.head.sha.eq_ignore_ascii_case(&self.expect_head)
    {
      Position::Current
    } else {
      Position::Historical
    }
  }
}

fn parse_full_sha(value: &str) -> Result<String, String> {
  validate_commit(value).map_err(|error| error.to_string())?;
  Ok(value.to_ascii_lowercase())
}

impl Inspection {
  fn display(&self) -> Result<()> {
    let position = match self.position {
      Position::Current => "current",
      Position::Historical => "historical",
    };
    print_line(format_args!(
      "CI for {} #{}  review epoch {} ({position})\nBase  {}\nHEAD  {}",
      terminal_text(&self.link.repository),
      self.link.number,
      self.epoch,
      self.base_sha,
      self.head_sha
    ))?;
    match &self.result {
      InspectionResult::List(list) => {
        if list.attempts.is_empty() {
          return print_line(format_args!("No check attempts for this commit"));
        }
        for attempt in &list.attempts {
          display_attempt(attempt)?;
        }
        print_line(format_args!(
          "Repeat with --check-run ID or --status-id ID to open an attempt."
        ))
      }
      InspectionResult::Detail(detail) => {
        display_attempt(&detail.attempt)?;
        for (label, value) in [
          ("Title", &detail.title),
          ("Summary", &detail.summary),
          ("Details", &detail.text),
          ("Description", &detail.description),
        ] {
          if let Some(value) = value {
            print_line(format_args!("{label}"))?;
            for line in terminal_text(value).lines() {
              print_line(format_args!("  {line}"))?;
            }
          }
        }
        if let Some(url) = &detail.url {
          print_line(format_args!("Provider URL  {}", inline_text(url)))?;
        }
        if detail.truncated {
          print_line(format_args!("Long fields were shortened."))?;
        }
        Ok(())
      }
    }
  }
}

fn display_attempt(attempt: &CiAttempt) -> Result<()> {
  let selector = match attempt.kind {
    CiAttemptKind::CheckRun => "--check-run",
    CiAttemptKind::CommitStatus => "--status-id",
  };
  let conclusion = attempt.conclusion.as_deref().map(inline_text);
  let time = attempt
    .completed_at
    .as_deref()
    .or(attempt.started_at.as_deref())
    .or(attempt.created_at.as_deref())
    .map(inline_text);
  let mut line = format!(
    "{selector} {}  {}  {}",
    attempt.id,
    inline_text(&attempt.name),
    inline_text(&attempt.status)
  );
  if let Some(conclusion) = conclusion {
    line.push_str("  ");
    line.push_str(&conclusion);
  }
  if let Some(time) = time {
    line.push_str("  ");
    line.push_str(&time);
  }
  print_line(format_args!("{line}"))
}

fn inline_text(value: &str) -> String {
  terminal_text(value).split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
  use clap::Parser;
  use serde_json::json;

  use super::*;
  use crate::project::reviews::{CiState, ReviewEvidence, ReviewRevision};

  const JOB: &str = "079e605f-c3b2-4271-b1e1-011dd5915bdf";
  const BASE: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
  const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

  #[derive(Parser)]
  struct FixtureCli {
    #[command(flatten)]
    inspect: InspectArgs,
  }

  fn cli(args: &[&str]) -> std::result::Result<InspectArgs, clap::Error> {
    FixtureCli::try_parse_from(["inspect", JOB].into_iter().chain(args.iter().copied())).map(|cli| cli.inspect)
  }

  #[test]
  fn inspection_requires_exact_revision_and_one_optional_positive_attempt_id() {
    let pin = ["--epoch", "2", "--expect-base", BASE, "--expect-head", HEAD];
    let listing = cli(&pin).unwrap();
    assert_eq!(listing.expect_base, BASE.to_ascii_lowercase());
    assert!(listing.check_run.is_none() && listing.status_id.is_none());
    assert!(cli(&pin[..4]).is_err());
    assert!(cli(&["--epoch", "0", "--expect-base", BASE, "--expect-head", HEAD]).is_err());
    assert!(cli(&["--epoch", "2", "--expect-base", "aaaa", "--expect-head", HEAD]).is_err());
    for flag in ["--check-run", "--status-id"] {
      assert!(cli(&[pin.as_slice(), &[flag, "42"]].concat()).is_ok());
      assert!(cli(&[pin.as_slice(), &[flag, "0"]].concat()).is_err());
    }
    assert!(cli(&[pin.as_slice(), &["--check-run", "42", "--status-id", "42"]].concat()).is_err());
  }

  #[test]
  fn immutable_selection_must_remain_retained_and_live_position_checks_both_commits() -> Result<()> {
    let args = cli(&["--epoch", "2", "--expect-base", BASE, "--expect-head", HEAD])?;
    let mut history = ReviewHistory {
      link: SharedReviewLink {
        repository_id: 1,
        repository: "example/repo".into(),
        number: 7,
        base_branch: "dev".into(),
        head_branch: "work".into(),
      },
      current_epoch: 2,
      revisions: vec![ReviewRevision {
        epoch: 2,
        evidence: ReviewEvidence {
          base_sha: BASE.to_ascii_lowercase(),
          head_sha: HEAD.into(),
          ci: CiState::Failing,
          failure_diagnostics: None,
          open: true,
          draft: false,
          merged: false,
          merge_commit: None,
        },
      }],
      reported_decisions: Vec::new(),
    };
    let mut pull: Pull = serde_json::from_value(json!({
      "number": 7, "title": "Fixture change", "html_url": "https://example.invalid/pull/7",
      "state": "open", "draft": false, "merged": false,
      "base": {"ref": "dev", "sha": args.expect_base}, "head": {"ref": "work", "sha": HEAD}
    }))?;
    args.verify_revision(&history)?;
    assert_eq!(args.position(&history, &pull), Position::Current);
    pull.base.sha = "c".repeat(40);
    assert_eq!(args.position(&history, &pull), Position::Historical);
    pull.base.sha.clone_from(&args.expect_base);
    history.current_epoch = 3;
    assert_eq!(args.position(&history, &pull), Position::Historical);
    args.verify_revision(&history)?;
    history.revisions[0].evidence.head_sha = "d".repeat(40);
    assert!(args.verify_revision(&history).is_err());
    history.revisions.clear();
    assert!(args.verify_revision(&history).is_err());
    Ok(())
  }
}
