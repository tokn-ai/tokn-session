use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use std::{fmt, io};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize, Serializer, de::DeserializeOwned};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  process::Command,
  time::{sleep, timeout},
};
use uuid::Uuid;

mod ci_inspection;
pub(crate) use ci_inspection::{CiAttempt, CiAttemptDetail, CiAttemptKind, CiAttempts};

const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DIFF_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WRITE_RESPONSE_BYTES: u64 = 1024 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_AUTH_TOKEN_BYTES: u64 = 4096;
const MAX_REVIEW_BODY_BYTES: usize = 64 * 1024;
const MAX_PULL_TITLE_BYTES: usize = 256;
const MAX_PULL_BODY_BYTES: usize = 64 * 1024;
const MAX_PULL_BRANCH_BYTES: usize = 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const MERGE_WAIT: Duration = Duration::from_secs(45);
const MERGE_POLL: Duration = Duration::from_secs(2);
const API_VERSION: &str = "X-GitHub-Api-Version: 2026-03-10";
const JSON_MEDIA: &str = "application/vnd.github+json";
const SQUASH: &str = "squash";
const DIRECT_MERGE: &str = "direct_merge";
pub(crate) const REVIEW_MARKER_PREFIX: &str = "<!-- tokn-swarm-review:";

pub(crate) struct GitHub;

pub(crate) struct ReviewAuth {
  executable: OsString,
  token: String,
  author_id: u64,
  author_login: Option<String>,
}

#[derive(Clone, Copy)]
struct Gh<'a> {
  executable: &'a OsStr,
  token: Option<&'a str>,
}

impl<'a> Gh<'a> {
  fn new(executable: &'a OsStr) -> Self {
    Self {
      executable,
      token: None,
    }
  }
}

#[derive(Debug)]
pub(crate) struct GitHubCliNotStarted(io::Error);

impl fmt::Display for GitHubCliNotStarted {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str("could not launch GitHub CLI")
  }
}

