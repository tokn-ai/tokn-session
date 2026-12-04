use anyhow::{Context, Result};
use serde::Serialize;

use crate::forge::{ReviewAuth, ReviewComment, ReviewCommentSide, ReviewCommentSubject};
use crate::project::review_job::forge_link;
use crate::project::workspace::{
  WorkspaceInlineAnchor, WorkspaceInlineComment, WorkspaceInlineDiscussion, WorkspaceReviewDiffSource,
  WorkspaceReviewSide,
};
use crate::review::ensure_same_revision;
use crate::{print_line, terminal_text};

use super::{ReviewReadError, ReviewRevision, SharedReviewLink, confirm_repository_name, verify_repository};

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum DiffSource {
  PullRequest,
  Compare,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Anchor {
  Current,
  Historical,
  Unavailable,
}

#[derive(Serialize)]
pub(in crate::project) struct Discussion {
  observed_base_sha: String,
  observed_head_sha: String,
  diff_source: DiffSource,
  comments: Vec<InlineComment>,
}

#[derive(Serialize)]
struct InlineComment {
  anchor: Anchor,
  #[serde(flatten)]
  comment: ReviewComment,
}

pub(super) struct Sample {
  observed_base_sha: String,
  observed_head_sha: String,
  diff_source: DiffSource,
  comments: Vec<ReviewComment>,
}

pub(super) async fn read(
  auth: &ReviewAuth,
  link: &SharedReviewLink,
  revision: &ReviewRevision,
  current_epoch: u64,
  verify_patch: bool,
) -> Result<(String, Sample)> {
  let evidence = &revision.evidence;
  let mut forge = forge_link(link);
  let repository = auth
    .repository(&link.repository)
    .await
    .context(ReviewReadError::ForgeUnavailable)?;
  forge.repository = verify_repository(link, repository).context(ReviewReadError::Changed)?;
  let before = auth
    .pull(&forge.repository, forge.number)
    .await
    .context(ReviewReadError::ForgeUnavailable)?;
  forge.verify(&before).context(ReviewReadError::Changed)?;
  let current =
    revision.epoch == current_epoch && before.base.sha == evidence.base_sha && before.head.sha == evidence.head_sha;
  let read_diff = async {
    let compare = || auth.diff(&forge.repository, &evidence.base_sha, &evidence.head_sha);
    if !current {
      return Ok((compare().await?, DiffSource::Compare));
    }
    let pull_diff = auth.pull_diff(&forge.repository, forge.number);
    if !verify_patch {
      return Ok((pull_diff.await?, DiffSource::PullRequest));
    }
    // Before and after PR metadata can match even if the mutable PR patch
    // endpoint observed an intervening push. Return the immutable patch and
    // use mapped GitHub anchors only when both patches agree byte for byte.
    let (comparison, live) = tokio::join!(compare(), pull_diff);
    let comparison = comparison?;
    let source = if live.is_ok_and(|patch| patch == comparison) {
      DiffSource::PullRequest
    } else {
      DiffSource::Compare
    };
    Ok::<_, anyhow::Error>((comparison, source))
  };
  let read_comments = async {
    auth
      .review_comments(&forge.repository, forge.number)
      .await
      .context("Could not read GitHub inline discussion for the linked pull request")
  };
  let ((diff, diff_source), comments) = tokio::try_join!(
    async {
      read_diff
        .await
        .context("Could not read the GitHub diff for the selected review")
    },
    read_comments,
  )
  .context(ReviewReadError::ForgeUnavailable)?;
  let after = auth
    .pull(&forge.repository, forge.number)
    .await
    .context(ReviewReadError::ForgeUnavailable)?;
  forge.verify(&after).context(ReviewReadError::Changed)?;
  ensure_same_revision(&before, &after).context(ReviewReadError::Changed)?;
  let repository = auth
    .repository(&link.repository)
    .await
    .context(ReviewReadError::ForgeUnavailable)?;
  let repository = verify_repository(link, repository).context(ReviewReadError::Changed)?;
  confirm_repository_name(&forge.repository, &repository).context(ReviewReadError::Changed)?;
  Ok((
    diff,
    Sample {
      observed_base_sha: after.base.sha,
      observed_head_sha: after.head.sha,
      diff_source,
      comments,
    },
  ))
}

impl From<Discussion> for WorkspaceInlineDiscussion {
  fn from(discussion: Discussion) -> Self {
    Self {
      observed_base_sha: discussion.observed_base_sha,
      observed_head_sha: discussion.observed_head_sha,
      diff_source: match discussion.diff_source {
        DiffSource::PullRequest => WorkspaceReviewDiffSource::PullRequest,
        DiffSource::Compare => WorkspaceReviewDiffSource::Compare,
      },
      comments: discussion
        .comments
        .into_iter()
        .map(|inline| {
          let comment = inline.comment;
          let anchor = match (
            inline.anchor,
            comment.line,
            comment.original_line,
            workspace_side(comment.side),
          ) {
            (Anchor::Current, Some(line), _, Some(side)) => WorkspaceInlineAnchor::Current {
              side,
              line,
              start_side: workspace_side(comment.start_side),
              start_line: comment.start_line,
            },
            (Anchor::Historical, _, Some(line), _) => WorkspaceInlineAnchor::Historical {
              line,
              start_line: comment.original_start_line.filter(|line| *line > 0),
            },
            _ => WorkspaceInlineAnchor::Unavailable,
          };
          let author = comment.author_login().map(str::to_owned);
          WorkspaceInlineComment {
            id: comment.id.to_string(),
            path: comment.path,
            author,
            body: comment.body,
            reply_to: comment.in_reply_to_id.map(|id| id.to_string()),
            anchor,
          }
        })
        .collect(),
    }
  }
}

fn workspace_side(side: Option<ReviewCommentSide>) -> Option<WorkspaceReviewSide> {
  match side {
    Some(ReviewCommentSide::Left) => Some(WorkspaceReviewSide::Left),
    Some(ReviewCommentSide::Right) => Some(WorkspaceReviewSide::Right),
    _ => None,
  }
}

impl Sample {
  pub(super) fn for_epoch(self, revision: &ReviewRevision, current_epoch: u64) -> Discussion {
    let current = matches!(self.diff_source, DiffSource::PullRequest)
      && revision.epoch == current_epoch
      && self.observed_base_sha == revision.evidence.base_sha
      && self.observed_head_sha == revision.evidence.head_sha;
    Discussion {
      observed_base_sha: self.observed_base_sha,
      observed_head_sha: self.observed_head_sha,
      diff_source: self.diff_source,
      comments: self
        .comments
        .into_iter()
        .map(|comment| InlineComment {
          anchor: anchor(&comment, &revision.evidence.head_sha, current),
          comment,
        })
        .collect(),
    }
  }
}

fn anchor(comment: &ReviewComment, selected_head: &str, current: bool) -> Anchor {
  if !matches!(comment.subject_type, None | Some(ReviewCommentSubject::Line)) {
    return Anchor::Unavailable;
  }
  let current_range = match (comment.start_line, comment.start_side, comment.line) {
    (None, None, _) => true,
    (Some(start), Some(side), Some(end)) => {
      start > 0 && side_name(Some(side)).is_some() && (Some(side) != comment.side || start <= end)
    }
    _ => false,
  };
  if current
    && comment.commit_id.as_deref() == Some(selected_head)
    && comment.line.is_some_and(|line| line > 0)
    && side_name(comment.side).is_some()
    && current_range
  {
    Anchor::Current
  } else if comment.original_commit_id.as_deref() == Some(selected_head)
    && comment.original_line.is_some_and(|line| line > 0)
  {
    // GitHub supplies an original head and line, but no original base or side.
    Anchor::Historical
  } else {
    Anchor::Unavailable
  }
}

fn side_name(side: Option<ReviewCommentSide>) -> Option<&'static str> {
  match side {
    Some(ReviewCommentSide::Left) => Some("left"),
    Some(ReviewCommentSide::Right) => Some("right"),
    _ => None,
  }
}

