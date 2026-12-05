use std::{
  fs::{self, File},
  io::{self, Write},
  path::{Path, PathBuf},
  time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokn_session_storage::{acquire_private_lock, read_private_json, try_acquire_private_lock, update_private_json};
use uuid::Uuid;

use crate::forge::{
  GitHubCliNotStarted, REVIEW_MARKER_PREFIX, Review, ReviewAuth, ReviewEvent, validate_commit, validate_review_body,
};
use crate::{print_json, print_line};

use super::super::{
  Command, Credential, Reply,
  reviews::{ReportedReviewDecision, ReviewDecision, ReviewDecisionInput},
  transport::retryable_project_read,
  workspace::workspace_review_auth,
};
use super::{
  ProjectReview, ReviewActionSelection, ReviewJobs, ReviewReadError, SharedReviewLink, cli, forge_link,
  read_review_pull, resolve_review_link, selected, verify_review_selection, verify_selected_pull,
};

const VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 8 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Intent {
  version: u32,
  request_id: Uuid,
  job: Uuid,
  link: SharedReviewLink,
  epoch: u64,
  base_sha: String,
  head_sha: String,
  event: ReviewEvent,
  author: u64,
  body_digest: [u8; 32],
  created_at_ms: u64,
  phase: Phase,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  workspace_profile: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Phase {
  Unknown,
  NotSent,
  Submitted { review_id: u64 },
}

pub(in crate::project) enum WorkspaceApprovalStatus {
  Unknown,
  NotSent,
  Approved(u64),
}

struct NewReview<'a> {
  job: Uuid,
  revision: (&'a str, &'a str),
  event: ReviewEvent,
  body: &'a str,
  id: Uuid,
  selection: Option<ReviewActionSelection<'a>>,
}

#[derive(Serialize)]
struct Summary<'a> {
  request_id: Uuid,
  job: Uuid,
  repository: &'a str,
  pull_number: u64,
  epoch: u64,
  base_sha: &'a str,
  head_sha: &'a str,
  event: ReviewEvent,
  status: &'static str,
  review_id: Option<u64>,
  historical: Option<bool>,
  created_at_ms: u64,
}

impl Intent {
  fn matches_approval(&self, selection: ReviewActionSelection<'_>) -> bool {
    self.workspace_profile == Some(selection.profile_scope)
      && self.event == ReviewEvent::Approve
      && self.job == selection.job
      && self.epoch == selection.epoch
      && self.base_sha == selection.base
      && self.head_sha == selection.head
      && &self.link == selection.link
  }

