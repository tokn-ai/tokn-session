//! Native V4 guidance and follow-up admission, with no host-side delivery guess.
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};
use tokn_zcode_protocol::rpc::{
  CommandAck, ConversationRevision, ConversationRow, ConversationRowsRange, EditUserQueryResult, InputAccepted,
};

const EDIT_ROW_PAGE_SIZE: usize = 64;
const EDIT_ROW_PAGE_LIMIT: usize = 8;

impl Inner {
  pub(super) async fn deliver_followup(
    &self,
    session_id: &str,
    request_id: &str,
    input: MessageInput,
    delivery: DeliveryMode,
  ) -> Result<Reply, InteractionError> {
    let requested_delivery = match delivery {
      DeliveryMode::Guide => "guide",
      DeliveryMode::Queue => "queue",
      _ => {
        return Err(InteractionError::unsupported(
          "ZCode requires native guide or queue delivery",
        ));
      }
    };
    if input.expected_revision.is_some() {
      return Err(InteractionError::unsupported(
        "ZCode guide and queue do not support a revision or turn fence",
      ));
    }
    validate_command_id(request_id)?;
    if input.model.is_some() || !input.images.is_empty() {
      self.verify_managed_mcp_residency(session_id).await?;
    }
    let images = images::prepare(input.images)?;
    let selected = if input.model.is_some() || !images.is_empty() {
      Some(
        self
          .snapshot(session_id)
          .await?
          .input_model(input.model.as_ref(), !images.is_empty())?,
      )
    } else {
      None
    };
    let mut payload = json!({"text":input.text,"requestedDelivery":requested_delivery});
    if !input.hidden_tools.is_empty() {
      payload["toolDisallowlist"] = json!(input.hidden_tools.as_slice());
    }
    if let Some((selection, _)) = &selected {
      // Never submit modelSelectionBasis: native basis mismatch would silently
      // replace the user's explicit intent with a newer session default.
      payload["modelSelection"] = json!(selection);
    }
    if !images.is_empty() {
      payload["attachments"] = json!(self.stage_images(session_id, images).await?);
    }
    let ack = self
      .native_command(session_id, request_id, "sendText", payload, None)
      .await?;
    let mut receipt = input_receipt(ack, request_id, delivery)?;
    receipt.model = selected.map(|(_, model)| model);
    Ok(Reply::Admission(receipt))
  }

  pub(super) async fn stop_turn(&self, session_id: &str, request_id: &str) -> Result<Reply, InteractionError> {
    if let Err(error) = self
      .native_command(session_id, request_id, "stop", json!({}), None)
      .await
    {
      if error.kind == ErrorKind::Uncertain {
        // A Stop whose write may have taken effect cannot leave its forms
        // eligible to receive answers on retained native reverse envelopes.
        self.retire_forms(session_id, None);
      }
      return Err(error);
    }
    self.retire_interactions(session_id, true);
    Ok(Reply::Acknowledged)
  }