impl std::error::Error for GitHubCliNotStarted {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    Some(&self.0)
  }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Repository {
  pub(crate) id: u64,
  pub(crate) full_name: String,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct GitCommit {
  pub(crate) sha: String,
  pub(crate) parents: Vec<String>,
}

#[derive(Deserialize)]
struct GitCommitResponse {
  sha: String,
  parents: Vec<GitCommitParent>,
}

#[derive(Deserialize)]
struct GitCommitParent {
  sha: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Pull {
  pub(crate) number: u64,
  pub(crate) title: String,
  pub(crate) html_url: String,
  pub(crate) state: String,
  pub(crate) draft: bool,
  pub(crate) merged: bool,
  pub(crate) merge_commit_sha: Option<String>,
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CreatePull {
  Created(u64),
  Rejected(u16),
}

#[derive(Deserialize)]
pub(crate) struct PullCandidate {
  pub(crate) number: u64,
  pub(crate) state: String,
  pub(crate) body: Option<String>,
  pub(crate) base: PullRef,
  pub(crate) head: PullRef,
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
  #[serde(serialize_with = "serialize_review_body")]
  body: Option<String>,
  pub(crate) html_url: String,
  #[serde(skip_serializing)]
  user: Option<GitHubActor>,
}

impl Review {
  pub(crate) fn author_id(&self) -> Option<u64> {
    self.user.as_ref().and_then(GitHubActor::positive_id)
  }

  pub(crate) fn raw_body(&self) -> Option<&str> {
    self.body.as_deref()
  }

  pub(crate) fn body(&self) -> Option<&str> {
    self.raw_body().and_then(visible_review_body)
  }
}

#[derive(Deserialize)]
struct GitHubActor {
  id: Option<u64>,
  login: Option<String>,
}

impl GitHubActor {
  fn positive_id(&self) -> Option<u64> {
    self.id.filter(|id| *id > 0)
  }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ReviewComment {
  pub(crate) id: u64,
  pub(crate) pull_request_review_id: Option<u64>,
  pub(crate) in_reply_to_id: Option<u64>,
  pub(crate) path: String,
  pub(crate) body: String,
  pub(crate) html_url: Option<String>,
  pub(crate) commit_id: Option<String>,
  pub(crate) original_commit_id: Option<String>,
  pub(crate) line: Option<u32>,
  pub(crate) original_line: Option<u32>,
  pub(crate) start_line: Option<u32>,
  pub(crate) original_start_line: Option<u32>,
  pub(crate) side: Option<ReviewCommentSide>,
  pub(crate) start_side: Option<ReviewCommentSide>,
  pub(crate) subject_type: Option<ReviewCommentSubject>,
  user: Option<ReviewCommentAuthor>,
}

impl ReviewComment {
  pub(crate) fn author_login(&self) -> Option<&str> {
    self.user.as_ref().and_then(|user| user.login.as_deref())
  }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum ReviewCommentSide {
  Left,
  Right,
  #[serde(other)]
  Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReviewCommentSubject {
  Line,
  File,
  #[serde(other)]
  Unknown,
}

#[derive(Deserialize, Serialize)]
struct ReviewCommentAuthor {
  login: Option<String>,
}

fn serialize_review_body<S: Serializer>(body: &Option<String>, serializer: S) -> Result<S::Ok, S::Error> {
  body.as_deref().and_then(visible_review_body).serialize(serializer)
}

fn visible_review_body(body: &str) -> Option<&str> {
  let Some((note, request_id)) = body.rsplit_once(REVIEW_MARKER_PREFIX) else {
    return Some(body);
  };
  let Some(request_id) = request_id.strip_suffix(" -->") else {
    return Some(body);
  };
  if request_id.len() != 36 || Uuid::try_parse(request_id).is_err() {
    return Some(body);
  }
  if note.is_empty() {
    return None;
  }
  Some(
    note
      .strip_suffix("\n\n")
      .or_else(|| note.strip_suffix('\n'))
      .unwrap_or(note),
  )
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum ReviewEvent {
  Comment,
  Approve,
  RequestChanges,
}

impl ReviewEvent {
  pub(crate) fn submitted_state(self) -> &'static str {
    match self {
      Self::Comment => "COMMENTED",
      Self::Approve => "APPROVED",
      Self::RequestChanges => "CHANGES_REQUESTED",
    }
  }
}

#[derive(Serialize)]
struct ReviewRequest<'a> {
  commit_id: &'a str,
  event: ReviewEvent,
  #[serde(skip_serializing_if = "Option::is_none")]
  body: Option<&'a str>,
}

#[derive(Serialize)]
struct PullRequest<'a> {
  base: &'a str,
  head: &'a str,
  title: &'a str,
  body: &'a str,
}

#[derive(Deserialize)]
struct PullReceipt {
  number: u64,
}

#[derive(Deserialize)]
struct ForgeErrorResponse {
  message: String,
}

#[derive(Serialize)]
struct MergeRequest<'a> {
  sha: &'a str,
  merge_method: &'static str,
  merge_action: &'static str,
  bypass_rules: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum MergeAdmission {
  Pending(Uuid),
  ExistingRequest(Uuid),
  AlreadyMerged(String),
  Enqueued,
  Rejected(u16),
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum MergeOutcome {
  Merged(String),
  Failed,
  Enqueued,
}

#[derive(Deserialize)]
#[serde(tag = "status", content = "details", rename_all = "snake_case")]
enum AsyncMerge {
  Pending(PendingMerge),
  Merged { sha: String },
  Failed(ForgeErrorResponse),
  Enqueued(ForgeErrorResponse),
}

#[derive(Deserialize)]
struct PendingMerge {
  uuid: Uuid,
  merge_method: String,
  merge_action: String,
  expected_head_sha: String,
  bypass_rules: bool,
}

impl PendingMerge {
  fn verify(&self, head: Option<&str>, expected_uuid: Option<Uuid>) -> Result<()> {
    ensure!(
      !self.uuid.is_nil() && expected_uuid.is_none_or(|uuid| uuid == self.uuid),
      "GitHub returned an unexpected pending merge request ID"
    );
    if let Some(head) = head {
      ensure!(
        self.merge_method == SQUASH
          && self.merge_action == DIRECT_MERGE
          && self.expected_head_sha.eq_ignore_ascii_case(head)
          && !self.bypass_rules,
        "GitHub reported different merge options; inspect the PR before retrying"
      );
    }
    Ok(())
  }
}

impl GitHub {
  pub(crate) async fn repository(remote_slug: &str) -> Result<Repository> {
    read_repository(Gh::new(OsStr::new("gh")), remote_slug).await
  }

  pub(crate) async fn pull(repository: &Repository, number: u64) -> Result<Pull> {
    read_pull(Gh::new(OsStr::new("gh")), repository, number).await
  }

  pub(crate) async fn create_pull(
    repository: &Repository,
    base_branch: &str,
    head_branch: &str,
    title: &str,
    body: &str,
  ) -> Result<CreatePull> {
    create_pull(OsStr::new("gh"), repository, base_branch, head_branch, title, body).await
  }

  pub(crate) async fn pull_candidates(repository: &Repository, head_branch: &str) -> Result<Vec<PullCandidate>> {
    pull_candidates(OsStr::new("gh"), repository, head_branch).await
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
    read_reviews(Gh::new(OsStr::new("gh")), repository, number).await
  }

  pub(crate) async fn diff(repository: &Repository, base: &str, head: &str) -> Result<String> {
    read_diff(Gh::new(OsStr::new("gh")), repository, base, head).await
  }
}

impl ReviewAuth {
  pub(crate) async fn connect() -> Result<Self> {
    Self::connect_using(OsStr::new("gh")).await
  }

  pub(crate) async fn connect_using(executable: &OsStr) -> Result<Self> {
    let mut command = silent_gh(executable);
    command.args(["auth", "token", "--hostname", "github.com"]);
    let (status, bytes) = capture(command, None, MAX_AUTH_TOKEN_BYTES).await?;
    ensure!(
      status.success(),
      "Could not read the active GitHub credential; check gh auth status"
    );
    let mut token = String::from_utf8(bytes).map_err(|_| anyhow!("GitHub CLI returned an invalid credential"))?;
    token.truncate(token.trim_ascii_end().len());
    ensure!(
      !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
      "GitHub CLI returned an invalid credential"
    );
    let (author_id, login) = read_viewer(Gh {
      executable,
      token: Some(&token),
    })
    .await?;
    Ok(Self {
      executable: executable.into(),
      token,
      author_id,
      author_login: login.filter(|login| {
        !login.is_empty()
          && login.len() <= 100
          && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'[' | b']'))
      }),
    })
  }

  fn gh(&self) -> Gh<'_> {
    Gh {
      executable: &self.executable,
      token: Some(&self.token),
    }
  }

  pub(crate) fn author_id(&self) -> u64 {
    self.author_id
  }

  pub(crate) fn account_label(&self) -> String {
    self
      .author_login
      .clone()
      .unwrap_or_else(|| format!("GitHub account #{}", self.author_id))
  }

  pub(crate) async fn repository(&self, remote_slug: &str) -> Result<Repository> {
    read_repository(self.gh(), remote_slug).await
  }

  pub(crate) async fn reviews(&self, repository: &Repository, number: u64) -> Result<Vec<Review>> {
    read_reviews(self.gh(), repository, number).await
  }

  pub(crate) async fn review_comments(&self, repository: &Repository, number: u64) -> Result<Vec<ReviewComment>> {
    read_review_comments(self.gh(), repository, number).await
  }

  pub(crate) async fn pull(&self, repository: &Repository, number: u64) -> Result<Pull> {
    read_pull(self.gh(), repository, number).await
  }

  pub(crate) async fn commit(&self, repository: &Repository, sha: &str) -> Result<GitCommit> {
    read_git_commit(self.gh(), repository, sha).await
  }

  pub(crate) async fn request_squash(
    &self,
    repository: &Repository,
    number: u64,
    head: &str,
  ) -> Result<MergeAdmission> {
    request_squash(self.gh(), repository, number, head).await
  }

  pub(crate) async fn wait_squash(
    &self,
    repository: &Repository,
    number: u64,
    head: Option<&str>,
    uuid: Uuid,
  ) -> Result<MergeOutcome> {
    wait_squash(self.gh(), repository, number, head, uuid).await
  }

  pub(crate) async fn merge_status(
    &self,
    repository: &Repository,
    number: u64,
    head: Option<&str>,
    uuid: Uuid,
  ) -> Result<Option<MergeOutcome>> {
    let endpoint = merge_status_endpoint(repository, number, head, uuid)?;
    read_merge_status(self.gh(), &endpoint, head, uuid).await
  }

  pub(crate) async fn pull_diff(&self, repository: &Repository, number: u64) -> Result<String> {
    read_patch(self.gh(), &pull_endpoint(repository, number)?).await
  }

  pub(crate) async fn diff(&self, repository: &Repository, base: &str, head: &str) -> Result<String> {
    read_diff(self.gh(), repository, base, head).await
  }

  pub(crate) async fn submit_review(
    &self,
    repository: &Repository,
    number: u64,
    head: &str,
    event: ReviewEvent,
    body: Option<&str>,
  ) -> Result<Review> {
    submit_review(self.gh(), repository, number, head, event, body).await
  }
}

pub(crate) fn validate_pull_text(title: &str, body: &str) -> Result<()> {
  ensure!(
    !title.trim().is_empty()
      && title.len() <= MAX_PULL_TITLE_BYTES
      && !title
        .chars()
        .any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')),
    "Pull request title must be one nonempty line of at most {MAX_PULL_TITLE_BYTES} bytes"
  );
  ensure!(
    body.len() <= MAX_PULL_BODY_BYTES
      && !body
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t')),
    "Pull request body must fit in {MAX_PULL_BODY_BYTES} bytes and use supported whitespace"
  );
  Ok(())
}

pub(crate) fn validate_review_body(event: ReviewEvent, body: Option<&str>) -> Result<()> {
  ensure!(
    matches!(event, ReviewEvent::Approve) || body.is_some_and(|body| !body.trim().is_empty()),
    "A comment or request for changes requires a review body"
  );
  ensure!(
    body.is_none_or(|body| body.len() <= MAX_REVIEW_BODY_BYTES && !body.contains('\0')),
    "Review body must fit in {MAX_REVIEW_BODY_BYTES} bytes and contain no NUL"
  );
  Ok(())
}

fn validate_pull_branch(branch: &str) -> Result<()> {
  ensure!(
    !branch.is_empty()
      && branch.len() <= MAX_PULL_BRANCH_BYTES
      && branch.bytes().all(|byte| byte.is_ascii_graphic() && byte != b':'),
    "Use a branch name in the verified GitHub repository"
  );
  Ok(())
}

async fn create_pull(
  gh: &OsStr,
  repository: &Repository,
  base_branch: &str,
  head_branch: &str,
  title: &str,
  body: &str,
) -> Result<CreatePull> {
  validate_pull_text(title, body)?;
  validate_pull_branch(base_branch)?;
  validate_pull_branch(head_branch)?;
  ensure!(
    base_branch != head_branch,
    "The pull request must use distinct branches"
  );
  let endpoint = pulls_endpoint(repository)?;
  let payload = serde_json::to_vec(&PullRequest {
    base: base_branch,
    head: head_branch,
    title,
    body,
  })?;
  let (status, data) = versioned_request(Gh::new(gh), "POST", &endpoint, Some(&payload)).await?;
  let (http_status, body) = split_http_response(&data)?;
  if matches!(http_status, 401 | 403 | 404) {
    let rejection: ForgeErrorResponse =
      serde_json::from_slice(body).map_err(|_| anyhow!("GitHub returned an invalid pull request response"))?;
    ensure!(
      !rejection.message.trim().is_empty(),
      "GitHub returned an invalid pull request response"
    );
    return Ok(CreatePull::Rejected(http_status));
  }
  ensure!(
    http_status == 201 && status.success(),
    "GitHub did not confirm pull request creation (HTTP {http_status})"
  );
  let receipt: PullReceipt =
    serde_json::from_slice(body).map_err(|_| anyhow!("GitHub returned an invalid pull request response"))?;
  ensure!(receipt.number > 0, "GitHub returned an invalid pull request number");
  Ok(CreatePull::Created(receipt.number))
}

async fn pull_candidates(gh: &OsStr, repository: &Repository, head_branch: &str) -> Result<Vec<PullCandidate>> {
  validate_pull_branch(head_branch)?;
  let endpoint = pulls_endpoint(repository)?;
  let owner = repository
    .full_name
    .split_once('/')
    .context("Expected a verified repository owner")?
    .0;
  let mut url = reqwest::Url::parse(&format!("https://api.github.com/{endpoint}"))?;
  url
    .query_pairs_mut()
    .append_pair("state", "all")
    .append_pair("head", &format!("{owner}:{head_branch}"))
    .append_pair("per_page", "100");
  let endpoint = format!("{endpoint}?{}", url.query().context("Missing pull request query")?);
  let bytes = read(Gh::new(gh), &endpoint, JSON_MEDIA, true, MAX_JSON_BYTES).await?;
  let pages: Vec<Vec<PullCandidate>> =
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("GitHub returned invalid pull request candidates"))?;
  ensure!(!pages.is_empty(), "GitHub returned an incomplete pull request list");
  let candidates: Vec<_> = pages.into_iter().flatten().collect();
  let mut seen = HashSet::new();
  for candidate in &candidates {
    ensure!(
      matches!(candidate.state.as_str(), "open" | "closed") && candidate.number > 0 && seen.insert(candidate.number),
      "GitHub returned inconsistent pull request candidates"
    );
    validate_commit(&candidate.base.sha)?;
    validate_commit(&candidate.head.sha)?;
  }
  Ok(candidates)
}

async fn submit_review(
  gh: Gh<'_>,
  repository: &Repository,
  number: u64,
  head: &str,
  event: ReviewEvent,
  body: Option<&str>,
) -> Result<Review> {
  validate_commit(head)?;
  validate_review_body(event, body)?;
  let endpoint = pull_write_endpoint(repository, number, "reviews")?;
  let payload = serde_json::to_vec(&ReviewRequest {
    commit_id: head,
    event,
    body,
  })?;
  let review: Review = versioned_json(gh, "POST", &endpoint, Some(&payload), 200)
    .await
    .context("GitHub review submission was not confirmed; inspect the PR reviews before retrying")?;
  ensure!(
    review.id > 0
      && review
        .commit_id
        .as_deref()
        .is_some_and(|commit| commit.eq_ignore_ascii_case(head))
      && review.state == event.submitted_state(),
    "GitHub returned an unexpected review receipt; inspect the PR reviews before retrying"
  );
  Ok(review)
}

async fn request_squash(gh: Gh<'_>, repository: &Repository, number: u64, head: &str) -> Result<MergeAdmission> {
  validate_commit(head)?;
  let endpoint = pull_write_endpoint(repository, number, "merge-async")?;
  let payload = serde_json::to_vec(&MergeRequest {
    sha: head,
    merge_method: SQUASH,
    merge_action: DIRECT_MERGE,
    bypass_rules: false,
  })?;
  let (status, data) = versioned_request(gh, "PUT", &endpoint, Some(&payload)).await?;
  let (http_status, body) = split_http_response(&data)?;
  if matches!(http_status, 401 | 403 | 404 | 422) {
    let rejection: ForgeErrorResponse =
      serde_json::from_slice(body).map_err(|_| anyhow!("GitHub returned an invalid merge response"))?;
    ensure!(
      !rejection.message.trim().is_empty(),
      "GitHub returned an invalid merge response"
    );
    return Ok(MergeAdmission::Rejected(http_status));
  }
  ensure!(
    matches!(http_status, 400 | 409) || (matches!(http_status, 200 | 202) && status.success()),
    "GitHub did not confirm the merge request (HTTP {http_status})"
  );
  let reply: AsyncMerge =
    serde_json::from_slice(body).map_err(|_| anyhow!("GitHub returned an invalid merge response"))?;
  match (http_status, reply) {
    (202, AsyncMerge::Pending(admission)) => {
      admission.verify(Some(head), None)?;
      Ok(MergeAdmission::Pending(admission.uuid))
    }
    (409, AsyncMerge::Pending(admission)) => {
      admission.verify(None, None)?;
      Ok(MergeAdmission::ExistingRequest(admission.uuid))
    }
    (200, AsyncMerge::Merged { sha }) => {
      validate_commit(&sha)?;
      Ok(MergeAdmission::AlreadyMerged(sha.to_ascii_lowercase()))
    }
    (200, AsyncMerge::Enqueued(result)) if !result.message.trim().is_empty() => Ok(MergeAdmission::Enqueued),
    (400, AsyncMerge::Failed(rejection)) if !rejection.message.trim().is_empty() => {
      Ok(MergeAdmission::Rejected(http_status))
    }
    _ => bail!("GitHub returned an unexpected merge response (HTTP {http_status})"),
  }
}

async fn wait_squash(
  gh: Gh<'_>,
  repository: &Repository,
  number: u64,
  head: Option<&str>,
  uuid: Uuid,
) -> Result<MergeOutcome> {
  let endpoint = merge_status_endpoint(repository, number, head, uuid)?;
  let poll = async {
    loop {
      if let Some(outcome) = read_merge_status(gh, &endpoint, head, uuid).await? {
        return Ok(outcome);
      }
      sleep(MERGE_POLL).await;
    }
  };
  timeout(MERGE_WAIT, poll)
    .await
    .context("Timed out waiting for the GitHub merge result")
    .and_then(|result| result)
    .with_context(|| format!("Inspect GitHub merge request {uuid} before retrying"))
}

fn merge_status_endpoint(repository: &Repository, number: u64, head: Option<&str>, uuid: Uuid) -> Result<String> {
  if let Some(head) = head {
    validate_commit(head)?;
  }
  ensure!(!uuid.is_nil(), "Expected a GitHub merge admission UUID");
  let endpoint = pull_write_endpoint(repository, number, "merge-async")?;
  Ok(format!("{endpoint}/{uuid}"))
}

async fn read_merge_status(gh: Gh<'_>, endpoint: &str, head: Option<&str>, uuid: Uuid) -> Result<Option<MergeOutcome>> {
  let response: AsyncMerge = versioned_json(gh, "GET", endpoint, None, 200).await?;
  let outcome = match response {
    AsyncMerge::Pending(current) => {
      current.verify(head, Some(uuid))?;
      return Ok(None);
    }
    AsyncMerge::Merged { sha } => {
      validate_commit(&sha)?;
      MergeOutcome::Merged(sha.to_ascii_lowercase())
    }
    AsyncMerge::Failed(result) if !result.message.trim().is_empty() => MergeOutcome::Failed,
    AsyncMerge::Enqueued(result) if !result.message.trim().is_empty() => MergeOutcome::Enqueued,
    _ => bail!("GitHub returned an invalid merge result"),
  };
  Ok(Some(outcome))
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

fn pulls_endpoint(repository: &Repository) -> Result<String> {
  ensure!(repository.id > 0, "expected a verified GitHub repository identity");
  repo_endpoint(repository, "pulls")
}

fn pull_write_endpoint(repository: &Repository, number: u64, route: &str) -> Result<String> {
  ensure!(repository.id > 0, "expected a verified GitHub repository identity");
  ensure!(number > 0, "PR number must be positive");
  repo_endpoint(repository, &format!("pulls/{number}/{route}"))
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

pub(crate) fn validate_commit(sha: &str) -> Result<()> {
  ensure!(
    sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()),
    "expected a full GitHub commit SHA"
  );
  Ok(())
}

async fn read_git_commit(gh: Gh<'_>, repository: &Repository, sha: &str) -> Result<GitCommit> {
  validate_commit(sha)?;
  ensure!(repository.id > 0, "expected a verified GitHub repository identity");
  let sha = sha.to_ascii_lowercase();
  let endpoint = repo_endpoint(repository, &format!("git/commits/{sha}"))?;
  let bytes = read(gh, &endpoint, JSON_MEDIA, false, MAX_JSON_BYTES).await?;
  let response: GitCommitResponse =
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("GitHub returned an invalid commit object"))?;
  validate_commit(&response.sha)?;
  ensure!(
    response.sha.eq_ignore_ascii_case(&sha),
    "GitHub returned a different commit from the one requested"
  );
  let mut parents = Vec::with_capacity(response.parents.len());
  for parent in response.parents {
    validate_commit(&parent.sha).context("GitHub returned an invalid commit parent")?;
    parents.push(parent.sha.to_ascii_lowercase());
  }
  Ok(GitCommit { sha, parents })
}

async fn read_json<T: DeserializeOwned>(endpoint: &str, paginate: bool) -> Result<T> {
  read_json_using(Gh::new(OsStr::new("gh")), endpoint, paginate).await
}

async fn read_json_using<T: DeserializeOwned>(gh: Gh<'_>, endpoint: &str, paginate: bool) -> Result<T> {
  let data = read(gh, endpoint, JSON_MEDIA, paginate, MAX_JSON_BYTES).await?;
  serde_json::from_slice(&data).with_context(|| format!("invalid GitHub response for {endpoint}"))
}

async fn read_repository(gh: Gh<'_>, remote_slug: &str) -> Result<Repository> {
  validate_repository(remote_slug)?;
  let repository: Repository = read_json_using(gh, &format!("repos/{remote_slug}"), false).await?;
  validate_repository(&repository.full_name)?;
  ensure!(repository.id != 0, "GitHub did not return a valid repository identity");
  Ok(repository)
}

fn pull_endpoint(repository: &Repository, number: u64) -> Result<String> {
  ensure!(number > 0, "PR number must be positive");
  repo_endpoint(repository, &format!("pulls/{number}"))
}

async fn read_pull(gh: Gh<'_>, repository: &Repository, number: u64) -> Result<Pull> {
  let pull: Pull = read_json_using(gh, &pull_endpoint(repository, number)?, false).await?;
  validate_commit(&pull.base.sha)?;
  validate_commit(&pull.head.sha)?;
  Ok(pull)
}

async fn read_diff(gh: Gh<'_>, repository: &Repository, base: &str, head: &str) -> Result<String> {
  validate_commit(base)?;
  validate_commit(head)?;
  read_patch(gh, &repo_endpoint(repository, &format!("compare/{base}...{head}"))?).await
}

async fn read_patch(gh: Gh<'_>, endpoint: &str) -> Result<String> {
  let diff = read(gh, endpoint, "application/vnd.github.diff", false, MAX_DIFF_BYTES).await?;
  String::from_utf8(diff).context("the commit diff response is not UTF-8")
}

async fn read_reviews(gh: Gh<'_>, repository: &Repository, number: u64) -> Result<Vec<Review>> {
  ensure!(number > 0, "PR number must be positive");
  let pages = read_json_using::<Vec<Vec<Review>>>(
    gh,
    &repo_endpoint(repository, &format!("pulls/{number}/reviews?per_page=100"))?,
    true,
  )
  .await?;
  ensure!(!pages.is_empty(), "GitHub returned an incomplete review list");
  let reviews: Vec<_> = pages.into_iter().flatten().collect();
  ensure!(
    reviews.iter().map(|review| review.id).collect::<HashSet<_>>().len() == reviews.len(),
    "GitHub review pages changed during the read"
  );
  Ok(reviews)
}

async fn read_review_comments(gh: Gh<'_>, repository: &Repository, number: u64) -> Result<Vec<ReviewComment>> {
  let endpoint = format!("{}/comments?per_page=100", pull_endpoint(repository, number)?);
  let data = read(gh, &endpoint, JSON_MEDIA, true, MAX_JSON_BYTES).await?;
  // A malformed field can contain private comment text. Return only the failure reason.
  let pages: Vec<Vec<ReviewComment>> =
    serde_json::from_slice(&data).map_err(|_| anyhow!("GitHub returned an invalid review comment list"))?;
  ensure!(!pages.is_empty(), "GitHub returned an incomplete review comment list");
  let comments: Vec<_> = pages.into_iter().flatten().collect();
  let mut ids = HashSet::with_capacity(comments.len());
  ensure!(
    comments.iter().all(|comment| comment.id > 0 && ids.insert(comment.id)),
    "GitHub returned invalid or repeated review comment IDs"
  );
  Ok(comments)
}

async fn read_viewer(gh: Gh<'_>) -> Result<(u64, Option<String>)> {
  let data = read(gh, "user", JSON_MEDIA, false, MAX_JSON_BYTES).await?;
  let actor: GitHubActor =
    serde_json::from_slice(&data).map_err(|_| anyhow!("GitHub returned an invalid authenticated user"))?;
  let id = actor
    .positive_id()
    .context("GitHub did not return a valid authenticated user ID")?;
  Ok((id, actor.login))
}

async fn read(gh: Gh<'_>, endpoint: &str, accept: &str, paginate: bool, limit: u64) -> Result<Vec<u8>> {
  let mut command = gh_command(gh, "GET", accept);
  if paginate {
    command.args(["--paginate", "--slurp"]);
  }
  command.arg(endpoint);
  let (status, bytes) = capture(command, None, limit).await?;
  ensure!(
    status.success(),
    "GitHub API request failed for {endpoint} ({status}); check gh auth status and repository access"
  );
  Ok(bytes)
}

async fn versioned_json<T: DeserializeOwned>(
  gh: Gh<'_>,
  method: &str,
  endpoint: &str,
  input: Option<&[u8]>,
  expected_status: u16,
) -> Result<T> {
  let (status, data) = versioned_request(gh, method, endpoint, input).await?;
  let (http_status, body) = split_http_response(&data)?;
  ensure!(
    http_status == expected_status && status.success(),
    "GitHub did not confirm the request (HTTP {http_status})"
  );
  serde_json::from_slice(body).map_err(|_| anyhow!("GitHub returned an invalid response"))
}

async fn versioned_request(
  gh: Gh<'_>,
  method: &str,
  endpoint: &str,
  input: Option<&[u8]>,
) -> Result<(ExitStatus, Vec<u8>)> {
  let mut command = gh_command(gh, method, JSON_MEDIA);
  command.args(["--include", "-H", API_VERSION]);
  if input.is_some() {
    command.args(["-H", "Content-Type: application/json", "--input", "-"]);
  }
  command.arg(endpoint);
  capture(command, input, MAX_WRITE_RESPONSE_BYTES).await
}

fn split_http_response(data: &[u8]) -> Result<(u16, &[u8])> {
  let mut lines = data.split_inclusive(|byte| *byte == b'\n');
  let first_line = lines.next().context("GitHub CLI did not return an HTTP status")?;
  ensure!(
    first_line.len() <= MAX_HTTP_HEADER_BYTES,
    "GitHub response headers exceed the size limit"
  );
  let mut status_fields = std::str::from_utf8(first_line)?.split_ascii_whitespace();
  ensure!(
    status_fields
      .next()
      .is_some_and(|protocol| protocol.starts_with("HTTP/")),
    "GitHub CLI did not return an HTTP status"
  );
  let status: u16 = status_fields
    .next()
    .and_then(|status| status.parse().ok())
    .filter(|status| (100..=599).contains(status))
    .context("GitHub CLI did not return a valid HTTP status code")?;
  let mut body_offset = first_line.len();
  for line in lines {
    body_offset += line.len();
    ensure!(
      body_offset <= MAX_HTTP_HEADER_BYTES,
      "GitHub response headers exceed the size limit"
    );
    if matches!(line, b"\n" | b"\r\n") {
      return Ok((status, &data[body_offset..]));
    }
  }
  bail!("GitHub CLI did not return a complete HTTP response")
}

fn gh_command(gh: Gh<'_>, method: &str, accept: &str) -> Command {
  let mut command = silent_gh(gh.executable);
  command.args([
    "api",
    "--hostname",
    "github.com",
    "--method",
    method,
    "-H",
    &format!("Accept: {accept}"),
  ]);
  if let Some(token) = gh.token {
    command.env("GH_TOKEN", token);
  }
  command
}

fn silent_gh(executable: &OsStr) -> Command {
  let mut command = Command::new(executable);
  command
    .env("GH_PROMPT_DISABLED", "1")
    .env("GH_PAGER", "cat")
    .env("NO_COLOR", "1")
    .env_remove("GH_DEBUG")
    .env_remove("GH_FORCE_TTY")
    .env_remove("CLICOLOR_FORCE")
    .stderr(Stdio::null());
  command
}

async fn capture(mut command: Command, input: Option<&[u8]>, limit: u64) -> Result<(ExitStatus, Vec<u8>)> {
  let mut child = command
    .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
    .stdout(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .map_err(GitHubCliNotStarted)?;
  let stdout = child.stdout.take().context("GitHub CLI did not open stdout")?;
  let stdin = child.stdin.take();
  let send = async move {
    if let Some(input) = input {
      let mut stdin = stdin.context("GitHub CLI did not open stdin")?;
      stdin.write_all(input).await?;
      stdin.shutdown().await?;
    }
    Ok::<(), anyhow::Error>(())
  };
  let read = async move {
    let mut bytes = Vec::new();
    stdout.take(limit + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() as u64 <= limit, "GitHub response exceeds the size limit");
    Ok::<Vec<u8>, anyhow::Error>(bytes)
  };
  let request = async {
    let ((), bytes) = tokio::try_join!(send, read)?;
    let status = child.wait().await?;
    Ok((status, bytes))
  };
  timeout(REQUEST_TIMEOUT, request)
    .await
    .context("timed out waiting for GitHub CLI")?
}

#[cfg(test)]
mod tests {
  use super::*;

  #[cfg(unix)]
  fn fake_gh(responses: &[(u16, serde_json::Value)]) -> Result<(tempfile::TempDir, std::path::PathBuf)> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir()?;
    let executable = fixture.path().join("gh");
    fs::write(
      &executable,
      r#"#!/bin/sh
fixture_dir=${0%/*}
call=1
while [ -e "$fixture_dir/$call.args" ]; do call=$((call + 1)); done
printf '%s\n' "$@" > "$fixture_dir/$call.args"
/bin/cat > "$fixture_dir/$call.input"
response="$fixture_dir/$call.body"
for argument do
  if [ "$argument" = --include ]; then response="$fixture_dir/$call.response"; fi
done
/bin/cat "$response"
exit "$(/bin/cat "$fixture_dir/$call.exit")"
"#,
    )?;
    fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
    for (index, (status, body)) in responses.iter().enumerate() {
      fs::write(fixture.path().join(format!("{}.body", index + 1)), body.to_string())?;
      fs::write(
        fixture.path().join(format!("{}.response", index + 1)),
        format!("HTTP/2.0 {status} Fixture\nContent-Type: application/json\r\n\r\n{body}"),
      )?;
      fs::write(
        fixture.path().join(format!("{}.exit", index + 1)),
        if (200..300).contains(status) { "0" } else { "1" },
      )?;
    }
    Ok((fixture, executable))
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn creates_a_pull_from_literal_stdin_and_classifies_only_valid_permission_rejections() -> Result<()> {
    use serde_json::json;
    use std::fs;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let title = "Fix the fixture à";
    let body = "Literal @file `{owner}` $(keep as text)\r\n\t<!-- fixture -->";
    let private = "FORGE_PRIVATE_RESPONSE";
    let permission = json!({ "message": private });
    let (fixture, gh) = fake_gh(&[
      (201, json!({ "number": 7 })),
      (401, permission.clone()),
      (403, permission.clone()),
      (404, permission.clone()),
      (422, permission),
      (201, json!({ "number": 0 })),
      (403, json!(private)),
      (201, json!({ "number": 9 })),
    ])?;
    fs::write(fixture.path().join("8.response"), private)?;
    let create = || create_pull(gh.as_os_str(), &repository, "dev", "worker/feature", title, body);
    assert_eq!(create().await?, CreatePull::Created(7));
    assert_eq!(create().await?, CreatePull::Rejected(401));
    assert_eq!(create().await?, CreatePull::Rejected(403));
    assert_eq!(create().await?, CreatePull::Rejected(404));
    for _ in 0..4 {
      let error = create().await.unwrap_err();
      assert!(!format!("{error:#}").contains(private));
    }
    assert!(
      create_pull(gh.as_os_str(), &repository, "dev", "other:feature", title, body)
        .await
        .is_err()
    );
    assert!(
      create_pull(gh.as_os_str(), &repository, "dev", "worker/feature", "two\nlines", body)
        .await
        .is_err()
    );
    assert!(!fixture.path().join("9.args").exists());

    let args = fs::read_to_string(fixture.path().join("1.args"))?;
    assert!(args.contains("--method\nPOST\n"));
    assert!(args.contains("--input\n-\nrepos/example/repo/pulls\n"));
    assert!(!args.contains(title));
    let input: serde_json::Value = serde_json::from_slice(&fs::read(fixture.path().join("1.input"))?)?;
    assert_eq!(
      input,
      json!({"title": title, "body": body, "base": "dev", "head": "worker/feature"})
    );
    Ok(())
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn lists_paginated_candidates_for_the_literal_branch_across_all_states() -> Result<()> {
    use serde_json::json;
    use std::fs;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let branch = "worker/fix&literal=value%";
    let base = "1".repeat(40);
    let head = "2".repeat(40);
    let marker = "<!-- fixture request -->";
    let candidate = |number, state, body: Option<&str>| {
      json!({ "number": number, "state": state, "body": body,
        "base": { "ref": "dev", "sha": base, "repo": repository },
        "head": { "ref": branch, "sha": head, "repo": repository },
      })
    };
    let earlier = candidate(5, "closed", None);
    let current = candidate(7, "open", Some(marker));
    let (fixture, gh) = fake_gh(&[
      (200, json!([[earlier], [current]])),
      (200, json!([[current], [current]])),
      (200, json!({"unexpected": marker})),
      (200, json!([[]])),
    ])?;
    let list = || pull_candidates(gh.as_os_str(), &repository, branch);
    let candidates = list().await?;
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].number, 5);
    assert_eq!(candidates[0].state, "closed");
    assert_eq!(candidates[1].body.as_deref(), Some(marker));
    assert_eq!(candidates[1].head.reference, branch);
    assert_eq!(candidates[1].head.repo.as_ref().map(|repo| repo.id), Some(1));
    assert_eq!(candidates[1].base.sha, base);
    assert!(list().await.is_err());
    let error = list().await.err().context("Malformed candidates were accepted")?;
    assert!(!format!("{error:#}").contains(marker));
    assert!(list().await?.is_empty());
    let args = fs::read_to_string(fixture.path().join("1.args"))?;
    assert!(args.contains("--method\nGET\n"));
    assert!(args.ends_with(concat!(
      "--paginate\n--slurp\nrepos/example/repo/pulls?state=all",
      "&head=example%3Aworker%2Ffix%26literal%3Dvalue%25&per_page=100\n"
    )));
    Ok(())
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn reads_paginated_review_comments_with_optional_anchors_and_private_errors() -> Result<()> {
    use serde_json::json;
    use std::fs;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let private = "PRIVATE_REVIEW_COMMENT à\n@other";
    let root = json!({
      "id": 3, "pull_request_review_id": 7, "path": "src/main.rs", "body": private,
      "commit_id": "b".repeat(40), "original_commit_id": "a".repeat(40),
      "line": 8, "original_line": 7, "start_line": 6, "original_start_line": 5,
      "side": "RIGHT", "start_side": "LEFT", "subject_type": "line", "user": {"login": "reviewer"}
    });
    let reply = json!({
      "id": 5, "in_reply_to_id": 3, "path": "src/main.rs", "body": "Reply", "side": "FUTURE_SIDE",
      "position": 4, "original_position": 2, "user": null, "line": null
    });
    let mut invalid = root.clone();
    invalid["line"] = json!(private);
    let (fixture, executable) = fake_gh(&[
      (200, json!([[root], [reply]])),
      (403, json!({"message": private})),
      (200, json!([[invalid]])),
      (200, json!([[root], [root]])),
      (200, json!([])),
      (200, json!([[]])),
    ])?;
    let gh = Gh::new(executable.as_os_str());
    let comments = read_review_comments(gh, &repository, 42).await?;
    assert_eq!(comments.iter().map(|comment| comment.id).collect::<Vec<_>>(), [3, 5]);
    assert_eq!(comments[0].body, private);
    assert_eq!(comments[0].author_login(), Some("reviewer"));
    assert_eq!(comments[0].original_line, Some(7));
    assert_eq!(comments[0].start_side, Some(ReviewCommentSide::Left));
    assert_eq!(comments[0].subject_type, Some(ReviewCommentSubject::Line));
    assert_eq!(comments[1].in_reply_to_id, Some(3));
    assert_eq!(comments[1].side, Some(ReviewCommentSide::Unknown));
    assert_eq!(comments[1].line, None);
    assert_eq!(comments[1].original_line, None);
    assert_eq!(comments[1].author_login(), None);
    let args = fs::read_to_string(fixture.path().join("1.args"))?;
    assert!(args.contains("--hostname\ngithub.com\n--method\nGET\n"));
    assert!(args.ends_with("--paginate\n--slurp\nrepos/example/repo/pulls/42/comments?per_page=100\n"));
    assert!(fs::read(fixture.path().join("1.input"))?.is_empty());
    for expected in [
      "check gh auth status",
      "invalid review comment list",
      "repeated",
      "incomplete",
    ] {
      let error = read_review_comments(gh, &repository, 42)
        .await
        .err()
        .context("an invalid review comment list was accepted")?;
      let error = format!("{error:#}");
      assert!(error.contains(expected));
      assert!(!error.contains(private));
    }
    assert!(read_review_comments(gh, &repository, 42).await?.is_empty());
    assert!(read_review_comments(gh, &repository, 0).await.is_err());
    assert!(!fixture.path().join("7.args").exists());
    Ok(())
  }

  #[test]
  fn validates_pull_text_before_any_request() {
    assert!(validate_pull_text("Valid title", "").is_ok());
    assert!(validate_pull_text(" ", "body").is_err());
    assert!(validate_pull_text("Unsafe\u{2028}title", "body").is_err());
    assert!(validate_pull_text("Title", "Body\0").is_err());
    assert!(validate_pull_text(&"x".repeat(MAX_PULL_TITLE_BYTES + 1), "").is_err());
    assert!(validate_pull_text("Title", &"x".repeat(MAX_PULL_BODY_BYTES + 1)).is_err());
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn reads_only_an_exact_git_commit_and_normalizes_its_parents() -> Result<()> {
    use serde_json::json;
    use std::fs;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let sha = "a".repeat(40);
    let private = "PRIVATE_FORGE_COMMIT_MESSAGE";
    let (fixture, gh) = fake_gh(&[
      (
        200,
        json!({"sha": sha.to_ascii_uppercase(), "parents": [{"sha": "C".repeat(40)}, {"sha": "b".repeat(40)}], "message": private}),
      ),
      (200, json!({"sha": sha, "parents": []})),
      (200, json!({"sha": "d".repeat(40), "parents": []})),
      (200, json!({"sha": sha, "parents": [{"sha": private}]})),
      (200, json!({"sha": sha, "message": private})),
      (404, json!({"message": private})),
    ])?;

    assert!(
      read_git_commit(Gh::new(gh.as_os_str()), &repository, "refs/heads/dev")
        .await
        .is_err()
    );
    assert!(!fixture.path().join("1.args").exists());
    assert_eq!(
      read_git_commit(Gh::new(gh.as_os_str()), &repository, &sha.to_ascii_uppercase()).await?,
      GitCommit {
        sha: sha.clone(),
        parents: vec!["c".repeat(40), "b".repeat(40)],
      }
    );
    let args = fs::read_to_string(fixture.path().join("1.args"))?;
    assert!(args.contains("--method\nGET\n"));
    assert!(!args.contains("--input"));
    assert!(!args.contains("--include"));
    assert!(!args.contains("--paginate"));
    assert!(args.ends_with(&format!("repos/example/repo/git/commits/{sha}\n")));
    assert!(
      read_git_commit(Gh::new(gh.as_os_str()), &repository, &sha)
        .await?
        .parents
        .is_empty()
    );
    for expected in [
      "different commit",
      "invalid commit parent",
      "invalid commit object",
      "request failed",
    ] {
      let error = read_git_commit(Gh::new(gh.as_os_str()), &repository, &sha)
        .await
        .unwrap_err();
      assert!(format!("{error:#}").contains(expected));
      assert!(!format!("{error:#}").contains(private));
    }
    assert!(!fixture.path().join("7.args").exists());
    Ok(())
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn submits_literal_review_body_on_stdin_and_rejects_an_unmatched_receipt() -> Result<()> {
    use serde_json::json;
    use std::fs;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let head = "1".repeat(40);
    let body = "Review à\n@- `{owner}` $(literal)";
    let receipt = json!({
      "id": 8, "commit_id": head, "state": "CHANGES_REQUESTED", "body": body,
      "html_url": "https://github.com/example/repo/pull/42#pullrequestreview-8"
    });
    let mut different = receipt.clone();
    different["commit_id"] = json!("2".repeat(40));
    let (fixture, gh) = fake_gh(&[(200, receipt), (200, different)])?;
    let review = submit_review(
      Gh::new(gh.as_os_str()),
      &repository,
      42,
      &head,
      ReviewEvent::RequestChanges,
      Some(body),
    )
    .await?;
    assert_eq!(review.id, 8);
    let args = fs::read_to_string(fixture.path().join("1.args"))?;
    assert!(args.contains("--method\nPOST\n"));
    assert!(args.contains("--input\n-\nrepos/example/repo/pulls/42/reviews\n"));
    assert!(!args.contains("$(literal)"));
    let input: serde_json::Value = serde_json::from_slice(&fs::read(fixture.path().join("1.input"))?)?;
    assert_eq!(
      input,
      json!({"commit_id": head, "event": "REQUEST_CHANGES", "body": body})
    );
    assert!(
      submit_review(
        Gh::new(gh.as_os_str()),
        &repository,
        42,
        &head,
        ReviewEvent::RequestChanges,
        Some(body)
      )
      .await
      .is_err()
    );
    assert!(!fixture.path().join("3.args").exists());
    Ok(())
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn reads_the_authenticated_github_user_id() -> Result<()> {
    use serde_json::json;
    use std::fs;

    let (fixture, gh) = fake_gh(&[
      (200, json!({"id": 71, "login": "example"})),
      (200, json!({"id": 0})),
      (200, json!({"login": "example"})),
      (200, json!({"id": "71"})),
      (401, json!({"message": "example private response"})),
    ])?;
    let gh = Gh::new(gh.as_os_str());
    assert_eq!(read_viewer(gh).await?, (71, Some("example".into())));
    let args = fs::read_to_string(fixture.path().join("1.args"))?;
    assert!(args.contains("--hostname\ngithub.com\n--method\nGET\n"));
    assert!(args.ends_with("\nuser\n"));
    assert!(fs::read(fixture.path().join("1.input"))?.is_empty());
    for _ in 0..4 {
      let error = read_viewer(gh).await.unwrap_err();
      assert!(!format!("{error:#}").contains("example"));
    }
    Ok(())
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn pins_the_same_github_credential_when_the_default_account_changes() -> Result<()> {
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let head = "1".repeat(40);
    let merge = "3".repeat(40);
    let admission = Uuid::new_v4();
    let receipt = json!({
      "id": 8, "commit_id": head, "state": "APPROVED", "body": "Approval", "user": {"id": 71},
      "html_url": "https://github.com/example/repo/pull/42#pullrequestreview-8"
    });
    let pull = json!({
      "number": 42, "title": "Test review", "html_url": "https://github.com/example/repo/pull/42",
      "state": "open", "draft": false, "merged": false,
      "base": {"sha": "2".repeat(40), "ref": "dev", "repo": {"id": 9, "full_name": "example/repo"}},
      "head": {"sha": head, "ref": "worker", "repo": {"id": 9, "full_name": "example/repo"}}
    });
    let (fixture, _) = fake_gh(&[
      (200, json!({"id": 71})),
      (200, json!({"id": 9, "full_name": "example/repo"})),
      (200, pull),
      (200, receipt.clone()),
      (200, json!([[receipt]])),
      (
        200,
        json!([[{"id": 3, "path": "src/main.rs", "body": "Private review note"}]]),
      ),
      (200, json!(null)),
      (200, json!(null)),
      (200, json!({"sha": merge, "parents": [{"sha": "2".repeat(40)}]})),
      (200, json!({"status": "merged", "details": {"sha": merge}})),
      (
        202,
        json!({"status": "pending", "details": {
          "uuid": admission, "merge_method": "squash", "merge_action": "direct_merge",
          "expected_head_sha": head, "bypass_rules": false
        }}),
      ),
      (200, json!({"status": "merged", "details": {"sha": merge}})),
    ])?;
    fs::write(fixture.path().join("7.body"), "current review diff\n")?;
    fs::write(fixture.path().join("8.body"), "retained commit diff\n")?;
    let path = fixture.path().join("account-aware-gh");
    fs::write(
      &path,
      r#"#!/bin/sh
set -eu
dir=${0%/*}
if [ "${1-}" = auth ]; then
  [ "$*" = 'auth token --hostname github.com' ]
  [ ! -e "$dir/active-account-changed" ]
  printf '%s\n' 'synthetic-reviewer-token'
  exit
fi
[ -z "${GH_DEBUG-}" ]
if [ "${GH_TOKEN-}" != 'synthetic-reviewer-token' ]; then
  printf '%s\n' '{"id":72}'
  exit
fi
case "$*" in
  *' user') : > "$dir/active-account-changed" ;;
  *) [ -f "$dir/active-account-changed" ] ;;
esac
exec "$dir/gh" "$@"
"#,
    )?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;

    let auth = ReviewAuth::connect_using(path.as_os_str()).await?;
    assert_eq!(auth.author_id(), 71);
    let repository = auth.repository("example/repo").await?;
    assert_eq!(repository.id, 9);
    let pull = auth.pull(&repository, 42).await?;
    assert_eq!(pull.head.sha, head);
    let review = auth
      .submit_review(&repository, 42, &head, ReviewEvent::Approve, Some("Approval"))
      .await?;
    assert_eq!(review.author_id(), Some(auth.author_id()));
    assert_eq!(auth.reviews(&repository, 42).await?[0].author_id(), Some(71));
    assert_eq!(
      auth.review_comments(&repository, 42).await?[0].body,
      "Private review note"
    );
    assert_eq!(auth.pull_diff(&repository, 42).await?, "current review diff\n");
    assert_eq!(
      auth.diff(&repository, &pull.base.sha, &head).await?,
      "retained commit diff\n"
    );
    assert_eq!(
      auth.commit(&repository, &merge).await?,
      GitCommit {
        sha: merge.clone(),
        parents: vec![pull.base.sha.clone()]
      }
    );
    assert_eq!(
      auth.merge_status(&repository, 42, Some(&head), admission).await?,
      Some(MergeOutcome::Merged(merge.clone()))
    );
    assert_eq!(
      auth.request_squash(&repository, 42, &head).await?,
      MergeAdmission::Pending(admission)
    );
    assert_eq!(
      auth.wait_squash(&repository, 42, Some(&head), admission).await?,
      MergeOutcome::Merged(merge.clone())
    );
    let commit = fs::read_to_string(fixture.path().join("9.args"))?;
    assert!(commit.contains("--method\nGET\n"));
    assert!(commit.ends_with(&format!("repos/example/repo/git/commits/{merge}\n")));
    let current = fs::read_to_string(fixture.path().join("7.args"))?;
    assert!(current.ends_with("Accept: application/vnd.github.diff\nrepos/example/repo/pulls/42\n"));
    let retained = fs::read_to_string(fixture.path().join("8.args"))?;
    assert!(retained.ends_with(&format!(
      "Accept: application/vnd.github.diff\nrepos/example/repo/compare/{}...{head}\n",
      pull.base.sha
    )));
    let squash = fs::read_to_string(fixture.path().join("11.args"))?;
    assert!(squash.contains("--method\nPUT\n"));
    assert!(squash.ends_with("repos/example/repo/pulls/42/merge-async\n"));
    assert_eq!(
      serde_json::from_slice::<serde_json::Value>(&fs::read(fixture.path().join("11.input"))?)?,
      json!({ "sha": head, "merge_method": "squash", "merge_action": "direct_merge", "bypass_rules": false })
    );
    let poll = fs::read_to_string(fixture.path().join("12.args"))?;
    assert!(poll.contains("--method\nGET\n"));
    assert!(poll.ends_with(&format!("repos/example/repo/pulls/42/merge-async/{admission}\n")));
    assert!(fs::read(fixture.path().join("12.input"))?.is_empty());
    for call in 1..=12 {
      let args = fs::read_to_string(fixture.path().join(format!("{call}.args")))?;
      assert!(!args.contains("synthetic-reviewer-token"));
    }
    assert!(!fixture.path().join("13.args").exists());
    Ok(())
  }

  #[test]
  fn keeps_review_evidence_private_and_preserves_the_visible_body() -> Result<()> {
    use serde_json::json;

    let request_id = Uuid::new_v4();
    let marker = format!("{REVIEW_MARKER_PREFIX}{request_id} -->");
    let note = "Review à\n";
    let marked = format!("{note}\n\n{marker}");
    let original = json!({
      "id": 9,
      "commit_id": "1".repeat(40),
      "state": "APPROVED",
      "body": note,
      "html_url": "https://github.com/example/repo/pull/42#pullrequestreview-9",
    });
    let mut wire = original.clone();
    wire["body"] = json!(marked);
    wire["user"] = json!({"id": 73, "login": "example"});
    let review: Review = serde_json::from_value(wire.clone())?;
    assert_eq!(review.author_id(), Some(73));
    assert_eq!(review.raw_body(), Some(marked.as_str()));
    assert_eq!(review.body(), Some(note));
    assert_eq!(serde_json::to_value(review)?, original);

    let invalid_marker = format!("{REVIEW_MARKER_PREFIX}invalid -->");
    let empty_note = format!("\n\n{marker}");
    let embedded_marker = format!("{marker}\nOther text");
    for (body, expected) in [
      (None, None),
      (Some(marker.as_str()), None),
      (Some(invalid_marker.as_str()), Some(invalid_marker.as_str())),
      (Some(empty_note.as_str()), Some("")),
      (Some(embedded_marker.as_str()), Some(embedded_marker.as_str())),
    ] {
      wire["body"] = json!(body);
      wire["user"] = json!(null);
      let review: Review = serde_json::from_value(wire.clone())?;
      assert_eq!(review.author_id(), None);
      assert_eq!(review.raw_body(), body);
      assert_eq!(review.body(), expected);
      assert_eq!(serde_json::to_value(review)?["body"], json!(expected));
    }
    let ordinary = serde_json::from_value::<Review>(original)?;
    assert_eq!(ordinary.author_id(), None);
    assert_eq!(ordinary.body(), Some(note));
    Ok(())
  }

  #[test]
  fn validates_review_body_before_submission() {
    assert!(validate_review_body(ReviewEvent::Approve, None).is_ok());
    assert!(validate_review_body(ReviewEvent::Comment, Some("\n   ")).is_err());
    assert!(validate_review_body(ReviewEvent::RequestChanges, None).is_err());
    assert!(validate_review_body(ReviewEvent::Approve, Some("NUL\0")).is_err());
    let body = "à".repeat(MAX_REVIEW_BODY_BYTES / 2);
    assert!(validate_review_body(ReviewEvent::Comment, Some(&body)).is_ok());
    assert!(validate_review_body(ReviewEvent::Comment, Some(&format!("{body}\n"))).is_err());
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn submits_one_rule_respecting_squash_request_and_polls_only_the_exact_admission() -> Result<()> {
    use serde_json::json;
    use std::fs;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let head = "1".repeat(40);
    let merged_sha = "2".repeat(40);
    let uuid = Uuid::new_v4();
    let pending = json!({"status": "pending", "details": {
      "uuid": uuid, "merge_method": "squash", "merge_action": "direct_merge",
      "expected_head_sha": head, "bypass_rules": false
    }});
    let merged = json!({"status": "merged", "details": {"sha": merged_sha}});
    let (fixture, gh) = fake_gh(&[(202, pending.clone()), (200, merged.clone())])?;
    assert_eq!(
      request_squash(Gh::new(gh.as_os_str()), &repository, 42, &head).await?,
      MergeAdmission::Pending(uuid)
    );
    assert!(!fixture.path().join("2.args").exists());
    let args = fs::read_to_string(fixture.path().join("1.args"))?;
    assert!(args.contains("--method\nPUT\n"));
    assert!(args.contains("--input\n-\nrepos/example/repo/pulls/42/merge-async\n"));
    let input: serde_json::Value = serde_json::from_slice(&fs::read(fixture.path().join("1.input"))?)?;
    assert_eq!(
      input,
      json!({"sha": head, "merge_method": "squash", "merge_action": "direct_merge", "bypass_rules": false})
    );
    assert_eq!(
      wait_squash(Gh::new(gh.as_os_str()), &repository, 42, Some(&head), uuid).await?,
      MergeOutcome::Merged(merged_sha.clone())
    );
    let poll = fs::read_to_string(fixture.path().join("2.args"))?;
    assert!(poll.contains("--method\nGET\n"));
    assert!(poll.ends_with(&format!("repos/example/repo/pulls/42/merge-async/{uuid}\n")));
    assert!(!fixture.path().join("3.args").exists());

    let mut bypass = pending.clone();
    bypass["details"]["bypass_rules"] = json!(true);
    let (fixture, gh) = fake_gh(&[(202, bypass), (200, merged.clone())])?;
    assert!(
      request_squash(Gh::new(gh.as_os_str()), &repository, 42, &head)
        .await
        .is_err()
    );
    assert!(!fixture.path().join("2.args").exists());

    let replacement = Uuid::new_v4();
    let (fixture, gh) = fake_gh(&[(200, pending), (200, merged)])?;
    assert!(
      wait_squash(Gh::new(gh.as_os_str()), &repository, 42, None, replacement)
        .await
        .is_err()
    );
    let poll = fs::read_to_string(fixture.path().join("1.args"))?;
    assert!(poll.ends_with(&format!("repos/example/repo/pulls/42/merge-async/{replacement}\n")));
    assert!(!fixture.path().join("2.args").exists());
    Ok(())
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn reads_merge_status_once_without_submitting_or_accepting_a_different_pending_admission() -> Result<()> {
    use serde_json::json;
    use std::fs;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let head = "a".repeat(40);
    let other_head = "b".repeat(40);
    let id = Uuid::new_v4();
    let other = Uuid::new_v4();
    let pending = json!({"status": "pending", "details": {
      "uuid": id, "merge_method": "squash", "merge_action": "direct_merge",
      "expected_head_sha": head, "bypass_rules": false
    }});
    let (fixture, gh) = fake_gh(&[(200, pending.clone()), (200, pending.clone()), (200, pending)])?;
    let auth = ReviewAuth {
      executable: gh.into_os_string(),
      token: "synthetic-reviewer-token".into(),
      author_id: 71,
      author_login: None,
    };

    assert!(
      auth
        .merge_status(&repository, 42, Some(&head), Uuid::nil())
        .await
        .is_err()
    );
    assert!(!fixture.path().join("1.args").exists());
    assert_eq!(auth.merge_status(&repository, 42, Some(&head), id).await?, None);
    assert!(!fixture.path().join("2.args").exists());
    let stale = auth
      .merge_status(&repository, 42, Some(&other_head), id)
      .await
      .unwrap_err();
    assert!(stale.to_string().contains("different merge options"));
    let wrong_admission = auth
      .merge_status(&repository, 42, Some(&head), other)
      .await
      .unwrap_err();
    assert!(
      wrong_admission
        .to_string()
        .contains("unexpected pending merge request ID")
    );

    for (call, expected) in [(1, id), (2, id), (3, other)] {
      let args = fs::read_to_string(fixture.path().join(format!("{call}.args")))?;
      assert!(args.contains("--method\nGET\n"));
      assert!(args.ends_with(&format!("repos/example/repo/pulls/42/merge-async/{expected}\n")));
      assert!(fs::read(fixture.path().join(format!("{call}.input")))?.is_empty());
    }
    assert!(!fixture.path().join("4.args").exists());
    Ok(())
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn observes_existing_merge_requests_without_claiming_their_options() -> Result<()> {
    use serde_json::json;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let head = "a".repeat(40);
    let sha = "b".repeat(40);
    let uuid = Uuid::new_v4();
    let other = Uuid::new_v4();
    let pending = json!({"status": "pending", "details": {
      "uuid": uuid, "merge_method": "squash", "merge_action": "direct_merge",
      "expected_head_sha": head, "bypass_rules": false
    }});
    let mut other_options = pending.clone();
    other_options["details"] = json!({
      "uuid": other, "merge_method": "rebase", "merge_action": "default",
      "expected_head_sha": "c".repeat(40), "bypass_rules": true
    });
    let mut invalid = pending.clone();
    invalid["details"]["uuid"] = json!(Uuid::nil());
    let (_fixture, gh) = fake_gh(&[
      (409, pending),
      (409, other_options.clone()),
      (409, invalid),
      (200, other_options.clone()),
      (200, other_options),
      (200, json!({"status": "merged", "details": {"sha": sha}})),
    ])?;

    let request = || request_squash(Gh::new(gh.as_os_str()), &repository, 42, &head);
    assert_eq!(request().await?, MergeAdmission::ExistingRequest(uuid));
    assert_eq!(request().await?, MergeAdmission::ExistingRequest(other));
    assert!(request().await.is_err());
    assert!(
      wait_squash(Gh::new(gh.as_os_str()), &repository, 42, Some(&head), other)
        .await
        .is_err()
    );
    assert_eq!(
      wait_squash(Gh::new(gh.as_os_str()), &repository, 42, None, other).await?,
      MergeOutcome::Merged(sha)
    );
    Ok(())
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn classifies_merge_responses_without_claiming_an_unconfirmed_write() -> Result<()> {
    use serde_json::json;

    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let head = "a".repeat(40);
    let private = "PRIVATE_FORGE_DETAILS";
    let api_error = json!({"message": private});
    let failed = json!({"status": "failed", "details": {"message": private}});
    let enqueued = json!({"status": "enqueued", "details": {"message": private}});
    let already_merged = json!({"status": "merged", "details": {"sha": "B".repeat(40), "message": private}});
    let (_fixture, gh) = fake_gh(&[
      (200, already_merged),
      (400, failed.clone()),
      (401, api_error.clone()),
      (403, api_error.clone()),
      (404, api_error.clone()),
      (422, api_error.clone()),
      (409, api_error.clone()),
      (400, api_error),
      (403, json!({"message": "  "})),
      (200, enqueued.clone()),
      (200, failed),
      (200, enqueued),
      (200, json!({"status": "failed", "details": {}})),
    ])?;
    let request = || request_squash(Gh::new(gh.as_os_str()), &repository, 42, &head);
    assert_eq!(request().await?, MergeAdmission::AlreadyMerged("b".repeat(40)));
    for status in [400, 401, 403, 404, 422] {
      assert_eq!(request().await?, MergeAdmission::Rejected(status));
    }
    for _ in 0..3 {
      let error = request().await.unwrap_err();
      assert!(!format!("{error:#}").contains(private));
    }
    assert_eq!(request().await?, MergeAdmission::Enqueued);
    let uuid = Uuid::new_v4();
    let wait = || wait_squash(Gh::new(gh.as_os_str()), &repository, 42, Some(&head), uuid);
    assert_eq!(wait().await?, MergeOutcome::Failed);
    assert_eq!(wait().await?, MergeOutcome::Enqueued);
    assert!(wait().await.is_err());
    Ok(())
  }

  #[tokio::test]
  async fn distinguishes_a_missing_gh_executable_from_an_uncertain_request() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let repository = Repository {
      id: 1,
      full_name: "example/repo".into(),
    };
    let gh = fixture.path().join("missing-gh");
    let error = request_squash(Gh::new(gh.as_os_str()), &repository, 42, &"a".repeat(40))
      .await
      .unwrap_err();
    assert_eq!(error.to_string(), "could not launch GitHub CLI");
    assert!(error.is::<GitHubCliNotStarted>());
    Ok(())
  }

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
