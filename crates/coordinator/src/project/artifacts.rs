use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

use crate::board::{validate_slug, validate_text};

use super::{ProjectError, ProjectResult, invalid, unix_time};

const MAX_ARTIFACTS: usize = 64;
const MAX_TITLE_BYTES: usize = 160;
pub(super) const MAX_BODY_BYTES: usize = 8 * 1024;
const MAX_DECISIONS: usize = 16;
const MAX_REASON_BYTES: usize = 512;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArtifactInput {
  pub(super) id: Uuid,
  pub(super) task: String,
  pub(super) title: String,
  pub(super) body: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecisionInput {
  pub(super) id: Uuid,
  pub(super) outcome: DecisionOutcome,
  pub(super) reason: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum DecisionOutcome {
  Accepted,
  Superseded,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct ArtifactSummary {
  pub(super) id: Uuid,
  pub(super) task: String,
  pub(super) title: String,
  pub(super) author: Uuid,
  pub(super) created_at: u64,
  pub(super) body_digest: String,
  pub(super) revision: u64,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub(super) latest_decision: Option<DecisionSummary>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct DecisionSummary {
  pub(super) id: Uuid,
  pub(super) actor: Uuid,
  pub(super) outcome: DecisionOutcome,
  pub(super) decided_at: u64,
  pub(super) revision: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Artifact {
  #[serde(flatten)]
  pub(super) summary: ArtifactSummary,
  pub(super) body: String,
  pub(super) decisions: Vec<ArtifactDecision>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct ArtifactDecision {
  #[serde(flatten)]
  pub(super) summary: DecisionSummary,
  pub(super) reason: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(try_from = "StoredCatalog")]
pub(super) struct ArtifactCatalog {
  items: Vec<Artifact>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCatalog {
  items: Vec<Artifact>,
}

impl TryFrom<StoredCatalog> for ArtifactCatalog {
  type Error = &'static str;

  fn try_from(stored: StoredCatalog) -> Result<Self, Self::Error> {
    let mut artifact_ids = BTreeSet::new();
    let mut decision_ids = BTreeSet::new();
    if stored.items.len() > MAX_ARTIFACTS
      || stored
        .items
        .iter()
        .any(|artifact| !artifact_ids.insert(artifact.summary.id) || !artifact.valid(&mut decision_ids))
    {
      return Err("Invalid shared artifact catalog");
    }
    Ok(Self { items: stored.items })
  }
}

impl ArtifactCatalog {
  pub(super) fn is_empty(&self) -> bool {
    self.items.is_empty()
  }

  pub(super) fn summaries(&self) -> Vec<ArtifactSummary> {
    self
      .items
      .iter()
      .rev()
      .map(|artifact| artifact.summary.clone())
      .collect()
  }

  pub(super) fn get(&self, id: Uuid) -> Option<Artifact> {
    self.items.iter().find(|artifact| artifact.summary.id == id).cloned()
  }

  pub(super) fn publish(&mut self, actor: Uuid, input: ArtifactInput) -> ProjectResult<(Artifact, bool)> {
    validate_id(input.id, "Artifact")?;
    validate_id(actor, "Artifact author")?;
    if let Some(existing) = self.get(input.id) {
      if existing.summary.author == actor
        && existing.summary.task == input.task
        && existing.summary.title == input.title
        && existing.body == input.body
      {
        return Ok((existing, false));
      }
      return Err(conflict("This artifact ID is already used"));
    }
    validate_artifact_content(&input.task, &input.title, &input.body)?;
    if self.items.len() >= MAX_ARTIFACTS {
      return Err(conflict("The project reached its shared artifact limit"));
    }

    let artifact = Artifact {
      summary: ArtifactSummary {
        id: input.id,
        task: input.task,
        title: input.title,
        author: actor,
        created_at: unix_time()?,
        body_digest: body_digest(&input.body),
        revision: 1,
        latest_decision: None,
      },
      body: input.body,
      decisions: Vec::new(),
    };
    self.items.push(artifact.clone());
    Ok((artifact, true))
  }

  pub(super) fn decide(
    &mut self,
    actor: Uuid,
    id: Uuid,
    expected_revision: u64,
    input: DecisionInput,
  ) -> ProjectResult<(Artifact, bool)> {
    validate_id(id, "Artifact")?;
    validate_id(input.id, "Decision")?;
    validate_id(actor, "Decision author")?;
    let index = self
      .items
      .iter()
      .position(|artifact| artifact.summary.id == id)
      .ok_or_else(|| ProjectError::Invalid("Unknown shared artifact".into()))?;

    if let Some((artifact_id, existing)) = self.decision(input.id) {
      if artifact_id == id
        && existing.summary.actor == actor
        && existing.summary.revision - 1 == expected_revision
        && existing.summary.outcome == input.outcome
        && existing.reason == input.reason
      {
        return Ok((self.items[index].clone(), false));
      }
      return Err(conflict("This decision ID is already used"));
    }
    let artifact = &mut self.items[index];
    if artifact.summary.revision != expected_revision {
      return Err(conflict("Artifact changed. Read its current revision and retry"));
    }
    validate_content(&input.reason, "Decision reason", MAX_REASON_BYTES, true)?;
    if artifact.decisions.len() >= MAX_DECISIONS {
      return Err(conflict("The artifact reached its decision limit"));
    }

    let last_time = artifact
      .summary
      .latest_decision
      .as_ref()
      .map_or(artifact.summary.created_at, |decision| decision.decided_at);
    let decision = DecisionSummary {
      id: input.id,
      actor,
      outcome: input.outcome,
      decided_at: unix_time()?.max(last_time),
      revision: expected_revision + 1,
    };
    artifact.summary.revision = decision.revision;
    artifact.summary.latest_decision = Some(decision.clone());
    artifact.decisions.push(ArtifactDecision {
      summary: decision,
      reason: input.reason,
    });
    Ok((artifact.clone(), true))
  }

  fn decision(&self, id: Uuid) -> Option<(Uuid, &ArtifactDecision)> {
    self.items.iter().find_map(|artifact| {
      artifact
        .decisions
        .iter()
        .find(|decision| decision.summary.id == id)
        .map(|decision| (artifact.summary.id, decision))
    })
  }
}

impl Artifact {
  fn valid(&self, decision_ids: &mut BTreeSet<Uuid>) -> bool {
    if self.summary.id.is_nil()
      || self.summary.author.is_nil()
      || validate_artifact_content(&self.summary.task, &self.summary.title, &self.body).is_err()
      || self.summary.body_digest != body_digest(&self.body)
      || self.decisions.len() > MAX_DECISIONS
      || self.summary.revision != self.decisions.len() as u64 + 1
      || self.summary.latest_decision.as_ref() != self.decisions.last().map(|decision| &decision.summary)
    {
      return false;
    }

    let mut previous_time = self.summary.created_at;
    for (index, decision) in self.decisions.iter().enumerate() {
      if decision.summary.id.is_nil()
        || decision.summary.actor.is_nil()
        || !decision_ids.insert(decision.summary.id)
        || decision.summary.revision != index as u64 + 2
        || decision.summary.decided_at < previous_time
        || validate_content(&decision.reason, "Decision reason", MAX_REASON_BYTES, true).is_err()
      {
        return false;
      }
      previous_time = decision.summary.decided_at;
    }
    true
  }
}

fn validate_id(id: Uuid, field: &str) -> ProjectResult<()> {
  if id.is_nil() {
    return Err(ProjectError::Invalid(format!("{field} ID is invalid")));
  }
  Ok(())
}

fn validate_artifact_content(task: &str, title: &str, body: &str) -> ProjectResult<()> {
  validate_slug(task).map_err(invalid)?;
  validate_content(title, "Artifact title", MAX_TITLE_BYTES, false)?;
  validate_content(body, "Artifact body", MAX_BODY_BYTES, true)
}

fn validate_content(value: &str, field: &str, limit: usize, multiline: bool) -> ProjectResult<()> {
  validate_text(value, field, limit).map_err(invalid)?;
  if value
    .chars()
    .any(|ch| ch.is_control() && !(multiline && matches!(ch, '\n' | '\r' | '\t')))
  {
    return Err(ProjectError::Invalid(format!(
      "{field} contains unsupported control characters"
    )));
  }
  Ok(())
}

fn body_digest(body: &str) -> String {
  blake3::hash(body.as_bytes()).to_hex().to_string()
}

fn conflict(message: &str) -> ProjectError {
  ProjectError::Conflict(message.into())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn artifact() -> ArtifactInput {
    ArtifactInput {
      id: Uuid::new_v4(),
      task: "review".into(),
      title: "Export recommendation".into(),
      body: "# Use UTC\n\nKeep the raw timezone offset in the exported value.\n".into(),
    }
  }

  fn decision(outcome: DecisionOutcome) -> DecisionInput {
    DecisionInput {
      id: Uuid::new_v4(),
      outcome,
      reason: "The sample exercises the date boundary.".into(),
    }
  }

  #[test]
  fn publication_and_old_decision_replay_preserve_the_latest_history_after_restart() {
    let mut catalog = ArtifactCatalog::default();
    assert!(catalog.is_empty());
    let author = Uuid::new_v4();
    let reviewer = Uuid::new_v4();
    let publication = artifact();
    let id = publication.id;
    let (published, changed) = catalog.publish(author, publication.clone()).unwrap();
    assert!(changed);
    assert_eq!(published.summary.author, author);
    assert_eq!(published.summary.revision, 1);
    assert_eq!(published.summary.body_digest, body_digest(&publication.body));
    assert!(published.decisions.is_empty());

    let accepted = decision(DecisionOutcome::Accepted);
    let (reviewed, changed) = catalog.decide(reviewer, id, 1, accepted.clone()).unwrap();
    assert!(changed);
    assert_eq!(reviewed.summary.revision, 2);
    assert_eq!(reviewed.summary.latest_decision.as_ref().unwrap().actor, reviewer);
    let superseded = decision(DecisionOutcome::Superseded);
    assert!(matches!(
      catalog.decide(author, id, 1, superseded.clone()),
      Err(ProjectError::Conflict(_))
    ));
    let (current, changed) = catalog.decide(author, id, 2, superseded).unwrap();
    assert!(changed);
    assert_eq!(current.body, publication.body);
    assert_eq!(current.summary.revision, 3);
    assert_eq!(current.decisions.len(), 2);
    assert_eq!(current.decisions[0].summary.id, accepted.id);

    let saved = serde_json::to_vec(&catalog).unwrap();
    let mut catalog: ArtifactCatalog = serde_json::from_slice(&saved).unwrap();
    assert_eq!(catalog.get(id), Some(current.clone()));
    assert_eq!(
      catalog.publish(author, publication.clone()).unwrap(),
      (current.clone(), false)
    );
    assert_eq!(
      catalog.decide(reviewer, id, 1, accepted.clone()).unwrap(),
      (current.clone(), false)
    );
    assert!(matches!(
      catalog.decide(reviewer, id, 3, accepted),
      Err(ProjectError::Conflict(_))
    ));
    let altered = ArtifactInput {
      body: "A different proposal".into(),
      ..publication
    };
    assert!(matches!(
      catalog.publish(author, altered),
      Err(ProjectError::Conflict(_))
    ));
    assert_eq!(serde_json::to_vec(&catalog).unwrap(), saved);
  }

  #[test]
  fn watch_summaries_omit_content_and_persisted_state_checks_immutable_body() {
    let mut catalog = ArtifactCatalog::default();
    let author = Uuid::new_v4();
    let publication = artifact();
    let id = publication.id;
    catalog.publish(author, publication.clone()).unwrap();
    let decision = decision(DecisionOutcome::Accepted);
    let (accepted, _) = catalog.decide(author, id, 1, decision.clone()).unwrap();

    let summaries = serde_json::to_value(catalog.summaries()).unwrap();
    let summary = &summaries[0];
    assert_eq!(summary["latest_decision"]["outcome"], "accepted");
    assert_eq!(summary["latest_decision"]["actor"], author.to_string());
    assert!(summary.get("body").is_none());
    assert!(summary.get("decisions").is_none());
    assert!(summary["latest_decision"].get("reason").is_none());
    let full = serde_json::to_value(&accepted).unwrap();
    assert_eq!(full["body"], publication.body);
    assert_eq!(full["decisions"][0]["reason"], decision.reason);
    assert_eq!(full["id"], id.to_string());

    let mut modified = serde_json::to_value(&catalog).unwrap();
    modified["items"][0]["body"] = serde_json::json!("Tampered content");
    assert!(serde_json::from_value::<ArtifactCatalog>(modified).is_err());
  }

  #[test]
  fn limits_and_id_conflicts_leave_the_catalog_unchanged() {
    let mut catalog = ArtifactCatalog::default();
    let actor = Uuid::new_v4();
    for input in [
      ArtifactInput {
        id: Uuid::nil(),
        ..artifact()
      },
      ArtifactInput {
        title: "line\nbreak".into(),
        ..artifact()
      },
      ArtifactInput {
        body: "x".repeat(MAX_BODY_BYTES + 1),
        ..artifact()
      },
    ] {
      assert!(matches!(catalog.publish(actor, input), Err(ProjectError::Invalid(_))));
    }
    assert!(catalog.is_empty());
    let mut ids = Vec::new();
    for _ in 0..MAX_ARTIFACTS {
      let input = artifact();
      ids.push(input.id);
      catalog.publish(actor, input).unwrap();
    }
    assert!(matches!(
      catalog.publish(actor, artifact()),
      Err(ProjectError::Conflict(_))
    ));
    let invalid = DecisionInput {
      reason: " ".repeat(MAX_REASON_BYTES + 1),
      ..decision(DecisionOutcome::Accepted)
    };
    assert!(matches!(
      catalog.decide(actor, ids[0], 1, invalid),
      Err(ProjectError::Invalid(_))
    ));
    let first = decision(DecisionOutcome::Accepted);
    catalog.decide(actor, ids[0], 1, first.clone()).unwrap();
    assert!(matches!(
      catalog.decide(actor, ids[1], 1, first.clone()),
      Err(ProjectError::Conflict(_))
    ));
    for expected in 2..=MAX_DECISIONS as u64 {
      catalog
        .decide(actor, ids[0], expected, decision(DecisionOutcome::Superseded))
        .unwrap();
    }
    let revision = MAX_DECISIONS as u64 + 1;
    assert!(matches!(
      catalog.decide(actor, ids[0], revision, decision(DecisionOutcome::Accepted)),
      Err(ProjectError::Conflict(_))
    ));
    assert!(!catalog.decide(actor, ids[0], 1, first).unwrap().1);
    assert_eq!(catalog.get(ids[0]).unwrap().decisions.len(), MAX_DECISIONS);
    assert_eq!(catalog.get(ids[1]).unwrap().summary.revision, 1);
  }
}
