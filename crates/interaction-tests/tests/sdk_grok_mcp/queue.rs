use super::{
  configure_model, foreground_requests, is_title_request, wait_for_foreground, wait_for_idle_instance,
  wait_for_input_admission, wait_for_ready_session,
};
use serde_json::{Value, json};
use std::{env, fs, path::PathBuf};
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{Client, DeliveryMode, InputDeliveryStatus, Message, Provider, Uuid};

const INITIAL: &str = "Initialize the isolated queue fixture.";
const ACTIVE: &str = "Run the active fixture turn.";
const FIRST_QUEUED: &str = "Run the first queued fixture turn.";
const SECOND_QUEUED: &str = "Run the second queued fixture turn.";
const OVERLAP: &str = "Reject the overlapping ordinary fixture prompt.";

#[tokio::test]
#[ignore = "requires pinned native Grok in the network-disabled SDK Docker runner"]
async fn sdk_queues_grok_input_during_a_native_turn() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let grok_home = PathBuf::from(env::var_os("GROK_HOME").ok_or("Missing isolated Grok home")?);
  let project_dir = root.join("queue");
  fs::create_dir(&project_dir)?;

  let (held_response, gate) = ModelStep::gated_text("The active fixture turn is complete.");
  let model = ModelServer::start_with_request_override(
    vec![
      ModelStep::text("Ready for the queue fixture."),
      held_response,
      ModelStep::text("The first follow-up finished."),
      ModelStep::text("The second follow-up finished."),
    ],
    |request| {
      is_title_request(request)
        .then(|| ModelStep::tool_call("session_title", json!({"session_title": "Grok queue SDK fixture"})))
    },
  )
  .await?;
  let config = configure_model(&grok_home, &model)?;
  fs::write(
    grok_home.join("config.toml"),
    format!("{config}\n[ui]\nfollow_up_behavior = \"queue\"\ncombine_queued_prompts = false\n"),
  )?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let draft = client.prepare_session(&project, Provider::Grok, INITIAL).await?;
  let session = client.create_session(&draft).await?;
  wait_for_ready_session(&session).await?;
  let original_instance = wait_for_idle_instance(&session).await?;

  let active = Message::new(Uuid::new_v4(), ACTIVE);
  assert_eq!(session.begin_send(&active).await?.status, InputDeliveryStatus::Pending);
  let requests = wait_for_foreground(&model, 2).await?;
  assert!(last_user_content(&requests[1])?.contains(ACTIVE));
  let status = session.input_status().await?;
  assert!(
    status
      .delivery_modes
      .as_ref()
      .is_some_and(|modes| modes.contains(&DeliveryMode::Queue)),
    "Grok did not advertise queue delivery during its active turn: {status:?}"
  );

  let first = Message::new(Uuid::new_v4(), FIRST_QUEUED).with_delivery(DeliveryMode::Queue);
  let second = Message::new(Uuid::new_v4(), SECOND_QUEUED).with_delivery(DeliveryMode::Queue);
  for message in [&first, &second] {
    let receipt = session.begin_send(message).await?;
    assert_eq!(receipt.request_id, message.request_id.to_string());
    assert!(
      matches!(
        receipt.status,
        InputDeliveryStatus::Pending | InputDeliveryStatus::Accepted
      ),
      "Grok could not start the queued submission: {}",
      receipt.message
    );
    let receipt = wait_for_input_admission(&session, message).await?;
    assert_eq!(receipt.request_id, message.request_id.to_string());
  }
  let first_receipt = session.input_receipt(&first).await?;
  let retry = session.begin_send(&first).await?;
  assert_eq!(serde_json::to_value(retry)?, serde_json::to_value(first_receipt)?);
  let overlap = Message::new(Uuid::new_v4(), OVERLAP).with_delivery(DeliveryMode::Prompt);
  let rejected = session.begin_send(&overlap).await?;
  assert_eq!(rejected.status, InputDeliveryStatus::NotSent, "{}", rejected.message);
  assert_eq!(
    session.input_receipt(&active).await?.status,
    InputDeliveryStatus::Pending
  );
  assert_eq!(
    foreground_requests(&model).len(),
    2,
    "queued prompts reached the model before the active turn finished"
  );

  gate.release();
  wait_for_input_admission(&session, &active).await?;
  wait_for_foreground(&model, 4).await.map_err(|error| {
    let observed: Vec<_> = foreground_requests(&model)
      .iter()
      .filter_map(|request| last_user_content(request).ok())
      .collect();
    format!("Grok did not drain both queued turns: {error}. Observed user messages: {observed:?}")
  })?;
  assert_eq!(wait_for_idle_instance(&session).await?, original_instance);
  let requests = foreground_requests(&model);
  assert_eq!(
    requests.len(),
    4,
    "unexpected foreground model traffic after draining the queue"
  );
  let expected = [INITIAL, ACTIVE, FIRST_QUEUED, SECOND_QUEUED];
  for (request, prompt) in requests.iter().zip(expected) {
    let content = last_user_content(request)?;
    let observed: Vec<_> = expected
      .into_iter()
      .filter(|marker| content.contains(*marker))
      .collect();
    assert_eq!(observed, [prompt], "Grok changed the order or combined queued prompts");
    assert_eq!(content.matches(prompt).count(), 1, "Grok repeated a fixture prompt");
  }
  assert!(
    requests
      .iter()
      .all(|request| !request["messages"].to_string().contains(OVERLAP))
  );

  let inventory = client.runtime_inventory().await?;
  let runtime = inventory
    .runtimes
    .iter()
    .find(|runtime| runtime.instance_id == original_instance)
    .ok_or("Could not find the native Grok runtime to close")?;
  assert!(client.close_runtime(Uuid::new_v4(), runtime).await?);
  let model_count = model.requests().len();
  let inactive = session.input_status().await?;
  assert!(
    inactive
      .delivery_modes
      .as_ref()
      .is_none_or(|modes| !modes.contains(&DeliveryMode::Queue)),
    "Grok advertised queue delivery without a live binding: {inactive:?}"
  );
  let unbound =
    Message::new(Uuid::new_v4(), "Reject queue delivery without a live runtime.").with_delivery(DeliveryMode::Queue);
  let rejected = session.begin_send(&unbound).await?;
  assert_eq!(rejected.status, InputDeliveryStatus::NotSent, "{}", rejected.message);
  assert!(
    client.runtime_inventory().await?.runtimes.is_empty(),
    "queue delivery started a new native runtime"
  );
  assert_eq!(
    model.requests().len(),
    model_count,
    "unbound queue delivery reached the model"
  );
  client.shutdown().await?;
  Ok(())
}

fn last_user_content(request: &Value) -> TestResult<String> {
  let message = request["messages"]
    .as_array()
    .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
    .ok_or("Grok sent no user message to the fixture model")?;
  Ok(message["content"].to_string())
}
