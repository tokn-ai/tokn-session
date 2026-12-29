use super::*;
use std::{
  fs,
  os::unix::fs::{DirBuilderExt, symlink},
};
use tokn_interaction_core::runtime::NativeCreationError;

const SESSION_ID: &str = "sess_fixture";

struct Fixture(PathBuf);

impl Fixture {
  fn new() -> Self {
    let path = std::env::temp_dir().join(format!("tokn-zcode-mcp-{}", uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    Self(path.canonicalize().unwrap())
  }

  async fn adapter(&self, version: &str, scenario: &str) -> ZCodeAdapter {
    // Exercise the supported Node bundle launch shape with a stable shell
    // executable. The new script is read as data, even during concurrent forks.
    let executable = self.0.join("node");
    symlink("/bin/sh", &executable).unwrap();
    let bundle = "zcode.cjs";
    let history_path = self.0.join("history.sqlite");
    fs::write(self.0.join(bundle), r#"
      if [ "$1" = --version ]; then
        printf '%s\n' "$FIXTURE_VERSION"
        exit 0
      fi
      [ "$1" = app-server ] && [ "$2" = --stdio ] || exit 2
      printf '{"method":"startup/storageState","params":{"databaseKind":"session","phase":"ready","databaseId":"%s"}}\n' "$FIXTURE_DATABASE_ID"
      native_state=unloaded
      generation=0
      revision=0
      lifecycle_reads=0
      held_stop_id=
      if [ "$FIXTURE_SCENARIO" = already_resident ]; then
        native_state=ready
        generation=1
      fi
      native_session='{"sessionId":"sess_fixture","workspace":{"workspacePath":"'"$PWD"'","workspaceKey":"'"$PWD"'"},"sessionKind":"interactive"}'
      profile_callbacks() {
        case "$FIXTURE_SCENARIO" in profiles_*) ;; *) return ;; esac
        printf '{"id":"preferences-foreign","method":"session/requestRuntimePreferences","params":{"sessionId":"sess_other","scope":"runtime-materialization","workspace":{"workspacePath":"%s","workspaceKey":"%s"}}}\n' "$PWD" "$PWD"
        IFS= read -r callback_reply || exit 21
        printf '%s\n' "$callback_reply" >> "$FIXTURE_TRACE"
        printf '{"id":"preferences-exact","method":"session/requestRuntimePreferences","params":{"sessionId":"sess_fixture","scope":"runtime-materialization","directorySessionId":"sess_fixture","workspace":{"workspacePath":"%s","workspaceKey":"%s"}}}\n' "$PWD" "$PWD"
        IFS= read -r callback_reply || exit 22
        printf '%s\n' "$callback_reply" >> "$FIXTURE_TRACE"
        case "$FIXTURE_SCENARIO:$callback_reply" in
          profiles_missing_snapshot:*|*'"error":'*) return ;;
        esac
        printf '{"id":"snapshot-foreign","method":"subagents/readRuntimeConfig","params":{"sessionId":"sess_fixture","workspace":{"workspacePath":"%s","workspaceKey":"/wrong-workspace"}}}\n' "$PWD"
        IFS= read -r callback_reply || exit 23
        printf '%s\n' "$callback_reply" >> "$FIXTURE_TRACE"
        printf '{"id":"snapshot-exact","method":"subagents/readRuntimeConfig","params":{"sessionId":"sess_fixture","workspace":{"workspacePath":"%s","workspaceKey":"%s"}}}\n' "$PWD" "$PWD"
        IFS= read -r callback_reply || exit 24
        printf '%s\n' "$callback_reply" >> "$FIXTURE_TRACE"
      }
      while IFS= read -r request; do
        printf '%s\n' "$request" >> "$FIXTURE_TRACE"
        id=${request#*'"id":'}; id=${id%%,*}
        case "$request" in
          *'"method":"runtime/capabilities"'*)
            printf '{"id":%s,"result":{"sessionLifecycleWorkspace":true,"sessionWorkspaceRouting":true}}\n' "$id"
            ;;
          *'"method":"session/list"'*)
            printf '{"id":%s,"result":{"sessions":[%s]}}\n' "$id" "$native_session"
            ;;
          *'"method":"session/lifecycle/getState"'*)
            lifecycle_reads=$((lifecycle_reads + 1))
            callback_session=sess_fixture
            callback_state=$native_state
            callback_generation=$generation
            case "$FIXTURE_SCENARIO:$lifecycle_reads" in
              wrong_lifecycle_id:*|initial_wrong_lifecycle_id:1|later_wrong_lifecycle_id:2) callback_session=sess_other ;;
              restarted_after_bind:3|later_generation:2) callback_generation=$((generation + 1)) ;;
              later_unloaded:2) callback_state=unloaded ;;
              subagents_during_bind:1|subagents_closed_during_bind:1)
                printf '%s\n' '{"method":"session/event","params":{"sessionId":"sess_fixture","type":"session.updated","deliveryKind":"desktop-continuous","seq":12,"payload":{"agentId":"task_resumed","taskId":"task_resumed","childSessionId":"sess_resumed","executionId":"execution_resumed","parentToolCallId":"call_resumed","status":"running","agentType":"general-purpose","description":"Resumed during bind","resumed":true}}}'
                if [ "$FIXTURE_SCENARIO" = subagents_closed_during_bind ]; then
                  printf '%s\n' '{"method":"session/event","params":{"sessionId":"sess_fixture","type":"session.closed"}}'
                fi
                ;;
              close_during_bind:1|close_during_verification:2)
                printf '%s\n' '{"method":"session/event","params":{"sessionId":"sess_fixture","type":"session.closed"}}'
                ;;
            esac
            printf '{"id":%s,"result":{"sessionId":"%s","state":"%s","generation":%s,"revision":%s}}\n' "$id" "$callback_session" "$callback_state" "$callback_generation" "$revision"
            ;;
          *'"method":"session/lifecycle/ensureReady"'*)
            native_state=ready
            generation=1
            profile_callbacks
            printf '{"id":%s,"result":{"completed":true}}\n' "$id"
            ;;
          *'"method":"v4/storage/sessionData/deletionPreview"'*)
            case "$FIXTURE_SCENARIO" in
              queued_work) blocker=',"blockedReason":"running"' ;;
              foreign_work) blocker=',"blockedReason":"in-use"' ;;
              *) blocker='' ;;
            esac
            printf '{"id":%s,"result":{"sessionId":"sess_fixture","sessionIds":["sess_fixture"],"incomplete":false,"completed":false%s}}\n' "$id" "$blocker"
            ;;
          *'"method":"session/lifecycle/stop"'*)
            native_state=unloaded
            revision=$((revision + 2))
            printf '%s\n' '{"method":"session/event","params":{"sessionId":"sess_fixture","type":"session.closed"}}'
            if [ "$FIXTURE_SCENARIO" = bad_stop_ack ]; then
              printf '{"id":%s,"result":{"completed":true,"unexpected":true}}\n' "$id"
            else
              printf '{"id":%s,"result":{"completed":true}}\n' "$id"
            fi
            ;;
          *'"method":"v4/command"'*'"type":"stop"'*)
            case "$FIXTURE_SCENARIO" in
              form_stop_*) held_stop_id=$id; : > "$FIXTURE_TRACE.stop" ;;
              *) exit 3 ;;
            esac
            ;;
          *'"method":"session/create"'*|*'"method":"session/resume"'*|*'"method":"session/read"'*)
            projection_session=sess_fixture
            case "$request" in
              *'"method":"session/resume"'*)
                [ "$FIXTURE_SCENARIO" != wrong_resume_id ] || projection_session=sess_other
                native_state=ready
                generation=$((generation + 1))
                revision=$((revision + 2))
                profile_callbacks
                ;;
              *'"method":"session/create"'*)
                native_state=ready
                generation=1
                revision=2
                profile_callbacks
                ;;
            esac
            pending='[]'
            [ "$FIXTURE_SCENARIO" != pending_request ] || pending='["request_pending"]'
            goal='null'
            [ "$FIXTURE_SCENARIO" != active_goal ] || goal='{"sessionId":"sess_fixture","status":"active"}'
            active_turn=''
            case "$FIXTURE_SCENARIO:$request" in
              form_stop_*:*'"method":"session/read"'*) active_turn=',"activeTurnId":"turn_exact"' ;;
            esac
            printf '{"id":%s,"result":{"protocol":{"name":"ZCode Protocol","version":1},"session":%s,"runtime":{"stateRevision":0,"pendingRequestIds":%s%s},"settings":{"model":{"current":null,"available":[]}},"projection":{"sessionId":"%s","status":"idle","turnCount":1,"target":%s}}}\n' "$id" "$native_session" "$pending" "$active_turn" "$projection_session" "$goal"
            if [ -n "$held_stop_id" ]; then
              while [ ! -f "$FIXTURE_TRACE.release" ]; do sleep 0.01; done
              stop_status=accepted
              [ "$FIXTURE_SCENARIO" != form_stop_uncertain ] || stop_status=failed
              printf '{"id":%s,"result":{"commandId":"stop-form","status":"%s","revisionAtDecision":3}}\n' "$held_stop_id" "$stop_status"
              held_stop_id=
            fi
            ;;
          *'"method":"session/subscribe"'*)
            case "$FIXTURE_SCENARIO" in
              subagents_*_bind)
                printf '%s\n' '{"method":"session/event","params":{"sessionId":"sess_fixture","type":"session.updated","deliveryKind":"desktop-continuous","seq":10,"payload":{"agentId":"task_prior","taskId":"task_prior","childSessionId":"sess_prior","executionId":"execution_prior","parentToolCallId":"call_prior","status":"running","agentType":"general-purpose","description":"Before binding","resumed":true}}}'
                printf '{"id":%s,"result":{"sessionId":"sess_fixture","eventSeq":10}}\n' "$id"
                ;;
              *) printf '{"id":%s,"result":{"sessionId":"sess_fixture"}}\n' "$id" ;;
            esac
            ;;
          *'"method":"session/subagents"'*)
            printf '{"id":%s,"result":{"childSessionIds":["sess_prior","sess_resumed"],"running":[]}}\n' "$id"
            ;;
          *'"id":"server-form"'*'"result":'*) ;;
          *'"id":"snapshot-warm"'*'"result":'*) ;;
          *) exit 3 ;;
        esac
      done
    "#).unwrap();
    let adapter = ZCodeAdapter::launch(LaunchOptions {
      runtime_id: "fixture".into(),
      executable,
      arguments: vec![bundle.into()],
      directory: self.0.clone(),
      environment: BTreeMap::from([
        ("FIXTURE_VERSION".into(), version.into()),
        ("FIXTURE_SCENARIO".into(), scenario.into()),
        ("FIXTURE_DATABASE_ID".into(), database_hash(&history_path).unwrap()),
        (
          "FIXTURE_TRACE".into(),
          self.0.join("trace.jsonl").to_str().unwrap().into(),
        ),
      ]),
      history_path,
    })
    .await
    .unwrap_or_else(|error| panic!("could not launch ZCode fixture {version} ({scenario}): {error:?}"));
    let expected = if version == tokn_zcode_protocol::rpc::TESTED_TOOL_VISIBILITY_VERSION {
      Verification::Verified
    } else {
      Verification::Incompatible
    };
    assert_eq!(
      adapter.inner.cli_018.get(),
      Some(&expected),
      "unexpected CLI verification for ZCode fixture {version} ({scenario})"
    );
    adapter
  }

  fn frames(&self) -> Vec<Value> {
    fs::read_to_string(self.0.join("trace.jsonl"))
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str(line).unwrap())
      .collect()
  }

  fn methods(&self) -> Vec<String> {
    self
      .frames()
      .into_iter()
      .map(|frame| frame["method"].as_str().unwrap().to_owned())
      .collect()
  }
}

