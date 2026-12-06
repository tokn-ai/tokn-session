use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

use super::tool_broker::Broker;
use crate::project::local_job::report_observer_start;
use crate::project::peer_exchange::{PeerOutcome, PeerRequestInput, PeerRequestKind, PeerResponseInput, PeerState};
use crate::project::{Change, Command, Reply, cli, peer_cli, publisher, worker_grants};

const MAX_TASK_ARTIFACT_SUMMARIES: usize = 8;

pub(super) fn catalog() -> Value {
  let task = json!({"type": "string", "description": "Shared task ID"});
  let task_selection = json!({"task": task});
  let message = json!({"type": "string", "maxLength": 1024});
  let uuid = json!({"type": "string", "format": "uuid"});
  let revision = json!({"type": "integer", "minimum": 1});
  json!([
    tool(
      "project_overview",
      "Read the shared project brief, task names and teammates. Read a task by ID for its prompt and jobs.",
      json!({}),
      &[],
      true
    ),
    tool(
      "read_task",
      "Read one shared task with its worker progress, PR summaries and recent artifact titles.",
      task_selection.clone(),
      &["task"],
      true
    ),
    tool(
      "read_artifact",
      "Read one shared artifact and its decision history by exact artifact ID.",
      json!({"id": uuid}),
      &["id"],
      true
    ),
    tool(
      "add_task",
      "Create a shared task from the plan. Include only project information the teammate intended to share.",
      json!({
        "task": task, "assignee": {"type": "string"}, "prompt": {"type": "string"}, "board_revision": revision,
      }),
      &["task", "assignee", "prompt", "board_revision"],
      false
    ),
    tool(
      "worker_targets",
      "List worker targets the teammate approved. The local checkout paths remain private.",
      json!({}),
      &[],
      true
    ),
    tool(
      "start_worker",
      "Start or recover the worker for the approved task. Use one call per task to run workers in parallel.",
      task_selection,
      &["task"],
      false
    ),
    tool(
      "peer_inbox",
      "Read the latest peer requests and replies visible to this coordinator's teammate.",
      json!({}),
      &[],
      true
    ),
    tool(
      "request_peer",
      "Send a task-specific request to a teammate's inbox. Share only details intended for that teammate.",
      json!({
        "task": task, "recipient": uuid, "kind": {"enum": ["review", "clarify", "verify"]}, "note": message,
        "request_id": uuid,
      }),
      &["task", "recipient", "kind", "note"],
      false
    ),
    tool(
      "route_peer",
      "Allow the recipient to route your selected pending peer request to their coordinator. Use its current revision.",
      json!({"id": uuid, "revision": revision}),
      &["id", "revision"],
      false
    ),
    tool(
      "answer_peer",
      "Record the selected task result for the teammate who requested it. Use the peer request's current revision.",
      json!({
        "id": uuid, "revision": revision, "outcome": {"enum": ["answered", "blocked", "declined"]},
        "summary": message, "shared_job": uuid,
      }),
      &["id", "revision", "outcome", "summary"],
      false
    ),
  ])
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str], read_only: bool) -> Value {
  json!({
    "name": name,
    "description": description,
    "inputSchema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false},
    "annotations": {"readOnlyHint": read_only},
  })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskSelection {
  task: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactSelection {
  id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskDraft {
  task: String,
  assignee: String,
  prompt: String,
  board_revision: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PeerDraft {
  task: String,
  recipient: Uuid,
  kind: PeerRequestKind,
  note: String,
  #[serde(default)]
  request_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerAnswer {
  id: Uuid,
  revision: u64,
  outcome: PeerOutcome,
  summary: String,
  #[serde(default)]
  shared_job: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerRoute {
  id: Uuid,
  revision: u64,
}

pub(super) async fn run(broker: &Broker, name: &str, args: Value) -> Result<Value> {
  let client = &broker.client;
  let credential = &broker.credential;
  match name {
    "project_overview" => {
      let _: Empty = arguments(args)?;
      let project = cli::snapshot(client, credential).await?;
      let tasks: Vec<_> = project
        .tasks
        .iter()
        .map(|task| {
          json!({
            "task": task.id, "assignee": task.assignee, "complete": task.completion.is_some(),
          })
        })
        .collect();
      Ok(
        json!({"brief": project.brief, "board_revision": project.board_revision, "activity_revision": project.revision,
        "members": project.members, "tasks": tasks, "peer_pending": project.peer_pending}),
      )
    }
    "read_task" => {
      let TaskSelection { task } = arguments(args)?;
      let project = cli::snapshot(client, credential).await?;
      let task = project
        .tasks
        .iter()
        .find(|entry| entry.id == task)
        .context("No shared task with that ID")?;
      let jobs: Vec<_> = project.jobs.iter().filter(|job| job.task == task.id).collect();
      let reviews: Vec<_> = project
        .reviews
        .iter()
        .filter(|review| jobs.iter().any(|job| job.id == review.job))
        .collect();
      let mut artifacts: Vec<_> = project
        .artifacts
        .iter()
        .filter(|artifact| artifact.task == task.id)
        .collect();
      let artifact_count = artifacts.len();
      artifacts.truncate(MAX_TASK_ARTIFACT_SUMMARIES);
      Ok(json!({
        "task": task, "jobs": jobs, "reviews": reviews,
        "artifacts": artifacts, "artifact_count": artifact_count
      }))
    }
    "read_artifact" => {
      let ArtifactSelection { id } = arguments(args)?;
      match client.command(Some(credential), Command::Artifact { id }).await? {
        Reply::Artifact(Some(artifact)) => Ok(json!(artifact)),
        Reply::Artifact(None) => bail!("No shared artifact with that ID"),
        _ => bail!("Project host returned an unexpected artifact response"),
      }
    }
    "add_task" => {
      let draft: TaskDraft = arguments(args)?;
      let existing = cli::snapshot(client, credential).await?;
      if let Some(task) = existing.tasks.iter().find(|task| task.id == draft.task) {
        ensure!(
          task.assignee == draft.assignee && task.prompt == draft.prompt,
          "That task ID is already in use"
        );
        return Ok(json!(task));
      }
      let reply = client
        .command(
          Some(credential),
          Command::Update {
            expected_revision: draft.board_revision,
            change: Change::Add {
              task: draft.task.clone(),
              assignee: draft.assignee,
              prompt: draft.prompt,
            },
          },
        )
        .await?;
      ensure!(
        matches!(reply, Reply::Updated),
        "Project host returned an unexpected task response"
      );
      Ok(json!({"task": draft.task, "created": true}))
    }
    "worker_targets" => {
      let _: Empty = arguments(args)?;
      cli::snapshot(client, credential).await?;
      Ok(serde_json::to_value(worker_grants::list(
        &broker.conversation.with_file_name("worker-grants.json"),
      )?)?)
    }
    "start_worker" => {
      let TaskSelection { task } = arguments(args)?;
      let local = broker.local_jobs()?;
      let launched = worker_grants::dispatch(
        &broker.conversation.with_file_name("worker-grants.json"),
        &local,
        &task,
        async |id| {
          if let Some(observer) = &broker.observer {
            return observer
              .start(&std::env::current_exe()?, &broker.state_root, &local.runs, id)
              .await;
          }
          report_observer_start(
            id,
            publisher::spawn(
              &broker.profile,
              broker.project_port,
              &broker.state_root,
              &broker.tokn_session,
              id,
            ),
          )
        },
      )
      .await;
      // A local launch error may contain a path. Shared jobs and their attention
      // reports remain the appropriate model-facing observation surface.
      Ok(serde_json::to_value(launched.map_err(|_| anyhow::anyhow!(
        "Could not start this approved worker. Check worker targets, task status and the local dispatch record before retrying."
      ))?)?)
    }
    "peer_inbox" => {
      let _: Empty = arguments(args)?;
      let Reply::PeerInbox(mut inbox) = client.command(Some(credential), Command::PeerInbox).await? else {
        bail!("Project host returned an unexpected peer inbox response")
      };
      // Pending items come first even if newer entries have already been handled.
      inbox
        .requests
        .sort_by_key(|request| request.state != PeerState::Pending);
      let remaining = inbox.requests.len().saturating_sub(16);
      inbox.requests.truncate(16);
      Ok(json!({"pending": inbox.pending, "requests": inbox.requests, "remaining": remaining}))
    }
    "request_peer" => {
      let draft: PeerDraft = arguments(args)?;
      let id = draft.request_id.unwrap_or_else(|| draft.stable_id(broker.request_id));
      let reply = client
        .command(
          Some(credential),
          Command::SendPeer {
            input: PeerRequestInput {
              id,
              recipient: draft.recipient,
              task: draft.task,
              kind: draft.kind,
              note: draft.note,
            },
          },
        )
        .await?;
      let Reply::PeerRequest(Some(request)) = reply else {
        bail!("Project host returned an unexpected peer request response")
      };
      Ok(json!(request))
    }
    "answer_peer" => {
      let answer: PeerAnswer = arguments(args)?;
      let request = peer_cli::get(client, credential, answer.id).await?;
      if request.recipient == credential.member_id
        && answer.revision.checked_add(1) == Some(request.revision)
        && answer.matches(&request.state)
      {
        return Ok(json!(request));
      }
      let reply = client
        .command(
          Some(credential),
          Command::AnswerPeer {
            id: answer.id,
            expected_revision: answer.revision,
            input: PeerResponseInput {
              outcome: answer.outcome,
              summary: answer.summary,
              shared_job: answer.shared_job,
            },
          },
        )
        .await?;
      let Reply::PeerRequest(Some(request)) = reply else {
        bail!("Project host returned an unexpected peer reply response")
      };
      Ok(json!(request))
    }
    "route_peer" => {
      let route: PeerRoute = arguments(args)?;
      let reply = client
        .command(
          Some(credential),
          Command::RoutePeer {
            id: route.id,
            expected_revision: route.revision,
          },
        )
        .await?;
      let Reply::PeerRequest(Some(request)) = reply else {
        bail!("Project host returned an unexpected peer route response")
      };
      Ok(json!(request))
    }
    _ => bail!("Unknown project tool"),
  }
}

fn arguments<T: DeserializeOwned>(args: Value) -> Result<T> {
  serde_json::from_value(args).map_err(|_| anyhow::anyhow!("Tool arguments do not match the published schema"))
}

impl PeerDraft {
  fn stable_id(&self, conversation: Uuid) -> Uuid {
    let mut hasher = blake3::Hasher::new_derive_key("tokn swarm coordinator peer request v1");
    hasher.update(conversation.as_bytes());
    // A typed tuple preserves text boundaries and avoids ambiguous delimiters.
    hasher.update(&serde_json::to_vec(self).expect("PeerDraft contains serializable inputs"));
    let mut bytes: [u8; 16] = hasher.finalize().as_bytes()[..16]
      .try_into()
      .expect("128-bit request identity");
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
  }
}

impl PeerAnswer {
  fn matches(&self, state: &PeerState) -> bool {
    let result = match (self.outcome, state) {
      (PeerOutcome::Answered, PeerState::Answered { result })
      | (PeerOutcome::Blocked, PeerState::Blocked { result })
      | (PeerOutcome::Declined, PeerState::Declined { result }) => result,
      _ => return false,
    };
    self.summary == result.summary && self.shared_job == result.shared_job
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn exact_peer_request_replays_only_for_the_same_coordinator_and_content() {
    let conversation = Uuid::new_v4();
    let mut draft = PeerDraft {
      task: "shared-task".into(),
      recipient: Uuid::new_v4(),
      kind: PeerRequestKind::Verify,
      note: "Check the review.".into(),
      request_id: None,
    };
    let id = draft.stable_id(conversation);
    assert_eq!(id, draft.stable_id(conversation));
    assert_ne!(id, draft.stable_id(Uuid::new_v4()));
    draft.note.push('!');
    assert_ne!(id, draft.stable_id(conversation));
  }
}