  pub(super) async fn edit_last_message(
    &self,
    session_id: &str,
    request_id: &str,
    expected_message_id: &str,
    text: &str,
  ) -> Result<Reply, InteractionError> {
    if !self.edit_supported.load(Ordering::Acquire) {
      return Err(InteractionError::unsupported(
        "This ZCode app-server does not expose verified same-session editing",
      ));
    }
    validate_edit_last_message(text, expected_message_id)?;
    validate_command_id(request_id)?;
    let (row, revision) = self.last_user_row(session_id).await?;
    // The native projection uses the persisted transcript message ID as the
    // entity ID for real, editable user rows. Legacy placeholder IDs cannot edit.
    if row.entity_id.as_deref() != Some(expected_message_id) {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "ZCode's latest user message changed. Refresh the conversation before editing",
      ));
    }
    if !row
      .actions
      .is_some_and(|actions| actions.can_edit && actions.edit_disposition.as_deref() == Some("rewind"))
    {
      return Err(InteractionError::new(
        ErrorKind::Rejected,
        "ZCode does not allow editing this user message in place",
      ));
    }
    self.check_edit_ready(session_id).await?;
    let ack = self
      .native_command(
        session_id,
        request_id,
        "editUserQuery",
        // Omitted attachments and options use the original message settings.
        json!({
          "target":{"rowId":row.row_id,"entityId":expected_message_id},
          "newText":text,
          "workspaceMode":"preserve",
        }),
        Some(&revision),
      )
      .await?;
    edit_reply(ack, session_id)
  }

  async fn last_user_row(&self, session_id: &str) -> Result<(ConversationRow, ConversationRevision), InteractionError> {
    let mut before_row_id = None;
    let mut revision = None;
    for _ in 0..EDIT_ROW_PAGE_LIMIT {
      let mut params = json!({
        "workspace": self.workspace(),
        "sessionId": session_id,
        "limit": EDIT_ROW_PAGE_SIZE,
        "residency": "resident-only",
      });
      if let Some(before) = before_row_id {
        params["beforeRowId"] = json!(before);
      }
      let page: ConversationRowsRange = wire::decode(
        self.transport.call("v4/conversation/rowsRange", params, false).await?,
        false,
      )?;
      if page.revision.at_log_epoch.trim().is_empty()
        || page.rows.len() > EDIT_ROW_PAGE_SIZE
        || page.rows.windows(2).any(|pair| pair[0].row_id >= pair[1].row_id)
        || before_row_id.is_some_and(|before| page.rows.last().is_some_and(|row| row.row_id >= before))
      {
        return Err(InteractionError::unavailable(
          "ZCode returned an invalid conversation row range",
        ));
      }
      if revision.as_ref().is_some_and(|earlier| earlier != &page.revision) {
        return Err(InteractionError::new(
          ErrorKind::Conflict,
          "ZCode's conversation changed while locating the message. Refresh before editing",
        ));
      }
      before_row_id = page.rows.first().map(|row| row.row_id);
      if let Some(row) = page
        .rows
        .into_iter()
        .rev()
        .find(|row| row.kind == "userInput" && row.origin.as_deref() == Some("realUser"))
      {
        return Ok((row, page.revision));
      }
      if !page.has_more || before_row_id.is_none() {
        break;
      }
      revision = Some(page.revision);
    }
    Err(InteractionError::new(
      ErrorKind::StaleTarget,
      "ZCode could not verify the latest user message in its live conversation",
    ))
  }

  pub(super) async fn native_command(
    &self,
    session_id: &str,
    command_id: &str,
    kind: &str,
    payload: Value,
    revision: Option<&ConversationRevision>,
  ) -> Result<CommandAck, InteractionError> {
    validate_command_id(command_id)?;
    if matches!(kind, "sendText" | "editUserQuery") {
      self.verify_managed_mcp_residency(session_id).await?;
    }
    let mut params = command_envelope(
      self.workspace(),
      &self.descriptor.instance_id,
      session_id,
      command_id,
      kind,
      payload,
    );
    if let Some(revision) = revision {
      params["baseRevision"] = json!(revision.at_revision);
      params["baseLogEpoch"] = json!(revision.at_log_epoch);
    }
    // Native V4 returns the CommandAck directly as the RPC result.
    let ack: CommandAck = wire::decode(self.transport.call("v4/command", params, true).await?, true)?;
    if kind == "stopSubagent"
      && ack.command_id == command_id
      && matches!(ack.status.as_str(), "failed" | "rejected")
      && matches!(
        ack.reason_code.as_deref(),
        Some("fault.command.subagentStopRejected.not_found" | "fault.command.subagentStopRejected.not_running")
      )
    {
      return Err(subagents::stale_execution());
    }
    validate_ack(&ack, command_id)?;
    Ok(ack)
  }
}

fn validate_command_id(command_id: &str) -> Result<(), InteractionError> {
  if command_id.is_empty()
    || command_id.len() > 128
    || command_id.trim() != command_id
    || command_id.chars().any(char::is_control)
  {
    return Err(InteractionError::invalid(
      "ZCode requires a bounded native command identity",
    ));
  }
  Ok(())
}

