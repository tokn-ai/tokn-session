use std::collections::HashSet;

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Gh, JSON_MEDIA, MAX_JSON_BYTES, Repository, ReviewAuth, read, repo_endpoint, validate_commit};

const MAX_LABEL_BYTES: usize = 512;
const MAX_STATE_BYTES: usize = 64;
const MAX_TIMESTAMP_BYTES: usize = 64;
const MAX_OUTPUT_TITLE_BYTES: usize = 1024;
const MAX_OUTPUT_BODY_BYTES: usize = 16 * 1024;
const MAX_STATUS_DESCRIPTION_BYTES: usize = 1024;
const MAX_URL_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CiAttemptKind {
  CheckRun,
  CommitStatus,
}

#[derive(Debug, Serialize)]
pub(crate) struct CiAttempts {
  pub(crate) head_sha: String,
  pub(crate) attempts: Vec<CiAttempt>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CiAttempt {
  pub(crate) kind: CiAttemptKind,
  pub(crate) id: u64,
  pub(crate) name: String,
  pub(crate) status: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) conclusion: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) started_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) completed_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) created_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CiAttemptDetail {
  pub(crate) attempt: CiAttempt,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) title: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) summary: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) text: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) description: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) url: Option<String>,
  pub(crate) truncated: bool,
}

#[derive(Deserialize)]
struct CheckAttemptPage {
  total_count: usize,
  check_runs: Vec<CheckAttempt>,
}

#[derive(Deserialize)]
struct CheckAttempt {
  id: u64,
  name: String,
  head_sha: String,
  status: String,
  conclusion: Option<String>,
  started_at: Option<String>,
  completed_at: Option<String>,
}

#[derive(Deserialize)]
struct CheckDetail {
  #[serde(flatten)]
  attempt: CheckAttempt,
  output: Option<CheckOutput>,
  details_url: Option<String>,
}

#[derive(Default, Deserialize)]
struct CheckOutput {
  title: Option<String>,
  summary: Option<String>,
  text: Option<String>,
}

#[derive(Deserialize)]
struct StatusAttempt {
  id: u64,
  context: String,
  state: String,
  created_at: Option<String>,
  description: Option<String>,
  target_url: Option<String>,
  url: Option<String>,
  sha: Option<String>,
  head_sha: Option<String>,
}

impl ReviewAuth {
  pub(crate) async fn ci_attempts(&self, repository: &Repository, head: &str) -> Result<CiAttempts> {
    let head_sha = verified_head(repository, head)?;
    let (checks, statuses) = tokio::try_join!(
      read_check_attempts(self.gh(), repository, &head_sha),
      read_status_attempts(self.gh(), repository, &head_sha),
    )?;
    let attempts = checks
      .into_iter()
      .map(CheckAttempt::brief)
      .chain(statuses.into_iter().map(StatusAttempt::brief))
      .collect();
    Ok(CiAttempts { head_sha, attempts })
  }

  pub(crate) async fn ci_attempt(
    &self,
    repository: &Repository,
    head: &str,
    kind: CiAttemptKind,
    id: u64,
  ) -> Result<CiAttemptDetail> {
    let head = verified_head(repository, head)?;
    ensure!(id > 0, "CI attempt ID must be positive");
    match kind {
      CiAttemptKind::CheckRun => {
        let endpoint = repo_endpoint(repository, &format!("check-runs/{id}"))?;
        let detail: CheckDetail = read_ci_json(self.gh(), &endpoint, false).await?;
        ensure!(detail.attempt.id == id, "GitHub returned a different check run ID");
        detail.attempt.verify(&head)?;
        Ok(detail.view())
      }
      CiAttemptKind::CommitStatus => read_status_attempts(self.gh(), repository, &head)
        .await?
        .into_iter()
        .find(|attempt| attempt.id == id)
        .map(StatusAttempt::detail)
        .context("GitHub did not return that status ID for the selected commit"),
    }
  }
}

fn verified_head(repository: &Repository, head: &str) -> Result<String> {
  validate_commit(head)?;
  ensure!(repository.id > 0, "expected a verified GitHub repository identity");
  Ok(head.to_ascii_lowercase())
}

