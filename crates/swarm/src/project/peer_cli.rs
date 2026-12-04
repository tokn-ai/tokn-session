use std::io::{self, Write};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::Serialize;
use uuid::Uuid;

use crate::{print_json, print_line, terminal_text};

use super::peer_exchange::{
  PeerOutcome, PeerRequest, PeerRequestInput, PeerRequestKind, PeerResponseInput, PeerReviewInput, PeerReviewStatus,
  PeerState,
};
use super::review_history::{HistoricalReview, ReviewHistoryJobs};
use super::transport::Client;
use super::{Command, Credential, Reply};

#[derive(Subcommand)]
pub(super) enum PeerCommand {
  /// List peer requests visible to this profile.
  Inbox,
  /// Inspect one shared request and its result.
  Show { id: Uuid },
  /// Ask a teammate for a review, clarification, or verification.
  Request {
    task: String,
    #[arg(long)]
    to: String,
    #[arg(long, value_enum)]
    kind: PeerRequestKind,
    #[arg(long)]
    note: String,
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Ask a teammate to review an exact pull request revision.
  RequestReview {
    job: Uuid,
    /// Exact teammate name or project member ID.
    #[arg(long)]
    to: String,
    #[arg(long)]
    epoch: u64,
    #[arg(long)]
    expect_base: String,
    #[arg(long)]
    expect_head: String,
    #[arg(long)]
    note: String,
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Open the exact diff selected in a peer review request.
  Review { id: Uuid },
  /// Record a response to the selected incoming request.
  Reply {
    id: Uuid,
    #[arg(long)]
    at: u64,
    #[arg(long, value_enum)]
    outcome: PeerOutcome,
    #[arg(long)]
    summary: String,
    #[arg(long)]
    shared_job: Option<Uuid>,
  },
  /// Cancel a pending outgoing request.
  Cancel {
    id: Uuid,
    #[arg(long)]
    at: u64,
  },
  /// Allow the recipient to route this pending request to their coordinator.
  Route {
    id: Uuid,
    #[arg(long)]
    at: u64,
  },
}

#[derive(Serialize)]
struct PeerReviewView {
  request: PeerRequest,
  review: HistoricalReview,
}

pub(super) async fn run(command: PeerCommand, client: &Client, credential: &Credential, json: bool) -> Result<()> {
  let routing = matches!(command, PeerCommand::Route { .. });
  let command = match command {
    PeerCommand::Inbox => {
      let Reply::PeerInbox(inbox) = client.command(Some(credential), Command::PeerInbox).await? else {
        bail!("Unexpected peer inbox response from the Swarm project host");
      };
      if json {
        return print_json(&inbox);
      }
      print_line(format_args!(
        "{} incoming and {} outgoing pending requests",
        inbox.pending.incoming, inbox.pending.outgoing
      ))?;
      for request in &inbox.requests {
        display(
          request,
          credential.member_id,
          false,
          inbox.review_states.get(&request.id),
        )?;
      }
      return Ok(());
    }
    PeerCommand::RequestReview {
      job,
      to,
      epoch,
      expect_base,
      expect_head,
      note,
      request_id,
    } => {
      let recipient = match Uuid::parse_str(&to) {
        Ok(id) => id,
        Err(_) => member_by_name(client, credential, &to).await?,
      };
      let id = request_id.unwrap_or_else(Uuid::new_v4);
      writeln!(io::stderr().lock(), "Swarm peer review request {id}")?;
      Command::SendPeerReview {
        input: PeerReviewInput {
          id,
          recipient,
          job,
          epoch,
          base_sha: expect_base,
          head_sha: expect_head,
          note,
        },
      }
    }
    PeerCommand::Review { id } => {
      let request = get(client, credential, id).await?;
      let pin = request
        .pinned_review
        .as_ref()
        .context("This peer request does not select a pull request revision")?;
      let review = ReviewHistoryJobs::new(client, credential).inspect_handoff(pin).await?;
      if json {
        return print_json(&PeerReviewView { request, review });
      }
      display(&request, credential.member_id, true, None)?;
      return super::cli::display_historical_review(&review);
    }
    PeerCommand::Show { id } => Command::PeerRequest { id },
    PeerCommand::Request {
      task,
      to,
      kind,
      note,
      request_id,
    } => {
      let recipient = member_by_name(client, credential, &to).await?;
      Command::SendPeer {
        input: PeerRequestInput {
          id: request_id.unwrap_or_else(Uuid::new_v4),
          recipient,
          task,
          kind,
          note,
        },
      }
    }
    PeerCommand::Reply {
      id,
      at,
      outcome,
      summary,
      shared_job,
    } => Command::AnswerPeer {
      id,
      expected_revision: at,
      input: PeerResponseInput {
        outcome,
        summary,
        shared_job,
      },
    },
    PeerCommand::Cancel { id, at } => Command::CancelPeer {
      id,
      expected_revision: at,
    },
    PeerCommand::Route { id, at } => Command::RoutePeer {
      id,
      expected_revision: at,
    },
  };
  let request = exchange(client, credential, command).await?;
  if json {
    print_json(&request)
  } else {
    display(&request, credential.member_id, true, None)?;
    if routing {
      print_line(format_args!("Coordinator routing authorized for the recipient."))?;
    }
    Ok(())
  }
}

async fn member_by_name(client: &Client, credential: &Credential, name: &str) -> Result<Uuid> {
  super::cli::snapshot(client, credential)
    .await?
    .members
    .iter()
    .find(|member| member.name == name)
    .map(|member| member.id)
    .with_context(|| format!("No active project teammate named {}", terminal_text(name)))
}

pub(super) async fn get(client: &Client, credential: &Credential, id: Uuid) -> Result<PeerRequest> {
  exchange(client, credential, Command::PeerRequest { id }).await
}

pub(super) async fn routed(
  client: &Client,
  credential: &Credential,
  sender: Uuid,
  task: &str,
) -> Result<Vec<PeerRequest>> {
  let Reply::RoutedPeers(requests) = client
    .command(
      Some(credential),
      Command::RoutedPeers {
        sender,
        task: task.to_owned(),
      },
    )
    .await?
  else {
    bail!("Unexpected routed peer response from the Swarm project host");
  };
  ensure!(
    requests.iter().all(|request| {
      request.sender == sender
        && request.recipient == credential.member_id
        && request.task == task
        && request.state == PeerState::Pending
    }),
    "The project host returned a routed request outside the selected scope"
  );
  Ok(requests)
}

async fn exchange(client: &Client, credential: &Credential, command: Command) -> Result<PeerRequest> {
  match client.command(Some(credential), command).await? {
    Reply::PeerRequest(Some(request)) => Ok(request),
    Reply::PeerRequest(None) => bail!("No peer request with that ID is visible to this profile"),
    _ => bail!("Unexpected peer request response from the Swarm project host"),
  }
}

fn display(request: &PeerRequest, member: Uuid, full: bool, review_status: Option<&PeerReviewStatus>) -> Result<()> {
  let direction = if request.recipient == member {
    "incoming"
  } else {
    "outgoing"
  };
  let (status, result) = match &request.state {
    PeerState::Pending => ("pending", None),
    PeerState::Answered { result } => ("answered", Some(result)),
    PeerState::Blocked { result } => ("blocked", Some(result)),
    PeerState::Declined { result } => ("declined", Some(result)),
    PeerState::Cancelled => ("cancelled", None),
  };
  print_line(format_args!(
    "{}  {direction}  {:?}  {}  {status}  revision {}",
    request.id, request.kind, request.task, request.revision
  ))?;
  if let Some(pin) = &request.pinned_review {
    print_line(format_args!(
      "  PR {}/pull/{}  epoch {}{}",
      terminal_text(&pin.link.repository),
      pin.link.number,
      pin.epoch,
      review_status.map_or_else(String::new, |status| format!("  {}", status.label())),
    ))?;
    print_line(format_args!(
      "  Base {}  head {}",
      terminal_text(&pin.base_sha),
      terminal_text(&pin.head_sha),
    ))?;
    print_line(format_args!("  project peer review {}", request.id))?;
  }
  if full {
    print_line(format_args!("  {}", terminal_text(&request.note)))?;
    if let Some(result) = result {
      print_line(format_args!("  {}", terminal_text(&result.summary)))?;
      if let Some(job) = result.shared_job {
        print_line(format_args!("  Shared job {job}"))?;
      }
    }
  }
  Ok(())
}
