use super::{
  MODEL, has_current_prompt, is_native_web_search, model_config, model_tools, only_runtime, profile_input, wait_idle,
};
use std::{env, fs, path::PathBuf, time::Duration};
use tokio::time::timeout;
use tokn_interaction_tests::{ModelServer, ModelStep, TestResult};
use tokn_session_sdk::{
  Client, DaemonError, Error, Event, HostedClient, InputDeliveryStatus, InputReceiptLookup, Message, Provider,
  SessionObservation, SessionObserver, SessionView, UpdateLevel, Uuid, codex::CodexWebSearchPolicy,
};

const DEFAULT_PROFILE: &str = "Offline Codex receipt fixture default";
const PROFILE: &str = "Offline Codex receipt fixture selected profile";
const INITIAL_PROMPT: &str = "Initialize the local Codex receipt fixture.";
const ATTACHED_PROMPT: &str = "Accept the attached local image in this follow-up.";
const FRESH_PROMPT: &str = "Reply after resuming the exact thread on its current profile.";
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(20);
// A solid 32×32 PNG for the actual Codex follow-up.
const PNG: &[u8] = &[
  137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 32, 0, 0, 0, 32, 8, 2, 0, 0, 0, 252, 24, 237,
  163, 0, 0, 0, 49, 73, 68, 65, 84, 120, 156, 99, 120, 61, 77, 153, 166, 136, 97, 212, 130, 209, 32, 26, 77, 69, 163,
  249, 96, 180, 168, 24, 45, 77, 71, 235, 131, 209, 42, 115, 180, 85, 49, 218, 46, 26, 109, 58, 78, 27, 34, 249, 0, 0,
  129, 50, 144, 91, 59, 186, 0, 149, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[tokio::test]
#[ignore = "requires the pinned Codex CLI package in the network-disabled SDK Docker runner"]
async fn sdk_recovers_codex_followup_receipts_after_daemon_restart() -> TestResult {
  let root = PathBuf::from(env::var_os("TOKN_SDK_TEST_ROOT").ok_or("Missing fixture home")?);
  let cli = PathBuf::from(env::var_os("TOKN_SDK_TEST_CLI").ok_or("Missing fixture CLI")?);
  let codex_home = PathBuf::from(env::var_os("CODEX_HOME").ok_or("Missing isolated Codex home")?);
  let executable = env::var("TOKN_SESSION_CODEX_EXECUTABLE")?;
  let project_dir = root.join("codex-restart-receipts");
  fs::create_dir(&project_dir)?;
  fs::create_dir_all(&codex_home)?;
  let notes = project_dir.join("notes.txt");
  let project_bytes = "Nothing in this receipt fixture should edit the project.\n";
  fs::write(&notes, project_bytes)?;
  let model = ModelServer::start(
    (0..3)
      .map(|_| ModelStep::text("Local Codex receipt fixture result."))
      .collect(),
  )
  .await?;
  let config_path = codex_home.join("config.toml");
  let config = model_config(&project_dir, &model, MODEL, "cached");
  fs::write(&config_path, &config)?;

  assert!(Client::connect().await?.is_none());
  let client = Client::connect_or_start(&cli).await?;
  let project = client.register_project(&project_dir).await?;
  let initial_profiles = client
    .save_codex_runtime_profile(
      client.runtime_profiles().await?.revision,
      profile_input(DEFAULT_PROFILE, executable.clone(), &project_dir, &codex_home, true),
      CodexWebSearchPolicy::Inherit,
    )
    .await?;
  let profiles = client
    .save_codex_runtime_profile(
      initial_profiles.revision,
      profile_input(PROFILE, executable, &project_dir, &codex_home, false),
      CodexWebSearchPolicy::Disabled,
    )
    .await?;
  let profile = profiles
    .profiles
    .iter()
    .find(|profile| profile.name == PROFILE)
    .ok_or("Missing selected Codex profile")?;
  let draft = client
    .prepare_session_using(
      &project,
      Provider::Codex,
      Some(&profile.profile_id),
      Uuid::new_v4(),
      INITIAL_PROMPT,
    )
    .await?;
  let mut observer = SessionObserver::for_creation(draft.request_id, UpdateLevel::Messages);
  let SessionObservation::Ready(client) = timeout(OBSERVATION_TIMEOUT, observer.next()).await?? else {
    return Err("The observer did not subscribe before creation".into());
  };
  let session = client.create_session(&draft).await?;
  timeout(OBSERVATION_TIMEOUT, async {
    loop {
      match observer.next().await? {
        SessionObservation::Changed {
          event: Event::ManagedSessionChanged(snapshot),
          ..
        } => {
          assert_eq!(snapshot.request_id, draft.request_id);
          return Ok::<_, Error>(());
        }
        SessionObservation::Changed { .. } | SessionObservation::Refresh(_) => {}
        _ => panic!("The observer lost its subscription during creation"),
      }
    }
  })
  .await??;
  assert!(
    !model_tools(&model, 1, INITIAL_PROMPT)
      .await?
      .iter()
      .any(is_native_web_search)
  );
  let snapshot = wait_idle(&session).await?;
  let native = snapshot.session_id.ok_or("Missing exact native Codex thread")?;
  let key = snapshot.session_key.ok_or("Missing exact SDK session key")?;
  observer.pin_session(&key)?;
  let original = wait_for_prompt(&mut observer, &key, INITIAL_PROMPT).await?;
  let runtime = only_runtime(&client, &profile.profile_id, profiles.revision).await?;
  let hosted = hosted_client().await?;
  let hosted_session = hosted.session_by_key(&key);

  let request_id = Uuid::new_v4();
  let upload = session.image_upload(Uuid::new_v4()).await?;
  let image = upload.stage(PNG, "image/png", Some("receipt.png")).await?;
  let message = session
    .attach_images(Message::new(request_id, ATTACHED_PROMPT), std::slice::from_ref(&image))
    .await?;
  let lookup = hosted_session.prepare_input_receipt(&message).await?;
  let saved_lookup = serde_json::to_string(&lookup)?;
  assert_eq!(
    saved_lookup,
    serde_json::to_string(&session.prepare_input_receipt(&message).await?)?,
    "Both daemon listeners must prepare the same input identity"
  );
  assert!(!saved_lookup.contains(ATTACHED_PROMPT));
  assert!(!saved_lookup.contains(image.image_id()));
  assert_eq!(
    session.lookup_input_receipt(&lookup).await?.status,
    InputDeliveryStatus::Unknown
  );
  assert_eq!(model.requests().len(), 1, "Preparing a receipt sent model input");
  let accepted = session.send(&message).await?;
  assert_eq!(accepted.status, InputDeliveryStatus::Accepted, "{accepted:?}");
  model.wait_for_requests(2).await?;
  let requests = model.requests();
  assert_eq!(requests.len(), 2);
  assert!(has_current_prompt(&requests[1], ATTACHED_PROMPT));
  assert!(
    has_current_image(&requests[1]),
    "The real Codex follow-up did not deliver its image"
  );
  wait_idle(&session).await?;
  let followup = wait_for_prompt(&mut observer, &key, ATTACHED_PROMPT).await?;
  assert_eq!(followup.cursor().subscription_id, original.cursor().subscription_id);
  assert_eq!(
    hosted_session.lookup_input_receipt(&lookup).await?.status,
    InputDeliveryStatus::Accepted
  );
  upload.release().await?;

  let updated = client
    .set_codex_web_search_policy(profiles.revision, &profile.profile_id, CodexWebSearchPolicy::Inherit)
    .await?;
  assert_eq!(updated.revision, profiles.revision + 1);
  client.shutdown().await?;
  drop((client, session, upload, hosted_session, hosted));
  timeout(OBSERVATION_TIMEOUT, async {
    loop {
      match observer.next().await? {
        SessionObservation::Stale => return Ok::<_, Error>(()),
        SessionObservation::Changed { .. } | SessionObservation::Refresh(_) | SessionObservation::Window(_) => {}
        _ => panic!("Unexpected observation before a daemon was started"),
      }
    }
  })
  .await??;
  assert!(
    timeout(Duration::from_secs(2), observer.next()).await.is_err(),
    "The offline observer must report stale once, then wait for a daemon"
  );
  assert!(Client::connect().await?.is_none());
  assert_eq!(model.requests().len(), 2, "Passive observation sent model input");

  Client::connect_or_start(&cli).await?;
  let SessionObservation::Ready(client) = timeout(OBSERVATION_TIMEOUT, observer.next()).await?? else {
    return Err("The observer did not subscribe to the replacement daemon".into());
  };
  let hosted = hosted_client().await?;
  assert_cold(&client, &model).await?;
  let by_key = client.session_by_key(key.clone());
  let restored_view = wait_for_prompt(&mut observer, &key, ATTACHED_PROMPT).await?;
  assert_ne!(
    restored_view.cursor().subscription_id,
    original.cursor().subscription_id
  );
  assert!(contains_prompt(&restored_view, INITIAL_PROMPT));
  assert!(by_key.pending_interactions().await?.is_empty());
  let hosted_by_key = hosted.session_by_key(&key);
  let by_request = client
    .recover_session(&draft, Some(&key))
    .await?
    .ok_or("Missing prepared Codex launch after restart")?;
  let recovered = by_request.snapshot().await?.ok_or("Missing recovered Codex session")?;
  assert_eq!(recovered.request_id, draft.request_id);
  assert_eq!(recovered.session_id.as_deref(), Some(native.as_str()));
  assert_eq!(recovered.session_key.as_deref(), Some(key.as_str()));
  assert_cold(&client, &model).await?;
  let restored: InputReceiptLookup = serde_json::from_str(&saved_lookup)?;
  assert_eq!(restored.request_id(), request_id);
  assert_eq!(restored.session_key(), key);
  for session in [&by_key, &by_request, &hosted_by_key] {
    assert_eq!(
      session.lookup_input_receipt(&restored).await?.status,
      InputDeliveryStatus::Accepted,
      "The retained receipt must survive restart on both daemon listeners"
    );
  }
  assert_cold(&client, &model).await?;
  assert_eq!(
    by_request.input_receipt(&message).await?.status,
    InputDeliveryStatus::Accepted
  );

  // Neither the original staged image nor a replacement upload exists now.
  // A retry must return the stored outcome before it tries to resolve either.
  assert_eq!(by_key.send(&message).await?.status, InputDeliveryStatus::Accepted);
  assert_eq!(
    hosted_by_key.send(&message).await?.status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    by_request.begin_send(&message).await?.status,
    InputDeliveryStatus::Accepted
  );
  let mut changed_text = message.clone();
  changed_text.text = "This different payload must stay unsent.".into();
  let mut changed_image = message.clone();
  changed_image.image_ids = vec![Uuid::new_v4().to_string()];
  for changed in [&changed_text, &changed_image] {
    let lookup = by_key.prepare_input_receipt(changed).await?;
    assert_eq!(
      hosted_by_key.lookup_input_receipt(&lookup).await?.status,
      InputDeliveryStatus::Unknown
    );
    let conflict = by_key.send(changed).await?;
    assert_eq!(conflict.status, InputDeliveryStatus::NotSent, "{conflict:?}");
    assert!(
      conflict.message.contains("different message"),
      "Expected a receipt conflict before resolving an image: {conflict:?}"
    );
  }
  assert_cold(&client, &model).await?;
  assert_eq!(
    by_key.lookup_input_receipt(&restored).await?.status,
    InputDeliveryStatus::Accepted
  );

  let fresh = Message::new(Uuid::new_v4(), FRESH_PROMPT);
  let fresh_lookup = by_key.prepare_input_receipt(&fresh).await?;
  let connection = hosted_connection().await?;
  let lost_reply = Client::connect_remote(move |command, payload| {
    let connection = connection.clone();
    async move {
      let reply: serde_json::Value = connection.call_checked(command, payload).await?;
      if command == "submit_session_input" && reply["status"] == "accepted" {
        return Err(DaemonError::DeliveryUnknown(
          "Fixture lost the admitted Send response".into(),
        ));
      }
      Ok(reply)
    }
  })
  .await?;
  assert!(matches!(
    lost_reply.session_by_key(&key).send(&fresh).await,
    Err(Error::Daemon(DaemonError::DeliveryUnknown(_)))
  ));
  assert_eq!(
    hosted_by_key.lookup_input_receipt(&fresh_lookup).await?.status,
    InputDeliveryStatus::Accepted
  );
  assert_eq!(
    by_key.lookup_input_receipt(&fresh_lookup).await?.status,
    InputDeliveryStatus::Accepted
  );
  assert!(
    model_tools(&model, 3, FRESH_PROMPT)
      .await?
      .iter()
      .any(is_native_web_search)
  );
  let final_snapshot = wait_idle(&by_request).await?;
  assert_eq!(final_snapshot.session_id.as_deref(), Some(native.as_str()));
  assert_eq!(final_snapshot.session_key.as_deref(), Some(key.as_str()));
  let resumed = only_runtime(&client, &profile.profile_id, updated.revision).await?;
  assert_ne!(resumed.instance_id, runtime.instance_id);
  assert_eq!(model.requests().len(), 3);
  wait_for_prompt(&mut observer, &key, FRESH_PROMPT).await?;
  observer.close().await?;
  client.shutdown().await?;
  assert!(Client::connect().await?.is_none());
  assert_eq!(fs::read_to_string(config_path)?, config);
  assert_eq!(fs::read_to_string(notes)?, project_bytes);
  Ok(())
}

fn contains_prompt(view: &SessionView, prompt: &str) -> bool {
  view
    .timeline()
    .any(|row| row.role.as_deref() == Some("user") && row.summary.contains(prompt))
}

async fn wait_for_prompt(observer: &mut SessionObserver, key: &str, prompt: &str) -> TestResult<SessionView> {
  timeout(OBSERVATION_TIMEOUT, async {
    loop {
      match observer.next().await? {
        SessionObservation::Window(view) => {
          assert_eq!(view.session_key(), key);
          assert_eq!(view.level(), UpdateLevel::Messages);
          if contains_prompt(&view, prompt) {
            return Ok(view);
          }
        }
        SessionObservation::Changed { .. } | SessionObservation::Refresh(_) => {}
        _ => return Err("The observer lost its pinned session".into()),
      }
    }
  })
  .await?
}

async fn hosted_client() -> TestResult<Client> {
  Ok(Client::from_hosted(hosted_connection().await?).await?)
}

async fn hosted_connection() -> TestResult<HostedClient> {
  let daemon = tokn_session_daemon::discover().await?.ok_or("Missing fixture daemon")?;
  Ok(daemon.hosted_client().await?)
}

async fn assert_cold(client: &Client, model: &ModelServer) -> TestResult {
  assert!(
    client.runtime_inventory().await?.runtimes.is_empty(),
    "A receipt operation started Codex"
  );
  assert_eq!(model.requests().len(), 2, "A receipt operation sent model input");
  Ok(())
}

fn has_current_image(request: &serde_json::Value) -> bool {
  request["input"]
    .as_array()
    .and_then(|items| items.iter().rfind(|item| item["role"] == "user"))
    .and_then(|item| item["content"].as_array())
    .is_some_and(|parts| {
      parts.iter().any(|part| {
        part["type"] == "input_image"
          && part["image_url"]
            .as_str()
            .is_some_and(|url| url.starts_with("data:image/"))
      })
    })
}