async fn read_ci_json<T: DeserializeOwned>(gh: Gh<'_>, endpoint: &str, paginate: bool) -> Result<T> {
  let bytes = read(gh, endpoint, JSON_MEDIA, paginate, MAX_JSON_BYTES).await?;
  // A parser error can interpolate a private field from a malformed response.
  serde_json::from_slice(&bytes).map_err(|_| anyhow!("GitHub returned invalid CI data"))
}

async fn read_check_attempts(gh: Gh<'_>, repository: &Repository, head: &str) -> Result<Vec<CheckAttempt>> {
  let endpoint = repo_endpoint(
    repository,
    &format!("commits/{head}/check-runs?per_page=100&filter=all"),
  )?;
  let pages: Vec<CheckAttemptPage> = read_ci_json(gh, &endpoint, true).await?;
  let total = pages.first().context("GitHub returned no check run pages")?.total_count;
  ensure!(
    pages.iter().all(|page| page.total_count == total),
    "GitHub check run pages changed during the read"
  );
  let attempts: Vec<_> = pages.into_iter().flat_map(|page| page.check_runs).collect();
  let mut ids = HashSet::with_capacity(attempts.len());
  ensure!(
    attempts.len() == total && attempts.iter().all(|attempt| ids.insert(attempt.id)),
    "GitHub returned incomplete or repeated check run attempts"
  );
  for attempt in &attempts {
    attempt.verify(head)?;
  }
  Ok(attempts)
}

async fn read_status_attempts(gh: Gh<'_>, repository: &Repository, head: &str) -> Result<Vec<StatusAttempt>> {
  // The combined status endpoint collapses repeated contexts. The full list
  // is scoped to an immutable SHA so even a status without a response SHA is bound.
  let endpoint = repo_endpoint(repository, &format!("commits/{head}/statuses?per_page=100"))?;
  let pages: Vec<Vec<StatusAttempt>> = read_ci_json(gh, &endpoint, true).await?;
  ensure!(!pages.is_empty(), "GitHub returned no commit status pages");
  let attempts: Vec<_> = pages.into_iter().flatten().collect();
  let mut ids = HashSet::with_capacity(attempts.len());
  for attempt in &attempts {
    ensure!(
      attempt.id > 0 && ids.insert(attempt.id),
      "GitHub returned invalid or repeated commit status IDs"
    );
    attempt.verify(repository, head)?;
  }
  Ok(attempts)
}

impl CheckAttempt {
  fn verify(&self, head: &str) -> Result<()> {
    ensure!(self.id > 0, "GitHub returned an invalid check run ID");
    ensure!(
      self.head_sha.eq_ignore_ascii_case(head),
      "GitHub returned a check run for a different commit"
    );
    Ok(())
  }

  fn brief(self) -> CiAttempt {
    CiAttempt {
      kind: CiAttemptKind::CheckRun,
      id: self.id,
      name: brief_text(self.name, MAX_LABEL_BYTES),
      status: brief_text(self.status, MAX_STATE_BYTES),
      conclusion: self.conclusion.map(|value| brief_text(value, MAX_STATE_BYTES)),
      started_at: self.started_at.map(|value| brief_text(value, MAX_TIMESTAMP_BYTES)),
      completed_at: self.completed_at.map(|value| brief_text(value, MAX_TIMESTAMP_BYTES)),
      created_at: None,
    }
  }
}

impl CheckDetail {
  fn view(self) -> CiAttemptDetail {
    let output = self.output.unwrap_or_default();
    let mut truncated = false;
    CiAttemptDetail {
      attempt: self.attempt.brief(),
      title: detail_text(output.title, MAX_OUTPUT_TITLE_BYTES, &mut truncated),
      summary: detail_text(output.summary, MAX_OUTPUT_BODY_BYTES, &mut truncated),
      text: detail_text(output.text, MAX_OUTPUT_BODY_BYTES, &mut truncated),
      description: None,
      url: self.details_url.as_deref().and_then(display_url),
      truncated,
    }
  }
}

