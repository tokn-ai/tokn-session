use super::{configure_model, is_title_request, wait_for_ready_session};
use serde_json::{Value, json};
use std::{
  collections::{BTreeMap, BTreeSet},
  env, fs,
  path::PathBuf,
  sync::Mutex,
  time::Duration,
};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, Event, Events, InputDeliveryStatus, InteractionKind, InteractionResponse, Message, PendingRequest,
  PermissionDecision, Provider, ResponseReceipt, Session, Uuid,
  grok::{GrokBuiltinSubagent, GrokSubagent},
};

const BUILTINS: [GrokBuiltinSubagent; 2] = [GrokBuiltinSubagent::Explore, GrokBuiltinSubagent::Plan];
const PROFILES: [&str; 2] = ["builtin", "override"];
const SPAWN_DESCRIPTION: &str = "Inspect the isolated Grok fixture";
const CHILD_PROMPT: &str = "Report on the isolated fixture";
const PROJECT_INSTRUCTIONS: &str = "Use the SDK-defined Grok project instructions";

#[tokio::test]
#[ignore = "requires pinned native Grok in the network-disabled SDK Docker runner"]
async fn sdk_preserves_grok_builtin_subagent_tools() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let grok_home = PathBuf::from(env::var_os("GROK_HOME").ok_or("Missing isolated Grok home")?);
  let model = start_model().await?;
  configure_model(&grok_home, &model)?;
  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let mut baseline = BTreeMap::new();
  for profile in PROFILES {
    let dir = root.join(profile);
    fs::create_dir(&dir)?;
    if profile == "override" {
      for builtin in BUILTINS {
        let artifact = GrokSubagent::override_builtin(builtin, SPAWN_DESCRIPTION, PROJECT_INSTRUCTIONS).render()?;
        let path = dir.join(artifact.relative_path());
        fs::create_dir_all(path.parent().ok_or("Missing Grok definition directory")?)?;
        fs::write(path, artifact.markdown())?;
      }
    }
    let project = client.register_project(&dir).await?;
    for builtin in BUILTINS {
      let name = builtin.name();
      // Each background child's completion can wake its own parent.
      let draft = client
        .prepare_session(&project, Provider::Grok, "Initialize the local fixture.")
        .await?;
      let session = client.create_session(&draft).await?;
      wait_for_ready_session(&session).await?;
      let session_key = session.session_key().await?;
      let mut events = client.events().await?;
      assert!(matches!(events.next().await?, Some(Event::Ready)));
      let prompt = parent_prompt(profile, builtin);
      let message = Message::new(Uuid::new_v4(), &prompt);
      let started = session.begin_send(&message).await?;
      assert_eq!(started.status, InputDeliveryStatus::Pending, "{profile} {name}");
      let retry = session.begin_send(&message).await?;
      assert_eq!(retry.request_id, started.request_id);
      assert_eq!(retry.status, InputDeliveryStatus::Pending, "{profile} {name}");
      wait_for_spawn_attention(&mut events, &session_key).await?;
      let request = wait_for_child(&session, &model, profile, builtin).await?;
      wait_for_parent_admission(&session, &message).await?;
      assert_eq!(
        model
          .requests()
          .iter()
          .filter(|request| is_initial_parent_request(request, &prompt))
          .count(),
        1,
        "Native Grok started the {profile} {name} parent prompt more than once"
      );
      let instructions_loaded = request["messages"].as_array().is_some_and(|messages| {
        messages
          .iter()
          .any(|message| message["role"] == "system" && message["content"].to_string().contains(PROJECT_INSTRUCTIONS))
      });
      assert_eq!(instructions_loaded, profile == "override", "{profile} {name} prompt");
      let tools: BTreeSet<_> = request["tools"]
        .as_array()
        .ok_or("Missing native child tools")?
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect();
      for required in ["read_file", "list_dir", "grep"] {
        assert!(tools.contains(required), "{profile} {name} is missing {required}");
      }
      assert_eq!(tools.contains("todo_write"), builtin == GrokBuiltinSubagent::Plan);
      for excluded in ["run_terminal_command", "run_terminal_cmd", "search_replace", "write"] {
        assert!(!tools.contains(excluded), "{profile} {name} exposed {excluded}");
      }
      if profile == "builtin" {
        baseline.insert(name, tools);
      } else {
        assert_eq!(Some(&tools), baseline.get(name), "{name} model-facing tools changed");
      }
    }
  }
  client.shutdown().await?;
  Ok(())
}

async fn start_model() -> TestResult<ModelServer> {
  let requested_spawns = Mutex::new(BTreeSet::new());
  ModelServer::start_with_request_override(Vec::new(), move |request| {
    if is_title_request(request) {
      return Some(ModelStep::tool_call(
        "session_title",
        json!({"session_title":"Grok subagent SDK fixture"}),
      ));
    }
    let mut requested = requested_spawns.lock().unwrap();
    for profile in PROFILES {
      for builtin in BUILTINS {
        if has_user_message(request, &parent_prompt(profile, builtin)) && requested.insert((profile, builtin.name())) {
          return Some(ModelStep::tool_call(
            "spawn_subagent",
            json!({
              "subagent_type": builtin.name(),
              "description": SPAWN_DESCRIPTION,
              "prompt": child_prompt(profile, builtin),
              "run_in_background": true
            }),
          ));
        }
      }
    }
    Some(ModelStep::text("The local fixture is complete."))
  })
  .await
}