  fn summary(&self, historical: Option<bool>) -> Summary<'_> {
    let (status, review_id) = match self.phase {
      Phase::Unknown => ("unknown", None),
      Phase::NotSent => ("not_sent", None),
      Phase::Submitted { review_id } => ("submitted", Some(review_id)),
    };
    Summary {
      request_id: self.request_id,
      job: self.job,
      repository: &self.link.repository,
      pull_number: self.link.number,
      epoch: self.epoch,
      base_sha: &self.base_sha,
      head_sha: &self.head_sha,
      event: self.event,
      status,
      review_id,
      historical,
      created_at_ms: self.created_at_ms,
    }
  }

  fn verify_input(&self, revision: (&str, &str), event: ReviewEvent, body: &str) -> Result<()> {
    ensure!(
      self.base_sha == revision.0
        && self.head_sha == revision.1
        && self.event == event
        && self.body_digest == body_digest(body),
      "This review request already has a different revision, event, or body"
    );
    Ok(())
  }

  fn verify_author(&self, author: u64) -> Result<()> {
    ensure!(
      self.author == author,
      "Switch to the original GitHub account to inspect this review request"
    );
    Ok(())
  }

  fn matches(&self, review: &Review) -> bool {
    review.id > 0
      && review.author_id() == Some(self.author)
      && review
        .commit_id
        .as_deref()
        .is_some_and(|commit| commit == self.head_sha)
      && review.state == self.event.submitted_state()
      && review
        .raw_body()
        .is_some_and(|body| body_digest(body) == self.body_digest)
  }

  fn match_readback(&self, reviews: Vec<Review>) -> Result<Option<Review>> {
    let mut matches = reviews.into_iter().filter(|review| self.matches(review));
    let Some(review) = matches.next() else {
      return Ok(None);
    };
    ensure!(
      matches.next().is_none(),
      "GitHub returned more than one matching review"
    );
    if let Phase::Submitted { review_id } = self.phase {
      ensure!(
        review_id == review.id,
        "GitHub returned a different review ID for this request"
      );
    }
    Ok(Some(review))
  }

  async fn readback(&self, auth: &ReviewAuth) -> Result<Option<Review>> {
    let link = forge_link(&self.link);
    let repository = auth.repository(&link.repository.full_name).await?;
    ensure!(
      repository.id == link.repository.id,
      "The original review belongs to a different GitHub repository"
    );
    let reviews = auth.reviews(&repository, link.number).await?;
    self.match_readback(reviews)
  }

  fn shared_decision(&self) -> Result<ReviewDecision> {
    match self.event {
      ReviewEvent::Approve => Ok(ReviewDecision::Approved),
      ReviewEvent::RequestChanges => Ok(ReviewDecision::ChangesRequested),
      ReviewEvent::Comment => anyhow::bail!("Only a submitted approval or request for changes can be shared"),
    }
  }

  async fn confirm_decision_submission<F: Future<Output = Result<Option<Review>>> + Send>(
    &mut self,
    store: &Store,
    author: u64,
    readback: impl FnOnce(Intent) -> F + Send,
  ) -> Result<()> {
    self.verify_author(author)?;
    match self.phase {
      Phase::Submitted { review_id } if review_id > 0 => Ok(()),
      Phase::Submitted { .. } => anyhow::bail!("The saved GitHub review submission is invalid"),
      Phase::NotSent => anyhow::bail!("The original GitHub review was not sent"),
      Phase::Unknown => {
        let review = readback(self.clone())
          .await?
          .context("GitHub has no confirmed match for the original review request")?;
        ensure!(
          self.matches(&review),
          "GitHub did not confirm the original review submission"
        );
        store.set_phase(self, Phase::Submitted { review_id: review.id })
      }
    }
  }

  fn decision_report(&self, credential: &Credential, decision: ReviewDecision) -> ReviewDecisionInput {
    ReviewDecisionInput {
      id: decision_report_id(credential, self.job, self.request_id),
      epoch: self.epoch,
      base_sha: self.base_sha.clone(),
      head_sha: self.head_sha.clone(),
      decision,
    }
  }
}

