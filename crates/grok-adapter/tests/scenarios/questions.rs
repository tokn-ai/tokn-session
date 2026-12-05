use super::{child_permissions::wait_for_trace, *};

fn respond(target: &SessionTarget, interaction_id: &str, response: InteractionResponse) -> InteractionRequest {
  request(
    target,
    Command::Respond {
      interaction_id: interaction_id.into(),
      response,
    },
  )
}

async fn pending(adapter: &GrokAdapter, target: &SessionTarget) -> Vec<PendingInteraction> {
  let Reply::Interactions(pending) = adapter
    .execute(request(target, Command::PendingInteractions))
    .await
    .unwrap()
  else {
    panic!("Expected live interactions");
  };
  pending
}

async fn requested(
  events: &mut broadcast::Receiver<RuntimeEvent>,
  parent: &SessionTarget,
  kind: InteractionKind,
) -> PendingInteraction {
  let event = event(events, |kind| matches!(kind, RuntimeEventKind::InteractionRequested(_))).await;
  assert_eq!(event.session_id, parent.session_id);
  let RuntimeEventKind::InteractionRequested(item) = event.kind else {
    unreachable!()
  };
  assert_eq!(item.session_id, parent.session_id);
  assert_eq!(item.kind, kind);
  item
}

fn fixture_answers(items: &[QuestionItem]) -> Vec<QuestionAnswer> {
  assert_eq!(items.len(), 3);
  assert_eq!(items[0].prompt, "Pick a fixture color?");
  assert_eq!(items[0].options[1].label, "Gold");
  assert!(
    items[0].options[1]
      .description
      .as_deref()
      .unwrap()
      .starts_with("Second color")
  );
  assert_ne!(items[0].question_id, "native-color");
  assert!(!items[0].multiple);
  assert!(items[1].multiple);
  assert!(items[2].allows_free_text);
  assert!(items[0].allows_option_notes);
  let [color, shapes, note] = items else { unreachable!() };
  vec![
    QuestionAnswer {
      question_id: color.question_id.clone(),
      answers: vec!["Gold".into()],
      custom: None,
    },
    QuestionAnswer {
      question_id: shapes.question_id.clone(),
      answers: vec!["Circle".into(), "Triangle".into()],
      custom: None,
    },
    QuestionAnswer {
      question_id: note.question_id.clone(),
      answers: Vec::new(),
      custom: Some("Disposable fixture note".into()),
    },
  ]
}

