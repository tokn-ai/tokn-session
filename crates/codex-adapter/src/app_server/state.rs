use super::transport::ReplyMode;
use super::*;

fn human_frame(native: &Value) -> bool {
  native["method"] == wire::COMMAND_EXECUTION_REQUEST_APPROVAL && native["params"]["kind"] == "humanCommand"
}

impl Inner {
  pub(super) fn server_version(&self) -> Option<Version> {
    let initialize = self.initialize.lock().unwrap_or_else(|error| error.into_inner());
    let (prefix, _) = initialize["userAgent"].as_str()?.split_once(" (")?;
    let (_, version) = prefix.rsplit_once('/')?;
    (version.len() <= 128).then(|| Version::parse(version).ok()).flatten()
  }

  pub(super) fn ensure_open(&self) -> Result<(), InteractionError> {
    if self.transport.is_closed() {
      Err(InteractionError::unavailable("Codex app-server connection is closed"))
    } else {
      Ok(())
    }
  }
  pub(super) fn check_identity(&self, target: &SessionTarget) -> Result<(), InteractionError> {
    if target.runtime_id != self.descriptor.runtime_id || target.instance_id != self.descriptor.instance_id {
      return Err(InteractionError::new(
        ErrorKind::StaleTarget,
        "Codex runtime instance changed",
      ));
    }
    if target.session_id.as_deref().is_some_and(|id| !mapping::valid_id(id)) {
      return Err(InteractionError::invalid("Invalid Codex thread ID"));
    }
    Ok(())
  }
  pub(super) fn check_target(&self, target: &SessionTarget) -> Result<(), InteractionError> {
    self.check_identity(target)?;
    self.ensure_open()
  }
  pub(super) fn epoch(&self) -> u64 {
    self.snapshot.lock().unwrap_or_else(|error| error.into_inner()).epoch
  }
  fn accept_thread(
    &self,
    thread: &Value,
    expected: Option<u64>,
    require_fresh_dynamic_id: bool,
  ) -> Result<SessionRecord, InteractionError> {
    let id = thread
      .get("id")
      .and_then(Value::as_str)
      .filter(|id| mapping::valid_id(id))
      .ok_or_else(|| InteractionError::unavailable("Codex thread identity is invalid"))?;
    let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    if require_fresh_dynamic_id {
      let at_dispatch = expected.ok_or_else(|| InteractionError::uncertain("Missing Codex thread creation context"))?;
      // A new thread/started observation may precede the reply. A bound,
      // staged or previously known identity cannot satisfy dynamic creation.
      if snapshot.bound.contains(id)
        || snapshot.staged_threads.contains(id)
        || snapshot
          .sessions
          .get(id)
          .is_some_and(|record| record.first_seen <= at_dispatch)
      {
        return Err(InteractionError::uncertain(
          "Codex returned an existing thread ID for managed dynamic creation",
        ));
      }
    }
    if let Some(record) = snapshot.sessions.get(id) {
      if expected.is_some_and(|epoch| record.generation > epoch) {
        return Ok(record.clone());
      }
    } else if snapshot.sessions.len() >= MAX_SESSIONS {
      return Err(InteractionError::unavailable(
        "Codex session cache is full; attach a new runtime",
      ));
    }
    snapshot.epoch = snapshot.epoch.saturating_add(1);
    let generation = snapshot.epoch;
    let previous = snapshot.sessions.get(id);
    let status = mapping::status(&thread["status"]);
    let turn_id = thread
      .get("turns")
      .filter(|_| status == ExecutionState::Running)
      .and_then(Value::as_array)
      .and_then(|turns| turns.iter().rev().find(|turn| turn["status"] == "inProgress"))
      .and_then(|turn| turn["id"].as_str())
      .map(str::to_owned)
      .or_else(|| {
        previous
          .filter(|_| status == ExecutionState::Running)
          .and_then(|record| record.turn_id.clone())
      });
    let record = SessionRecord {
      first_seen: previous.map_or(generation, |record| record.first_seen),
      generation,
      state: SessionState {
        session_id: Some(id.to_owned()),
        status,
        model: if thread.get("model").is_some() {
          mapping::model(thread)
        } else {
          previous.and_then(|record| record.state.model.clone())
        },
        pending_inputs: None,
        revision: turn_id.clone(),
      },
      name: thread
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| previous.and_then(|record| record.name.clone())),
      turn_id,
    };
    let turn_changed = previous.is_some_and(|previous| previous.turn_id != record.turn_id);
    snapshot.sessions.insert(id.to_owned(), record.clone());
    if turn_changed
      && snapshot
        .dynamic_tools
        .retire_calls(id, |active| Some(active) != record.turn_id.as_deref())
    {
      self.publish_app_tool_calls_changed(id);
    }
    Ok(record)
  }
  pub(super) fn publish(&self, session_id: Option<String>, kind: RuntimeEventKind) {
    let mut sequence = self.sequence.lock().unwrap_or_else(|error| error.into_inner());
    *sequence = sequence.checked_add(1).expect("Codex event sequence exhausted");
    let _ = self.events.send(RuntimeEvent {
      runtime_id: self.descriptor.runtime_id.clone(),
      instance_id: self.descriptor.instance_id.clone(),
      session_id,
      sequence: *sequence,
      kind,
    });
  }
  pub(super) fn disconnect(&self, reason: String) {
    if self.disconnected.swap(true, Ordering::AcqRel) {
      return;
    }
    self.human_commands.cancel_all();
    let interactions = {
      let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      snapshot.dynamic_tools.disconnect();
      snapshot.history = history::Streams::default();
      std::mem::take(&mut snapshot.interactions)
    };
    for (interaction_id, record) in interactions {
      self.publish(
        record.interaction.session_id,
        RuntimeEventKind::InteractionResolved { interaction_id },
      );
    }
    self.publish(None, RuntimeEventKind::Disconnected { reason });
  }
  pub(super) async fn receive(self: &Arc<Self>, message: Incoming) {
    if self.disconnected.load(Ordering::Acquire) {
      if let Incoming::Response {
        reply,
        result,
        mutation,
        ..
      } = message
      {
        let error = result.err().unwrap_or_else(|| {
          if mutation {
            InteractionError::uncertain("Codex RPC disconnected before admission could be reconciled")
          } else {
            InteractionError::unavailable("Codex RPC disconnected")
          }
        });
        let _ = reply.send(Err(error));
      }
      return;
    }
    match message {
      Incoming::Response {
        method,
        params,
        result,
        reply,
        context,
        reply_mode,
        ..
      } => {
        let result = if reply_mode.reconciles_snapshot() {
          result.and_then(|value| {
            self.accept_response(
              &method,
              &params,
              value,
              context,
              matches!(reply_mode, ReplyMode::PrivateThreadOpen),
            )
          })
        } else {
          result
        };
        let _ = reply.send(result);
      }
      Incoming::Disconnected { reason } => self.disconnect(reason),
      Incoming::Native(mut native) => {
        if human_frame(&native) {
          self.disconnect("Codex sent a malformed human checkpoint envelope".into());
          let _ = self.transport.close().await;
        } else if native["method"] == wire::DYNAMIC_TOOL_CALL {
          self.disconnect("Codex sent a malformed dynamic tool callback envelope".into());
          let _ = self.transport.close().await;
        } else {
          dynamic_tools::redact_dynamic_items(&mut native);
          self.publish(None, RuntimeEventKind::Native(native));
        }
      }
      Incoming::Notification {
        method,
        params,
        mut native,
      } => {
        if human_frame(&native) {
          self.disconnect("Codex sent a human checkpoint without a request ID".into());
          let _ = self.transport.close().await;
          return;
        }
        if method == wire::DYNAMIC_TOOL_CALL {
          self.disconnect("Codex sent a dynamic tool callback without a request ID".into());
          let _ = self.transport.close().await;
          return;
        }
        self.notification(&method, &params);
        let id = params
          .get("threadId")
          .and_then(Value::as_str)
          .or_else(|| {
            params
              .get("thread")
              .and_then(|thread| thread.get("id"))
              .and_then(Value::as_str)
          })
          .map(str::to_owned);
        dynamic_tools::redact_dynamic_items(&mut native);
        if self.descriptor.capabilities.native_session_history
          && let Some(id) = id.as_deref()
          && let Some(frame) = history::Frame::capture(&method, &native)
        {
          self
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .history
            .push(id, frame);
        }
        self.publish(id, RuntimeEventKind::Native(native));
      }
      Incoming::Request {
        id,
        method,
        params,
        native,
      } => {
        if method == wire::DYNAMIC_TOOL_CALL {
          self.receive_dynamic_tool_call(id, params).await;
          return;
        }
        if self
          .snapshot
          .lock()
          .unwrap_or_else(|error| error.into_inner())
          .dynamic_tools
          .holds_rpc(&id)
        {
          self.disconnect("Codex reused a dynamic tool callback request ID".into());
          let _ = self.transport.close().await;
          return;
        }
        if method == wire::COMMAND_EXECUTION_REQUEST_APPROVAL && params["kind"] == "humanCommand" {
          self.human_request(id, params).await;
          return;
        }
        if self.human_commands.contains(&id) {
          self.disconnect("Codex reused a human checkpoint request ID for a different request".into());
          let _ = self.transport.close().await;
          return;
        }
        match mapping::interaction(&id, &method, &params, native.clone()) {
          Ok(interaction) => {
            let duplicate = {
              let snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
              snapshot
                .interactions
                .get(&interaction.interaction_id)
                .map(|record| record.method == method && record.params == params)
            };
            if duplicate == Some(true) {
              return;
            }
            if duplicate == Some(false) {
              self.disconnect("Codex reused a pending request ID with different content".into());
              let _ = self.transport.close().await;
              return;
            }
            let accepted = {
              let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
              if snapshot.interactions.len() >= MAX_INTERACTIONS
                || snapshot.interactions.contains_key(&interaction.interaction_id)
              {
                false
              } else {
                snapshot.interactions.insert(
                  interaction.interaction_id.clone(),
                  PendingRecord {
                    responding: false,
                    id: id.clone(),
                    method,
                    params,
                    interaction: interaction.clone(),
                  },
                );
                true
              }
            };
            if accepted {
              self.publish(
                interaction.session_id.clone(),
                RuntimeEventKind::InteractionRequested(interaction),
              );
            } else {
              let _ = self
                .transport
                .respond_error(&id, -32000, "Codex interaction capacity reached or duplicate request")
                .await;
            }
          }
          Err(error) => {
            let code = if error.kind == ErrorKind::Unsupported {
              -32601
            } else {
              -32602
            };
            let _ = self.transport.respond_error(&id, code, &error.message).await;
          }
        }
        self.publish(params_session(&native), RuntimeEventKind::Native(native));
      }
    }
  }
  pub(super) fn accept_response(
    &self,
    method: &str,
    params: &Value,
    mut value: Value,
    context: Option<u64>,
    stage_thread_open: bool,
  ) -> Result<Value, InteractionError> {
    if matches!(method, "thread/start" | "thread/resume" | "thread/read") {
      let parsed: wire::ThreadReadResponse = serde_json::from_value(value.clone()).map_err(|_| {
        if method == "thread/read" {
          InteractionError::unavailable("Malformed Codex thread response")
        } else {
          InteractionError::uncertain("Codex may have loaded a thread, but its response was malformed")
        }
      })?;
      if params
        .get("threadId")
        .and_then(Value::as_str)
        .is_some_and(|id| id != parsed.thread.id)
      {
        return Err(InteractionError::new(
          if method == "thread/read" {
            ErrorKind::StaleTarget
          } else {
            ErrorKind::Uncertain
          },
          "Codex returned an unexpected thread identity",
        ));
      }
      // Cold path-based resume can ignore the requested thread ID. The native
      // response must prove both the identity above and the exact source before
      // this adapter records the thread as bound.
      if method == "thread/resume"
        && params["path"]
          .as_str()
          .is_some_and(|path| parsed.thread.path.as_deref() != Some(path))
      {
        return Err(InteractionError::uncertain(
          "Codex returned a different rollout path for the resumed thread",
        ));
      }
      let mut thread = value["thread"].clone();
      for key in ["model", "modelProvider"] {
        if let Some(model) = value.get(key) {
          thread[key] = model.clone();
        }
      }
      let dynamic_creation =
        method == "thread/start" && params["dynamicTools"].as_array().is_some_and(|tools| !tools.is_empty());
      self
        .accept_thread(&thread, context, dynamic_creation)
        .map_err(|error| {
          if method == "thread/read" {
            error
          } else {
            InteractionError::uncertain(format!(
              "Codex may have loaded a thread, but its state could not be retained: {}",
              error.message
            ))
          }
        })?;
      if method != "thread/read" {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
        let id = parsed.thread.id;
        if snapshot.staged_threads.contains(&id) || (stage_thread_open && snapshot.bound.contains(&id)) {
          return Err(InteractionError::uncertain(
            "Codex returned an already controlled or unverified thread",
          ));
        }
        if self.descriptor.capabilities.native_session_history {
          snapshot.history.open(&id, method == "thread/start", &thread);
        }
        if stage_thread_open {
          snapshot.staged_threads.insert(id);
        } else {
          snapshot.bound.insert(id);
        }
      }
      value["thread"] = thread;
    }
    if method == "thread/turns/list" {
      let turns: Vec<wire::Turn> = serde_json::from_value(value["data"].clone())
        .map_err(|_| InteractionError::unavailable("Malformed Codex turn page"))?;
      if turns.len() > 1 {
        return Err(InteractionError::unavailable(
          "Codex exceeded the requested turn page bound",
        ));
      }
      let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      if let Some(id) = params["threadId"].as_str() {
        if let Some(record) = snapshot.sessions.get_mut(id).filter(|record| {
          context.is_some_and(|epoch| record.generation <= epoch) && record.state.status == ExecutionState::Running
        }) {
          let turn = turns
            .iter()
            .find(|turn| turn.status == "inProgress")
            .map(|turn| turn.id.clone());
          if record.turn_id != turn {
            record.turn_id = turn.clone();
            record.state.revision = turn.clone();
            if snapshot
              .dynamic_tools
              .retire_calls(id, |active| Some(active) != turn.as_deref())
            {
              self.publish_app_tool_calls_changed(id);
            }
          }
        }
      }
    }
    Ok(value)
  }
  pub(super) fn notification(&self, method: &str, params: &Value) {
    self.human_commands.notification(method, params);
    self.observe_dynamic_tool_item(method, params);
    if method == "thread/started" {
      if let Ok(record) = self.accept_thread(&params["thread"], None, false) {
        self.publish(record.state.session_id.clone(), RuntimeEventKind::State(record.state));
      }
      return;
    }
    let Some(id) = params.get("threadId").and_then(Value::as_str) else {
      return;
    };
    if matches!(method, "turn/completed" | "thread/closed" | "thread/archived") {
      let resolved = {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
        let keys = snapshot
          .interactions
          .iter()
          .filter(|(_, record)| {
            record.interaction.session_id.as_deref() == Some(id)
              && (method != "turn/completed"
                || record.params.get("turnId") == params.get("turn").and_then(|turn| turn.get("id")))
          })
          .map(|(key, _)| key.clone())
          .collect::<Vec<_>>();
        for key in &keys {
          snapshot.interactions.remove(key);
        }
        let roster_changed = if method != "turn/completed" {
          let changed = snapshot.dynamic_tools.retire_thread(id);
          snapshot.bound.remove(id);
          snapshot.history.close(id);
          if snapshot.staged_threads.remove(id) {
            snapshot.unverified_policy_opens -= 1;
          }
          changed
        } else {
          params["turn"]["id"]
            .as_str()
            .is_some_and(|turn| snapshot.dynamic_tools.retire_calls(id, |active| active == turn))
        };
        if roster_changed {
          self.publish_app_tool_calls_changed(id);
        }
        keys
      };
      for interaction_id in resolved {
        self.publish(
          Some(id.to_owned()),
          RuntimeEventKind::InteractionResolved { interaction_id },
        );
      }
    }
    if method == "serverRequest/resolved" {
      if let Ok(rpc_id) = serde_json::from_value::<wire::RpcId>(params["requestId"].clone()) {
        let key = mapping::interaction_id(&rpc_id);
        let removed = {
          let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
          if snapshot.dynamic_tools.resolve_rpc(id, &rpc_id) {
            self.publish_app_tool_calls_changed(id);
          }
          if snapshot
            .interactions
            .get(&key)
            .is_some_and(|record| record.interaction.session_id.as_deref() == Some(id))
          {
            snapshot.interactions.remove(&key).is_some()
          } else {
            false
          }
        };
        if removed {
          self.publish(
            Some(id.to_owned()),
            RuntimeEventKind::InteractionResolved { interaction_id: key },
          );
        }
      }
      return;
    }
    let state = {
      let mut snapshot = self.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      let roster_changed = if method == "turn/started" {
        let turn = params["turn"]["id"].as_str();
        snapshot.dynamic_tools.retire_calls(id, |active| Some(active) != turn)
      } else if method == "thread/status/changed" && mapping::status(&params["status"]) != ExecutionState::Running {
        snapshot.dynamic_tools.retire_calls(id, |_| true)
      } else {
        false
      };
      snapshot.epoch = snapshot.epoch.saturating_add(1);
      let generation = snapshot.epoch;
      let Some(record) = snapshot.sessions.get_mut(id) else {
        return;
      };
      match method {
        "turn/started" => {
          record.state.status = ExecutionState::Running;
          record.turn_id = params["turn"]["id"].as_str().map(str::to_owned);
        }
        "turn/completed" => {
          if record
            .turn_id
            .as_deref()
            .is_some_and(|active| Some(active) != params["turn"]["id"].as_str())
          {
            return;
          }
          record.turn_id = None;
          record.state.status = ExecutionState::Idle;
        }
        "thread/status/changed" => {
          record.state.status = mapping::status(&params["status"]);
          if record.state.status != ExecutionState::Running {
            record.turn_id = None;
          }
        }
        "thread/settings/updated" => {
          record.state.model = mapping::model(&params["threadSettings"]);
        }
        "thread/closed" | "thread/archived" => {
          record.turn_id = None;
          record.state.status = ExecutionState::Stopped;
        }
        _ => return,
      }
      record.generation = generation;
      record.state.revision = record.turn_id.clone();
      let state = record.state.clone();
      if roster_changed {
        self.publish_app_tool_calls_changed(id);
      }
      state
    };
    self.publish(Some(id.to_owned()), RuntimeEventKind::State(state));
  }
}