impl Drop for Fixture {
  fn drop(&mut self) {
    let _ = fs::remove_dir_all(&self.0);
  }
}

fn servers() -> Vec<McpServer> {
  vec![McpServer {
    name: "local_fixture".into(),
    transport: McpTransport::Stdio {
      command: PathBuf::from("/fixture/catalog"),
      args: vec!["--catalog-only".into()],
      env: BTreeMap::from([("FIXTURE".into(), "catalog".into())]),
    },
  }]
}

fn expected_servers() -> Value {
  json!([{
    "name": "local_fixture", "scope": "user", "command": "/fixture/catalog", "args": ["--catalog-only"],
    "env": [{"name": "FIXTURE", "value": "catalog"}], "isolation": "session", "protocolVersion": "legacy", "alwaysLoad": true
  }])
}

fn managed_profiles(instructions: &str) -> tokn_zcode_protocol::subagent_config::ZCodeSubagentConfiguration {
  use tokn_zcode_protocol::subagent_config::{ZCodeSubagentConfiguration, ZCodeSubagentProfile};
  ZCodeSubagentConfiguration::Managed {
    profiles: vec![ZCodeSubagentProfile {
      name: "Explore".into(),
      description: "Synthetic replacement".into(),
      instructions: instructions.into(),
      model: None,
      tools: Some(vec!["Read".into()]),
    }],
    stock_models: Default::default(),
  }
}

