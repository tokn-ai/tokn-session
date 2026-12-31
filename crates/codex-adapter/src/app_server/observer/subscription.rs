//! The receive pump installs a resume page before delivering the response
//! to its caller. This orders it with the very first delta on the socket.
use super::*;

enum Subscription {
  Joining(PathBuf),
  Following { completed: bool },
  Retiring,
}

#[derive(Default)]
pub(in crate::app_server) struct PeerHistory {
  pub(in crate::app_server) streams: history::Streams,
  subscriptions: BTreeMap<String, Subscription>,
}

impl PeerHistory {
  pub(super) fn retire(&mut self, id: &str) {
    // The roster may already contain a new activation of this ID while
    // the old subscription is still waiting for thread/unsubscribe.
    self.streams.close(id);
    if let Some(subscription) = self.subscriptions.get_mut(id) {
      *subscription = Subscription::Retiring;
    }
  }

  pub(super) fn resumed(&mut self, params: &Value, mut response: Value) -> Result<Value, InteractionError> {
    let id = params["threadId"].as_str().ok_or_else(unavailable)?;
    let Some(Subscription::Joining(path)) = self.subscriptions.get(id) else {
      return Err(unavailable());
    };
    let thread: wire::ObservedThreadMetadata =
      serde_json::from_value(response.get_mut("thread").ok_or_else(unavailable)?.take()).map_err(|_| unavailable())?;
    if thread.context.id != id || thread.ephemeral || thread.path.as_ref() != Some(path) {
      return Err(unavailable());
    }
    // No atomic "join only if loaded" exists. The writer may have left
    // between our last metadata read and resume. Release a stale join.
    if !matches!(thread.status, wire::ThreadRosterStatus::Active { .. }) || response["initialTurnsPage"].is_null() {
      return Ok(Value::Bool(false));
    }
    let page = history::decode_page(response["initialTurnsPage"].take(), id, None, 1)?;
    let Some(turn) = page.data.into_iter().next().filter(|turn| turn.status == "inProgress") else {
      return Ok(Value::Bool(false));
    };
    let bytes = serde_json::to_vec(&turn).map_err(|_| unavailable())?;
    self.streams.rebase(id, Some(bytes.into()));
    self
      .subscriptions
      .insert(id.to_owned(), Subscription::Following { completed: false });
    Ok(Value::Bool(true))
  }

  pub(super) fn notification(&mut self, id: &str, method: &str, mut native: Value) {
    let Some(Subscription::Following { completed }) = self.subscriptions.get_mut(id) else {
      return;
    };
    dynamic_tools::redact_dynamic_items(&mut native);
    if let Some(frame) = history::Frame::capture(method, &native) {
      self.streams.push(id, frame);
      if matches!(method, "turn/completed" | "turn/started") {
        *completed = method == "turn/completed";
      }
    }
  }
}

