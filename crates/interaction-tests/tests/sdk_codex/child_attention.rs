use super::{
  MODEL, has_current_prompt, is_child_request, launch, model_config, only_runtime, profile_input, spawn_agent_step,
  wait_idle,
};
use serde_json::json;
use std::{env, fs, path::PathBuf, sync::Mutex, time::Duration};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Error, ErrorKind, InputDeliveryStatus, InteractionKind, InteractionResponse, PendingInteraction,
  PendingRequest, PermissionDecision, ResponseReceipt, Session, Uuid,
};

const PROFILE: &str = "Offline Codex child approval";
const FIRST_PARENT: &str = "Spawn the first fixture child and reply locally.";
const OTHER_PARENT: &str = "Spawn the unrelated fixture child and reply locally.";
const FIRST_CHILD: &str = "Local question and approval fixture under the first parent.";
const OTHER_CHILD: &str = "Local approval fixture under the unrelated parent.";
const COMMAND_MARKER: &str = "unexpected-child-command-execution";

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_addresses_codex_child_approval() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project_dir = root.join("codex-child-attention-project");
  fs::create_dir(&project_dir)?;
  fs::create_dir_all(&codex_home)?;
  let model = scripted_model().await?;
  let config_path = codex_home.join("config.toml");
  let config = format!(
    "{}\n[features]\nmulti_agent_v2 = true\ndefault_mode_request_user_input = true\n",
    model_config(&project_dir, &model, MODEL, "disabled").replacen(
      "approval_policy = \"never\"",
      "approval_policy = \"on-request\"\napprovals_reviewer = \"user\"",
      1,
    )
  );
  fs::write(&config_path, &config)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let saved = client
    .save_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(PROFILE, executable, &project_dir, &codex_home, false),
    )
    .await?;
  let profile = saved
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing fixture profile")?;
  let runtime = client
    .start_runtime(Uuid::new_v4(), &profile.profile_id, saved.revision)
    .await?;

  let (_, first) = launch(&client, &project, &profile.profile_id, FIRST_PARENT).await?;
  model.wait_for_requests(4).await?;
  let first_parent = wait_idle(&first).await?.session_id.ok_or("Missing first parent")?;
  let (first_approval, first_child) = wait_for_approval(&first).await?;
  let (_, other) = launch(&client, &project, &profile.profile_id, OTHER_PARENT).await?;
  model.wait_for_requests(7).await?;
  let other_parent = wait_idle(&other).await?.session_id.ok_or("Missing unrelated parent")?;
  let (other_approval, other_child) = wait_for_approval(&other).await?;
  assert_ne!(first_parent, other_parent);
  assert_ne!(first_child, other_child);
  for (session, child) in [(&first, &first_child), (&other, &other_child)] {
    assert_ne!(child, &first_parent);
    assert_ne!(child, &other_parent);
    assert!(session.pending_interactions().await?.is_empty());
    assert_eq!(
      session.control_status().await?.instance_id.as_deref(),
      Some(runtime.instance_id.as_str())
    );
  }
  assert_eq!(
    only_runtime(&client, &profile.profile_id, saved.revision)
      .await?
      .instance_id,
    runtime.instance_id
  );
  let before_response = model.requests();
  assert_eq!(before_response.len(), 7);
  assert!(before_response.iter().any(|request| {
    is_child_request(request, FIRST_CHILD)
      && request["input"]
        .to_string()
        .contains("request_user_input can only be used by the root thread")
  }));

  let cancel = InteractionResponse::Permission {
    decision: PermissionDecision::Cancel,
  };
  let cancel_id = Uuid::new_v4();
  assert!(matches!(
    other.respond(&first_approval, cancel_id, cancel.clone()).await,
    Err(Error::InvalidRequest(_))
  ));
  let ResponseReceipt::Native(receipt) = first.respond(&first_approval, cancel_id, cancel.clone()).await? else {
    return Err("Expected an addressed native approval acknowledgment".into());
  };
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted);
  assert_eq!(
    first
      .interaction_receipt(&first_approval, cancel_id, &cancel)
      .await?
      .status,
    InputDeliveryStatus::Accepted
  );
  wait_for_resolved_child(&first).await?;
  assert_eq!(wait_for_approval(&other).await?.1, other_child);
  assert_eq!(
    wait_idle(&first).await?.session_id.as_deref(),
    Some(first_parent.as_str())
  );
  assert_eq!(
    wait_idle(&other).await?.session_id.as_deref(),
    Some(other_parent.as_str())
  );
  assert_eq!(
    model.requests().len(),
    7,
    "Cancel resumed the child or sent new model input"
  );
  assert!(
    !project_dir.join(COMMAND_MARKER).exists(),
    "An unapproved fixture command ran"
  );

  let ResponseReceipt::Native(receipt) = other.respond(&other_approval, Uuid::new_v4(), cancel).await? else {
    return Err("Expected an addressed native cleanup acknowledgment".into());
  };
  assert_eq!(receipt.status, InputDeliveryStatus::Accepted);
  wait_for_resolved_child(&other).await?;
  assert_eq!(model.requests().len(), 7);
  assert!(!project_dir.join(COMMAND_MARKER).exists());
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(fs::read_to_string(config_path)?, config);
  Ok(())
}