impl ReviewJobs<'_> {
  pub(in crate::project) async fn submit(
    &self,
    root: &Path,
    job: Uuid,
    revision: (&str, &str),
    event: ReviewEvent,
    note: Option<&str>,
    request_id: Option<Uuid>,
  ) -> Result<Review> {
    validate_commit(revision.0)?;
    validate_commit(revision.1)?;
    let store = self.review_action_store(root)?;
    let id = request_id.unwrap_or_else(Uuid::new_v4);
    ensure!(!id.is_nil(), "A review request ID cannot be nil");
    let body = marked_body(id, event, note)?;

    if request_id.is_some() {
      // A supplied ID grants only readback of an existing local intent.
      let initial = store.find(job, id)?;
      self.read_existing_review(job).await?;
      let auth = ReviewAuth::connect().await?;
      initial.verify_author(auth.author_id())?;
      initial.verify_input(revision, event, &body)?;
      let _operation = store.lock(id)?;
      let mut record = store.find(job, id)?;
      ensure!(record.phase != Phase::NotSent, "The original review was not sent");
      let review = record
        .readback(&auth)
        .await?
        .with_context(|| format!("GitHub has no confirmed match for review request {id}"))?;
      store.set_phase(&mut record, Phase::Submitted { review_id: review.id })?;
      return Ok(review);
    }

    let view = self.current(job).await?;
    selected(&view, revision.0, revision.1)?;
    let auth = ReviewAuth::connect().await?;
    self
      .submit_new_review(
        &store,
        NewReview {
          job,
          revision,
          event,
          body: &body,
          id,
          selection: None,
        },
        view,
        &auth,
      )
      .await
  }

  pub(in crate::project) async fn submit_pinned_approval(
    &self,
    root: &Path,
    selection: ReviewActionSelection<'_>,
    id: Uuid,
    auth: &ReviewAuth,
  ) -> Result<(u64, bool)> {
    let store = self.review_action_store(root)?;
    let _pin_operation = store
      .try_approval_lock(selection.job, selection.epoch)?
      .context(super::ReviewActionUnconfirmed)?;
    let body = marked_body(id, ReviewEvent::Approve, None)?;
    let view = self.current(selection.job).await?;
    selection.verify(&view)?;
    store.check_new_approval(selection, auth.author_id())?;
    let review = self
      .submit_new_review(
        &store,
        NewReview {
          job: selection.job,
          revision: (selection.base, selection.head),
          event: ReviewEvent::Approve,
          body: &body,
          id,
          selection: Some(selection),
        },
        view,
        auth,
      )
      .await?;
    let published = self
      .share_decision_using(root, selection.job, id, Some(auth))
      .await
      .is_ok();
    Ok((review.id, published))
  }

  async fn submit_new_review(
    &self,
    store: &Store,
    input: NewReview<'_>,
    view: ProjectReview,
    auth: &ReviewAuth,
  ) -> Result<Review> {
    let NewReview {
      job,
      revision,
      event,
      body,
      id,
      selection,
    } = input;
    let evidence = if let Some(selection) = selection {
      selection.verify(&view)?
    } else {
      selected(&view, revision.0, revision.1)?
    };
    let link = resolve_review_link(auth, &view.link)
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    let pull = read_review_pull(auth, &link)
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    verify_selected_pull(&pull, evidence).context(ReviewReadError::Changed)?;
    let latest = self.current(job).await?;
    verify_review_selection(&view, &latest, revision.0, revision.1).context(ReviewReadError::Changed)?;
    let _operation = store.lock(id)?;
    let mut record = Intent {
      version: VERSION,
      request_id: id,
      job,
      link: latest.link,
      epoch: latest.epoch,
      base_sha: revision.0.into(),
      head_sha: revision.1.into(),
      event,
      author: auth.author_id(),
      body_digest: body_digest(body),
      created_at_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis().try_into()?,
      phase: Phase::Unknown,
      workspace_profile: selection.map(|selection| selection.profile_scope),
    };
    store.save(None, &record)?;
    if selection.is_none() {
      let _ = writeln!(io::stderr().lock(), "GitHub review request {id}");
    }
    let result = auth
      .submit_review(&link.repository, link.number, revision.1, event, Some(body))
      .await;
    let review = match result {
      Ok(review) => review,
      Err(error) => {
        if error.is::<GitHubCliNotStarted>() {
          store.set_phase(&mut record, Phase::NotSent)?;
        }
        return Err(error).with_context(|| format!("Inspect review request {id} with review-action-status"));
      }
    };
    ensure!(
      record.matches(&review),
      "GitHub did not confirm the exact review request {id}; inspect it with review-action-status"
    );
    store
      .set_phase(&mut record, Phase::Submitted { review_id: review.id })
      .with_context(|| format!("Inspect review request {id} with review-action-status"))?;
    Ok(review)
  }

  pub(in crate::project) async fn pinned_approval_status(
    &self,
    root: &Path,
    selection: ReviewActionSelection<'_>,
    request_id: Option<Uuid>,
  ) -> Result<Option<(Uuid, WorkspaceApprovalStatus)>> {
    let store = self.review_action_store(root)?;
    let mut records = match request_id {
      Some(id) => store.read(id)?.into_iter().collect(),
      None => store.list(selection.job)?,
    };
    records.retain(|record| record.matches_approval(selection));
    if records.is_empty() {
      return Ok(None);
    }
    let auth = workspace_review_auth()
      .await
      .context(ReviewReadError::ForgeUnavailable)?;
    if request_id.is_some() && records[0].author != auth.author_id() {
      return Err(super::ReviewActionAccountChanged.into());
    }
    let Some(mut record) = records.into_iter().find(|record| record.author == auth.author_id()) else {
      return Ok(None);
    };
    let id = record.request_id;
    if record.phase == Phase::Unknown
      && let Some(_operation) = store.try_lock(id)?
    {
      record = store.find(selection.job, id)?;
      if record.matches_approval(selection)
        && record.author == auth.author_id()
        && record.phase == Phase::Unknown
        && let Ok(Some(review)) = record.readback(&auth).await
      {
        store.set_phase(&mut record, Phase::Submitted { review_id: review.id })?;
      }
    }
    let status = match record.phase {
      Phase::Unknown => WorkspaceApprovalStatus::Unknown,
      Phase::NotSent => WorkspaceApprovalStatus::NotSent,
      Phase::Submitted { review_id } => WorkspaceApprovalStatus::Approved(review_id),
    };
    Ok(Some((id, status)))
  }

  pub(in crate::project) async fn action_status(
    &self,
    root: &Path,
    job: Uuid,
    request_id: Option<Uuid>,
    json: bool,
  ) -> Result<()> {
    let store = self.review_action_store(root)?;
    let Some(id) = request_id else {
      let mut records = store.list(job)?;
      if !records.is_empty() {
        self.read_existing_review(job).await?;
        let author = ReviewAuth::connect().await?.author_id();
        records.retain(|record| record.author == author);
      }
      let summaries: Vec<_> = records.iter().map(|record| record.summary(None)).collect();
      return if json {
        print_json(&summaries)
      } else if summaries.is_empty() {
        print_line(format_args!(
          "No private GitHub review requests recorded for this job and account"
        ))
      } else {
        for summary in summaries {
          print_action(&summary)?;
        }
        Ok(())
      };
    };
    ensure!(!id.is_nil(), "A review request ID cannot be nil");
    let mut record = store.find(job, id)?;
    let current = self.read_existing_review(job).await?;
    let auth = ReviewAuth::connect().await?;
    record.verify_author(auth.author_id())?;
    if record.phase == Phase::Unknown
      && let Some(_operation) = store.try_lock(id)?
    {
      record = store.find(job, id)?;
      if record.phase == Phase::Unknown
        && let Ok(Some(review)) = record.readback(&auth).await
      {
        store.set_phase(&mut record, Phase::Submitted { review_id: review.id })?;
      }
    }
    let historical = match current {
      Some(view) if view.epoch != record.epoch || view.link != record.link => Some(true),
      Some(view) => forge_link(&view.link)
        .current()
        .await
        .ok()
        .map(|pull| pull.base.sha != record.base_sha || pull.head.sha != record.head_sha),
      None => None,
    };
    let summary = record.summary(historical);
    if json {
      print_json(&summary)
    } else {
      print_action(&summary)
    }
  }

  pub(in crate::project) async fn share_decision(
    &self,
    root: &Path,
    job: Uuid,
    request_id: Uuid,
  ) -> Result<ReportedReviewDecision> {
    self.share_decision_using(root, job, request_id, None).await
  }

  async fn share_decision_using(
    &self,
    root: &Path,
    job: Uuid,
    request_id: Uuid,
    provided_auth: Option<&ReviewAuth>,
  ) -> Result<ReportedReviewDecision> {
    ensure!(!request_id.is_nil(), "A review request ID cannot be nil");
    let store = self.review_action_store(root)?;
    let input = {
      store.find(job, request_id)?;
      let _operation = store.lock(request_id)?;
      let mut record = store.find(job, request_id)?;
      let decision = record.shared_decision()?;
      ensure!(
        record.phase != Phase::NotSent,
        "The original GitHub review was not sent"
      );
      let view = self.current(job).await?;
      ensure!(
        view.link == record.link,
        "The saved review belongs to a different linked pull request"
      );
      let cli_auth;
      let auth = match provided_auth {
        Some(auth) => auth,
        None => {
          cli_auth = ReviewAuth::connect().await?;
          &cli_auth
        }
      };
      record
        .confirm_decision_submission(
          &store,
          auth.author_id(),
          |record| async move { record.readback(auth).await },
        )
        .await?;
      record.decision_report(self.credential, decision)
    };

    // The original epoch is still meaningful after the live PR moves. The host checks it when it records the report.
    let reply = self
      .client
      .command(
        Some(self.credential),
        Command::ReportReviewDecision {
          job,
          input: input.clone(),
        },
      )
      .await;
    let reply = match reply {
      Err(error) if retryable_project_read(&error) => {
        return Err(error)
          .context("The GitHub submission is confirmed. Retry share-review-decision to check its project report");
      }
      result => result?,
    };
    let Reply::ReportedReviewDecision(report) = reply else {
      anyhow::bail!("Unexpected review decision response from the Swarm project host");
    };
    ensure!(
      matches_decision_report(&report, self.credential.member_id, job, &input),
      "The project host returned a different review decision report"
    );
    Ok(report)
  }

  async fn read_existing_review(&self, job: Uuid) -> Result<Option<ProjectReview>> {
    match self.linked(job).await {
      Err(error) if retryable_project_read(&error) => Ok(None),
      result => result,
    }
  }

  fn review_action_store(&self, root: &Path) -> Result<Store> {
    Ok(Store {
      directory: cli::private_path(&root.join("review-actions"))?
        .join(self.credential.project_id.to_string())
        .join(self.credential.member_id.to_string()),
    })
  }
}