impl CliHistoryObserver {
  pub(super) fn buffer(&self) -> std::sync::MutexGuard<'_, PeerHistory> {
    self.replay.lock().unwrap_or_else(|e| e.into_inner())
  }

  /// Reconcile with the full set of identities the host has just verified.
  /// Daemon activity drives this operation. A reader cannot request a join.
  pub async fn subscribe_verified(
    &mut self,
    verified: &[ObservedThread],
    is_bound: impl Fn(&str) -> bool,
  ) -> Result<(), InteractionError> {
    tokio::time::timeout(roster::METADATA_QUERY_TIMEOUT, self.subscribe_all(verified, is_bound))
      .await
      .map_err(|_| unavailable())?
  }

  async fn subscribe_all(
    &mut self,
    verified: &[ObservedThread],
    is_bound: impl Fn(&str) -> bool,
  ) -> Result<(), InteractionError> {
    let eligible = verified
      .iter()
      .filter(|thread| {
        self.residents.get(&thread.id).is_some_and(|resident| {
          resident.active
            && resident.thread.path == thread.path
            && resident.thread.history.stream_id() == thread.history.stream_id()
            && !is_bound(&thread.id)
        })
      })
      .map(|thread| thread.id.clone())
      .collect::<BTreeSet<_>>();
    // A previous header can be replaced or lose its verification while
    // the native thread is still running. Retire that subscription too.
    self.release_inactive(&|id| !eligible.contains(id)).await?;
    let candidates = eligible
      .into_iter()
      .filter_map(|id| {
        let resident = &self.residents[&id];
        (!resident.attempted).then(|| (id, resident.thread.path.clone()))
      })
      .collect::<Vec<_>>();
    let transport = &self.transport;
    let sessions = &self.sessions;
    let replay = &self.replay;
    let mut pending = stream::iter(candidates)
      .map(|(id, expected)| {
        let is_bound = &is_bound;
        async move {
          // Never send a path, settings, tools or client-specific overrides.
          // Recheck activity immediately before the only activating call.
          let Some((_, path, true)) = metadata(transport, sessions, &id).await else {
            return Ok(None);
          };
          if path != expected || is_bound(&id) {
            return Ok(None);
          }
          subscribe(transport, replay, &id, path).await?;
          Ok::<_, InteractionError>(Some(id))
        }
      })
      .buffer_unordered(roster::READ_CONCURRENCY);
    while let Some(result) = pending.next().await {
      if let Some(id) = result?
        && let Some(resident) = self.residents.get_mut(&id)
      {
        resident.attempted = true;
      }
    }
    Ok(())
  }

  /// Release completed subscriptions and hand off promptly to an explicit
  /// binding. The separate observer socket can only remove its own interest.
  pub(super) async fn release_inactive(
    &mut self,
    is_bound: &impl Fn(&str) -> bool,
  ) -> Result<BTreeSet<String>, InteractionError> {
    let subscribed = self.buffer().subscriptions.keys().cloned().collect::<Vec<_>>();
    let mut finished = BTreeSet::new();
    let mut release = Vec::new();
    for id in subscribed {
      if self.residents.get(&id).is_none_or(|r| !r.active || !r.attempted) || is_bound(&id) {
        release.push(id);
      }
    }
    let transport = &self.transport;
    let mut pending = stream::iter(release)
      .map(|id| async move { unsubscribe(transport, &id).await.map(|()| id) })
      .buffer_unordered(roster::READ_CONCURRENCY);
    while let Some(result) = pending.next().await {
      let id = result?;
      let previous = self
        .replay
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .subscriptions
        .remove(&id);
      if let Some(resident) = self.residents.get_mut(&id) {
        resident.attempted = false;
        resident.head = None;
        if matches!(previous, Some(Subscription::Following { completed: true })) {
          finished.insert(id);
        }
      }
    }
    Ok(finished)
  }

  pub(super) fn following(&self) -> BTreeSet<String> {
    self.buffer().subscriptions.keys().cloned().collect()
  }
}

async fn subscribe(
  transport: &Transport,
  replay: &Mutex<PeerHistory>,
  id: &str,
  path: PathBuf,
) -> Result<(), InteractionError> {
  replay
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .subscriptions
    .insert(id.to_owned(), Subscription::Joining(path));
  let params = json!({
    "threadId":id, "excludeTurns":true,
    "initialTurnsPage":{"limit":1,"sortDirection":"desc","itemsView":"full"}
  });
  // The receive pump consumes the private response and returns whether it
  // installed a baseline. An uncertain join must retire the whole socket.
  match transport
    .rpc_private_with_context("thread/resume", params, true, None)
    .await
  {
    Ok(Value::Bool(true)) => return Ok(()),
    Ok(Value::Bool(false)) => unsubscribe(transport, id).await?,
    Err(err) if err.kind == ErrorKind::Rejected => {}
    _ => return Err(unavailable()),
  }
  replay
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .subscriptions
    .remove(id);
  Ok(())
}

async fn unsubscribe(transport: &Transport, id: &str) -> Result<(), InteractionError> {
  let result = transport
    .rpc_private_with_context("thread/unsubscribe", json!({"threadId":id}), true, None)
    .await?;
  match result["status"].as_str() {
    Some("unsubscribed" | "notSubscribed" | "notLoaded") => Ok(()),
    _ => Err(unavailable()),
  }
}