impl StatusAttempt {
  fn verify(&self, repository: &Repository, head: &str) -> Result<()> {
    ensure!(
      [&self.sha, &self.head_sha]
        .into_iter()
        .flatten()
        .all(|sha| sha.eq_ignore_ascii_case(head))
        && self
          .url
          .as_deref()
          .is_none_or(|url| status_api_url_matches(url, repository, head)),
      "GitHub returned a status for a different commit or repository"
    );
    Ok(())
  }

  fn brief(self) -> CiAttempt {
    CiAttempt {
      kind: CiAttemptKind::CommitStatus,
      id: self.id,
      name: brief_text(self.context, MAX_LABEL_BYTES),
      status: brief_text(self.state, MAX_STATE_BYTES),
      conclusion: None,
      started_at: None,
      completed_at: None,
      created_at: self.created_at.map(|value| brief_text(value, MAX_TIMESTAMP_BYTES)),
    }
  }

  fn detail(mut self) -> CiAttemptDetail {
    let mut truncated = false;
    let description = detail_text(self.description.take(), MAX_STATUS_DESCRIPTION_BYTES, &mut truncated);
    let url = self.target_url.as_deref().and_then(display_url);
    CiAttemptDetail {
      attempt: self.brief(),
      title: None,
      summary: None,
      text: None,
      description,
      url,
      truncated,
    }
  }
}

fn status_api_url_matches(value: &str, repository: &Repository, head: &str) -> bool {
  let Ok(url) = Url::parse(value) else {
    return false;
  };
  let repository_path = format!("/repos/{}/statuses/{head}", repository.full_name);
  let numeric_path = format!("/repositories/{}/statuses/{head}", repository.id);
  url.scheme() == "https"
    && url.host_str() == Some("api.github.com")
    && url.port().is_none()
    && url.username().is_empty()
    && url.password().is_none()
    && url.query().is_none()
    && url.fragment().is_none()
    && (url.path().eq_ignore_ascii_case(&repository_path) || url.path().eq_ignore_ascii_case(&numeric_path))
}

fn display_url(value: &str) -> Option<String> {
  if value.len() > MAX_URL_BYTES
    || value.contains('\\')
    || value
      .chars()
      .any(|character| character.is_whitespace() || !visible_character(character))
    || !value
      .split_once("://")
      .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
  {
    return None;
  }
  let url = Url::parse(value).ok()?;
  (matches!(url.scheme(), "http" | "https")
    && url.host_str().is_some()
    && url.username().is_empty()
    && url.password().is_none()
    && url.as_str().len() <= MAX_URL_BYTES)
    .then(|| url.into())
}

