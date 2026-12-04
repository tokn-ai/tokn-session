use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::forge::{CheckRun, Checks, CommitStatus};

use super::CiState;

const MAX_FAILURE_LABELS: usize = 8;
const MAX_LABEL_BYTES: usize = 96;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FailureDiagnostics {
  pub(crate) checks: Vec<CiFailure>,
  pub(crate) omitted_count: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CiFailure {
  pub(crate) source: CiFailureSource,
  pub(crate) label: String,
  pub(crate) conclusion: CiFailureConclusion,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CiFailureSource {
  CheckRun,
  CommitStatus,
}

impl CiFailureSource {
  pub(crate) fn as_str(self) -> &'static str {
    match self {
      Self::CheckRun => "check_run",
      Self::CommitStatus => "commit_status",
    }
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CiFailureConclusion {
  Failure,
  Cancelled,
  ActionRequired,
  StartupFailure,
  Stale,
  TimedOut,
  Error,
}

impl CiFailureConclusion {
  pub(crate) fn as_str(self) -> &'static str {
    match self {
      Self::Failure => "failure",
      Self::Cancelled => "cancelled",
      Self::ActionRequired => "action_required",
      Self::StartupFailure => "startup_failure",
      Self::Stale => "stale",
      Self::TimedOut => "timed_out",
      Self::Error => "error",
    }
  }
}

enum CheckOutcome {
  State(CiState),
  Failed(CiFailureConclusion),
}

pub(in crate::project) fn sample(checks: &Checks) -> (CiState, Option<FailureDiagnostics>) {
  let runs = checks
    .runs
    .iter()
    .map(|run| (CiFailureSource::CheckRun, run.name.as_str(), check_run_outcome(run)));
  let statuses = checks.statuses.iter().map(|status| {
    (
      CiFailureSource::CommitStatus,
      status.context.as_str(),
      commit_status_outcome(status),
    )
  });
  let mut state = CiState::None;
  let mut failures = BTreeSet::new();
  let mut failed_count = 0;
  for (source, label, outcome) in runs.chain(statuses) {
    match outcome {
      CheckOutcome::State(observed) => state = combine_state(state, observed),
      CheckOutcome::Failed(conclusion) => {
        state = CiState::Failing;
        failed_count += 1;
        let label = label.trim();
        if shareable_label(label)
          && failures.insert(CiFailure {
            source,
            label: label.to_owned(),
            conclusion,
          })
          && failures.len() > MAX_FAILURE_LABELS
        {
          failures.pop_last();
        }
      }
    }
  }
  let diagnostics = (failed_count > 0).then(|| FailureDiagnostics {
    omitted_count: failed_count - failures.len(),
    checks: failures.into_iter().collect(),
  });
  (state, diagnostics)
}

impl FailureDiagnostics {
  pub(super) fn valid(&self) -> bool {
    (!self.checks.is_empty() || self.omitted_count > 0)
      && self.checks.len() <= MAX_FAILURE_LABELS
      && self.omitted_count.checked_add(self.checks.len()).is_some()
      && self.checks.windows(2).all(|pair| pair[0] < pair[1])
      && self.checks.iter().all(|failure| {
        shareable_label(&failure.label)
          && match failure.source {
            CiFailureSource::CheckRun => failure.conclusion != CiFailureConclusion::Error,
            CiFailureSource::CommitStatus => {
              matches!(
                failure.conclusion,
                CiFailureConclusion::Failure | CiFailureConclusion::Error
              )
            }
          }
      })
  }
}

fn shareable_label(label: &str) -> bool {
  !label.is_empty()
    && label.len() <= MAX_LABEL_BYTES
    && label == label.trim()
    && !label.contains("://")
    && !label.contains('\\')
    && !label.chars().any(|character| {
      character.is_control()
        || matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
    && !label.split_whitespace().any(|word| {
      let lower = word.to_ascii_lowercase();
      (word.starts_with('/') && word.len() > 1)
        || lower.starts_with("www.")
        || lower.starts_with("file:")
        || lower.starts_with("git@")
    })
}

fn check_run_outcome(check: &CheckRun) -> CheckOutcome {
  use CheckOutcome::{Failed, State};
  if check.status != "completed" {
    return State(match check.status.as_str() {
      "in_progress" | "queued" | "requested" | "waiting" | "pending" => CiState::Pending,
      _ => CiState::Unknown,
    });
  }
  match check.conclusion.as_deref() {
    Some("success" | "neutral" | "skipped") => State(CiState::Passing),
    Some("failure") => Failed(CiFailureConclusion::Failure),
    Some("cancelled") => Failed(CiFailureConclusion::Cancelled),
    Some("action_required") => Failed(CiFailureConclusion::ActionRequired),
    Some("startup_failure") => Failed(CiFailureConclusion::StartupFailure),
    Some("stale") => Failed(CiFailureConclusion::Stale),
    Some("timed_out") => Failed(CiFailureConclusion::TimedOut),
    _ => State(CiState::Unknown),
  }
}

fn commit_status_outcome(status: &CommitStatus) -> CheckOutcome {
  use CheckOutcome::{Failed, State};
  match status.state.as_str() {
    "error" => Failed(CiFailureConclusion::Error),
    "failure" => Failed(CiFailureConclusion::Failure),
    "expected" | "pending" => State(CiState::Pending),
    "success" => State(CiState::Passing),
    _ => State(CiState::Unknown),
  }
}

fn combine_state(current: CiState, observed: CiState) -> CiState {
  match (current, observed) {
    (CiState::Failing, _) | (_, CiState::Failing) => CiState::Failing,
    (CiState::Pending, _) | (_, CiState::Pending) => CiState::Pending,
    (CiState::Unknown, _) | (_, CiState::Unknown) => CiState::Unknown,
    (CiState::Passing, _) | (_, CiState::Passing) => CiState::Passing,
    _ => CiState::None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn run(id: u64, name: &str, conclusion: &str) -> CheckRun {
    CheckRun {
      id,
      name: name.into(),
      head_sha: "a".repeat(40),
      status: "completed".into(),
      conclusion: Some(conclusion.into()),
      details_url: Some("https://fixture.invalid/PRIVATE_CHECK_DETAILS".into()),
    }
  }

  #[test]
  fn shares_typed_failures_and_omits_private_or_unsafe_fields() -> anyhow::Result<()> {
    let mut checks = Checks {
      head_sha: "a".repeat(40),
      runs: vec![
        run(1, "  Build / Unicode α  ", "timed_out"),
        run(2, "Passing", "success"),
        run(3, "https://fixture.invalid/PRIVATE_CHECK_LABEL", "failure"),
        run(4, "Unsafe\nsecond line", "failure"),
      ],
      statuses: vec![CommitStatus {
        id: 5,
        context: "external/unit".into(),
        state: "error".into(),
        target_url: Some("https://fixture.invalid/PRIVATE_STATUS_DETAILS".into()),
      }],
    };
    let (state, failures) = sample(&checks);
    assert_eq!(state, CiState::Failing);
    let failures = failures.unwrap();
    assert!(failures.valid());
    assert_eq!(
      serde_json::to_value(&failures)?,
      serde_json::json!({
        "checks": [
          { "source": "check_run", "label": "Build / Unicode α", "conclusion": "timed_out" },
          { "source": "commit_status", "label": "external/unit", "conclusion": "error" }
        ],
        "omitted_count": 2
      })
    );
    checks.runs.retain(|run| run.id == 2);
    checks.statuses.clear();
    assert_eq!(sample(&checks), (CiState::Passing, None));
    Ok(())
  }

  #[test]
  fn bounds_failure_names_in_a_canonical_order() {
    let mut checks = Checks {
      head_sha: "a".repeat(40),
      runs: (0..12)
        .rev()
        .map(|index| run(index, &format!("Check {index:02}"), "failure"))
        .collect(),
      statuses: vec![],
    };
    checks.runs.push(run(12, "Check 00", "failure"));
    let result = sample(&checks);
    checks.runs.reverse();
    assert_eq!(sample(&checks), result);
    assert_eq!(result.0, CiState::Failing);
    let failures = result.1.unwrap();
    assert_eq!(failures.checks.len(), MAX_FAILURE_LABELS);
    assert_eq!(failures.checks[0].label, "Check 00");
    assert_eq!(failures.checks[MAX_FAILURE_LABELS - 1].label, "Check 07");
    assert_eq!(failures.omitted_count, 5);
    assert!(failures.valid());
    checks.runs = vec![run(1, "See /private/fixture", "failure")];
    let (_, unsafe_failure) = sample(&checks);
    assert_eq!(
      unsafe_failure.unwrap(),
      FailureDiagnostics {
        checks: vec![],
        omitted_count: 1
      }
    );
  }
}