fn decision_report_id(credential: &Credential, job: Uuid, request: Uuid) -> Uuid {
  let mut key = blake3::Hasher::new_derive_key("tokn swarm public review decision alias v1");
  key.update(credential.digest().as_bytes());
  key.update(job.as_bytes());
  key.update(request.as_bytes());
  let mut id = [0; 16];
  id.copy_from_slice(&key.finalize().as_bytes()[..16]);
  uuid::Builder::from_custom_bytes(id).into_uuid()
}

fn matches_decision_report(
  report: &ReportedReviewDecision,
  reporter: Uuid,
  job: Uuid,
  input: &ReviewDecisionInput,
) -> bool {
  report.id == input.id
    && report.job == job
    && report.reported_by == reporter
    && report.epoch == input.epoch
    && report.base_sha == input.base_sha
    && report.head_sha == input.head_sha
    && report.decision == input.decision
}

fn print_action(summary: &Summary<'_>) -> Result<()> {
  let selection = match summary.historical {
    Some(true) => "previous revision",
    Some(false) => "current revision",
    None => "current revision unconfirmed",
  };
  print_line(format_args!(
    "{}  {}  {:?}  {}#{}  base {}  head {}  {}",
    summary.request_id,
    summary.status,
    summary.event,
    summary.repository,
    summary.pull_number,
    summary.base_sha,
    summary.head_sha,
    selection
  ))?;
  if let Some(review_id) = summary.review_id {
    print_line(format_args!("GitHub review {review_id}"))?;
  }
  Ok(())
}