#[tokio::test]
async fn verified_profiles_scope_cold_callbacks_publish_warm_and_survive_mcp_reactivation() {
  use tokn_zcode_protocol::subagent_config::{ZCodeSubagentConfiguration, ZCodeSubagentSource};

  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "profiles_live").await;
  let created = adapter
    .create_session_with_id_and_extensions(SESSION_ID, None, &servers(), 7, &managed_profiles("Synthetic initial"))
    .await
    .unwrap();
  let target = created.target;
  let original = adapter.inspect_session_subagent_configuration(&target).unwrap();
  assert_eq!(original.source, ZCodeSubagentSource::Managed);
  assert_eq!(original.generation, 1);
  assert_eq!(original.active_revision, 7);
  assert_eq!(original.delivered_revision, Some(7));
  let created_frames = fixture.frames();
  let callback = |id: &str| created_frames.iter().find(|frame| frame["id"] == id).unwrap();
  assert_eq!(callback("preferences-foreign")["error"]["code"], -32601);
  assert_eq!(callback("snapshot-foreign")["error"]["code"], -32601);
  assert_eq!(
    callback("preferences-exact")["result"]["subagentRuntimeConfigEnabled"],
    true
  );
  assert_eq!(
    callback("snapshot-exact")["result"]["profiles"][0]["systemPrompt"],
    "Synthetic initial"
  );

  let lane = adapter.inner.session_mutation_gate(SESSION_ID);
  let shared = lane.mcp_apply.try_read().unwrap();
  let warm = adapter
    .publish_session_subagent_configuration(&target, 8, &managed_profiles("Synthetic updated"))
    .unwrap();
  assert_eq!(warm.active_revision, 8);
  assert_eq!(warm.delivered_revision, Some(7));
  assert_eq!(fixture.frames(), created_frames);
  adapter
    .inner
    .receive(json!({
      "id": "snapshot-warm", "method": "subagents/readRuntimeConfig",
      "params": {"sessionId": SESSION_ID, "workspace": adapter.inner.workspace()}
    }))
    .await
    .unwrap();
  assert_eq!(
    adapter
      .inspect_session_subagent_configuration(&target)
      .unwrap()
      .delivered_revision,
    Some(8)
  );
  drop(shared);

  let cold_required = adapter
    .publish_session_subagent_configuration(&target, 9, &ZCodeSubagentConfiguration::Inherit)
    .unwrap();
  assert!(cold_required.requires_cold_activation);
  assert_eq!(cold_required.active_revision, 8);
  assert_eq!(cold_required.source, ZCodeSubagentSource::Managed);
  assert_eq!(
    adapter.apply_session_mcp_configuration(&target, 1, &[]).await.unwrap(),
    2
  );
  let resumed = adapter.inspect_session_subagent_configuration(&target).unwrap();
  assert_eq!(resumed.generation, 2);
  assert_eq!(resumed.active_revision, 8);
  assert_eq!(resumed.delivered_revision, Some(8));
  let frames = fixture.frames();
  let profile_replies: Vec<_> = frames.iter().filter(|frame| frame["id"] == "snapshot-exact").collect();
  assert_eq!(profile_replies.len(), 2);
  assert_eq!(
    profile_replies[1]["result"]["profiles"][0]["systemPrompt"],
    "Synthetic updated"
  );
  let observe = |generation, state| {
    adapter.inner.receive(json!({
      "method":"session/lifecycle/changed", "params":{"sessionId":SESSION_ID,"generation":generation,"state":state}
    }))
  };
  observe(1, "unloaded").await.unwrap();
  assert_eq!(
    adapter.inspect_session_subagent_configuration(&target).unwrap(),
    resumed
  );
  observe(2, "stopping").await.unwrap();
  assert_eq!(
    adapter
      .inspect_session_subagent_configuration(&target)
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  observe(2, "unloaded").await.unwrap();
  assert!(
    !adapter
      .inner
      .subagent_configurations
      .lock()
      .unwrap()
      .contains_key(SESSION_ID)
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn profile_activation_requires_both_callback_writes_and_cold_inheritance_keeps_native_fallback() {
  use tokn_zcode_protocol::subagent_config::{ZCodeSubagentConfiguration, ZCodeSubagentSource};

  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "profiles_missing_snapshot").await;
  let failure = adapter
    .create_session_with_id_and_extensions(SESSION_ID, None, &[], 1, &ZCodeSubagentConfiguration::BuiltInOnly)
    .await
    .unwrap_err();
  assert!(matches!(
    failure,
    NativeCreationError::MayHaveDispatched(InteractionError {
      kind: ErrorKind::Uncertain,
      ..
    })
  ));
  assert_eq!(
    adapter.inner.require_confirmed_residency(SESSION_ID).unwrap_err().kind,
    ErrorKind::Uncertain
  );
  adapter.close().await.unwrap();

  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "profiles_inherit").await;
  let recovered = adapter
    .resume_session_with_extensions(SESSION_ID, &[], 3, &ZCodeSubagentConfiguration::Inherit)
    .await
    .unwrap();
  let initial = adapter
    .inspect_session_subagent_configuration(&recovered.target)
    .unwrap();
  assert_eq!(initial.source, ZCodeSubagentSource::Inherit);
  assert_eq!(initial.active_revision, 3);
  assert_eq!(initial.delivered_revision, None);
  let updated = adapter
    .publish_session_subagent_configuration(&recovered.target, 4, &ZCodeSubagentConfiguration::Inherit)
    .unwrap();
  assert_eq!(updated.active_revision, 4);
  assert_eq!(updated.delivered_revision, None);
  assert!(!updated.requires_cold_activation);
  let frames = fixture.frames();
  assert_eq!(
    frames.iter().find(|frame| frame["id"] == "preferences-exact").unwrap()["error"]["code"],
    -32601
  );
  assert!(!frames.iter().any(|frame| frame["id"] == "snapshot-exact"));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn older_compatible_server_inherits_after_a_saved_clear_and_rejects_hosted_profiles() {
  use tokn_zcode_protocol::subagent_config::ZCodeSubagentConfiguration;

  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.17.1", "profiles_inherit").await;
  assert_eq!(
    adapter
      .resume_session_with_extensions(SESSION_ID, &[], 3, &ZCodeSubagentConfiguration::BuiltInOnly)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  assert_eq!(fixture.methods(), ["runtime/capabilities"]);
  let recovered = adapter
    .resume_session_with_extensions(SESSION_ID, &[], 4, &ZCodeSubagentConfiguration::Inherit)
    .await
    .unwrap();
  assert_eq!(recovered.target.session_id.as_deref(), Some(SESSION_ID));
  let frames = fixture.frames();
  assert!(
    frames
      .iter()
      .any(|frame| frame["method"] == "session/lifecycle/ensureReady")
  );
  assert_eq!(
    frames.iter().find(|frame| frame["id"] == "preferences-exact").unwrap()["error"]["code"],
    -32601
  );
  assert!(!frames.iter().any(|frame| frame["id"] == "snapshot-exact"));
  assert!(
    !adapter
      .inner
      .subagent_configurations
      .lock()
      .unwrap()
      .contains_key(SESSION_ID)
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn managed_creation_sends_exact_wire_and_preserves_resident_configuration() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "").await;
  let created = adapter
    .create_session_with_id_and_mcp(SESSION_ID, None, &servers())
    .await
    .unwrap();
  assert_eq!(created.target.session_id.as_deref(), Some(SESSION_ID));
  let frames = fixture.frames();
  assert_eq!(frames[1]["method"], "session/create");
  assert_eq!(frames[1]["params"]["mcpServers"], expected_servers());
  assert_eq!(frames[1]["params"]["persistence"], "deferred");
  assert_eq!(
    &fixture.methods()[2..],
    ["session/subscribe", "session/lifecycle/getState"]
  );
  let resumed = adapter.resume_session_with_mcp(SESSION_ID, &servers()).await.unwrap();
  assert_eq!(resumed.target, created.target);
  let different = [McpServer::stdio("different", "/fixture/catalog")];
  assert_eq!(
    adapter
      .resume_session_with_mcp(SESSION_ID, &different)
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Conflict
  );
  assert_eq!(
    adapter.resume_session(SESSION_ID).await.unwrap_err().kind,
    ErrorKind::Conflict
  );
  assert_eq!(&fixture.methods()[4..], ["session/lifecycle/getState", "session/read"]);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn form_answers_wait_through_successful_or_uncertain_stop() {
  use tokn_interaction_core::mcp_forms::McpFormResponse;

  for (scenario, should_stop) in [("form_stop_accepted", true), ("form_stop_uncertain", false)] {
    let fixture = Fixture::new();
    let adapter = fixture.adapter("0.18.0", scenario).await;
    let target = adapter
      .create_session_with_id_and_mcp(SESSION_ID, None, &servers())
      .await
      .unwrap()
      .target;
    let schema = json!({"type":"object","properties":{"enabled":{"type":"boolean"}}});
    let form_id = "mcp-elicit-00000000-0000-4000-8000-000000000000";
    adapter
      .inner
      .receive_frame(
        json!({"id":"server-form","method":"interaction/requestUserInput","params":{
          "requestId":form_id,"toolCallId":form_id,"toolName":"McpElicitation",
          "sessionId":SESSION_ID,"turnId":"turn_exact","prompt":"Options",
          "schema":{"interaction":"mcp_elicitation","serverName":"local_fixture","requestedSchema":schema},
          "input":{"serverName":"local_fixture","message":"Options","requestedSchema":schema},
          "questions":[{"header":"enabled","question":"Options\n\nenabled",
            "options":[{"value":"true","label":"Yes"},{"value":"false","label":"No"}]}]
        }}),
        Some(&["enabled".into()]),
      )
      .await
      .unwrap();
    adapter
      .inner
      .receive(
        json!({"id":"server-permission","method":"interaction/requestPermission","params":{
          "requestId":"permission","sessionId":SESSION_ID,"turnId":"turn_exact",
          "toolCallId":"call_permission","toolName":"Bash","riskLevel":"medium","reason":"Run a command",
          "input":{"command":"printf fixture"},
          "options":[{"optionId":"deny","kind":"deny","name":"Deny","response":{"decision":"deny"}}]
        }}),
      )
      .await
      .unwrap();
    let request = |request_id: &str, command| InteractionRequest {
      request_id: request_id.into(),
      target: target.clone(),
      command,
    };
    let Reply::Interactions(pending) = adapter
      .execute(request("initial-pending", Command::PendingInteractions))
      .await
      .unwrap()
    else {
      panic!("expected pending callbacks");
    };
    assert!(pending.iter().any(|item| item.interaction_id == form_id));
    assert!(pending.iter().any(|item| item.interaction_id == "permission"));
    let stop_adapter = adapter.clone();
    let stop_request = request("stop-form", Command::CancelTurn { execution_id: None });
    let stop = tokio::spawn(async move { stop_adapter.execute(stop_request).await });
    tokio::time::timeout(Duration::from_secs(5), async {
      while !fixture.0.join("trace.jsonl.stop").is_file() {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
    })
    .await
    .unwrap();
    let next = fixture.frames().len();
    let mut answer = adapter.execute(request(
      "answer-form",
      Command::Respond {
        interaction_id: form_id.into(),
        response: InteractionResponse::McpForm {
          response: McpFormResponse::Decline,
        },
      },
    ));
    let state_while_stop_is_pending = tokio::time::timeout(Duration::from_secs(5), async {
      tokio::select! {
        biased;
        result = &mut answer => panic!("form response completed before Stop: {result:?}"),
        result = adapter.execute(request("read-state", Command::State)) => result,
      }
    })
    .await;
    let frames = fixture.frames();
    fs::write(fixture.0.join("trace.jsonl.release"), []).unwrap();
    assert!(matches!(state_while_stop_is_pending.unwrap().unwrap(), Reply::State(_)));
    assert_eq!(frames.len(), next + 1, "form reached native preflight before Stop ACK");
    assert_eq!(frames[next]["method"], "session/read");
    let stopped = stop.await.unwrap();
    if should_stop {
      assert!(matches!(stopped.unwrap(), Reply::Acknowledged));
    } else {
      assert_eq!(stopped.unwrap_err().kind, ErrorKind::Uncertain);
    }
    assert_eq!(answer.await.unwrap_err().kind, ErrorKind::StaleTarget);
    assert!(!fixture.frames().iter().any(|frame| frame["id"] == "server-form"));
    let Reply::Interactions(pending) = adapter
      .execute(request("final-pending", Command::PendingInteractions))
      .await
      .unwrap()
    else {
      panic!("expected pending callbacks");
    };
    assert!(!pending.iter().any(|item| item.interaction_id == form_id));
    assert_eq!(
      pending.iter().any(|item| item.interaction_id == "permission"),
      !should_stop
    );
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn cold_resume_verifies_exact_history_lifecycle_and_resident_generation() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "restarted_after_bind").await;
  let resumed = adapter.resume_session_with_mcp(SESSION_ID, &servers()).await.unwrap();
  let frames = fixture.frames();
  assert_eq!(
    &fixture.methods()[1..],
    [
      "session/list",
      "session/lifecycle/getState",
      "session/resume",
      "session/subscribe",
      "session/lifecycle/getState",
    ]
  );
  assert_eq!(frames[1]["params"]["sessionIds"], json!([SESSION_ID]));
  assert_eq!(frames[2]["params"]["sessionId"], SESSION_ID);
  assert_eq!(frames[3]["params"]["sessionId"], SESSION_ID);
  assert_eq!(frames[3]["params"]["workspace"], adapter.inner.workspace());
  assert_eq!(frames[3]["params"]["mcpServers"], expected_servers());
  let error = adapter
    .execute(InteractionRequest {
      request_id: "prompt".into(),
      target: resumed.target,
      command: Command::Message {
        input: MessageInput {
          text: "Fixture".into(),
          ..Default::default()
        },
        delivery: DeliveryMode::Queue,
      },
    })
    .await
    .unwrap_err();
  assert_eq!(error.kind, ErrorKind::Conflict);
  assert_eq!(&fixture.methods()[6..], ["session/lifecycle/getState"]);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn plain_create_and_cold_resume_record_a_passive_generation_anchor() {
  for create in [true, false] {
    let fixture = Fixture::new();
    let adapter = fixture.adapter("0.18.0", "").await;
    let target = if create {
      adapter.create_session_with_id(SESSION_ID, None).await.unwrap().target
    } else {
      adapter.resume_session(SESSION_ID).await.unwrap().target
    };
    let frames = fixture.frames();
    let subscription = &frames[frames.len() - 2..];
    assert_eq!(subscription[0]["method"], "session/subscribe");
    assert_eq!(subscription[1]["method"], "session/lifecycle/getState");
    let wrong_instance = SessionTarget {
      instance_id: "prior-instance".into(),
      ..target.clone()
    };
    assert_eq!(
      adapter.verify_resident_session(&wrong_instance).await.unwrap_err().kind,
      ErrorKind::StaleTarget
    );
    assert_eq!(fixture.frames(), frames);
    adapter.verify_resident_session(&target).await.unwrap();
    let observed = fixture.frames();
    assert_eq!(observed.len(), frames.len() + 1);
    assert_eq!(observed.last().unwrap()["method"], "session/lifecycle/getState");
    assert_eq!(observed.last().unwrap()["params"], json!({ "sessionId": SESSION_ID }));
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn passive_verification_rejects_changed_unloaded_or_closed_native_sessions() {
  for scenario in [
    "later_wrong_lifecycle_id",
    "later_generation",
    "later_unloaded",
    "close_during_verification",
  ] {
    let fixture = Fixture::new();
    let adapter = fixture.adapter("0.18.0", scenario).await;
    let target = adapter.create_session_with_id(SESSION_ID, None).await.unwrap().target;
    let before = fixture.frames().len();
    assert_eq!(
      adapter.verify_resident_session(&target).await.unwrap_err().kind,
      ErrorKind::StaleTarget,
      "{scenario}"
    );
    assert_eq!(&fixture.methods()[before..], ["session/lifecycle/getState"]);
    adapter.close().await.unwrap();
  }

  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "close_during_bind").await;
  assert_eq!(
    adapter.create_session_with_id(SESSION_ID, None).await.unwrap_err().kind,
    ErrorKind::Uncertain
  );
  assert!(adapter.inner.bound_generation(SESSION_ID).is_none());
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn projects_subagent_updates_received_between_subscribe_and_generation_verification() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "subagents_during_bind").await;
  let target = adapter.create_session_with_id(SESSION_ID, None).await.unwrap().target;
  let Reply::Subagents(roster) = adapter
    .execute(InteractionRequest {
      request_id: "subagent-roster".into(),
      target,
      command: Command::ListSubagents,
    })
    .await
    .unwrap()
  else {
    panic!("expected a ZCode subagent roster");
  };
  let [child] = roster.as_slice() else {
    panic!("expected only the child observed after the subscription sequence: {roster:?}");
  };
  assert_eq!(child.session_id, "sess_resumed");
  assert_eq!(child.execution_id.as_deref(), Some("execution_resumed"));
  adapter.close().await.unwrap();

  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "subagents_closed_during_bind").await;
  assert_eq!(
    adapter.create_session_with_id(SESSION_ID, None).await.unwrap_err().kind,
    ErrorKind::Uncertain
  );
  assert!(!adapter.inner.sessions.lock().unwrap().contains_key(SESSION_ID));
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn ordinary_sessions_without_an_anchor_stay_usable_and_never_reanchor_on_warm_attach() {
  for (version, scenario, kind) in [
    ("0.17.1", "", ErrorKind::Unsupported),
    ("0.18.0", "initial_wrong_lifecycle_id", ErrorKind::Unavailable),
  ] {
    let fixture = Fixture::new();
    let adapter = fixture.adapter(version, scenario).await;
    let target = adapter.create_session_with_id(SESSION_ID, None).await.unwrap().target;
    let original_read_count = usize::from(version == "0.18.0");
    assert_eq!(adapter.inner.bound_generation(SESSION_ID), Some(None));
    assert_eq!(adapter.resume_session(SESSION_ID).await.unwrap().target, target);
    assert_eq!(adapter.verify_resident_session(&target).await.unwrap_err().kind, kind);
    let methods = fixture.methods();
    assert_eq!(
      methods
        .iter()
        .filter(|method| method.as_str() == "session/lifecycle/getState")
        .count(),
      original_read_count
    );
    assert_eq!(adapter.inner.bound_generation(SESSION_ID), Some(None));
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn incompatible_and_unverified_activations_send_no_mutation() {
  use tokn_zcode_protocol::subagent_config::ZCodeSubagentConfiguration;

  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.17.1", "").await;
  assert!(!adapter.supports_session_mcp_replacement());
  let failure = adapter
    .create_session_with_id_and_extensions(SESSION_ID, None, &servers(), 0, &ZCodeSubagentConfiguration::Inherit)
    .await
    .unwrap_err();
  assert!(matches!(
    failure,
    NativeCreationError::NotDispatched(InteractionError {
      kind: ErrorKind::Unsupported,
      ..
    })
  ));
  assert_eq!(
    adapter
      .create_session_with_id_and_mcp(SESSION_ID, None, &servers())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  assert_eq!(
    adapter
      .resume_session_with_mcp(SESSION_ID, &servers())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported
  );
  assert_eq!(fixture.methods(), ["runtime/capabilities"]);
  adapter.resume_session(SESSION_ID).await.unwrap();
  assert_eq!(
    &fixture.methods()[1..],
    [
      "session/list",
      "session/lifecycle/ensureReady",
      "session/read",
      "session/subscribe"
    ]
  );
  adapter.close().await.unwrap();

  for (scenario, kind) in [
    ("already_resident", ErrorKind::Conflict),
    ("wrong_lifecycle_id", ErrorKind::StaleTarget),
  ] {
    let fixture = Fixture::new();
    let adapter = fixture.adapter("0.18.0", scenario).await;
    assert_eq!(
      adapter
        .resume_session_with_mcp(SESSION_ID, &servers())
        .await
        .unwrap_err()
        .kind,
      kind
    );
    assert_eq!(&fixture.methods()[1..], ["session/list", "session/lifecycle/getState"]);
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn uncertain_resume_cannot_retry_or_fall_back_to_inherited_mcp() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "wrong_resume_id").await;
  assert_eq!(
    adapter
      .resume_session_with_mcp(SESSION_ID, &servers())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
  let frames = fixture.frames();
  assert_eq!(
    &fixture.methods()[1..],
    ["session/list", "session/lifecycle/getState", "session/resume"]
  );
  assert_eq!(
    adapter.resume_session(SESSION_ID).await.unwrap_err().kind,
    ErrorKind::Uncertain
  );
  assert_eq!(
    adapter
      .resume_session_with_mcp(SESSION_ID, &servers())
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Uncertain
  );
  assert_eq!(fixture.frames(), frames);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn applies_and_clears_mcp_on_the_exact_session_with_fresh_subscriptions() {
  let fixture = Fixture::new();
  let adapter = fixture.adapter("0.18.0", "").await;
  let target = adapter.create_session_with_id(SESSION_ID, None).await.unwrap().target;
  let mut events = adapter.subscribe();
  adapter.verify_resident_session(&target).await.unwrap();
  assert_eq!(adapter.inspect_session_mcp_activation(&target).await.unwrap(), 1);
  assert_eq!(
    adapter
      .apply_session_mcp_configuration(&target, 1, &servers())
      .await
      .unwrap(),
    2
  );
  assert_eq!(adapter.inspect_session_mcp_activation(&target).await.unwrap(), 2);
  adapter.verify_resident_session(&target).await.unwrap();
  assert_eq!(
    adapter.apply_session_mcp_configuration(&target, 2, &[]).await.unwrap(),
    3
  );
  assert_eq!(adapter.inspect_session_mcp_activation(&target).await.unwrap(), 3);
  assert!(adapter.inner.mcp_activation(SESSION_ID).is_none());
  adapter.verify_resident_session(&target).await.unwrap();
  let states = std::iter::from_fn(|| events.try_recv().ok())
    .filter_map(|event| match event.kind {
      RuntimeEventKind::State(state) => Some(state.status),
      _ => None,
    })
    .collect::<Vec<_>>();
  assert_eq!(states, [ExecutionState::Idle, ExecutionState::Idle]);

  let frames = fixture.frames();
  let applied = frames
    .iter()
    .filter(|frame| frame["method"] == "session/resume")
    .collect::<Vec<_>>();
  assert_eq!(applied.len(), 2);
  assert_eq!(applied[0]["params"]["mcpServers"], expected_servers());
  assert_eq!(applied[1]["params"]["mcpServers"], json!([]));
  assert!(applied.iter().all(|frame| frame["params"]["sessionId"] == SESSION_ID));
  let methods = fixture.methods();
  assert_eq!(
    methods
      .iter()
      .filter(|method| method.as_str() == "session/lifecycle/stop")
      .count(),
    2
  );
  assert_eq!(
    methods
      .iter()
      .filter(|method| method.as_str() == "session/subscribe")
      .count(),
    3
  );
  assert!(
    !methods
      .iter()
      .any(|method| matches!(method.as_str(), "v4/command" | "session/lifecycle/ensureReady"))
  );
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn apply_rejects_stale_targets_inflight_input_and_native_activity_before_stop() {
  for scenario in ["queued_work", "foreign_work", "pending_request", "active_goal"] {
    let fixture = Fixture::new();
    let adapter = fixture.adapter("0.18.0", scenario).await;
    let target = adapter.create_session_with_id(SESSION_ID, None).await.unwrap().target;
    let gate = adapter.inner.session_mutation_gate(SESSION_ID);
    let _active_input = gate.mcp_apply.try_read().unwrap();
    let before = fixture.frames().len();
    assert_eq!(
      adapter
        .apply_session_mcp_configuration(&target, 1, &servers())
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Conflict
    );
    assert_eq!(fixture.frames().len(), before);
    assert!(
      adapter
        .inner
        .session_mutation_gate("sess_sibling")
        .mcp_apply
        .try_write()
        .is_ok()
    );
    drop(_active_input);
    assert_eq!(
      adapter
        .apply_session_mcp_configuration(&target, 2, &servers())
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Conflict
    );
    assert_eq!(
      adapter
        .apply_session_mcp_configuration(&target, 1, &servers())
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Conflict
    );
    let wrong_runtime = SessionTarget {
      instance_id: "previous-instance".into(),
      ..target
    };
    assert_eq!(
      adapter
        .inspect_session_mcp_activation(&wrong_runtime)
        .await
        .unwrap_err()
        .kind,
      ErrorKind::StaleTarget
    );
    assert_eq!(
      adapter
        .apply_session_mcp_configuration(&wrong_runtime, 1, &servers())
        .await
        .unwrap_err()
        .kind,
      ErrorKind::StaleTarget
    );
    assert!(
      !fixture
        .methods()
        .iter()
        .any(|method| matches!(method.as_str(), "session/lifecycle/stop" | "session/resume"))
    );
    assert!(adapter.inner.mcp_activation(SESSION_ID).is_none());
    adapter.close().await.unwrap();
  }
}

#[tokio::test]
async fn apply_uncertain_stop_or_resume_blocks_old_binding_and_inherited_fallback() {
  for scenario in ["bad_stop_ack", "wrong_resume_id"] {
    let fixture = Fixture::new();
    let adapter = fixture.adapter("0.18.0", scenario).await;
    let target = adapter.create_session_with_id(SESSION_ID, None).await.unwrap().target;
    let error = adapter
      .apply_session_mcp_configuration(&target, 1, &servers())
      .await
      .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Uncertain);
    assert!(matches!(
      adapter.inner.mcp_activation(SESSION_ID),
      Some(Activation::Pending)
    ));
    let before = fixture.frames();
    let error = adapter.verify_resident_session(&target).await.unwrap_err();
    assert!(matches!(error.kind, ErrorKind::StaleTarget | ErrorKind::Uncertain));
    assert_eq!(
      adapter.resume_session(SESSION_ID).await.unwrap_err().kind,
      ErrorKind::Uncertain
    );
    assert_eq!(
      adapter
        .resume_session_with_mcp(SESSION_ID, &servers())
        .await
        .unwrap_err()
        .kind,
      ErrorKind::Uncertain
    );
    let error = adapter
      .execute(InteractionRequest {
        request_id: "prompt".into(),
        target,
        command: Command::Message {
          input: MessageInput {
            text: "Fixture".into(),
            ..Default::default()
          },
          delivery: DeliveryMode::Queue,
        },
      })
      .await
      .unwrap_err();
    assert!(matches!(error.kind, ErrorKind::StaleTarget | ErrorKind::Uncertain));
    assert_eq!(fixture.frames(), before);
    adapter.close().await.unwrap();
  }
}