#[tokio::test]
async fn grok_root_question_follows_the_permission_phase_and_reuses_exact_response_receipt() {
  let (adapter, fixture) = launch("questions-accept").await;
  let root = adapter.create_session(None).await.unwrap().target;
  let unrelated = adapter.create_session(None).await.unwrap().target;
  let mut events = adapter.subscribe();
  let service = InteractionService::default();
  service.register(std::sync::Arc::new(adapter.clone())).unwrap();
  let sender = service.clone();
  let input = message(&root, DeliveryMode::Prompt);
  let turn = tokio::spawn(async move { sender.execute(input).await });

  let permission = requested(&mut events, &root, InteractionKind::Permission).await;
  let trace = fixture.path().join("methods.txt");
  wait_for_trace(&trace, "refused:wrong-phase").await;
  assert_eq!(
    pending(&adapter, &root).await[0].interaction_id,
    permission.interaction_id
  );
  assert!(!turn.is_finished());
  let allow = InteractionResponse::Permission {
    decision: PermissionDecision::AllowOnce,
  };
  assert!(matches!(
    adapter
      .execute(respond(&root, &permission.interaction_id, allow.clone()))
      .await
      .unwrap(),
    Reply::Acknowledged
  ));

  let question = requested(&mut events, &root, InteractionKind::Question).await;
  assert_ne!(question.interaction_id, permission.interaction_id);
  let rows = pending(&adapter, &root).await;
  assert_eq!(rows.len(), 1);
  assert_eq!(rows[0].interaction_id, question.interaction_id);
  assert_eq!(rows[0].native["response_pending"], false);
  assert!(pending(&adapter, &unrelated).await.is_empty());
  assert!(matches!(
    adapter.execute(request(&root, Command::PendingChildInteractions)).await.unwrap(),
    Reply::ChildInteractions(items) if items.is_empty()
  ));
  assert!(
    adapter
      .execute(respond(&root, &question.interaction_id, allow))
      .await
      .is_err()
  );
  assert_eq!(
    adapter
      .execute(respond(
        &unrelated,
        &question.interaction_id,
        InteractionResponse::Reject
      ))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
  assert!(!turn.is_finished());

  let answers = fixture_answers(&question.questions);
  let mut unoffered = answers.clone();
  unoffered[0].answers = vec!["Unlisted".into()];
  let mut duplicate = answers.clone();
  duplicate.push(duplicate[0].clone());
  let mut multiple_single = answers.clone();
  multiple_single[0].answers.push("Blue".into());
  for invalid in [unoffered, duplicate, multiple_single, answers[0..2].to_vec()] {
    let error = adapter
      .execute(respond(
        &root,
        &question.interaction_id,
        InteractionResponse::Answers { answers: invalid },
      ))
      .await
      .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
  }

  let observed_trace = wait_for_trace(&trace, "refused:new-envelope").await;
  assert!(!observed_trace.contains("answered:"));
  let mut refusals: Vec<_> = observed_trace
    .lines()
    .filter(|line| line.starts_with("refused:"))
    .collect();
  refusals.sort_unstable();
  assert_eq!(
    refusals,
    [
      "refused:ambiguous-question",
      "refused:child-question",
      "refused:foreign-prompt",
      "refused:foreign-session",
      "refused:new-envelope",
      "refused:wrapped-question",
      "refused:wrong-phase",
    ]
  );
  let response = respond(
    &root,
    &question.interaction_id,
    InteractionResponse::Answers { answers },
  );
  assert!(matches!(
    service.execute(request(&root, Command::PendingInteractions)).await.unwrap(),
    Reply::Interactions(items) if items.len() == 1 && items[0].interaction_id == question.interaction_id
  ));
  for _ in 0..2 {
    assert!(matches!(
      service.execute(response.clone()).await.unwrap(),
      Reply::Acknowledged
    ));
  }
  let mut changed = respond(&root, &question.interaction_id, InteractionResponse::Reject);
  changed.request_id = response.request_id.clone();
  assert_eq!(service.execute(changed).await.unwrap_err().kind, ErrorKind::Conflict);
  wait_for_trace(&trace, "answered:83").await;
  assert!(!turn.is_finished());
  assert!(pending(&adapter, &root).await[0].native["response_pending"] == true);

  complete(&adapter, &root, &mut events, &fixture, &question.interaction_id, turn).await;
  assert!(matches!(service.execute(response).await.unwrap(), Reply::Acknowledged));
  let trace = std::fs::read_to_string(trace).unwrap();
  assert_eq!(trace.lines().filter(|line| *line == "answered:83").count(), 1);
  assert_eq!(trace.lines().filter(|line| *line == "session/prompt").count(), 1);
  adapter.close().await.unwrap();
}

#[tokio::test]
async fn grok_root_question_dismissal_uses_the_original_text_envelope() {
  let (adapter, fixture) = launch("questions-cancel").await;
  let root = adapter.create_session(None).await.unwrap().target;
  let mut events = adapter.subscribe();
  let sender = adapter.clone();
  let input = message(&root, DeliveryMode::Prompt);
  let turn = tokio::spawn(async move { sender.execute(input).await });
  let question = requested(&mut events, &root, InteractionKind::Question).await;
  assert!(!turn.is_finished());
  let reject = respond(&root, &question.interaction_id, InteractionResponse::Reject);
  assert!(matches!(adapter.execute(reject).await.unwrap(), Reply::Acknowledged));
  let trace = fixture.path().join("methods.txt");
  wait_for_trace(&trace, "answered:question-cancel-rpc").await;
  assert!(!turn.is_finished());
  complete(&adapter, &root, &mut events, &fixture, &question.interaction_id, turn).await;
  let trace = std::fs::read_to_string(trace).unwrap();
  assert_eq!(
    trace
      .lines()
      .filter(|line| *line == "answered:question-cancel-rpc")
      .count(),
    1
  );
  adapter.close().await.unwrap();
}

async fn complete(
  adapter: &GrokAdapter,
  root: &SessionTarget,
  events: &mut broadcast::Receiver<RuntimeEvent>,
  fixture: &TempDir,
  interaction_id: &str,
  turn: tokio::task::JoinHandle<Result<Reply, InteractionError>>,
) {
  std::fs::write(fixture.path().join("finish-question"), "").unwrap();
  let resolved = event(events, |kind| {
    matches!(kind, RuntimeEventKind::InteractionResolved { interaction_id: resolved } if resolved == interaction_id)
  })
  .await;
  assert_eq!(resolved.session_id, root.session_id);
  let reply = tokio::time::timeout(Duration::from_secs(5), turn)
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(matches!(reply, Reply::Admission(receipt) if receipt.disposition == InputDisposition::Accepted));
  assert!(pending(adapter, root).await.is_empty());
  assert_eq!(
    adapter
      .execute(respond(root, interaction_id, InteractionResponse::Reject))
      .await
      .unwrap_err()
      .kind,
    ErrorKind::StaleTarget
  );
}