fn command_envelope(
  workspace: Value,
  client_id: &str,
  session_id: &str,
  command_id: &str,
  kind: &str,
  payload: Value,
) -> Value {
  json!({
    "workspace":workspace,
    "commandId":command_id,
    "clientId":client_id,
    "sessionId":session_id,
    "type":kind,
    "payload":payload,
    "issuedAt":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
  })
}

fn validate_ack(ack: &CommandAck, expected_id: &str) -> Result<(), InteractionError> {
  if ack.command_id != expected_id {
    return Err(InteractionError::uncertain(
      "ZCode returned a different command admission identity",
    ));
  }
  if matches!(ack.status.as_str(), "failed" | "rejected")
    && ack.reason_code.as_deref() == Some("heldQueueDispositionRequired")
  {
    // The native guard rejects before prompt admission or held-queue mutation.
    // Other execution failures remain uncertain and must never be replayed.
    return Err(InteractionError::new(
      ErrorKind::QueueHeld,
      "ZCode paused queued messages after Stop. Open ZCode to keep or clear the held queue before sending again.",
    ));
  }
  if matches!(ack.status.as_str(), "failed" | "rejected")
    && matches!(ack.reason_code.as_deref(), Some("modelUnavailable" | "restoreWarning"))
  {
    // Native preflight rejects these before app.sendInput. The durable input
    // ledger may be cancelled, but no prompt was admitted or run.
    return Err(InteractionError::new(
      ErrorKind::Rejected,
      "ZCode requires an available model before admitting this input",
    ));
  }
  match ack.status.as_str() {
    "accepted" | "duplicate" => Ok(()),
    "rejected" => Err(InteractionError::new(
      ErrorKind::Rejected,
      "ZCode did not admit the command",
    )),
    "stale" | "noop" => Err(InteractionError::new(
      ErrorKind::Conflict,
      "ZCode command does not match the current session state",
    )),
    _ => Err(InteractionError::uncertain(
      "ZCode did not confirm whether the command took effect",
    )),
  }
}

fn input_receipt(ack: CommandAck, request_id: &str, delivery: DeliveryMode) -> Result<InputReceipt, InteractionError> {
  let accepted: InputAccepted = wire::decode(
    ack
      .result
      .ok_or_else(|| InteractionError::uncertain("ZCode omitted the native input admission result"))?,
    true,
  )?;
  if accepted.kind != "inputAccepted" || accepted.input_id != request_id {
    return Err(InteractionError::uncertain(
      "ZCode returned a different input admission identity",
    ));
  }
  let disposition = match (delivery, accepted.delivery.as_str()) {
    (DeliveryMode::Guide | DeliveryMode::Queue, "startNow") => InputDisposition::Started,
    (DeliveryMode::Queue, "queue") => InputDisposition::Queued,
    // A queued guide can be consumed in the current turn or become a later
    // follow-up. This ACK does not distinguish those native outcomes.
    (DeliveryMode::Guide, "queue" | "guide") => InputDisposition::Accepted,
    _ => {
      return Err(InteractionError::uncertain(
        "ZCode returned an unexpected native delivery result",
      ));
    }
  };
  Ok(InputReceipt {
    disposition,
    model: None,
    model_ignored: false,
    native_id: Some(accepted.input_id),
  })
}

fn edit_reply(ack: CommandAck, session_id: &str) -> Result<Reply, InteractionError> {
  let result: EditUserQueryResult = wire::decode(
    ack
      .result
      .ok_or_else(|| InteractionError::uncertain("ZCode omitted the native edit result"))?,
    true,
  )?;
  if result.kind == "editUserQuery" && result.session_id == session_id {
    match result.disposition.as_str() {
      "rewind" => return Ok(Reply::Acknowledged),
      "blocked" => return Err(InteractionError::new(ErrorKind::Rejected, "ZCode blocked the edit")),
      _ => {}
    }
  }
  Err(InteractionError::uncertain(
    "ZCode did not confirm that it edited the requested session",
  ))
}

#[cfg(test)]
mod tests;
