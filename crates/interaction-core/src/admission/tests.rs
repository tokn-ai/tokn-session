use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "durable_tests.rs"]
mod durable_tests;

fn request(text: &str) -> SubmitSessionInputRequest {
  SubmitSessionInputRequest {
    delivery: None,
    model_selection: None,
    session_key: "session-a".into(),
    request_id: uuid::Uuid::new_v4().to_string(),
    text: text.into(),
    image_ids: Vec::new(),
    hidden_tools: HiddenTools::default(),
  }
}

#[test]
fn hidden_tools_extend_only_nonempty_input_fingerprints() {
  let mut legacy = request("prompt");
  legacy.delivery = Some(crate::DeliveryMode::Queue);
  let expected: [u8; 32] = Sha256::digest(br#"["session-input-v2","prompt",[],null,"queue"]"#).into();

  let mut wire = serde_json::to_value(&legacy).unwrap();
  assert!(wire.get("hidden_tools").is_none());
  assert_eq!(input_fingerprint(&legacy), expected);
  wire["hidden_tools"] = serde_json::json!([]);
  let explicit_empty: SubmitSessionInputRequest = serde_json::from_value(wire).unwrap();
  assert_eq!(input_fingerprint(&explicit_empty), expected);

  let mut hidden = legacy.clone();
  hidden.hidden_tools = HiddenTools::new(["WebSearch", "WebFetch"]).unwrap();
  let mut reordered = hidden.clone();
  reordered.hidden_tools = HiddenTools::new(["WebFetch", "WebSearch"]).unwrap();
  let mut different = hidden.clone();
  different.hidden_tools = HiddenTools::new(["WebFetch", "webSearch"]).unwrap();
  assert_eq!(input_fingerprint(&hidden), input_fingerprint(&reordered));
  assert_ne!(input_fingerprint(&hidden), input_fingerprint(&different));
  assert_ne!(input_fingerprint(&hidden), expected);
  validate_request(&mut hidden).unwrap();
  hidden.delivery = None;
  assert!(validate_request(&mut hidden).is_err());
}

#[tokio::test]
async fn repeated_requests_deliver_once_and_reject_conflicting_payloads() {
  let broker = InputBroker::default();
  let request = request("hello");
  let count = Arc::new(AtomicUsize::new(0));
  for _ in 0..2 {
    let delivered = count.clone();
    let result = broker
      .submit_with(request.clone(), async move {
        delivered.fetch_add(1, Ordering::SeqCst);
        Ok(Admission::Accepted)
      })
      .await;
    assert_eq!(result.status, InputDeliveryStatus::Accepted);
  }
  assert_eq!(count.load(Ordering::SeqCst), 1);
  let mut conflict = request.clone();
  conflict.text = "different".into();
  assert_eq!(
    broker
      .submit_with(conflict, async { panic!("must not send") })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
  let mut conflict = request;
  conflict.session_key = "session-b".into();
  assert_eq!(
    broker
      .submit_with(conflict, async { panic!("must not send") })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
}

#[tokio::test]
async fn serialized_attachment_payload_cannot_alias_plain_text() {
  let broker = InputBroker::default();
  let mut image = request("hello");
  image.image_ids.push(uuid::Uuid::new_v4().to_string());
  let mut text = image.clone();
  text.text = serde_json::to_string(&(&image.text, &image.image_ids)).unwrap();
  text.image_ids.clear();
  validate_request(&mut image).unwrap();
  validate_request(&mut text).unwrap();

  // The former text-only encoding and attachment encoding hashed the same bytes.
  assert_eq!(
    message_fingerprint(&image.text, &image.image_ids),
    message_fingerprint(&text.text, &text.image_ids),
  );
  assert_ne!(input_fingerprint(&image), input_fingerprint(&text));
  let admitted = broker.submit_with(image, async { Ok(Admission::Accepted) }).await;
  assert_eq!(admitted.status, InputDeliveryStatus::Accepted);
  assert!(broker.retained_message_receipt(&text.session_key, &text).is_none());
  let rejected = broker
    .submit_with(text, async { panic!("a different input must not dispatch") })
    .await;
  assert_eq!(rejected.status, InputDeliveryStatus::NotSent);
}

#[tokio::test]
async fn message_lookup_cannot_return_a_control_receipt() {
  let broker = InputBroker::default();
  let command = request("control payload");
  let adopted = broker
    .submit_control(&command.session_key, command.clone(), async { Ok(Admission::Accepted) })
    .await;
  assert_eq!(adopted.status, InputDeliveryStatus::Accepted);
  for fingerprint in [input_fingerprint(&command), request_fingerprint(&command, true)] {
    assert!(
      broker
        .retained_message_receipt_by_fingerprint(&command.session_key, &command.request_id, &fingerprint)
        .is_none()
    );
  }
  assert_eq!(
    broker
      .retained_control_receipt(&command.session_key, &command)
      .unwrap()
      .status,
    InputDeliveryStatus::Accepted
  );
}

#[test]
fn interaction_answer_fingerprint_preserves_the_control_digest_and_binds_the_exact_callback() {
  let response = InteractionResponse::Permission {
    decision: crate::PermissionDecision::AllowOnce,
  };
  let fingerprint = interaction_answer_fingerprint("runtime-a", "instance-a", "interaction-a", &response);
  let previous = br#"["runtime-a","instance-a","interaction-a",{"type":"permission","decision":"allow_once"}]"#;
  let previous = Sha256::digest(format!("session-control:interaction:{:x}", Sha256::digest(previous)));
  let previous: [u8; 32] = Sha256::digest([b"session-control:".as_slice(), previous.as_slice()].concat()).into();
  assert_eq!(fingerprint, previous);
  for (runtime, instance, interaction) in [
    ("other-runtime", "instance-a", "interaction-a"),
    ("runtime-a", "other-instance", "interaction-a"),
    ("runtime-a", "instance-a", "other-interaction"),
  ] {
    assert_ne!(
      interaction_answer_fingerprint(runtime, instance, interaction, &response),
      fingerprint
    );
  }
  let denied = InteractionResponse::Permission {
    decision: crate::PermissionDecision::Deny,
  };
  assert_ne!(
    interaction_answer_fingerprint("runtime-a", "instance-a", "interaction-a", &denied),
    fingerprint
  );
}

#[tokio::test]
async fn interaction_answer_receipts_are_exact_and_isolated_from_other_input() {
  let broker = InputBroker::default();
  let response = InteractionResponse::Permission {
    decision: crate::PermissionDecision::AllowOnce,
  };
  let fingerprint = interaction_answer_fingerprint("runtime", "instance", "interaction", &response);
  let request_id = uuid::Uuid::new_v4().to_string();
  let lookup = |target: &str, id: &str, fingerprint: &[u8; 32]| {
    broker.retained_interaction_receipt_by_fingerprint(target, id, fingerprint)
  };
  assert!(lookup("session-a", &request_id, &fingerprint).is_none());
  let accepted = broker
    .submit_interaction("session-a", request_id.clone(), fingerprint, async {
      Ok(Admission::Accepted)
    })
    .await;
  assert_eq!(accepted.status, InputDeliveryStatus::Accepted);
  assert_eq!(
    lookup("session-a", &request_id, &fingerprint).unwrap().status,
    InputDeliveryStatus::Accepted
  );
  assert!(lookup("session-b", &request_id, &fingerprint).is_none());
  assert!(lookup("session-a", &request_id, &[0; 32]).is_none());
  assert!(lookup("session-a", &uuid::Uuid::new_v4().to_string(), &fingerprint).is_none());
  assert!(
    broker
      .retained_message_receipt_by_fingerprint("session-a", &request_id, &fingerprint)
      .is_none()
  );
  assert_eq!(
    broker
      .submit_interaction("session-a", request_id, fingerprint, async {
        panic!("must replay the prior receipt")
      })
      .await
      .status,
    InputDeliveryStatus::Accepted
  );

  let message = request("operator message");
  let control = request("other operator control");
  broker
    .submit_with(message.clone(), async { Ok(Admission::Accepted) })
    .await;
  broker
    .submit_control("session-a", control.clone(), async { Ok(Admission::Accepted) })
    .await;
  assert!(lookup("session-a", &message.request_id, &input_fingerprint(&message)).is_none());
  assert!(lookup("session-a", &control.request_id, &request_fingerprint(&control, true)).is_none());
}

#[tokio::test]
async fn delivery_intent_is_bound_to_receipts_without_replay() {
  for uncertain in [false, true] {
    let broker = InputBroker::default();
    let mut request = request("same input");
    request.delivery = Some(crate::DeliveryMode::Guide);
    let fingerprint = input_fingerprint(&request);
    assert!(
      broker
        .retained_message_receipt_by_fingerprint(&request.session_key, &request.request_id, &fingerprint)
        .is_none()
    );
    let expected_status = if uncertain {
      InputDeliveryStatus::Unknown
    } else {
      InputDeliveryStatus::Accepted
    };
    assert_eq!(
      broker
        .submit_with(request.clone(), async move {
          if uncertain {
            Err(DeliveryError::uncertain("lost native ACK"))
          } else {
            Ok(Admission::Accepted)
          }
        })
        .await
        .status,
      expected_status
    );
    assert_eq!(
      broker
        .retained_message_receipt_by_fingerprint(&request.session_key, &request.request_id, &fingerprint)
        .unwrap()
        .status,
      expected_status
    );
    assert!(
      broker
        .retained_message_receipt_by_fingerprint("session-b", &request.request_id, &fingerprint)
        .is_none()
    );
    assert_eq!(
      broker
        .submit_with(request.clone(), async { panic!("must return receipt") })
        .await
        .status,
      expected_status
    );
    for delivery in [
      None,
      Some(crate::DeliveryMode::Prompt),
      Some(crate::DeliveryMode::Start),
      Some(crate::DeliveryMode::Queue),
    ] {
      request.delivery = delivery;
      assert!(
        broker
          .retained_message_receipt_by_fingerprint(
            &request.session_key,
            &request.request_id,
            &input_fingerprint(&request)
          )
          .is_none()
      );
      assert_eq!(
        broker
          .submit_with(request.clone(), async { panic!("changed delivery must not send") })
          .await
          .status,
        InputDeliveryStatus::NotSent
      );
    }
  }
}

#[tokio::test]
async fn client_cancellation_does_not_cancel_delivery_or_lose_its_receipt() {
  let broker = InputBroker::default();
  let request = request("hello");
  let (started, wait_started) = tokio::sync::oneshot::channel();
  let (complete, wait_complete) = tokio::sync::oneshot::channel();
  let task_broker = broker.clone();
  let task_request = request.clone();
  let caller = tokio::spawn(async move {
    task_broker
      .submit_with(task_request, async move {
        started.send(()).unwrap();
        wait_complete.await.unwrap();
        Ok(Admission::QueuedFollowUp)
      })
      .await
  });
  wait_started.await.unwrap();
  caller.abort();
  assert_eq!(
    broker
      .submit_with(request.clone(), async { panic!("duplicate pending delivery") })
      .await
      .status,
    InputDeliveryStatus::Pending
  );
  assert_eq!(
    broker
      .submit_with(super::tests::request("another"), async { panic!("session is busy") })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
  complete.send(()).unwrap();
  tokio::time::timeout(std::time::Duration::from_secs(1), async {
    loop {
      let result = broker
        .submit_with(request.clone(), async { panic!("must return receipt") })
        .await;
      if result.status == InputDeliveryStatus::Accepted {
        break;
      }
      tokio::task::yield_now().await;
    }
  })
  .await
  .unwrap();
}

#[tokio::test]
async fn begin_returns_the_pending_receipt_and_controls_can_complete_the_delivery() {
  use std::time::Duration;

  let broker = InputBroker::default();
  let prompt = request("wait for approval");
  let target = &prompt.session_key;
  let (started, wait_started) = tokio::sync::oneshot::channel();
  let (approve, wait_approval) = tokio::sync::oneshot::channel();
  let pending = tokio::time::timeout(
    Duration::from_secs(5),
    broker.begin_custom(target, prompt.clone(), async move {
      started.send(()).unwrap();
      wait_approval.await.unwrap();
      Ok(Admission::Started)
    }),
  )
  .await
  .expect("begin should return before the native result");
  assert_eq!(pending.request_id, prompt.request_id);
  assert_eq!(pending.status, InputDeliveryStatus::Pending);
  tokio::time::timeout(Duration::from_secs(5), wait_started)
    .await
    .unwrap()
    .unwrap();
  assert!(broker.has_unresolved(target));
  assert_eq!(
    broker.retained_message_receipt(target, &prompt).unwrap().status,
    InputDeliveryStatus::Pending
  );
  assert_eq!(
    broker
      .begin_custom(target, prompt.clone(), async {
        panic!("pending prompt must not replay")
      })
      .await
      .status,
    InputDeliveryStatus::Pending
  );
  assert_eq!(
    broker
      .submit_custom(target, prompt.clone(), async {
        panic!("the ordinary route shares the same receipt")
      })
      .await
      .status,
    InputDeliveryStatus::Pending
  );
  let changed = SubmitSessionInputRequest {
    text: "different payload".into(),
    ..prompt.clone()
  };
  assert_eq!(
    broker
      .begin_custom(target, changed, async { panic!("a conflicting ID must not dispatch") })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
  assert_eq!(
    broker
      .begin_custom(target, request("another prompt"), async {
        panic!("the session is busy")
      })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );

  let response = tokio::time::timeout(
    Duration::from_secs(5),
    broker.submit_control(target, request("allow once"), async move {
      approve.send(()).unwrap();
      Ok(Admission::Accepted)
    }),
  )
  .await
  .expect("control should remain available during native delivery");
  assert_eq!(response.status, InputDeliveryStatus::Accepted);
  tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let receipt = broker.retained_message_receipt(target, &prompt).unwrap();
      if receipt.status != InputDeliveryStatus::Pending {
        assert_eq!(receipt.status, InputDeliveryStatus::Accepted);
        break;
      }
      tokio::task::yield_now().await;
    }
  })
  .await
  .expect("the detached task should settle the existing receipt");
  assert!(!broker.has_unresolved(target));
  let repeat = broker
    .begin_custom(target, prompt.clone(), async {
      panic!("completed prompt must not replay")
    })
    .await;
  assert_eq!(repeat.request_id, prompt.request_id);
  assert_eq!(repeat.status, InputDeliveryStatus::Accepted);
}

#[tokio::test]
async fn native_queue_admission_releases_each_pending_input_independently() {
  use std::time::Duration;
  use tokio::sync::oneshot;

  let broker = InputBroker::default();
  let prompt = request("active");
  let target = &prompt.session_key;
  let queue = |text| SubmitSessionInputRequest {
    delivery: Some(crate::DeliveryMode::Queue),
    ..request(text)
  };
  let wait_until_accepted = |message: SubmitSessionInputRequest| {
    let broker = broker.clone();
    async move {
      tokio::time::timeout(Duration::from_secs(5), async {
        loop {
          let receipt = broker.retained_message_receipt(&message.session_key, &message).unwrap();
          if receipt.status != InputDeliveryStatus::Pending {
            assert_eq!(receipt.status, InputDeliveryStatus::Accepted);
            return receipt;
          }
          tokio::task::yield_now().await;
        }
      })
      .await
      .unwrap()
    }
  };

  let (finish_prompt, prompt_result) = oneshot::channel();
  assert_eq!(
    broker
      .begin_custom(target, prompt.clone(), async move {
        prompt_result.await.unwrap();
        Ok(Admission::Accepted)
      })
      .await
      .status,
    InputDeliveryStatus::Pending
  );
  assert_eq!(
    broker
      .begin_custom(target, queue("ordinary path"), async {
        panic!("host verification is required")
      })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
  assert_eq!(
    broker
      .begin_native_queue(target, request("ordinary prompt"), async {
        panic!("Queue delivery must be explicit")
      })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );

  let first = queue("first follow-up");
  let (finish_first, queue_result) = oneshot::channel();
  let pending = broker
    .begin_native_queue(target, first.clone(), async move {
      queue_result.await.unwrap();
      Ok(Admission::Queued)
    })
    .await;
  assert_eq!(pending.request_id, first.request_id);
  assert_eq!(pending.status, InputDeliveryStatus::Pending);
  assert_eq!(
    broker
      .submit_native_queue(target, first.clone(), async {
        panic!("a pending queue input must not replay")
      })
      .await
      .status,
    InputDeliveryStatus::Pending
  );
  assert_eq!(
    broker
      .begin_native_queue(target, queue("another while awaiting confirmation"), async {
        panic!("only one native queue submission may await confirmation")
      })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
  assert_eq!(
    broker
      .submit_control(target, request("respond"), async { Ok(Admission::Accepted) })
      .await
      .status,
    InputDeliveryStatus::Accepted
  );

  finish_first.send(()).unwrap();
  let queued = wait_until_accepted(first.clone()).await;
  assert!(queued.message.contains("queued"));
  assert_eq!(
    broker
      .begin_native_queue(target, first, async {
        panic!("an accepted queue input must not replay")
      })
      .await
      .status,
    InputDeliveryStatus::Accepted
  );
  assert!(broker.begin_transition(target).is_err());
  let second = queue("second follow-up");
  let (finish_second, queue_result) = oneshot::channel();
  assert_eq!(
    broker
      .begin_native_queue(target, second.clone(), async move {
        queue_result.await.unwrap();
        Ok(Admission::Queued)
      })
      .await
      .status,
    InputDeliveryStatus::Pending
  );
  finish_prompt.send(()).unwrap();
  wait_until_accepted(prompt.clone()).await;
  assert!(broker.has_unresolved(target));
  assert!(broker.begin_transition(target).is_err());
  assert_eq!(
    broker
      .begin_custom(target, request("another prompt"), async {
        panic!("queue admission is still pending")
      })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );

  finish_second.send(()).unwrap();
  wait_until_accepted(second).await;
  assert!(!broker.has_unresolved(target));
  assert!(broker.begin_transition(target).is_ok());
}

#[tokio::test]
async fn uncertain_failures_and_panics_are_cached_without_retry() {
  let broker = InputBroker::default();
  let request = request("hello");
  assert_eq!(
    broker
      .submit_with(request.clone(), async {
        Err(DeliveryError::uncertain("connection closed"))
      })
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
  assert_eq!(
    broker.submit_with(request, async { panic!("no retry") }).await.status,
    InputDeliveryStatus::Unknown
  );
  let panic_request = super::tests::request("panic");
  assert_eq!(
    broker
      .submit_with(panic_request.clone(), async { panic!("transport failed") })
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
  assert_eq!(
    broker
      .submit_with(panic_request, async { panic!("no retry") })
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
}

#[test]
fn multiline_unicode_messages_are_bounded_and_invalid_requests_rejected() {
  let mut valid = request("  你好\n  code\tvalue\r\n");
  validate_request(&mut valid).unwrap();
  assert_eq!(valid.text, "  你好\n  code\tvalue\r\n");
  for text in [
    "   ".to_string(),
    "text\0".into(),
    "text\u{7f}".into(),
    "🦀".repeat(MAX_INPUT_LENGTH + 1),
  ] {
    assert!(validate_request(&mut request(&text)).is_err());
  }
  assert!(validate_request(&mut request(&"🦀".repeat(MAX_INPUT_LENGTH))).is_ok());
  let mut invalid = request("hello");
  invalid.request_id = "not-a-uuid".into();
  assert!(validate_request(&mut invalid).is_err());
}

#[test]
fn image_only_messages_validate_and_ordered_attachments_bind_receipts() {
  let first = uuid::Uuid::new_v4().to_string();
  let second = uuid::Uuid::new_v4().to_string();
  let mut image_only = request("");
  image_only.image_ids = vec![first.clone(), second.clone()];
  validate_request(&mut image_only).unwrap();
  assert_ne!(
    message_fingerprint("", &image_only.image_ids),
    message_fingerprint("", &[second, first.clone()])
  );
  assert_eq!(
    message_fingerprint("text", &[]),
    <[u8; 32]>::from(Sha256::digest(b"text"))
  );
  image_only.image_ids = vec![first.clone(), first];
  assert!(validate_request(&mut image_only).is_err());
  image_only.image_ids = vec!["/client/image.png".into()];
  assert!(validate_request(&mut image_only).is_err());
}

#[tokio::test]
async fn image_receipts_reject_changed_attachments_without_a_second_delivery() {
  let broker = InputBroker::default();
  let mut original = request("caption");
  original.image_ids = vec![uuid::Uuid::new_v4().to_string()];
  let result = broker
    .submit_with(original.clone(), async {
      Err(DeliveryError::uncertain("closed after send"))
    })
    .await;
  assert_eq!(result.status, InputDeliveryStatus::Unknown);
  assert_eq!(
    broker
      .submit_with(original.clone(), async { panic!("must not retry") })
      .await
      .status,
    InputDeliveryStatus::Unknown
  );
  original.image_ids = vec![uuid::Uuid::new_v4().to_string()];
  assert_eq!(
    broker
      .submit_with(original, async { panic!("must not send conflicting images") })
      .await
      .status,
    InputDeliveryStatus::NotSent
  );
}

#[tokio::test]
async fn message_receipts_bind_model_intent_and_retain_confirmed_reset_on_failure() {
  use crate::managed_sessions::{MessageModelOutcome, MessageModelResult, MessageModelSelection, SessionModelState};
  let broker = InputBroker::default();
  let mut original = request("steer");
  original.model_selection = Some(MessageModelSelection {
    model_input_mode: None,
    model_provider: Some("synthetic".into()),
    model_id: "vision".into(),
    expected_revision: "old".into(),
    runtime_generation: Some("old-runtime".into()),
  });
  let reset = MessageModelResult {
    outcome: MessageModelOutcome::IgnoredWhileRunning,
    state: SessionModelState::live(None, "runtime"),
  };
  let result = broker
    .submit_with(original.clone(), async move {
      Err(DeliveryError::not_sent("active model cannot accept images").with_model_result(reset))
    })
    .await;
  assert_eq!(result.status, InputDeliveryStatus::NotSent);
  assert_eq!(
    result.model_result.as_ref().unwrap().outcome,
    MessageModelOutcome::IgnoredWhileRunning
  );
  let receipt = broker
    .submit_with(original.clone(), async { panic!("must not replay") })
    .await;
  assert_eq!(receipt.model_result, result.model_result);
  original.model_selection.as_mut().unwrap().model_id = "different".into();
  let conflict = broker
    .submit_with(original, async { panic!("must not change a receipt") })
    .await;
  assert_eq!(conflict.status, InputDeliveryStatus::NotSent);
  assert!(conflict.model_result.is_none());
}

#[tokio::test]
async fn model_bound_acceptance_and_queue_preserve_result_without_claiming_started_or_steered() {
  use crate::managed_sessions::{MessageModelOutcome, MessageModelResult, SessionModelState};
  for disposition in [ModelInputDisposition::Accepted, ModelInputDisposition::Queued] {
    let broker = InputBroker::default();
    let request = request("native-proof");
    let result = broker
      .submit_with(request.clone(), async move {
        Ok(Admission::WithModel {
          disposition,
          result: MessageModelResult {
            outcome: MessageModelOutcome::Unchanged,
            state: SessionModelState::live(None, "runtime"),
          },
        })
      })
      .await;
    assert_eq!(result.status, InputDeliveryStatus::Accepted);
    assert!(result.model_result.is_some());
    assert!(
      !result.message.contains("Started")
        && !result.message.contains("steering")
        && !result.message.contains("after the current turn")
    );
    assert_eq!(
      result.message.contains("queued"),
      matches!(disposition, ModelInputDisposition::Queued)
    );
    let repeated = broker.submit_with(request, async { panic!("must not replay") }).await;
    assert_eq!(repeated.model_result, result.model_result);
  }
}

#[tokio::test]
async fn model_bound_steering_returns_actual_state_with_message_receipt() {
  use crate::managed_sessions::{MessageModelOutcome, MessageModelResult, SessionModelState};
  let broker = InputBroker::default();
  let result = broker
    .submit_with(request("steer"), async {
      Ok(Admission::WithModel {
        disposition: ModelInputDisposition::Steered,
        result: MessageModelResult {
          outcome: MessageModelOutcome::IgnoredWhileRunning,
          state: SessionModelState::live(None, "runtime"),
        },
      })
    })
    .await;
  assert_eq!(result.status, InputDeliveryStatus::Accepted);
  assert!(result.message.contains("steering"));
  assert_eq!(
    result.model_result.unwrap().outcome,
    MessageModelOutcome::IgnoredWhileRunning
  );
}