fn visible_character(character: char) -> bool {
  !character.is_control()
    && !matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn brief_text(mut text: String, limit: usize) -> String {
  text.retain(visible_character);
  text.truncate(text.floor_char_boundary(limit));
  text
}

fn detail_text(text: Option<String>, limit: usize, truncated: &mut bool) -> Option<String> {
  text.map(|mut text| {
    text.retain(|character| visible_character(character) || matches!(character, '\n' | '\t'));
    *truncated |= text.len() > limit;
    text.truncate(text.floor_char_boundary(limit));
    text
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const OTHER_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

  fn repository() -> Repository {
    Repository {
      id: 9,
      full_name: "example/repo".into(),
    }
  }

  #[test]
  fn binds_status_urls_and_explicit_shas_to_the_repository_and_commit() {
    let repository = repository();
    for path in ["repos/example/repo", "repositories/9"] {
      let status: StatusAttempt = serde_json::from_value(json!({
        "id": 12, "context": "test", "state": "failure", "sha": HEAD,
        "url": format!("https://api.github.com/{path}/statuses/{HEAD}"),
      }))
      .unwrap();
      assert!(status.verify(&repository, HEAD).is_ok());
      assert!(status.verify(&repository, OTHER_HEAD).is_err());
    }
    for url in [
      format!("https://api.github.com/repos/example/foreign/statuses/{HEAD}"),
      format!("https://api.github.com/repositories/1/statuses/{HEAD}"),
      format!("https://example.invalid/repos/example/repo/statuses/{HEAD}"),
      format!("https://api.github.com/repos/example/repo/statuses/{OTHER_HEAD}"),
    ] {
      let status: StatusAttempt = serde_json::from_value(json!({
        "id": 12, "context": "test", "state": "failure", "sha": HEAD, "url": url,
      }))
      .unwrap();
      assert!(status.verify(&repository, HEAD).is_err());
    }
    let status: StatusAttempt = serde_json::from_value(json!({
      "id": 12, "context": "test", "state": "failure", "head_sha": OTHER_HEAD,
    }))
    .unwrap();
    assert!(status.verify(&repository, HEAD).is_err());
  }

  #[test]
  fn provider_links_are_display_only_and_detail_fields_are_bounded() {
    assert_eq!(
      display_url("https://ci.example.invalid/check/7"),
      Some("https://ci.example.invalid/check/7".into())
    );
    assert_eq!(
      display_url("http://ci.example.invalid/check/7"),
      Some("http://ci.example.invalid/check/7".into())
    );
    for value in [
      "javascript:alert(1)",
      "https:ci.example.invalid",
      "https://fixture:secret@ci.example.invalid",
      "https://ci.example.invalid/a\nb",
      "https://ci.example.invalid/a\u{202e}b",
      "https://ci.example.invalid\\relative",
      "https://",
      "file:///private/logs",
    ] {
      assert!(display_url(value).is_none(), "accepted unsafe display URL: {value:?}");
    }
    let wire: CheckDetail = serde_json::from_value(json!({
      "id": 9, "name": "unit\ntests", "head_sha": HEAD, "status": "completed", "conclusion": "failure",
      "output": { "title": "Unit tests", "summary": "two\nlines\tfor preview", "text": "界".repeat(MAX_OUTPUT_BODY_BYTES) },
      "details_url": "https://ci.example.invalid/run/9",
    }))
    .unwrap();
    let detail = wire.view();
    assert_eq!(detail.attempt.name, "unittests");
    assert_eq!(detail.title.as_deref(), Some("Unit tests"));
    assert_eq!(detail.summary.as_deref(), Some("two\nlines\tfor preview"));
    assert!(detail.truncated);
    let text = detail.text.unwrap();
    assert!(text.len() <= MAX_OUTPUT_BODY_BYTES);
    assert!(text.chars().all(|character| character == '界'));
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn reads_all_exact_attempts_and_details_using_only_the_pinned_github_account() -> Result<()> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir()?;
    let path = fixture.path();
    let executable = path.join("gh");
    fs::write(path.join("head"), HEAD)?;
    fs::write(
      &executable,
      r#"#!/bin/sh
set -eu
directory=${0%/*}
if [ "$*" = 'auth token --hostname github.com' ]; then
  printf '%s\n' 'synthetic-ci-reader-token'
  exit
fi
[ "${GH_TOKEN-}" = 'synthetic-ci-reader-token' ]
[ "$1 $2 $3 $4 $5" = 'api --hostname github.com --method GET' ]
head=$(/bin/cat "$directory/head")
case "$*" in
  *' user') printf '%s\n' '{"id":71}' ;;
  *" --paginate --slurp repos/example/repo/commits/$head/check-runs?per_page=100&filter=all") /bin/cat "$directory/runs" ;;
  *" --paginate --slurp repos/example/repo/commits/$head/statuses?per_page=100") /bin/cat "$directory/statuses" ;;
  *' repos/example/repo/check-runs/7') /bin/cat "$directory/selected-run" ;;
  *' repos/example/repo/check-runs/8') /bin/cat "$directory/foreign-run" ;;
  *) exit 1 ;;
esac
"#,
    )?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    let check = |id, sha: &str, conclusion| {
      json!({ "id": id, "head_sha": sha, "name": "Test", "status": "completed", "conclusion": conclusion,
        "output": {"title":"private check title","summary":"private check summary","text":"private check body"},
        "details_url": "https://ci.example.invalid/run" })
    };
    let status = |id, state, url: Option<String>| {
      json!({ "id": id, "context": "Integration", "state": state, "url": url,
        "created_at":"2026-01-01T00:00:00Z", "description":"private status description",
        "target_url":"https://ci.example.invalid/status" })
    };
    let old_check = check(7, HEAD, "failure");
    let new_check = check(6, HEAD, "success");
    let old_report = status(
      21,
      "failure",
      Some(format!("https://api.github.com/repos/example/repo/statuses/{HEAD}")),
    );
    let new_report = status(22, "success", None);
    fs::write(path.join("selected-run"), old_check.to_string())?;
    fs::write(path.join("foreign-run"), check(8, OTHER_HEAD, "failure").to_string())?;
    let pages = json!([
      {"total_count": 2, "check_runs": [new_check]},
      {"total_count": 2, "check_runs": [old_check.clone()]},
    ]);
    fs::write(path.join("runs"), pages.to_string())?;
    fs::write(
      path.join("statuses"),
      json!([[new_report.clone()], [old_report.clone()]]).to_string(),
    )?;

    let auth = ReviewAuth::connect_using(executable.as_os_str()).await?;
    assert_eq!(auth.author_id(), 71);
    let repository = repository();
    let listing = auth.ci_attempts(&repository, &HEAD.to_ascii_uppercase()).await?;
    assert_eq!(listing.head_sha, HEAD);
    let ids: Vec<_> = listing
      .attempts
      .iter()
      .map(|attempt| (attempt.kind, attempt.id))
      .collect();
    assert_eq!(
      ids,
      [
        (CiAttemptKind::CheckRun, 6),
        (CiAttemptKind::CheckRun, 7),
        (CiAttemptKind::CommitStatus, 22),
        (CiAttemptKind::CommitStatus, 21)
      ]
    );
    assert!(!serde_json::to_string(&listing)?.contains("private"));
    assert!(!serde_json::to_string(&listing)?.contains("ci.example.invalid"));
    let detail = auth.ci_attempt(&repository, HEAD, CiAttemptKind::CheckRun, 7).await?;
    assert_eq!(detail.attempt.conclusion.as_deref(), Some("failure"));
    assert_eq!(detail.text.as_deref(), Some("private check body"));
    assert_eq!(detail.url.as_deref(), Some("https://ci.example.invalid/run"));
    let detail = auth
      .ci_attempt(&repository, HEAD, CiAttemptKind::CommitStatus, 21)
      .await?;
    assert_eq!(detail.attempt.status, "failure");
    assert_eq!(detail.description.as_deref(), Some("private status description"));
    assert_eq!(detail.url.as_deref(), Some("https://ci.example.invalid/status"));
    assert!(
      auth
        .ci_attempt(&repository, HEAD, CiAttemptKind::CommitStatus, 23)
        .await
        .is_err()
    );
    assert!(
      auth
        .ci_attempt(&repository, HEAD, CiAttemptKind::CheckRun, 8)
        .await
        .is_err()
    );
    assert!(auth.ci_attempts(&repository, "main").await.is_err());

    fs::write(path.join("selected-run"), check(19, HEAD, "failure").to_string())?;
    let wrong_id = auth
      .ci_attempt(&repository, HEAD, CiAttemptKind::CheckRun, 7)
      .await
      .unwrap_err();
    assert!(wrong_id.to_string().contains("different check run ID"));
    fs::write(path.join("selected-run"), json!("malformed private output").to_string())?;
    let invalid = auth
      .ci_attempt(&repository, HEAD, CiAttemptKind::CheckRun, 7)
      .await
      .unwrap_err();
    assert!(!format!("{invalid:#}").contains("malformed private output"));
    fs::write(
      path.join("runs"),
      json!([{"total_count": 2, "check_runs": [old_check]}]).to_string(),
    )?;
    assert!(auth.ci_attempts(&repository, HEAD).await.is_err());
    fs::write(path.join("runs"), pages.to_string())?;
    fs::write(
      path.join("statuses"),
      json!([[old_report.clone()], [old_report]]).to_string(),
    )?;
    assert!(auth.ci_attempts(&repository, HEAD).await.is_err());
    Ok(())
  }
}
