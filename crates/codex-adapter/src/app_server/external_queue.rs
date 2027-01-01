use super::*;
use tokn_interaction_core::runtime::WriterConflict;

const QUEUE_ADMISSION_UNCONFIRMED: &str =
  "Codex did not confirm whether it queued this message. Check the Codex queue or conversation before retrying.";

impl CodexAdapter {
  /// Queue text against the exact saved rollout selected by the host. The host
  /// owns request deduplication because Codex does not deduplicate queue adds.
  /// A successful result confirms admission to the queue only.
  pub async fn queue_external_writer(
    &self,
    session_id: &str,
    expected_rollout: &Path,
    request_id: &str,
    input: &MessageInput,
  ) -> Result<(), InteractionError> {
    self
      .queue_after_writer_conflict(WriterConflict::Native, session_id, expected_rollout, request_id, input)
      .await
  }

  /// A busy Tokn lease only proves another host reserved this ID. In that
  /// case only the shared CLI daemon can confirm a resident writer. Never
  /// resume the thread or claim the other host's lease to queue a message.
  pub async fn queue_after_writer_conflict(
    &self,
    conflict: WriterConflict,
    session_id: &str,
    expected_rollout: &Path,
    request_id: &str,
    input: &MessageInput,
  ) -> Result<(), InteractionError> {
    self.inner.ensure_open()?;
    if conflict == WriterConflict::SessionLease && self.inner.connection != Connection::CliDaemon {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "This native session already has an owner. Queuing for that owner requires the shared Codex CLI daemon.",
      ));
    }
    if !mapping::valid_id(session_id) || uuid::Uuid::parse_str(request_id).is_err() {
      return Err(InteractionError::invalid("Invalid Codex thread or queue request ID"));
    }
    if !input.images.is_empty()
      || input.model.is_some()
      || input.expected_revision.is_some()
      || !input.hidden_tools.is_empty()
    {
      return Err(InteractionError::unsupported(
        "The queue for an externally owned Codex thread supports plain text with the owning runtime's settings",
      ));
    }
    let params = serde_json::to_value(wire::ThreadQueueAddParams {
      thread_id: session_id.into(),
      input: mapping::input(input)?,
      client_user_message_id: request_id.into(),
    })
    .map_err(|_| InteractionError::invalid("Could not encode the Codex queue request"))?;

    let metadata = self
      .inner
      .transport
      .rpc_private(wire::THREAD_READ, json!({"threadId":session_id,"includeTurns":false}))
      .await
      .ok()
      .and_then(|value| serde_json::from_value::<wire::ThreadReadResponse>(value).ok())
      .ok_or_else(|| InteractionError::unavailable("Could not verify the thread in this Codex runtime"))?;
    if conflict == WriterConflict::SessionLease {
      let status = serde_json::from_value::<wire::ThreadRosterStatus>(metadata.thread.status);
      if metadata.thread.extra.get("ephemeral").and_then(Value::as_bool) != Some(false)
        || !matches!(
          status,
          Ok(wire::ThreadRosterStatus::Idle | wire::ThreadRosterStatus::Active { .. })
        )
      {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "This native session already has an owner. The shared Codex daemon could not confirm a live writer.",
        ));
      }
    }
    let native_path = metadata.thread.path.filter(|_| metadata.thread.id == session_id);
    let expected = expected_rollout.to_path_buf();
    let rollout_matches = tokio::task::spawn_blocking(move || {
      native_path
        .as_deref()
        .and_then(|path| rollout_path::retained_logical_rollout_path(Path::new(path)))
        .is_some_and(|path| rollout_path::retained_logical_rollout_path(&expected).as_ref() == Some(&path))
    })
    .await
    .map_err(|_| InteractionError::unavailable("Could not verify the selected Codex history"))?;
    if !rollout_matches {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "The Codex runtime did not confirm the selected thread and rollout",
      ));
    }

    let value = self
      .inner
      .transport
      .rpc_private_with_context(wire::THREAD_QUEUE_ADD, params, true, None)
      .await
      .map_err(queue_admission_error)?;
    let response: wire::ThreadQueueAddResponse =
      serde_json::from_value(value).map_err(|_| InteractionError::uncertain(QUEUE_ADMISSION_UNCONFIRMED))?;
    let receipt = response.queued_submission;
    if receipt.client_user_message_id != request_id || !mapping::valid_id(&receipt.id) {
      return Err(InteractionError::uncertain(QUEUE_ADMISSION_UNCONFIRMED));
    }
    Ok(())
  }
}

fn queue_admission_error(error: InteractionError) -> InteractionError {
  if error.kind == ErrorKind::Rejected {
    if error.message.starts_with("Codex RPC -32601: ")
      || error.message == "Codex RPC -32600: thread/queue/add requires experimentalApi capability"
      || error.message == "Codex RPC -32600: user message queue is unavailable"
      || error
        .message
        .starts_with("Codex RPC -32600: Invalid request: unknown variant `thread/queue/add`")
    {
      return InteractionError::unsupported("This Codex runtime does not support the native message queue");
    }
    // Codex can return an internal RPC error after inserting the row. Treat
    // unrecognized native errors as unresolved admission rather than retryable.
    return InteractionError::uncertain(QUEUE_ADMISSION_UNCONFIRMED);
  }
  if error.kind == ErrorKind::Uncertain {
    return InteractionError::uncertain(QUEUE_ADMISSION_UNCONFIRMED);
  }
  error
}
