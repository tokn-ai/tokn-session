use super::*;

const PARENT: &str = "fixture-session";
const CHILD: &str = "fixture-child";
const OTHER_PARENT: &str = "fixture-other-parent";

async fn requested(events: &mut broadcast::Receiver<RuntimeEvent>, session: &str, title: &str) -> PendingInteraction {
  let event = event(events, |kind| matches!(kind, RuntimeEventKind::InteractionRequested(_))).await;
  assert_eq!(event.session_id.as_deref(), Some(session));
  let RuntimeEventKind::InteractionRequested(pending) = event.kind else {
    unreachable!()
  };
  assert_eq!(pending.session_id.as_deref(), Some(session));
  assert_eq!(pending.title, title);
  assert_eq!(
    pending.native["permission_decisions"],
    serde_json::json!(["allow_once", "deny"])
  );
  pending
}

async fn child_pending(adapter: &GrokAdapter, parent: &SessionTarget) -> Vec<PendingInteraction> {
  match adapter
    .execute(request(parent, Command::PendingChildInteractions))
    .await
    .unwrap()
  {
    Reply::ChildInteractions(items) => items,
    reply => panic!("Expected child permissions, got {reply:?}"),
  }
}

fn reply_to_child(
  parent: &SessionTarget,
  child: &str,
  interaction: &PendingInteraction,
  decision: PermissionDecision,
) -> InteractionRequest {
  request(
    parent,
    Command::RespondChild {
      child_session_id: child.into(),
      interaction_id: interaction.interaction_id.clone(),
      response: InteractionResponse::Permission { decision },
    },
  )
}

#[tokio::test]
async fn grok_child_permissions_preserve_exact_origin_without_replaying() {
  let (adapter, project) = launch("child-permissions").await;
  let parent = adapter.create_session(None).await.unwrap().target;
  let other_parent = adapter.create_session(None).await.unwrap().target;
  assert_eq!(parent.session_id.as_deref(), Some(PARENT));
  assert_eq!(other_parent.session_id.as_deref(), Some(OTHER_PARENT));
  assert!(adapter.descriptor().capabilities.supports(Operation::ChildInteractions));
  let mut events = adapter.subscribe();
  let service = InteractionService::default();
  service.register(std::sync::Arc::new(adapter.clone())).unwrap();
  let input = message(&parent, DeliveryMode::Prompt);
  let prompt = tokio::spawn({
    let service = service.clone();
    async move { service.execute(input).await }
  });
  let root = requested(&mut events, PARENT, "Parent").await;
  let child = requested(&mut events, CHILD, "Child").await;
  assert_ne!(root.interaction_id, child.interaction_id);
  assert!(child_pending(&adapter, &other_parent).await.is_empty());

  let Reply::Interactions(standalone) = adapter
    .execute(request(&parent, Command::PendingInteractions))
    .await
    .unwrap()
  else {
    panic!("Expected standalone root permissions")
  };
  assert_eq!(standalone.len(), 1);
  assert_eq!(standalone[0].interaction_id, root.interaction_id);
  let listed = child_pending(&adapter, &parent).await;
  assert_eq!(listed.len(), 1);
  assert_eq!(listed[0].session_id.as_deref(), Some(CHILD));
  assert_eq!(listed[0].interaction_id, child.interaction_id);
  assert_eq!(listed[0].native["response_pending"], false);
  assert!(!prompt.is_finished());

  let trace_path = project.path().join("methods.txt");
  for (target, subagent, item) in [
    (&other_parent, CHILD, &child),
    (&parent, "fixture-unknown-origin", &child),
    (&parent, CHILD, &root),
  ] {
    let failure = adapter
      .execute(reply_to_child(target, subagent, item, PermissionDecision::Deny))
      .await
      .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::StaleTarget);
  }
  let as_root = request(
    &parent,
    Command::Respond {
      interaction_id: child.interaction_id.clone(),
      response: InteractionResponse::Permission {
        decision: PermissionDecision::AllowOnce,
      },
    },
  );
  assert_eq!(adapter.execute(as_root).await.unwrap_err().kind, ErrorKind::StaleTarget);
  let non_offered = reply_to_child(&parent, CHILD, &child, PermissionDecision::AllowAlways);
  assert_eq!(
    adapter.execute(non_offered).await.unwrap_err().kind,
    ErrorKind::Unsupported
  );
  assert!(!std::fs::read_to_string(&trace_path).unwrap().contains("answered:"));

  // Successful standalone root approval uses its original numeric RPC ID.
  let root_reply = request(
    &parent,
    Command::Respond {
      interaction_id: root.interaction_id,
      response: InteractionResponse::Permission {
        decision: PermissionDecision::AllowOnce,
      },
    },
  );
  assert!(matches!(
    adapter.execute(root_reply).await.unwrap(),
    Reply::Acknowledged
  ));
  tokio::time::timeout(Duration::from_secs(5), prompt)
    .await
    .expect("Grok should finish the parent prompt")
    .unwrap()
    .unwrap();

  // A mismatched finish attempt did not retire the child. The exact child
  // remains answerable after the parent has no current prompt.
  let Reply::State(state) = adapter.execute(request(&parent, Command::State)).await.unwrap() else {
    panic!("Expected parent state")
  };
  assert_eq!(state.status, ExecutionState::Idle);
  assert_eq!(
    child_pending(&adapter, &parent).await[0].interaction_id,
    child.interaction_id
  );

  // A fresh roster is required for selection even when an earlier read
  // returned the same pending business ID.
  let mode = trace_path.with_file_name("roster-mode");
  std::fs::write(&mode, "empty").unwrap();
  assert!(child_pending(&adapter, &parent).await.is_empty());
  for unavailable in ["empty", "replaced"] {
    std::fs::write(&mode, unavailable).unwrap();
    let failure = adapter
      .execute(reply_to_child(&parent, CHILD, &child, PermissionDecision::Deny))
      .await
      .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::StaleTarget);
  }
  std::fs::remove_file(mode).unwrap();
  assert!(
    !std::fs::read_to_string(&trace_path)
      .unwrap()
      .contains("answered:child-fixture-rpc")
  );

  // Refresh the shared service baseline before submission. An exact service
  // retry observes the first acknowledgement without a second reverse reply.
  assert!(matches!(
    service
      .execute(request(&parent, Command::PendingChildInteractions))
      .await
      .unwrap(),
    Reply::ChildInteractions(items) if items.len() == 1 && items[0].interaction_id == child.interaction_id
  ));
  let selected = reply_to_child(&parent, CHILD, &child, PermissionDecision::AllowOnce);
  for _ in 0..2 {
    assert!(matches!(
      service.execute(selected.clone()).await.unwrap(),
      Reply::Acknowledged
    ));
  }
  let resolved = event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionResolved { interaction_id } if *interaction_id == child.interaction_id)
  })
  .await;
  assert_eq!(resolved.session_id.as_deref(), Some(CHILD));
  assert!(child_pending(&adapter, &parent).await.is_empty());
  assert_eq!(
    adapter
      .execute(reply_to_child(&parent, CHILD, &child, PermissionDecision::Deny))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );

  let trace = wait_for_trace(&trace_path, "cancelled:late-fixture-rpc").await;
  assert_eq!(
    trace
      .lines()
      .filter(|line| line.starts_with("answered:"))
      .collect::<Vec<_>>(),
    ["answered:71:Parent-once", "answered:child-fixture-rpc:Child-once"],
  );
  let mut refused: Vec<_> = trace.lines().filter(|line| line.starts_with("cancelled:")).collect();
  refused.sort_unstable();
  assert_eq!(
    refused,
    [
      "cancelled:late-fixture-rpc",
      "cancelled:missing-witness-rpc",
      "cancelled:wrong-origin-rpc",
    ],
  );
  assert_eq!(trace.lines().filter(|line| *line == "session/prompt").count(), 1);
  adapter.close().await.unwrap();
}

