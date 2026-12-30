use crate::Source;
use serde_json::json;
use std::{
  io::{IsTerminal, Write},
  path::{Path, PathBuf},
};
use tokio::sync::broadcast;
use tokn_interaction_core::{
  Command, DeliveryMode, ExecutionState, InteractionAdapter, InteractionKind, InteractionRequest, InteractionResponse,
  MessageInput, PermissionDecision, Reply, RuntimeEvent, RuntimeEventKind, SessionTarget,
};
use tokn_session_tools::{ToolId, ToolLease, ToolStore, bundled_tool_dir, launch_path};

pub(super) fn resolve_executor(
  source: Source,
  executor: Option<String>,
  cwd: Option<&Path>,
) -> Result<(PathBuf, Vec<String>, Option<ToolLease>), String> {
  let tool: ToolId = source.as_str().parse()?;
  let store = ToolStore::for_host()?;
  let (program, arguments) = if let Some(executor) = executor.or_else(|| super::executor_from_env(source)) {
    let mut parts = super::split_command_line(&executor)?.into_iter();
    let program = parts
      .next()
      .ok_or_else(|| format!("{} executor cannot be empty", tool.name()))?;
    (PathBuf::from(program), parts.collect::<Vec<_>>())
  } else {
    let program = launch_path(tool, &store, bundled_tool_dir().as_deref())?
      .ok_or_else(|| super::executor_required_error(source))?;
    (program, Vec::new())
  };
  if program.to_string_lossy().contains("{prompt}") || arguments.iter().any(|argument| argument.contains("{prompt}")) {
    return Err(format!(
      "{} ACP sends prompts over JSON-RPC; executor prompt placeholders are not supported",
      tool.name()
    ));
  }
  let lease = super::executor_lease(&store, tool, &program, cwd)?;
  Ok((program, arguments, lease))
}

pub(super) async fn run_prompt(
  adapter: &dyn InteractionAdapter,
  mut events: broadcast::Receiver<RuntimeEvent>,
  target: SessionTarget,
  prompt: String,
  provider: Source,
  label: &str,
) -> Result<(), String> {
  let prompt_result = format!("{}.prompt_result", provider.as_str());
  emit(&json!({"type":"session_started","provider":provider.as_str(),"session_id":target.session_id}))?;
  let request = InteractionRequest {
    request_id: uuid::Uuid::new_v4().to_string(),
    target: target.clone(),
    command: Command::Message {
      input: MessageInput {
        text: prompt,
        ..MessageInput::default()
      },
      delivery: DeliveryMode::Prompt,
    },
  };
  let prompt_id = request.request_id.clone();
  let admission = adapter.execute(request);
  tokio::pin!(admission);
  let mut admitted = false;
  let mut running = false;
  let mut finished = false;
  let mut terminal_status = "idle";
  let mut stop_reason = None;
  let mut terminal_error = None;
  loop {
    tokio::select! {
      result = &mut admission, if !admitted => {
        match result.map_err(|err| err.to_string())? {
          Reply::Admission(_) | Reply::Acknowledged => admitted = true,
          _ => return Err(format!("{label} ACP did not confirm prompt admission")),
        }
      }
      event = events.recv() => {
        let event = event.map_err(|_| format!("{label} ACP event stream disconnected or lost updates"))?;
        if let RuntimeEventKind::Disconnected { reason } = &event.kind {
          return Err(format!("{label} ACP disconnected: {reason}"));
        }
        if event.session_id != target.session_id {
          continue;
        }
        match &event.kind {
          RuntimeEventKind::State(state) => {
            if state.status == ExecutionState::Running {
              running = true;
            }
            if running && matches!(state.status, ExecutionState::Idle | ExecutionState::Stopped) {
              finished = true;
              terminal_status = if state.status == ExecutionState::Stopped { "stopped" } else { "idle" };
            }
          }
          RuntimeEventKind::InteractionRequested(interaction) => {
            let interactive_permission = std::io::stdin().is_terminal() && interaction.kind == InteractionKind::Permission;
            let can_ask = interactive_permission && interaction.native["permission_decisions"]
              .as_array()
              .is_some_and(|decisions| decisions.iter().any(|decision| *decision == "allow_once"));
            let allowed = if can_ask {
              eprint!("{label} requests permission: {}\nAllow once? [y/N] ", interaction.title);
              std::io::stderr().flush().map_err(|err| err.to_string())?;
              tokio::task::spawn_blocking(|| {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).is_ok() && line.trim().eq_ignore_ascii_case("y")
              }).await.unwrap_or(false)
            } else {
              false
            };
            let response = if interaction.kind == InteractionKind::Permission {
              InteractionResponse::Permission {
                decision: if allowed { PermissionDecision::AllowOnce } else { PermissionDecision::Deny },
              }
            } else {
              InteractionResponse::Reject
            };
            adapter.execute(InteractionRequest {
              request_id: uuid::Uuid::new_v4().to_string(),
              target: target.clone(),
              command: Command::Respond { interaction_id: interaction.interaction_id.clone(), response },
            }).await.map_err(|err| err.to_string())?;
            if !interactive_permission {
              let _ = adapter.execute(InteractionRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                target: target.clone(),
                command: Command::CancelTurn {execution_id:None},
              }).await;
              return Err(format!("{label} requested an interaction that this non-interactive ACP command cannot approve; the request was denied. Run {label} interactively to continue."));
            }
          }
          RuntimeEventKind::Native(value) if value["type"] == prompt_result && value["prompt_id"] == prompt_id => {
            stop_reason = value["stop_reason"].as_str().map(str::to_owned);
            terminal_error = match stop_reason.as_deref() {
              Some("cancelled") => Some(format!("{label} ACP cancelled the prompt")),
              Some("refusal") => Some(format!("{label} ACP refused the prompt")),
              _ if value.get("error_kind").is_some() => Some(format!("{label} ACP prompt failed; its outcome may be uncertain, so it was not retried")),
              _ => None,
            };
          }
          _ => {}
        }
        emit(&serde_json::to_value(event).map_err(|err| err.to_string())?)?;
        if let Some(error) = terminal_error.take() {
          return Err(error);
        }
      }
    }
    if admitted && finished && stop_reason.is_some() {
      emit(
        &json!({"type":"result","provider":provider.as_str(),"session_id":target.session_id,"state":terminal_status,"stop_reason":stop_reason}),
      )?;
      return if terminal_status == "stopped" {
        Err(format!("{label} ACP stopped before completing the prompt"))
      } else {
        Ok(())
      };
    }
  }
}

fn emit(value: &serde_json::Value) -> Result<(), String> {
  let mut output = std::io::stdout().lock();
  serde_json::to_writer(&mut output, value).map_err(|err| err.to_string())?;
  output
    .write_all(b"\n")
    .and_then(|_| output.flush())
    .map_err(|err| err.to_string())
}