fn marked_body(request_id: Uuid, event: ReviewEvent, note: Option<&str>) -> Result<String> {
  validate_review_body(event, note)?;
  ensure!(
    note.is_none_or(|note| !note.contains(REVIEW_MARKER_PREFIX)),
    "Review body contains a reserved Swarm review marker"
  );
  let marker = format!("{REVIEW_MARKER_PREFIX}{request_id} -->");
  let body = match note {
    Some(note) => format!("{note}\n\n{marker}"),
    None => marker,
  };
  validate_review_body(event, Some(&body))?;
  Ok(body)
}

fn body_digest(body: &str) -> [u8; 32] {
  blake3::derive_key("tokn swarm review action body v1", body.as_bytes())
}

struct Store {
  directory: PathBuf,
}

struct Operation(File);

impl Drop for Operation {
  fn drop(&mut self) {
    let _ = self.0.unlock();
  }
}

impl Store {
  fn path(&self, id: Uuid) -> PathBuf {
    self.directory.join(format!("{id}.json"))
  }

  fn lock(&self, id: Uuid) -> Result<Operation> {
    acquire_private_lock(&self.path(id).with_extension("operation.lock"))
      .map(Operation)
      .map_err(anyhow::Error::msg)
  }

  fn try_lock(&self, id: Uuid) -> Result<Option<Operation>> {
    try_acquire_private_lock(&self.path(id).with_extension("operation.lock"))
      .map(|file| file.map(Operation))
      .map_err(anyhow::Error::msg)
  }

  fn try_approval_lock(&self, job: Uuid, epoch: u64) -> Result<Option<Operation>> {
    let lock = self.directory.join(format!("{job}-{epoch}.approval.lock"));
    try_acquire_private_lock(&lock)
      .map(|file| file.map(Operation))
      .map_err(anyhow::Error::msg)
  }