pub(super) async fn wait_for_trace(path: &std::path::Path, line: &str) -> String {
  tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let trace = std::fs::read_to_string(path).unwrap();
      if trace.lines().any(|observed| observed == line) {
        return trace;
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .expect("Native peer should observe the expected reverse reply")
}

#[tokio::test]
async fn grok_child_permissions_fail_closed_on_a_reused_reverse_envelope() {
  let (adapter, project) = launch("child-permissions-duplicate-envelope").await;
  let parent = adapter.create_session(None).await.unwrap().target;
  let mut events = adapter.subscribe();
  let input = message(&parent, DeliveryMode::Prompt);
  let prompt = tokio::spawn({
    let adapter = adapter.clone();
    async move { adapter.execute(input).await }
  });
  requested(&mut events, PARENT, "Parent").await;
  requested(&mut events, CHILD, "Child").await;
  event(&mut events, |kind| {
    matches!(kind, RuntimeEventKind::Disconnected { .. })
  })
  .await;
  assert!(prompt.await.unwrap().is_err());
  adapter.close().await.unwrap();
  let trace = std::fs::read_to_string(project.path().join("methods.txt")).unwrap();
  assert_eq!(trace, "initialize\nsession/new\nsession/prompt\n");
}

#[tokio::test]
async fn grok_child_permissions_require_the_verified_native_version() {
  let (adapter, project) = launch("child-permissions-other-version").await;
  let parent = adapter.create_session(None).await.unwrap().target;
  let caps = adapter.descriptor().capabilities;
  assert!(caps.supports(Operation::PendingInteractions));
  assert!(caps.supports(Operation::Respond));
  assert!(!caps.supports(Operation::ChildInteractions));
  assert_eq!(
    adapter
      .execute(request(&parent, Command::PendingChildInteractions))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::Unsupported,
  );
  adapter.close().await.unwrap();
  let trace = std::fs::read_to_string(project.path().join("methods.txt")).unwrap();
  assert_eq!(trace, "initialize\nsession/new\n");
}
