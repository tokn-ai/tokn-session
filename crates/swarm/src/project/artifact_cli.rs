use std::io::{self, Read};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use uuid::Uuid;

use crate::board::validate_slug;
use crate::{print_json, print_line, terminal_text};

use super::artifacts::{Artifact, ArtifactInput, ArtifactSummary, DecisionInput, DecisionOutcome, MAX_BODY_BYTES};
use super::transport::Client;
use super::{Command, Credential, Reply, cli};

#[derive(Subcommand)]
pub(super) enum ArtifactCommand {
  /// Publish explicitly selected Markdown from stdin for a shared task.
  Publish {
    task: String,
    #[arg(long)]
    title: String,
    /// Reuse this artifact ID to retry the same publication.
    #[arg(long)]
    id: Option<Uuid>,
  },
  /// List artifact titles and decisions. Optionally filter by task.
  List { task: Option<String> },
  /// Read one artifact and its full decision history.
  Show { id: Uuid },
  /// Record a decision against the artifact revision you inspected.
  Decide {
    artifact: Uuid,
    #[arg(long)]
    at: u64,
    #[arg(long, value_enum)]
    outcome: DecisionOutcome,
    #[arg(long)]
    reason: String,
    /// Reuse this decision ID and the original revision to retry.
    #[arg(long = "id")]
    decision_id: Option<Uuid>,
  },
}

pub(super) async fn run(command: ArtifactCommand, client: &Client, credential: &Credential, json: bool) -> Result<()> {
  let command = match command {
    ArtifactCommand::Publish { task, title, id } => {
      validate_slug(&task).context("Invalid artifact task ID")?;
      let body = read_body(io::stdin().lock())?;
      Command::PublishArtifact {
        input: ArtifactInput {
          id: id.unwrap_or_else(Uuid::new_v4),
          task,
          title,
          body,
        },
      }
    }
    ArtifactCommand::List { task } => {
      if let Some(task) = &task {
        validate_slug(task).context("Invalid artifact task ID")?;
      }
      let snapshot = cli::snapshot(client, credential).await?;
      let items: Vec<_> = snapshot
        .artifacts
        .iter()
        .filter(|artifact| task.as_ref().is_none_or(|task| artifact.task == *task))
        .collect();
      if json {
        return print_json(&items);
      }
      for artifact in items {
        display_summary(artifact)?;
      }
      return Ok(());
    }
    ArtifactCommand::Show { id } => {
      let artifact = exchange(client, credential, Command::Artifact { id }).await?;
      return if json {
        print_json(&artifact)
      } else {
        display(&artifact)
      };
    }
    ArtifactCommand::Decide {
      artifact,
      at,
      outcome,
      reason,
      decision_id,
    } => Command::DecideArtifact {
      id: artifact,
      expected_revision: at,
      input: DecisionInput {
        id: decision_id.unwrap_or_else(Uuid::new_v4),
        outcome,
        reason,
      },
    },
  };
  let artifact = exchange(client, credential, command).await?;
  if json {
    print_json(&artifact.summary)
  } else {
    display_summary(&artifact.summary)
  }
}

async fn exchange(client: &Client, credential: &Credential, command: Command) -> Result<Artifact> {
  match client.command(Some(credential), command).await? {
    Reply::Artifact(Some(artifact)) => Ok(artifact),
    Reply::Artifact(None) => bail!("The project has no artifact with that ID"),
    _ => bail!("Unexpected artifact response from the Swarm project host"),
  }
}

fn read_body(input: impl Read) -> Result<String> {
  let mut bytes = Vec::new();
  input
    .take((MAX_BODY_BYTES + 1) as u64)
    .read_to_end(&mut bytes)
    .context("Could not read Markdown from stdin")?;
  ensure!(
    bytes.len() <= MAX_BODY_BYTES,
    "Artifact Markdown must be at most {MAX_BODY_BYTES} bytes"
  );
  let body = String::from_utf8(bytes).context("Artifact Markdown must be UTF-8")?;
  ensure!(!body.trim().is_empty(), "Read non-empty artifact Markdown from stdin");
  Ok(body)
}

pub(super) fn display_summary(artifact: &ArtifactSummary) -> Result<()> {
  let status = artifact
    .latest_decision
    .as_ref()
    .map_or("awaiting decision", |decision| outcome_text(decision.outcome));
  print_line(format_args!(
    "Artifact {}  task {}  revision {}  {status}  {}",
    artifact.id,
    terminal_text(&artifact.task),
    artifact.revision,
    terminal_text(&artifact.title),
  ))
}

fn display(artifact: &Artifact) -> Result<()> {
  display_summary(&artifact.summary)?;
  print_line(format_args!("Published by {}", artifact.summary.author))?;
  print_line(format_args!("{}", terminal_text(&artifact.body)))?;
  for decision in &artifact.decisions {
    print_line(format_args!(
      "Decision {}  {}  by {}  revision {}",
      decision.summary.id,
      outcome_text(decision.summary.outcome),
      decision.summary.actor,
      decision.summary.revision,
    ))?;
    print_line(format_args!("  {}", terminal_text(&decision.reason)))?;
  }
  Ok(())
}

fn outcome_text(outcome: DecisionOutcome) -> &'static str {
  match outcome {
    DecisionOutcome::Accepted => "accepted",
    DecisionOutcome::Superseded => "superseded",
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn publication_reads_exact_utf8_bytes_up_to_the_shared_limit() {
    let body = format!("{}\r\n", "é".repeat((MAX_BODY_BYTES - 2) / 2));
    assert_eq!(body.len(), MAX_BODY_BYTES);
    assert_eq!(read_body(body.as_bytes()).unwrap(), body);
    assert!(read_body(format!("{body}\n").as_bytes()).is_err());
    assert!(read_body(&[0xff][..]).is_err());
    assert!(read_body(" \n".as_bytes()).is_err());
  }
}