async fn wait_for_spawn_attention(events: &mut Events, session_key: &str) -> TestResult {
  tokio::time::timeout(Duration::from_secs(25), async {
    while let Some(event) = events.next().await? {
      if matches!(event, Event::InteractionsChanged { session_key: Some(key) } if key == session_key) {
        return Ok(());
      }
    }
    Err("Grok fixture event stream closed before the keyed permission event".into())
  })
  .await
  .map_err(|_| "Grok did not publish the keyed permission event")?
}

async fn wait_for_parent_admission(session: &Session, message: &Message) -> TestResult {
  tokio::time::timeout(Duration::from_secs(25), async {
    loop {
      let receipt = session.input_receipt(message).await?;
      match receipt.status {
        InputDeliveryStatus::Accepted => return Ok(()),
        InputDeliveryStatus::Pending => tokio::time::sleep(Duration::from_millis(80)).await,
        status => return Err(format!("Grok fixture parent input {status:?}: {}", receipt.message).into()),
      }
    }
  })
  .await
  .map_err(|_| "Grok did not confirm the parent input after permission approval")?
}

async fn wait_for_child(
  session: &Session,
  model: &ModelServer,
  profile: &str,
  builtin: GrokBuiltinSubagent,
) -> TestResult<Value> {
  let prompt = child_prompt(profile, builtin);
  let mut approved = false;
  tokio::time::timeout(Duration::from_secs(45), async {
    loop {
      if let Some(request) = model
        .requests()
        .into_iter()
        .find(|request| !is_title_request(request) && has_user_message(request, &prompt))
      {
        return Ok(request);
      }
      let pending = session
        .pending_interactions()
        .await
        .map_err(|error| format!("Could not observe {profile} {} permissions: {error}", builtin.name()))?;
      for pending in pending {
        let PendingRequest::Native(ref native) = pending.request else {
          return Err("Unexpected managed dialog before spawning the Grok fixture child".into());
        };
        if native.response_pending {
          continue;
        }
        let details: Value = serde_json::from_str(native.details.as_deref().ok_or("Missing Grok permission preview")?)?;
        assert!(!approved, "Repeated Grok child permission");
        assert_eq!(native.kind, InteractionKind::Permission);
        assert_eq!(native.title, SPAWN_DESCRIPTION);
        assert_eq!(details["input"]["variant"], "Task");
        assert_eq!(details["input"]["description"], SPAWN_DESCRIPTION);
        assert_eq!(details["input"]["prompt"], prompt);
        assert_eq!(details["input"]["subagent_type"], builtin.name());
        assert_eq!(details["input"]["run_in_background"], true);
        assert!(native.permission_decisions.contains(&PermissionDecision::AllowOnce));
        let ResponseReceipt::Native(receipt) = session
          .respond(
            &pending,
            Uuid::new_v4(),
            InteractionResponse::Permission {
              decision: PermissionDecision::AllowOnce,
            },
          )
          .await
          .map_err(|error| {
            format!(
              "Could not approve the {profile} {} fixture spawn: {error}",
              builtin.name()
            )
          })?
        else {
          return Err("Expected a receipt for the exact Grok child permission".into());
        };
        assert!(matches!(
          receipt.status,
          InputDeliveryStatus::Accepted | InputDeliveryStatus::Pending
        ));
        approved = true;
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| {
    format!(
      "Grok did not reach the model for the {profile} {} child",
      builtin.name()
    )
  })?
}

fn parent_prompt(profile: &str, builtin: GrokBuiltinSubagent) -> String {
  format!("Start the {profile} {} fixture subagent", builtin.name())
}

fn child_prompt(profile: &str, builtin: GrokBuiltinSubagent) -> String {
  format!("{CHILD_PROMPT} from the {profile} {} child", builtin.name())
}

fn has_user_message(request: &Value, text: &str) -> bool {
  request["messages"].as_array().is_some_and(|messages| {
    messages
      .iter()
      .any(|message| message["role"] == "user" && message["content"].to_string().contains(text))
  })
}

fn is_initial_parent_request(request: &Value, prompt: &str) -> bool {
  if is_title_request(request) {
    return false;
  }
  request["messages"].as_array().is_some_and(|messages| {
    let Some(at) = messages
      .iter()
      .rposition(|message| message["role"] == "user" && message["content"].to_string().contains(prompt))
    else {
      return false;
    };
    messages[at + 1..]
      .iter()
      .all(|message| matches!(message["role"].as_str(), Some("user" | "system")))
  })
}