  fn check_new_approval(&self, selection: ReviewActionSelection<'_>, author: u64) -> Result<()> {
    for intent in self.list(selection.job)? {
      if intent.author == author && intent.matches_approval(selection) {
        match intent.phase {
          Phase::Unknown => anyhow::bail!(super::ReviewActionUnconfirmed),
          Phase::Submitted { .. } => anyhow::bail!("An approval is already recorded for this review revision"),
          Phase::NotSent => {}
        }
      }
    }
    Ok(())
  }

  fn read(&self, id: Uuid) -> Result<Option<Intent>> {
    let record: Option<Intent> = read_private_json(&self.path(id), MAX_RECORD_BYTES).map_err(anyhow::Error::msg)?;
    ensure!(
      record
        .as_ref()
        .is_none_or(|record| record.version == VERSION && record.request_id == id),
      "The private review record does not match its request"
    );
    Ok(record)
  }

  fn find(&self, job: Uuid, id: Uuid) -> Result<Intent> {
    self
      .read(id)?
      .filter(|record| record.job == job)
      .context("No private review request matches this ID and job")
  }

  fn list(&self, job: Uuid) -> Result<Vec<Intent>> {
    let entries = match fs::read_dir(&self.directory) {
      Ok(entries) => entries,
      Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
      Err(error) => return Err(error.into()),
    };
    let mut records = Vec::new();
    for entry in entries {
      let path = entry?.path();
      if path.extension().is_some_and(|extension| extension == "json")
        && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
        && let Ok(id) = Uuid::parse_str(stem)
        && let Some(record) = self.read(id)?
        && record.job == job
      {
        records.push(record);
      }
    }
    records.sort_unstable_by_key(|record| std::cmp::Reverse((record.created_at_ms, record.request_id)));
    Ok(records)
  }

  fn save(&self, previous: Option<&Intent>, record: &Intent) -> Result<()> {
    update_private_json(
      &self.path(record.request_id),
      MAX_RECORD_BYTES,
      |current: Option<Intent>| {
        if current.as_ref() != previous {
          return Err("The private review receipt changed during this operation".into());
        }
        Ok(record.clone())
      },
    )
    .map(|_| ())
    .map_err(anyhow::Error::msg)
  }

