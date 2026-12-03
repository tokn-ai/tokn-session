use std::collections::HashSet;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{io::AsyncReadExt, process::Command};

const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DIFF_BYTES: u64 = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

pub(crate) struct GitHub;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Repository {
  pub(crate) id: u64,
  pub(crate) full_name: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Pull {
  pub(crate) number: u64,
  pub(crate) title: String,
  pub(crate) html_url: String,
  pub(crate) state: String,
  pub(crate) draft: bool,
  pub(crate) merged: bool,
  pub(crate) base: PullRef,
  pub(crate) head: PullRef,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct PullRef {
  #[serde(rename = "ref")]
  pub(crate) reference: String,
  pub(crate) sha: String,
  pub(crate) repo: Option<Repository>,
}

#[derive(Serialize)]
pub(crate) struct Checks {
  pub(crate) head_sha: String,
  pub(crate) runs: Vec<CheckRun>,
  pub(crate) statuses: Vec<CommitStatus>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CheckRun {
  pub(crate) id: u64,
  pub(crate) name: String,
  pub(crate) head_sha: String,
  pub(crate) status: String,
  pub(crate) conclusion: Option<String>,
  pub(crate) details_url: Option<String>,
}

#[derive(Deserialize)]
struct CheckPage {
  total_count: usize,
  check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct StatusPage {
  sha: String,
  total_count: usize,
  statuses: Vec<CommitStatus>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CommitStatus {
  pub(crate) id: u64,
  pub(crate) context: String,
  pub(crate) state: String,
  pub(crate) target_url: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Review {
  pub(crate) id: u64,
  pub(crate) commit_id: Option<String>,
  pub(crate) state: String,
  pub(crate) body: Option<String>,
  pub(crate) html_url: String,
}

impl GitHub {
  pub(crate) async fn repository(remote_slug: &str) -> Result<Repository> {
    validate_repository(remote_slug)?;
    let repository: Repository = read_json(&format!("repos/{remote_slug}"), false).await?;
    validate_repository(&repository.full_name)?;
    ensure!(repository.id != 0, "GitHub did not return a valid repository identity");
    Ok(repository)
  }

  pub(crate) async fn pull(repository: &Repository, number: u64) -> Result<Pull> {
    ensure!(number > 0, "PR number must be positive");
    let pull: Pull = read_json(&repo_endpoint(repository, &format!("pulls/{number}"))?, false).await?;
    validate_commit(&pull.base.sha)?;
    validate_commit(&pull.head.sha)?;
    Ok(pull)
  }

  pub(crate) async fn checks(repository: &Repository, head: &str) -> Result<Checks> {
    validate_commit(head)?;
    let runs = repo_endpoint(
      repository,
      &format!("commits/{head}/check-runs?per_page=100&filter=latest"),
    )?;
    let statuses = repo_endpoint(repository, &format!("commits/{head}/status?per_page=100"))?;
    let (run_pages, status_pages) = tokio::try_join!(
      read_json::<Vec<CheckPage>>(&runs, true),
      read_json::<Vec<StatusPage>>(&statuses, true)
    )?;
    checks_at(head, run_pages, status_pages)
  }

  pub(crate) async fn reviews(repository: &Repository, number: u64) -> Result<Vec<Review>> {
    ensure!(number > 0, "PR number must be positive");
    let pages = read_json::<Vec<Vec<Review>>>(
      &repo_endpoint(repository, &format!("pulls/{number}/reviews?per_page=100"))?,
      true,
    )
    .await?;
    let reviews: Vec<_> = pages.into_iter().flatten().collect();
    ensure!(
      reviews.iter().map(|review| review.id).collect::<HashSet<_>>().len() == reviews.len(),
      "GitHub review pages changed during the read"
    );
    Ok(reviews)
  }

  pub(crate) async fn diff(repository: &Repository, base: &str, head: &str) -> Result<String> {
    validate_commit(base)?;
    validate_commit(head)?;
    let endpoint = repo_endpoint(repository, &format!("compare/{base}...{head}"))?;
    let diff = read(&endpoint, "application/vnd.github.diff", false, MAX_DIFF_BYTES).await?;
    String::from_utf8(diff).context("the commit diff response is not UTF-8")
  }
}

fn checks_at(head: &str, run_pages: Vec<CheckPage>, status_pages: Vec<StatusPage>) -> Result<Checks> {
  ensure!(
    !run_pages.is_empty() && !status_pages.is_empty(),
    "GitHub returned an incomplete CI response"
  );
  let expected_runs = run_pages.first().map_or(0, |page| page.total_count);
  let expected_statuses = status_pages.first().map_or(0, |page| page.total_count);
  ensure!(
    run_pages.iter().all(|page| page.total_count == expected_runs)
      && status_pages.iter().all(|page| page.total_count == expected_statuses),
    "GitHub CI pages changed during the read"
  );
  ensure!(
    status_pages.iter().all(|page| page.sha == head),
    "GitHub returned statuses for a different commit"
  );
  let runs: Vec<_> = run_pages.into_iter().flat_map(|page| page.check_runs).collect();
  let statuses: Vec<_> = status_pages.into_iter().flat_map(|page| page.statuses).collect();
  ensure!(
    runs.iter().all(|run| run.head_sha == head),
    "GitHub returned check runs for a different commit"
  );
  ensure!(
    runs.len() == expected_runs
      && statuses.len() == expected_statuses
      && runs.iter().map(|run| run.id).collect::<HashSet<_>>().len() == runs.len()
      && statuses.iter().map(|status| status.id).collect::<HashSet<_>>().len() == statuses.len(),
    "GitHub returned incomplete CI evidence"
  );
  Ok(Checks {
    head_sha: head.to_owned(),
    runs,
    statuses,
  })
}

fn repo_endpoint(repository: &Repository, route: &str) -> Result<String> {
  validate_repository(&repository.full_name)?;
  Ok(format!("repos/{}/{route}", repository.full_name))
}

pub(crate) fn validate_repository(slug: &str) -> Result<()> {
  let (owner, name) = slug.split_once('/').context("expected a GitHub owner and repository")?;
  ensure!(
    !owner.is_empty()
      && owner.len() <= 100
      && owner.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
      && !name.is_empty()
      && name.len() <= 100
      && !matches!(name, "." | "..")
      && name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')),
    "invalid GitHub repository identity"
  );
  Ok(())
}

fn validate_commit(sha: &str) -> Result<()> {
  ensure!(
    sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()),
    "expected a full GitHub commit SHA"
  );
  Ok(())
}

async fn read_json<T: DeserializeOwned>(endpoint: &str, paginate: bool) -> Result<T> {
  let data = read(endpoint, "application/vnd.github+json", paginate, MAX_JSON_BYTES).await?;
  serde_json::from_slice(&data).with_context(|| format!("invalid GitHub response for {endpoint}"))
}

async fn read(endpoint: &str, accept: &str, paginate: bool, limit: u64) -> Result<Vec<u8>> {
  let mut command = Command::new("gh");
  command.args([
    "api",
    "--hostname",
    "github.com",
    "--method",
    "GET",
    "-H",
    &format!("Accept: {accept}"),
  ]);
  if paginate {
    command.args(["--paginate", "--slurp"]);
  }
  let mut child = command
    .arg(endpoint)
    .env("GH_PROMPT_DISABLED", "1")
    .env("GH_PAGER", "cat")
    .env("NO_COLOR", "1")
    .env_remove("GH_DEBUG")
    .env_remove("GH_FORCE_TTY")
    .env_remove("CLICOLOR_FORCE")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true)
    .spawn()
    .context("could not launch GitHub CLI")?;
  let stdout = child.stdout.take().context("GitHub CLI did not open stdout")?;
  let request = async {
    let mut bytes = Vec::new();
    stdout.take(limit + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() as u64 <= limit, "GitHub response exceeds the size limit");
    let status = child.wait().await?;
    ensure!(
      status.success(),
      "GitHub API request failed for {endpoint} ({status}); check gh auth status and repository access"
    );
    Ok(bytes)
  };
  tokio::time::timeout(REQUEST_TIMEOUT, request)
    .await
    .context("timed out reading GitHub")?
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn rejects_ref_expressions_and_foreign_or_incomplete_ci_evidence() -> Result<()> {
    let head = "1".repeat(40);
    let other = "2".repeat(40);
    assert!(validate_commit("dev").is_err());
    assert!(validate_repository("example/repo?query").is_err());
    let foreign = CheckRun {
      id: 1,
      name: "Rust".into(),
      head_sha: other,
      status: "completed".into(),
      conclusion: Some("success".into()),
      details_url: None,
    };
    let empty_statuses = || StatusPage {
      sha: head.clone(),
      total_count: 0,
      statuses: Vec::new(),
    };
    assert!(
      checks_at(
        &head,
        vec![CheckPage {
          total_count: 1,
          check_runs: vec![foreign]
        }],
        vec![empty_statuses()]
      )
      .is_err()
    );
    assert!(
      checks_at(
        &head,
        vec![CheckPage {
          total_count: 1,
          check_runs: Vec::new()
        }],
        vec![empty_statuses()]
      )
      .is_err()
    );
    let verified = || CheckRun {
      id: 2,
      name: "Rust".into(),
      head_sha: head.clone(),
      status: "completed".into(),
      conclusion: Some("failure".into()),
      details_url: None,
    };
    assert!(
      checks_at(
        &head,
        vec![
          CheckPage {
            total_count: 2,
            check_runs: vec![verified()]
          },
          CheckPage {
            total_count: 2,
            check_runs: vec![verified()]
          }
        ],
        vec![empty_statuses()],
      )
      .is_err()
    );
    let checks = checks_at(
      &head,
      vec![CheckPage {
        total_count: 1,
        check_runs: vec![verified()],
      }],
      vec![empty_statuses()],
    )?;
    assert_eq!(checks.head_sha, head);
    assert_eq!(checks.runs[0].conclusion.as_deref(), Some("failure"));
    Ok(())
  }
}