impl Discussion {
  pub(in crate::project) fn display_comparison_notice(&self) -> Result<()> {
    if matches!(self.diff_source, DiffSource::Compare) {
      print_line(format_args!(
        "GitHub currently reports base {} and HEAD {}. Showing the selected commit comparison.",
        self.observed_base_sha, self.observed_head_sha
      ))?;
    }
    Ok(())
  }

  pub(in crate::project) fn display(&self) -> Result<()> {
    if self.comments.is_empty() {
      return print_line(format_args!("No GitHub inline review comments"));
    }
    print_line(format_args!("GitHub inline review comments"))?;
    for inline in &self.comments {
      let comment = &inline.comment;
      let author = comment.author_login().unwrap_or("Unknown author").escape_debug();
      let path = comment.path.escape_debug();
      let coordinates = match inline.anchor {
        Anchor::Current => {
          let end = format!(
            "{} {}",
            side_name(comment.side).unwrap_or_default(),
            comment.line.unwrap_or_default()
          );
          let range = match (comment.start_line, side_name(comment.start_side)) {
            (Some(start), Some(side)) => format!("{side} {start} to {end}"),
            _ => end,
          };
          format!(
            "current {range} at {}",
            comment.commit_id.as_deref().unwrap_or_default().escape_debug()
          )
        }
        Anchor::Historical => {
          let end = comment.original_line.unwrap_or_default();
          let range = match comment.original_start_line {
            Some(start) if start > 0 => format!("lines {start} to {end}"),
            _ => format!("line {end}"),
          };
          format!(
            "historical GitHub {range} at {}",
            comment.original_commit_id.as_deref().unwrap_or_default().escape_debug()
          )
        }
        Anchor::Unavailable => "anchor unavailable for this diff".into(),
      };
      print_line(format_args!("  #{}  {author}  {path}  {coordinates}", comment.id))?;
      for line in terminal_text(&comment.body).lines() {
        print_line(format_args!("    {line}"))?;
      }
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::project::reviews::{CiState, ReviewEvidence};

  const BASE: &str = "1111111111111111111111111111111111111111";
  const HEAD: &str = "2222222222222222222222222222222222222222";
  const OLD: &str = "3333333333333333333333333333333333333333";

  fn line_comment() -> serde_json::Value {
    json!({
      "id": 1,
      "path": "src/lib.rs",
      "body": "Please add the missing error case.",
      "commit_id": HEAD,
      "original_commit_id": OLD,
      "line": 14,
      "original_line": 16,
      "side": "RIGHT",
      "start_line": 12,
      "start_side": "LEFT",
      "original_start_line": 15,
      "subject_type": "line",
    })
  }

  fn read_comment(value: serde_json::Value) -> ReviewComment {
    serde_json::from_value(value).unwrap()
  }

  #[test]
  fn mapped_comments_only_claim_current_lines_for_the_live_selected_pair() {
    let comment = read_comment(line_comment());
    assert_eq!(anchor(&comment, HEAD, true), Anchor::Current);
    assert_eq!(anchor(&comment, HEAD, false), Anchor::Unavailable);
    assert_eq!(anchor(&comment, OLD, false), Anchor::Historical);
  }

  #[test]
  fn positions_and_incomplete_ranges_do_not_supply_current_lines() {
    for (field, value) in [
      ("line", json!(null)),
      ("line", json!(0)),
      ("side", json!("UNRECOGNIZED")),
      ("start_line", json!(null)),
      ("start_side", json!(null)),
      ("subject_type", json!("file")),
      ("commit_id", json!(OLD)),
    ] {
      let mut comment = line_comment();
      comment["position"] = json!(28);
      comment[field] = value;
      assert_eq!(
        anchor(&read_comment(comment), HEAD, true),
        Anchor::Unavailable,
        "{field}"
      );
    }
    let mut reversed = line_comment();
    reversed["start_side"] = json!("RIGHT");
    reversed["start_line"] = json!(15);
    assert_eq!(anchor(&read_comment(reversed), HEAD, true), Anchor::Unavailable);
  }

  #[test]
  fn a_moved_base_disqualifies_current_anchors_even_when_the_head_matches() {
    let revision = ReviewRevision {
      epoch: 6,
      evidence: ReviewEvidence {
        base_sha: BASE.into(),
        head_sha: HEAD.into(),
        ci: CiState::Passing,
        failure_diagnostics: None,
        open: true,
        draft: false,
        merged: false,
        merge_commit: None,
      },
    };
    let discussion = Sample {
      observed_base_sha: OLD.into(),
      observed_head_sha: HEAD.into(),
      diff_source: DiffSource::Compare,
      comments: vec![read_comment(line_comment())],
    }
    .for_epoch(&revision, revision.epoch);
    let json = serde_json::to_value(discussion).unwrap();
    assert_eq!(json["diff_source"], "compare");
    assert_eq!(json["comments"][0]["anchor"], "unavailable");
    assert_eq!(json["comments"][0]["original_commit_id"], OLD);
    assert_eq!(json["comments"][0]["start_side"], "LEFT");
  }
}