  fn set_phase(&self, record: &mut Intent, phase: Phase) -> Result<()> {
    if record.phase != phase {
      ensure!(
        record.phase == Phase::Unknown,
        "The original review already has a different outcome"
      );
      let updated = Intent {
        phase,
        ..record.clone()
      };
      self.save(Some(record), &updated)?;
      *record = updated;
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const BODY: &str = "Synthetic note for the reviewed revision.";

  fn intent() -> (Intent, String) {
    let request_id = Uuid::new_v4();
    let event = ReviewEvent::Comment;
    let body = marked_body(request_id, event, Some(BODY)).unwrap();
    (
      Intent {
        version: VERSION,
        request_id,
        job: Uuid::new_v4(),
        link: SharedReviewLink {
          repository_id: 42,
          repository: "fixture-owner/reviews".into(),
          number: 7,
          base_branch: "dev".into(),
          head_branch: "feature".into(),
        },
        epoch: 1,
        base_sha: BASE.into(),
        head_sha: HEAD.into(),
        event,
        author: 102,
        body_digest: body_digest(&body),
        created_at_ms: 1,
        phase: Phase::Unknown,
        workspace_profile: None,
      },
      body,
    )
  }

  #[test]
  fn workspace_approval_receipt_requires_exact_review_and_saved_profile() {
    let (mut intent, _) = intent();
    intent.event = ReviewEvent::Approve;
    let link = intent.link.clone();
    let mut selection = ReviewActionSelection {
      job: intent.job,
      epoch: intent.epoch,
      base: BASE,
      head: HEAD,
      link: &link,
      profile_scope: [1; 32],
    };
    assert!(!intent.matches_approval(selection));
    intent.workspace_profile = Some(selection.profile_scope);
    assert!(intent.matches_approval(selection));
    assert!(!intent.matches_approval(ReviewActionSelection {
      epoch: selection.epoch + 1,
      ..selection
    }));
    selection.profile_scope = [2; 32];
    assert!(!intent.matches_approval(selection));
  }

  #[test]
  fn only_an_explicitly_unsent_approval_allows_a_new_request_for_the_same_pin() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store {
      directory: directory.path().to_owned(),
    };
    let (mut intent, _) = intent();
    intent.event = ReviewEvent::Approve;
    intent.workspace_profile = Some([1; 32]);
    let link = intent.link.clone();
    let selection = ReviewActionSelection {
      job: intent.job,
      epoch: intent.epoch,
      base: BASE,
      head: HEAD,
      link: &link,
      profile_scope: [1; 32],
    };
    store.save(None, &intent)?;
    assert!(
      store
        .check_new_approval(selection, intent.author)
        .unwrap_err()
        .is::<super::super::ReviewActionUnconfirmed>()
    );
    store.set_phase(&mut intent, Phase::NotSent)?;
    store.check_new_approval(selection, intent.author)?;
    let second = Intent {
      request_id: Uuid::new_v4(),
      phase: Phase::Submitted { review_id: 5 },
      ..intent
    };
    store.save(None, &second)?;
    assert!(store.check_new_approval(selection, second.author).is_err());
    store.check_new_approval(selection, second.author + 1)?;
    Ok(())
  }

  fn review(id: u64, head: &str, state: &str, author: u64, body: &str) -> Review {
    serde_json::from_value(json!({
      "id": id,
      "commit_id": head,
      "state": state,
      "user": { "id": author },
      "body": body,
      "html_url": "https://example.invalid/fixture-review"
    }))
    .unwrap()
  }

  #[test]
  fn rejects_a_different_request_body_event_revision_or_account() {
    let (saved, body) = intent();
    assert!(saved.verify_input((BASE, HEAD), ReviewEvent::Comment, &body).is_ok());
    assert!(saved.verify_input((HEAD, HEAD), ReviewEvent::Comment, &body).is_err());
    assert!(saved.verify_input((BASE, BASE), ReviewEvent::Comment, &body).is_err());
    assert!(saved.verify_input((BASE, HEAD), ReviewEvent::Approve, &body).is_err());
    assert!(saved.verify_input((BASE, HEAD), ReviewEvent::Comment, BODY).is_err());
    assert!(saved.verify_author(102).is_ok());
    assert!(saved.verify_author(103).is_err());
    assert!(marked_body(saved.request_id, ReviewEvent::Comment, Some(&body)).is_err());
  }

  #[test]
  fn recovers_only_one_matching_review_and_preserves_the_saved_review_id() {
    let (mut saved, body) = intent();
    let nonmatches = vec![
      review(1, HEAD, "COMMENTED", 102, BODY),
      review(2, HEAD, "COMMENTED", 103, &body),
      review(3, BASE, "COMMENTED", 102, &body),
      review(4, HEAD, "APPROVED", 102, &body),
    ];
    assert!(saved.match_readback(nonmatches).unwrap().is_none());
    let exact = || review(5, HEAD, "COMMENTED", 102, &body);
    assert_eq!(saved.match_readback(vec![exact()]).unwrap().unwrap().id, 5);
    assert!(
      saved
        .match_readback(vec![exact(), review(6, HEAD, "COMMENTED", 102, &body)])
        .is_err()
    );
    saved.phase = Phase::Submitted { review_id: 5 };
    assert!(
      saved
        .match_readback(vec![review(6, HEAD, "COMMENTED", 102, &body)])
        .is_err()
    );
  }

  #[test]
  fn persists_only_private_receipt_evidence_and_keeps_the_original_outcome() {
    let directory = tempfile::tempdir().unwrap();
    let (mut saved, _) = intent();
    let store = Store {
      directory: directory.path().into(),
    };
    let _operation = store.lock(saved.request_id).unwrap();
    store.save(None, &saved).unwrap();
    assert!(store.save(None, &saved).is_err());
    assert!(store.find(Uuid::new_v4(), saved.request_id).is_err());
    assert_eq!(store.find(saved.job, saved.request_id).unwrap(), saved);
    assert!(!fs::read_to_string(store.path(saved.request_id)).unwrap().contains(BODY));
    store.set_phase(&mut saved, Phase::Submitted { review_id: 5 }).unwrap();
    assert!(store.set_phase(&mut saved, Phase::NotSent).is_err());
    assert_eq!(store.list(saved.job).unwrap(), vec![saved.clone()]);
    let summary = serde_json::to_value(saved.summary(Some(true))).unwrap();
    assert_eq!(summary["status"], "submitted");
    assert_eq!(summary["review_id"], 5);
    assert_eq!(summary["historical"], true);
    assert!(summary.get("author").is_none());
    assert!(summary.get("body_digest").is_none());
  }

  #[tokio::test]
  async fn decision_reports_require_the_original_account_and_confirm_a_lost_review_before_sharing() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store {
      directory: directory.path().into(),
    };
    let (mut record, _) = intent();
    assert!(record.shared_decision().is_err());
    record.event = ReviewEvent::RequestChanges;
    assert_eq!(record.shared_decision()?, ReviewDecision::ChangesRequested);
    record.event = ReviewEvent::Approve;
    assert_eq!(record.shared_decision()?, ReviewDecision::Approved);
    let body = marked_body(record.request_id, record.event, Some(BODY))?;
    record.body_digest = body_digest(&body);
    store.save(None, &record)?;
    let exact = || review(5, HEAD, "APPROVED", 102, &body);
    async fn no_readback(_: Intent) -> Result<Option<Review>> {
      panic!("this approval must not look up a GitHub review")
    }

    assert!(
      record
        .confirm_decision_submission(&store, 103, no_readback)
        .await
        .is_err()
    );
    assert!(
      record
        .confirm_decision_submission(&store, 102, |_| async { Ok(None) })
        .await
        .is_err()
    );
    assert!(
      record
        .confirm_decision_submission(&store, 102, |original| {
          std::future::ready(original.match_readback(vec![exact(), review(6, HEAD, "APPROVED", 102, &body)]))
        })
        .await
        .is_err()
    );
    assert_eq!(store.find(record.job, record.request_id)?.phase, Phase::Unknown);

    record
      .confirm_decision_submission(&store, 102, |original| {
        std::future::ready(original.match_readback(vec![exact()]))
      })
      .await?;
    let mut saved = store.find(record.job, record.request_id)?;
    assert_eq!(saved.phase, Phase::Submitted { review_id: 5 });
    saved.confirm_decision_submission(&store, 102, no_readback).await?;
    saved.phase = Phase::NotSent;
    assert!(
      saved
        .confirm_decision_submission(&store, 102, no_readback)
        .await
        .is_err()
    );
    Ok(())
  }