async fn scripted_model() -> TestResult<ModelServer> {
  let started = Mutex::new([false; 2]);
  let question_attempted = Mutex::new(false);
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if is_child_request(request, FIRST_CHILD) {
      let mut attempted = question_attempted.lock().unwrap();
      if !*attempted {
        *attempted = true;
        return Some(ModelStep::tool_call(
          "request_user_input",
          json!({"questions":[{"id":"fixture","header":"Fixture question","question":"Choose a local fixture value.",
            "options":[{"label":"First","description":"First local choice"},{"label":"Second","description":"Second local choice"}]}]}),
        ));
      }
    }
    if is_child_request(request, FIRST_CHILD) || is_child_request(request, OTHER_CHILD) {
      return Some(ModelStep::tool_call(
        "exec_command",
        json!({
          "cmd":format!("/usr/bin/touch {COMMAND_MARKER}"),
          "sandbox_permissions":"require_escalated",
          "justification":"Verify that the fixture-only command stays unexecuted when cancelled."
        }),
      ));
    }
    let (index, task, role, prompt) = if has_current_prompt(request, FIRST_PARENT) {
      (0, "fixture_first_approval", "explorer", FIRST_CHILD)
    } else if has_current_prompt(request, OTHER_PARENT) {
      (1, "fixture_other_approval", "worker", OTHER_CHILD)
    } else {
      return None;
    };
    let mut started = started.lock().unwrap();
    if started[index] {
      return Some(ModelStep::text("A harmless local parent reply."));
    }
    started[index] = true;
    Some(spawn_agent_step(task, role, prompt))
  })
  .await
}

async fn wait_for_approval(parent: &Session) -> TestResult<(PendingInteraction, String)> {
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      match parent.pending_child_interactions().await {
        Ok(pending) if !pending.is_empty() => {
          let [callback] = pending.as_slice() else {
            return Err("Expected one exact Codex child approval".into());
          };
          let PendingRequest::Native(request) = &callback.request else {
            return Err("Expected a native Codex approval".into());
          };
          assert_eq!(request.kind, InteractionKind::Permission);
          assert_eq!(
            request.permission_decisions,
            [PermissionDecision::AllowOnce, PermissionDecision::Cancel]
          );
          let child_id = callback
            .child_session_id()
            .ok_or("Missing native child callback address")?
            .to_owned();
          let roster = parent.subagents().await?;
          let [child] = roster.active() else {
            return Err("Expected one active roster child".into());
          };
          assert_eq!(child.session_id, child_id);
          let status = child.codex.as_ref().ok_or("Missing native child status")?;
          assert!(status.waiting_on_approval);
          assert!(!status.waiting_on_user_input);
          return Ok((callback.clone(), child_id));
        }
        Ok(_) => {}
        Err(Error::Interaction(error)) if error.kind == ErrorKind::Unavailable => {}
        Err(error) => return Err(error.into()),
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| "Codex fixture child approval never appeared")?
}

async fn wait_for_resolved_child(parent: &Session) -> TestResult {
  tokio::time::timeout(Duration::from_secs(20), async {
    loop {
      match parent.pending_child_interactions().await {
        Ok(pending) if pending.is_empty() && parent.subagents().await?.active().is_empty() => return Ok(()),
        Ok(_) => {}
        Err(Error::Interaction(error)) if error.kind == ErrorKind::Unavailable => {}
        Err(error) => return Err(error.into()),
      }
      tokio::time::sleep(Duration::from_millis(80)).await;
    }
  })
  .await
  .map_err(|_| "Codex fixture did not retire the exact child approval")?
}