  #[test]
  fn report_identity_is_scoped_and_its_payload_contains_only_the_exact_public_pin() -> Result<()> {
    let (mut record, _) = intent();
    record.event = ReviewEvent::Approve;
    record.phase = Phase::Submitted { review_id: 5 };
    let credential = Credential::generate(Uuid::new_v4(), Uuid::new_v4());
    let other = Credential::generate(credential.project_id, Uuid::new_v4());
    let decision = record.shared_decision()?;
    let input = record.decision_report(&credential, decision);
    assert_eq!(record.decision_report(&credential, decision).id, input.id);
    assert_ne!(record.decision_report(&other, decision).id, input.id);
    assert_ne!(
      decision_report_id(&credential, Uuid::new_v4(), record.request_id),
      input.id
    );
    assert_ne!(input.id, record.request_id);

    let public = serde_json::to_value(&input)?;
    assert_eq!(
      public,
      json!({
        "id": input.id,
        "epoch": record.epoch,
        "base_sha": BASE,
        "head_sha": HEAD,
        "decision": "approved",
      })
    );
    let mut confirmed = ReportedReviewDecision {
      id: input.id,
      job: record.job,
      reported_by: credential.member_id,
      reported_by_name: "fixture-reviewer".into(),
      epoch: input.epoch,
      base_sha: input.base_sha.clone(),
      head_sha: input.head_sha.clone(),
      decision,
    };
    assert!(matches_decision_report(
      &confirmed,
      credential.member_id,
      record.job,
      &input
    ));
    assert!(!matches_decision_report(
      &confirmed,
      other.member_id,
      record.job,
      &input
    ));
    confirmed.epoch += 1;
    assert!(!matches_decision_report(
      &confirmed,
      credential.member_id,
      record.job,
      &input
    ));
    Ok(())
  }
}
