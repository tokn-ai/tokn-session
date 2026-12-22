use crate::{
  model::{IndexActivity, IndexWorkerError, SessionIndexProgress, ViewerProvider},
  service::{INDEX_PENDING_BODY_REFRESH_INTERVAL, IndexRefresh, SessionIndexWake, ViewerService},
  session_list::SessionListUpdate,
  watcher::{SessionFileWatcher, WatchRequest},
};
use std::{
  collections::{BTreeMap, BTreeSet},
  path::PathBuf,
  sync::Arc,
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::broadcast;
use tokn_interaction_core::creation::CreationManager;

const APP_TOOL_CALLS_CHANGED_EVENT: &str = "session-app-tool-calls-changed";

#[derive(Clone, Debug, serde::Serialize)]
pub struct ViewerEvent {
  pub event: String,
  /// Broadcast receivers filter interests before serializing or editing the payload.
  pub payload: Arc<serde_json::Value>,
  #[serde(skip)]
  list_batch: Option<Arc<ListBatch>>,
}

#[derive(Debug)]
struct ListBatch {
  subscription_ids: Vec<String>,
  payload: serde_json::Value,
  local: bool,
}

impl ViewerEvent {
  pub fn new(event: impl Into<String>, payload: serde_json::Value) -> Self {
    Self {
      event: event.into(),
      payload: Arc::new(payload),
      list_batch: None,
    }
  }

  fn app_tool_calls_changed(session_key: Option<String>) -> Self {
    Self::new(
      APP_TOOL_CALLS_CHANGED_EVENT,
      serde_json::json!({ "session_key": session_key }),
    )
  }

  /// All routes reading a page from the same cutoff share one broadcast slot.
  pub fn session_list_batch(
    subscription_ids: Vec<String>,
    update: &SessionListUpdate,
    local: bool,
  ) -> Result<Self, String> {
    let payload = serde_json::to_value(update).map_err(|error| error.to_string())?;
    Ok(Self {
      event: "session-list-updated".into(),
      payload: Arc::new(serde_json::Value::Null),
      list_batch: Some(Arc::new(ListBatch {
        subscription_ids,
        payload,
        local,
      })),
    })
  }

  /// Expand a shared list update only for this adapter's subscriptions.
  /// Ordinary events pass through for the adapter's normal visibility checks.
  pub fn for_subscriptions(self, matches: impl FnMut(&str) -> bool) -> impl Iterator<Item = Self> {
    self.for_delivery(false, matches)
  }

  pub fn for_local_viewer(self) -> impl Iterator<Item = Self> {
    self.for_local_subscriptions(None)
  }

  /// A local owner can subscribe to its own timelines and lists while still
  /// receiving general notifications. List batches are filtered before expansion.
  pub fn for_local_subscriptions(self, prefix: Option<&str>) -> impl Iterator<Item = Self> {
    let matches = move |id: &str| prefix.is_none_or(|p| id.split_once(':').is_some_and(|(head, _)| head == p));
    let addressed = matches!(
      self.event.as_str(),
      "session-updated" | "background-session-updated" | "session-list-updated" | "session-subscription-invalidated"
    );
    let include = prefix.is_none()
      || self.list_batch.is_some()
      || !addressed
      || self
        .payload
        .get("subscription_id")
        .and_then(|v| v.as_str())
        .is_some_and(matches);
    self.for_delivery(true, matches).filter(move |_| include)
  }

  fn for_delivery(mut self, local: bool, mut matches: impl FnMut(&str) -> bool) -> impl Iterator<Item = Self> {
    let batch = self.list_batch.take();
    let private = matches!(
      self.event.as_str(),
      "managed-session-changed" | "session-interactions-changed" | APP_TOOL_CALLS_CHANGED_EVENT
    );
    let single = (batch.is_none() && (local || !private)).then_some(self);
    let batch = batch.filter(|batch| batch.local == local);
    let count = batch.as_ref().map_or(0, |batch| batch.subscription_ids.len());
    single.into_iter().chain((0..count).filter_map(move |i| {
      let batch = batch.as_ref()?;
      let id = &batch.subscription_ids[i];
      if !matches(id) {
        return None;
      }
      let mut payload = batch.payload.clone();
      payload["subscription_id"] = serde_json::Value::String(id.clone());
      Some(Self::new("session-list-updated", payload))
    }))
  }
}

fn emit<T: serde::Serialize>(events: &broadcast::Sender<ViewerEvent>, event: &str, payload: T) -> Result<(), String> {
  let payload = serde_json::to_value(payload).map_err(|e| e.to_string())?;
  let _ = events.send(ViewerEvent::new(event, payload));
  Ok(())
}

pub(crate) async fn publish_relay_change(
  service: ViewerService,
  events: &broadcast::Sender<ViewerEvent>,
  change: crate::relay::RelayChange,
) {
  let timeline_events = events.clone();
  let key = change.session_key.clone();
  let reset = change.reset;
  // Relay publishes source switches, new external catalogs and status changes
  // without a session key. A single reader's timeline change does not alter
  // the external directory. Native metadata updates arrive on index commit.
  if key.is_none() {
    service.session_lists.invalidate(None);
  }
  let _ = tokio::task::spawn_blocking(move || {
    if reset {
      for interest in service.invalidate_session_subscriptions(key.as_deref()) {
        let _ = emit(&timeline_events, "session-subscription-invalidated", interest);
      }
    } else {
      for update in service.publish_session_updates(key.as_deref()) {
        let _ = emit(&timeline_events, "session-updated", update);
      }
    }
  })
  .await;
  let _ = emit(events, "relay-changed", change);
}

/// Establish a silent compact baseline before the first index reconciliation.
/// This reads only SQLite projections and prevents an initial sibling-index
/// change from replaying every historical card as if it were a live update.
async fn seed_runtime_background(service: &ViewerService) {
  let reader = service.clone();
  let _ = tokio::task::spawn_blocking(move || {
    let keys = reader.background_baseline_keys();
    for notification in reader.session_notifications(&keys) {
      reader.seed_background_notification(&notification);
    }
  })
  .await;
}

/// A second viewer follows committed compact metadata instead of reading any
/// provider history merely to refresh background session cards.
async fn publish_shared_index_background(
  service: &ViewerService,
  events: &broadcast::Sender<ViewerEvent>,
  include_present: bool,
) {
  let subscribed = service.has_background_subscriptions();
  if !subscribed && !include_present {
    return;
  }
  let reader = service.clone();
  if let Ok(updates) = tokio::task::spawn_blocking(move || {
    let keys = reader.background_notification_keys(include_present);
    // A follower also keeps its source-free fingerprints current without
    // clients, so a later registration cannot replay changes from before it.
    reader
      .session_notifications(&keys)
      .iter()
      .flat_map(|notification| reader.publish_background_notification(notification))
      .collect::<Vec<_>>()
  })
  .await
  {
    for (index, update) in updates.into_iter().enumerate() {
      let _ = emit(events, "background-session-updated", update);
      if (index + 1) % 32 == 0 {
        tokio::task::yield_now().await;
      }
    }
  }
}

/// Sidebar metadata can change without changing session membership. Only
/// explicit recovery reconciles all compact interests; ordinary source
/// updates publish their changed sessions and canonical ancestors directly.
pub(crate) async fn publish_index_refresh(
  service: &ViewerService,
  events: &broadcast::Sender<ViewerEvent>,
  mut refresh: IndexRefresh,
) {
  if !refresh.changed {
    return;
  }
  if refresh.background_reconciliation_required {
    publish_shared_index_background(service, events, false).await;
  }
  let mut keys = refresh.updated_session_keys.clone();
  keys.extend(refresh.attention_session_keys.iter().cloned());
  keys.sort();
  keys.dedup();
  let exact_rows = (!refresh.catalog_refresh_required || refresh.detail_scope.is_some())
    && !refresh.background_reconciliation_required
    && !keys.is_empty();
  if !exact_rows {
    service.session_lists.invalidate(None);
  }
  if !keys.is_empty() {
    let reader = service.clone();
    let expected_notifications = keys.clone();
    let scope = refresh.detail_scope;
    match tokio::task::spawn_blocking(move || reader.index_notifications(&keys, scope)).await {
      Ok(notifications) => {
        let incomplete = expected_notifications.iter().any(|key| {
          !notifications
            .iter()
            .any(|notification| notification["session_key"].as_str() == Some(key))
        });
        refresh.catalog_refresh_required |= incomplete;
        if exact_rows {
          if incomplete || notifications.iter().any(|row| row["removed"] == true) {
            service.session_lists.invalidate(None);
          } else {
            let affected = notifications
              .iter()
              .filter_map(|row| row["session_key"].as_str().map(str::to_owned))
              .collect::<Vec<_>>();
            service.session_lists.invalidate_details(&affected);
          }
        }
        let mut published = 0usize;
        for notification in notifications {
          for update in service.publish_background_notification(&notification) {
            let _ = emit(events, "background-session-updated", update);
            published += 1;
            if published % 32 == 0 {
              tokio::task::yield_now().await;
            }
          }
          if emit(events, "session-notification", notification).is_err() {
            refresh.catalog_refresh_required = true;
          }
        }
      }
      Err(_) => {
        refresh.catalog_refresh_required = true;
        if exact_rows {
          service.session_lists.invalidate(None);
        }
      }
    }
  }
  let _ = emit(events, "session-index-changed", refresh);
}

async fn reconcile_creation_history(creations: CreationManager) {
  use tokio::time::Instant;

  const FIRST_RETRY: Duration = Duration::from_secs(1);
  const MAX_RETRY: Duration = Duration::from_secs(60);
  const ATTEMPTS_PER_TICK: usize = 4;

  let mut tick = tokio::time::interval(FIRST_RETRY);
  tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  let mut retries = BTreeMap::new();
  loop {
    tick.tick().await;
    let pending: BTreeSet<_> = creations.pending_history_requests().into_iter().collect();
    retries.retain(|id, _| pending.contains(id));
    let now = Instant::now();
    for id in pending {
      retries.entry(id).or_insert((now, FIRST_RETRY));
    }
    let mut due: Vec<_> = retries.iter_mut().filter(|(_, (next, _))| *next <= now).collect();
    due.sort_unstable_by_key(|(id, (next, _))| (*next, *id));
    // Run one attempt at a time. Several providers verify a shared history
    // source, so stale receipts should not trigger concurrent full reads.
    for (id, (next, delay)) in due.into_iter().take(ATTEMPTS_PER_TICK) {
      let _ = creations.reconcile_pending_history(id).await;
      *next = Instant::now() + *delay;
      *delay = (*delay * 2).min(MAX_RETRY);
    }
  }
}

/// Owns the shared background workers. Adapters subscribe and forward events.
pub struct ViewerRuntime {
  pub service: ViewerService,
  pub events: broadcast::Sender<ViewerEvent>,
  tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for ViewerRuntime {
  fn drop(&mut self) {
    for task in &self.tasks {
      task.abort();
    }
  }
}

impl ViewerRuntime {
  pub fn start(service: ViewerService) -> Self {
    let (events, _) = broadcast::channel(128);
    let mut tasks = Vec::new();
    let lists = service.clone();
    let list_events = events.clone();
    tasks.push(tokio::spawn(async move {
      loop {
        lists.session_lists.changed.notified().await;
        let reader = lists.clone();
        let events = list_events.clone();
        let _ = tokio::task::spawn_blocking(move || {
          reader.publish_session_list_batches(|update, ids, local| {
            if let Ok(batch) = ViewerEvent::session_list_batch(ids, &update, local) {
              let _ = events.send(batch);
            }
          });
        })
        .await;
      }
    }));
    let mut project_changes = service.subscribe_project_registry_changes();
    let project_events = events.clone();
    tasks.push(tokio::spawn(async move {
      loop {
        match project_changes.recv().await {
          Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
          Err(_) => return,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        while project_changes.try_recv().is_ok() {}
        let _ = emit(&project_events, "registered-projects-changed", serde_json::json!({}));
      }
    }));
    let mut rpc_changes = service.sessions.runtimes.subscribe();
    let mut rpc_output_events = service.sessions.runtimes.subscribe_events();
    let mut app_tool_invalidations = service.sessions.runtimes.subscribe_app_tool_invalidations();
    let rpc_output = service.sessions.runtimes.clone();
    let interaction_events = events.clone();
    tasks.push(tokio::spawn(async move {
      use tokn_interaction_core::RuntimeEventKind;
      let mut outputs = crate::live_output::PendingOutputs::default();
      let mut tick = tokio::time::interval(Duration::from_millis(100));
      tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
      loop {
        tokio::select! {
          result = app_tool_invalidations.changed() => {
            if result.is_err() { return; }
            let _ = interaction_events.send(ViewerEvent::app_tool_calls_changed(None));
          }
          event = rpc_output_events.recv() => match event {
            Ok(event) if matches!(event.kind, RuntimeEventKind::AppToolCallsChanged) => {
              let keys = rpc_output.app_tool_notification_keys(&event);
              if keys.len() > 32 {
                let _ = interaction_events.send(ViewerEvent::app_tool_calls_changed(None));
              } else {
                for key in keys {
                  let _ = interaction_events.send(ViewerEvent::app_tool_calls_changed(Some(key)));
                }
              }
            }
            Ok(event) => {
              if matches!(event.kind, RuntimeEventKind::InteractionRequested(_) | RuntimeEventKind::InteractionResolved { .. }) {
                let keys = rpc_output.interaction_notification_keys(&event);
                if keys.len() > 32 {
                  let _ = emit(&interaction_events, "session-interactions-changed", serde_json::json!({"session_key":null}));
                } else {
                  for key in keys {
                    let _ = emit(&interaction_events, "session-interactions-changed", serde_json::json!({"session_key":key}));
                  }
                }
              } else if matches!(event.kind, RuntimeEventKind::Disconnected { .. }) {
                // Runtime cleanup may have already removed its bindings.
                let _ = emit(&interaction_events, "session-interactions-changed", serde_json::json!({"session_key":null}));
              }
              if rpc_output.record_live_output(&event) { outputs.mark(&event); }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
              rpc_output.clear_live_output();
              let _ = emit(&interaction_events, "session-interactions-changed", serde_json::json!({"session_key":null}));
              let _ = interaction_events.send(ViewerEvent::app_tool_calls_changed(None));
              outputs.invalidate_all();
            }
            Err(_) => return,
          },
          _ = tick.tick(), if !outputs.is_empty() => {
            for key in outputs.drain(|r,i,s| rpc_output.output_keys(r,i,s)) {
              let _ = emit(&interaction_events, "session-live-output-changed", serde_json::json!({"session_key":key}));
            }
          },
        }
      }
    }));
    let rpc_events = events.clone();
    tasks.push(tokio::spawn(async move {
      loop {
        match rpc_changes.recv().await {
          Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
          Err(_) => return,
        }
        // Control transitions and bounded live-output previews share one
        // coalesced signal rather than forcing an inventory read per chunk.
        tokio::time::sleep(Duration::from_millis(100)).await;
        while rpc_changes.try_recv().is_ok() {}
        let _ = emit(&rpc_events, "rpc-runtimes-changed", serde_json::json!({}));
      }
    }));
    let mut managed_changes = service.sessions.managed.subscribe();
    let managed_service = service.clone();
    let managed_events = events.clone();
    let mut session_workers = service.session_workers();
    tasks.push(tokio::spawn(async move {
      loop {
        let snapshot = match managed_changes.recv().await {
          Ok(snapshot) => Some(snapshot),
          Err(broadcast::error::RecvError::Lagged(_)) => None,
          Err(_) => return,
        };
        let current_workers = managed_service.session_workers();
        if current_workers != session_workers {
          session_workers = current_workers;
          let _ = emit(&managed_events, "rpc-session-workers-changed", serde_json::json!({}));
        }
        let Some(snapshot) = snapshot else { continue };
        let mut pending = snapshot.clone();
        match managed_service.enrich_managed_session(snapshot).await {
          Ok(snapshot) => {
            let _ = emit(&managed_events, "managed-session-changed", snapshot);
          }
          Err(error) => {
            pending.message = Some(error);
            let _ = emit(&managed_events, "managed-session-changed", pending);
          }
        }
      }
    }));
    if let Ok(creations) = service.creation_manager() {
      let mut changes = creations.subscribe();
      let creation_service = service.clone();
      let creation_events = events.clone();
      tasks.push(tokio::spawn(async move {
        loop {
          let receipt = match changes.recv().await {
            Ok(receipt) => receipt,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return,
          };
          let service = creation_service.clone();
          if let Ok(Ok(snapshot)) = tokio::task::spawn_blocking(move || service.creation_snapshot(receipt)).await {
            let _ = emit(&creation_events, "managed-session-changed", snapshot);
          }
        }
      }));
      tasks.push(tokio::spawn(reconcile_creation_history(creations)));
    }
    let relay = service.relay.clone();
    let mut changes = relay.changes.subscribe();
    let relay_events = events.clone();
    let update_service = service.clone();
    tasks.push(tokio::spawn(async move {
      let mut last_status = None;
      loop {
        let change = match changes.recv().await {
          Ok(change) => change,
          Err(broadcast::error::RecvError::Lagged(_)) => crate::relay::RelayChange {
            session_key: None,
            reset: true,
          },
          Err(_) => return,
        };
        publish_relay_change(update_service.clone(), &relay_events, change).await;
        emit_changed_relay_status(&relay_events, &mut last_status, relay.status());
      }
    }));
    let (retry_sender, mut retry_receiver) = tokio::sync::mpsc::unbounded_channel();
    service.set_session_index_retry_sender(retry_sender);
    let mut index_wakes = RelayIndexWakes::new(service.relay.index_wakes.subscribe());
    // Filesystem registration can block (FSEventStreamStart on macOS).
    // Serve cached pages and the UI immediately, while still establishing
    // watches before the scan which consumes the initial directory snapshot.
    let watcher_service = service.clone();
    let watcher_start = tokio::task::spawn_blocking(move || {
      let _stage = crate::timing::stage("register_watches");
      let mut watcher = SessionFileWatcher::new(
        watcher_service.watched_file_catalog_roots(),
        #[cfg(target_os = "macos")]
        &watcher_service.recent_watch_paths(),
      )?;
      for error in watcher.take_initial_watch_errors() {
        eprintln!("viewer session watcher is partially unavailable: {error}");
      }
      Ok::<_, String>(watcher)
    });
    let mut refresh_service = service.clone();
    let (batch_sender, mut batch_receiver) = tokio::sync::mpsc::channel(4);
    refresh_service.discovery_updates = Some(batch_sender);
    let preview_service = service.clone();
    let preview_events = events.clone();
    tasks.push(tokio::spawn(async move {
      while let Some(batch) = batch_receiver.recv().await {
        publish_index_refresh(&preview_service, &preview_events, batch).await;
      }
    }));
    let scheduler_events = events.clone();
    tasks.push(tokio::spawn(forward_index_progress(
      service.subscribe_session_index_progress(),
      events.clone(),
    )));

    tasks.push(tokio::spawn(async move {
      if refresh_service.relay.status().settings.mode != crate::relay::RelayMode::External {
        seed_runtime_background(&refresh_service).await;
      }
      let mut watcher_start = Some(watcher_start);
      let mut session_watcher = None;
      let mut next_full_catalog_refresh = Instant::now();
      let mut next_unwatched_provider_catalog_refresh = Instant::now();
      let mut consecutive_catalog_retries = 0_u8;
      let mut consecutive_unwatched_provider_catalog_retries = 0_u8;
      let mut consecutive_changed_file_retries = 0_u8;
      let mut pending_wake = None;
      let mut delayed_changed_file_wake = None;
      let mut next_changed_file_retry = None;
      let mut lease = None;
      let mut retry_generation = 0;
      let mut pending_bodies = PendingBodySchedule::new(
        refresh_service.session_index_progress().body.pending_jobs > 0,
        Instant::now(),
      );
      loop {
        // An explicitly external viewer must not monopolize the native index
        // lease while sourcing all its catalogs from a different server.
        if refresh_service.relay.status().settings.mode == crate::relay::RelayMode::External {
          lease = None;
          refresh_service.pause_native_index();
          while retry_receiver.try_recv().is_ok() {}
          index_wakes.discard();
          tokio::time::sleep(Duration::from_secs(1)).await;
          continue;
        }
        if lease.is_none() {
          let acquired = refresh_service.indexer_lock.as_ref().map_or_else(
            || Ok(Some(crate::indexer::IndexerLease::in_memory())),
            |lock| lock.try_acquire(),
          );
          match acquired {
            Ok(Some(owner)) => {
              lease = Some(std::sync::Arc::new(owner));
              next_full_catalog_refresh = Instant::now();
              pending_bodies.require_initial_catalog();
            }
            Ok(None) => {
              match refresh_service.follow_shared_index() {
                Ok(true) => {
                  refresh_service.session_lists.invalidate(None);
                  publish_shared_index_background(&refresh_service, &scheduler_events, true).await;
                  let _ = emit(
                    &scheduler_events,
                    "session-index-changed",
                    IndexRefresh {
                      changed: true,
                      catalog_refresh_required: true,
                      ..Default::default()
                    },
                  );
                  let _ = emit(
                    &scheduler_events,
                    "relay-changed",
                    crate::relay::RelayChange {
                      session_key: None,
                      reset: true,
                    },
                  );
                }
                Ok(false) => {}
                Err(error) => eprintln!("shared index observation failed: {error}"),
              }
              // Followers never consume provider work. The owner has its own
              // watcher/feed; explicit retries use the shared generation file.
              while retry_receiver.try_recv().is_ok() {}
              index_wakes.discard();
              tokio::time::sleep(Duration::from_secs(1)).await;
              continue;
            }
            Err(error) => {
              eprintln!("could not acquire session indexer: {error}");
              refresh_service.settle_session_index_worker_error_after_refresh(
                IndexWorkerError::RefreshFailed,
                retry_at_ms_after(Duration::from_secs(1)),
              );
              tokio::time::sleep(Duration::from_secs(1)).await;
              continue;
            }
          }
        }
        if let Some(start) = watcher_start.take() {
          // Publish the first verified rows while the native watcher starts.
          // The ordinary scan still waits for registration so that no writes
          // between the directory walk and watch setup can be missed.
          if refresh_service
            .session_index_progress()
            .catalog
            .pending_providers
            .contains(&ViewerProvider::Codex)
          {
            let preview = refresh_service.clone();
            let owner = lease.clone();
            let _ = tokio::task::spawn_blocking(move || {
              let _owner = owner;
              // Optional hints are retried by ordinary discovery on failure.
              preview.publish_startup_sessions()
            })
            .await;
          }
          session_watcher = match start.await.unwrap_or_else(|error| Err(error.to_string())) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
              eprintln!("viewer session watcher is unavailable: {error}");
              None
            }
          };
        }
        if let Some(lock) = &refresh_service.indexer_lock {
          match lock.retry_generation() {
            Ok(generation) if generation != retry_generation => {
              retry_generation = generation;
              // The requester can be a different process following this
              // lease. Only the owner can release its failed revisions.
              refresh_service.allow_index_retries();
              pending_wake = Some(SessionIndexWake::FullCatalog);
            }
            Ok(_) => {}
            Err(error) => eprintln!("could not observe session index retry: {error}"),
          }
        }
        let now = Instant::now();
        let catalog_due = now >= next_full_catalog_refresh;
        let unwatched_provider_catalog_due = now >= next_unwatched_provider_catalog_refresh;
        let changed_file_retry_due = next_changed_file_retry.is_some_and(|deadline| now >= deadline);
        let pending_body_due = pending_bodies.is_due(now);
        let headers_due =
          catalog_due || changed_file_retry_due || pending_wake.is_some() || unwatched_provider_catalog_due;
        let body_before_catalog = pending_bodies.should_run_before_catalog(now, headers_due);
        let work = if body_before_catalog {
          // Leave all catalog/file requests queued while this bounded body
          // pass runs. A busy live source must not starve older histories.
          None
        } else if catalog_due {
          // A full pass subsumes any queued single-file checks.
          pending_wake = None;
          delayed_changed_file_wake = None;
          next_changed_file_retry = None;
          Some(SessionIndexWork::FullCatalog)
        } else if matches!(pending_wake.as_ref(), Some(SessionIndexWake::FullCatalog)) {
          pending_wake = None;
          Some(SessionIndexWork::FullCatalog)
        } else if changed_file_retry_due {
          next_changed_file_retry = None;
          delayed_changed_file_wake
            .take()
            .or_else(|| pending_wake.take())
            .map(session_index_work_from_wake)
        } else if unwatched_provider_catalog_due {
          // A steady stream of appends cannot starve providers without a
          // watcher. Keep pending file notifications for the following turn.
          let providers = providers_without_native_watch(&session_watcher);
          if providers.is_empty() {
            next_unwatched_provider_catalog_refresh = now + INDEX_FULL_CATALOG_RECOVERY_INTERVAL;
            pending_wake.take().map(session_index_work_from_wake)
          } else {
            Some(SessionIndexWork::ProviderCatalog(providers))
          }
        } else {
          pending_wake.take().map(session_index_work_from_wake)
        };
        if work.is_none() && !pending_body_due {
          match refresh_service.observe_shared_index_change() {
            Ok(true) => {
              refresh_service.session_lists.invalidate(None);
              publish_shared_index_background(&refresh_service, &scheduler_events, true).await;
              let _ = emit(
                &scheduler_events,
                "session-index-changed",
                IndexRefresh {
                  changed: true,
                  catalog_refresh_required: true,
                  ..Default::default()
                },
              );
            }
            Ok(false) => {}
            Err(error) => eprintln!("shared index observation failed: {error}"),
          }
          if let Some(wake) = wait_for_session_index_work(
            &mut retry_receiver,
            &mut session_watcher,
            &mut index_wakes,
            Duration::from_secs(1),
          )
          .await
          {
            merge_session_index_wake(&mut pending_wake, wake);
          }
          continue;
        }
        let full_catalog = matches!(work.as_ref(), Some(SessionIndexWork::FullCatalog));
        let provider_catalog = matches!(work.as_ref(), Some(SessionIndexWork::ProviderCatalog(_)));
        let body_refresh = work.is_none();
        let service = refresh_service.clone();
        let worker_lease = lease.clone();
        service
          .index_priorities
          .set_headers_pending(body_refresh && headers_due);
        let mut task = tokio::task::spawn_blocking(move || {
          // Aborting an async runtime cannot stop a blocking scan. Retain the
          // lease until that scan has actually finished writing.
          let _lease = worker_lease;
          match work {
            Some(SessionIndexWork::FullCatalog) => service.refresh_session_catalog(),
            Some(SessionIndexWork::ProviderCatalog(providers)) => service.refresh_session_catalog_providers(&providers),
            Some(SessionIndexWork::ChangedFiles(paths)) => service.refresh_changed_file_catalogs(paths),
            None => service.refresh_pending_session_index_automated(),
          }
        });
        let result = if body_refresh && !headers_due {
          // Listen during a read as well as between publications. Never drop
          // the blocking worker or its lease on a higher-priority wake.
          tokio::select! {
            result = &mut task => result,
            wake = next_index_wake(&mut retry_receiver, &mut session_watcher, &mut index_wakes) => {
              merge_session_index_wake(&mut pending_wake, wake);
              refresh_service.index_priorities.set_headers_pending(true);
              refresh_service.relay.wake_sources().await;
              task.await
            }
          }
        } else {
          task.await
        };
        if body_refresh {
          let advanced = matches!(&result, Ok(Ok(refresh)) if !refresh.waiting_for_files);
          pending_bodies.finish_body_refresh(Instant::now(), advanced);
        }
        match result {
          Ok(Ok(refresh)) => {
            // A full catalog is the deliberate recovery path for watcher
            // gaps and provider topology changes. Its normal cadence starts
            // after the potentially slow scan returns; ordinary writes use
            // `ChangedFiles` above instead of resetting this timer.
            if full_catalog {
              if let Some(watcher) = session_watcher.as_mut() {
                #[cfg(target_os = "macos")]
                let recent = {
                  let service = refresh_service.clone();
                  tokio::task::spawn_blocking(move || service.recent_watch_paths())
                    .await
                    .unwrap_or_default()
                };
                for error in watcher.refresh_watches(
                  #[cfg(target_os = "macos")]
                  &recent,
                ) {
                  eprintln!("viewer session watcher is partially unavailable: {error}");
                }
              }
              let retry_soon = full_catalog_needs_prompt_retry(&refresh)
                && consecutive_catalog_retries < MAX_CONSECUTIVE_CATALOG_RETRIES;
              if retry_soon {
                consecutive_catalog_retries += 1;
                next_full_catalog_refresh = Instant::now() + INDEX_CATALOG_RETRY_INTERVAL;
              } else {
                consecutive_catalog_retries = 0;
                consecutive_unwatched_provider_catalog_retries = 0;
                consecutive_changed_file_retries = 0;
                next_full_catalog_refresh = Instant::now() + INDEX_FULL_CATALOG_RECOVERY_INTERVAL;
              }
              next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_UNWATCHED_PROVIDER_CATALOG_INTERVAL;
            } else if provider_catalog {
              // SQLite- and compressed-log-backed providers retain their
              // responsive cadence without making every Codex/Pi append
              // enumerate unrelated histories. Retry only the subset that
              // just changed topology or failed to enumerate.
              let retry_soon = provider_catalog_needs_prompt_retry(&refresh)
                && consecutive_unwatched_provider_catalog_retries < MAX_CONSECUTIVE_CATALOG_RETRIES;
              if retry_soon {
                consecutive_unwatched_provider_catalog_retries += 1;
                next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_CATALOG_RETRY_INTERVAL;
              } else {
                consecutive_unwatched_provider_catalog_retries = 0;
                next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_UNWATCHED_PROVIDER_CATALOG_INTERVAL;
              }
            } else if refresh.retry_catalog_soon {
              // A direct header read that raced a rename/delete leaves its
              // old source visible and asks the proven full path to settle
              // membership shortly.
              consecutive_catalog_retries = 0;
              consecutive_changed_file_retries = 0;
              next_full_catalog_refresh = next_full_catalog_refresh.min(Instant::now() + INDEX_CATALOG_RETRY_INTERVAL);
              delayed_changed_file_wake = None;
              next_changed_file_retry = None;
            } else if !refresh.retry_changed_file_paths.is_empty()
              && (next_changed_file_retry.is_some()
                || consecutive_changed_file_retries < MAX_CONSECUTIVE_CHANGED_FILE_RETRIES)
            {
              // An ordinary append happened during the tiny direct-header
              // read window. Recheck that one known file shortly instead of
              // turning normal session activity into a global rescan.
              merge_session_index_wake(
                &mut delayed_changed_file_wake,
                SessionIndexWake::ChangedFiles(refresh.retry_changed_file_paths.clone()),
              );
              // Other sessions can complete many times before this deadline.
              // Count attempts, never observations of the same stale revision.
              if next_changed_file_retry.is_none() {
                consecutive_changed_file_retries += 1;
                next_changed_file_retry = Some(Instant::now() + INDEX_CATALOG_RETRY_INTERVAL);
              }
            } else if !refresh.retry_changed_file_paths.is_empty() {
              // If a file never stays still long enough for a direct header
              // snapshot, avoid a permanent one-second target loop. The
              // full catalog's per-source cursor checks remain the bounded
              // recovery path.
              consecutive_changed_file_retries = 0;
              next_full_catalog_refresh = next_full_catalog_refresh.min(Instant::now() + INDEX_CATALOG_RETRY_INTERVAL);
            } else if !body_refresh && next_changed_file_retry.is_none() {
              consecutive_changed_file_retries = 0;
            }
            pending_bodies.update_pending(
              refresh.has_pending_body_jobs,
              !body_refresh && refresh.changed && !refresh.waiting_for_files,
              Instant::now(),
            );
            let needs_retry = refresh.needs_retry();
            let details_pending = refresh.has_pending_body_jobs;
            publish_index_refresh(&refresh_service, &scheduler_events, refresh).await;
            let until_full_catalog = next_full_catalog_refresh.saturating_duration_since(Instant::now());
            let until_unwatched_provider_catalog =
              next_unwatched_provider_catalog_refresh.saturating_duration_since(Instant::now());
            let until_catalog = until_full_catalog.min(until_unwatched_provider_catalog);
            let until_changed_file_retry = next_changed_file_retry
              .map(|deadline| deadline.saturating_duration_since(Instant::now()))
              .unwrap_or(until_catalog);
            let body_or_catalog_delay = pending_bodies
              .delay(Instant::now())
              .map_or(until_catalog, |body| body.min(until_catalog));
            let delay = if pending_wake.is_some() {
              Duration::ZERO
            } else {
              body_or_catalog_delay.min(until_changed_file_retry)
            };
            if needs_retry {
              refresh_service.settle_session_index_waiting_to_retry_after_refresh(retry_at_ms_after(
                until_catalog.min(until_changed_file_retry),
              ));
            } else if !details_pending {
              refresh_service.settle_session_index_idle_after_refresh();
            }
            if let Some(wake) = wait_for_session_index_work(
              &mut retry_receiver,
              &mut session_watcher,
              &mut index_wakes,
              delay.min(Duration::from_secs(1)),
            )
            .await
            {
              refresh_service.relay.wake_sources().await;
              merge_session_index_wake(&mut pending_wake, wake);
            }
          }
          Ok(Err(error)) => {
            eprintln!("viewer session index refresh failed: {error}");
            if full_catalog {
              let retry_soon = consecutive_catalog_retries < MAX_CONSECUTIVE_CATALOG_RETRIES;
              if retry_soon {
                consecutive_catalog_retries += 1;
                next_full_catalog_refresh = Instant::now() + INDEX_CATALOG_RETRY_INTERVAL;
              } else {
                consecutive_catalog_retries = 0;
                next_full_catalog_refresh = Instant::now() + INDEX_FULL_CATALOG_RECOVERY_INTERVAL;
              }
              consecutive_changed_file_retries = 0;
              next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_UNWATCHED_PROVIDER_CATALOG_INTERVAL;
            } else if provider_catalog {
              let retry_soon = consecutive_unwatched_provider_catalog_retries < MAX_CONSECUTIVE_CATALOG_RETRIES;
              if retry_soon {
                consecutive_unwatched_provider_catalog_retries += 1;
                next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_CATALOG_RETRY_INTERVAL;
              } else {
                consecutive_unwatched_provider_catalog_retries = 0;
                next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_UNWATCHED_PROVIDER_CATALOG_INTERVAL;
              }
            } else if !body_refresh {
              consecutive_changed_file_retries = 0;
              next_full_catalog_refresh = Instant::now() + INDEX_CATALOG_RETRY_INTERVAL;
            }
            let catalog_delay = next_full_catalog_refresh
              .saturating_duration_since(Instant::now())
              .min(next_unwatched_provider_catalog_refresh.saturating_duration_since(Instant::now()));
            let delay = pending_bodies
              .delay(Instant::now())
              .map_or(catalog_delay, |body| body.min(catalog_delay));
            refresh_service.settle_session_index_worker_error_after_refresh(
              IndexWorkerError::RefreshFailed,
              retry_at_ms_after(delay),
            );
            if let Some(wake) = wait_for_session_index_work(
              &mut retry_receiver,
              &mut session_watcher,
              &mut index_wakes,
              delay.min(Duration::from_secs(1)),
            )
            .await
            {
              refresh_service.relay.wake_sources().await;
              merge_session_index_wake(&mut pending_wake, wake);
            }
          }
          Err(error) => {
            eprintln!("viewer session index refresh task failed: {error}");
            if full_catalog {
              let retry_soon = consecutive_catalog_retries < MAX_CONSECUTIVE_CATALOG_RETRIES;
              if retry_soon {
                consecutive_catalog_retries += 1;
                next_full_catalog_refresh = Instant::now() + INDEX_CATALOG_RETRY_INTERVAL;
              } else {
                consecutive_catalog_retries = 0;
                next_full_catalog_refresh = Instant::now() + INDEX_FULL_CATALOG_RECOVERY_INTERVAL;
              }
              consecutive_changed_file_retries = 0;
              next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_UNWATCHED_PROVIDER_CATALOG_INTERVAL;
            } else if provider_catalog {
              let retry_soon = consecutive_unwatched_provider_catalog_retries < MAX_CONSECUTIVE_CATALOG_RETRIES;
              if retry_soon {
                consecutive_unwatched_provider_catalog_retries += 1;
                next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_CATALOG_RETRY_INTERVAL;
              } else {
                consecutive_unwatched_provider_catalog_retries = 0;
                next_unwatched_provider_catalog_refresh = Instant::now() + INDEX_UNWATCHED_PROVIDER_CATALOG_INTERVAL;
              }
            } else if !body_refresh {
              consecutive_changed_file_retries = 0;
              next_full_catalog_refresh = Instant::now() + INDEX_CATALOG_RETRY_INTERVAL;
            }
            let catalog_delay = next_full_catalog_refresh
              .saturating_duration_since(Instant::now())
              .min(next_unwatched_provider_catalog_refresh.saturating_duration_since(Instant::now()));
            let delay = pending_bodies
              .delay(Instant::now())
              .map_or(catalog_delay, |body| body.min(catalog_delay));
            refresh_service
              .settle_session_index_worker_error_after_refresh(IndexWorkerError::TaskFailed, retry_at_ms_after(delay));
            if let Some(wake) = wait_for_session_index_work(
              &mut retry_receiver,
              &mut session_watcher,
              &mut index_wakes,
              delay.min(Duration::from_secs(1)),
            )
            .await
            {
              refresh_service.relay.wake_sources().await;
              merge_session_index_wake(&mut pending_wake, wake);
            }
          }
        }
      }
    }));

    Self { service, events, tasks }
  }
}

/// Sample only the progress channel. SQLite commits, list updates and live
/// session notifications never wait on this presentation timer.
async fn forward_index_progress(
  mut receiver: tokio::sync::watch::Receiver<SessionIndexProgress>,
  events: broadcast::Sender<ViewerEvent>,
) {
  const INTERVAL: Duration = Duration::from_millis(150);
  let initial = receiver.borrow_and_update().clone();
  let at_rest = |activity| matches!(activity, IndexActivity::Idle | IndexActivity::WaitingForFiles);
  let mut idle = at_rest(initial.activity);
  let _ = emit(&events, "session-index-progress", initial);
  while receiver.changed().await.is_ok() {
    // A routine append typically finishes before one UI tick. Coalesce its
    // header, queued, reading and completed snapshots into the latest state.
    // First discovery, manual retry and failures remain immediately visible.
    let routine = idle && {
      let next = receiver.borrow();
      next.is_refreshing
        && next.catalog.pending_providers.is_empty()
        && next.catalog.discovery.is_none()
        && next.body.pending_jobs <= next.body.batch_size
        && next.worker_error.is_none()
    };
    if routine {
      tokio::time::sleep(INTERVAL).await;
    }
    let progress = receiver.borrow_and_update().clone();
    let busy = progress.is_refreshing;
    idle = at_rest(progress.activity);
    let _ = emit(&events, "session-index-progress", progress);
    if busy {
      tokio::time::sleep(INTERVAL).await;
    }
  }
}

fn emit_changed_relay_status(
  events: &broadcast::Sender<ViewerEvent>,
  previous: &mut Option<crate::relay::RelayStatus>,
  status: crate::relay::RelayStatus,
) {
  if previous.as_ref() != Some(&status) {
    let _ = emit(events, "relay-status", &status);
    *previous = Some(status);
  }
}

/// A native watcher keeps actively written Codex and Pi files current. This
/// slow full pass is only a recovery net for missed notifications, session
/// tree topology changes, and providers that do not have an incremental path
/// yet.
const INDEX_FULL_CATALOG_RECOVERY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Providers without native file watching keep the former short catalog
/// cadence, but only they are enumerated. This prevents a large Codex/Pi
/// rollout tree from being rediscovered just to notice a SQLite- or
/// compressed-log-backed provider update.
const INDEX_UNWATCHED_PROVIDER_CATALOG_INTERVAL: Duration = Duration::from_secs(10);
const INDEX_CATALOG_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const MAX_CONSECUTIVE_CATALOG_RETRIES: u8 = 2;
const MAX_CONSECUTIVE_CHANGED_FILE_RETRIES: u8 = 3;
// Relay emits one hint per normalized record. Apply the same bounded batching
// as filesystem writes so streaming events do not each start an index pass.
const RELAY_INDEX_QUIET_PERIOD: Duration = Duration::from_millis(200);
const RELAY_INDEX_MAX_BATCH_AGE: Duration = Duration::from_secs(1);

/// Alternate live header requests and ready details when both are busy.
/// A publication boundary never imposes a delay on eligible work.
struct PendingBodySchedule {
  pending: bool,
  next_refresh: Instant,
  yielded_to_catalog: bool,
}

impl PendingBodySchedule {
  fn new(pending: bool, now: Instant) -> Self {
    Self {
      pending,
      next_refresh: now,
      yielded_to_catalog: false,
    }
  }

  fn is_due(&self, now: Instant) -> bool {
    self.pending && now >= self.next_refresh
  }

  fn require_initial_catalog(&mut self) {
    self.yielded_to_catalog = false;
  }

  fn should_run_before_catalog(&mut self, now: Instant, headers_due: bool) -> bool {
    if !self.is_due(now) {
      return false;
    }
    if headers_due && !self.yielded_to_catalog {
      self.yielded_to_catalog = true;
      return false;
    }
    true
  }

  fn finish_body_refresh(&mut self, now: Instant, advanced: bool) {
    self.next_refresh = if advanced {
      now
    } else {
      now + INDEX_PENDING_BODY_REFRESH_INTERVAL
    };
    self.yielded_to_catalog = false;
  }

  fn update_pending(&mut self, pending: bool, new_work: bool, now: Instant) {
    if pending && (!self.pending || new_work) {
      self.next_refresh = now;
    }
    if !pending {
      self.yielded_to_catalog = false;
    }
    self.pending = pending;
  }

  fn delay(&self, now: Instant) -> Option<Duration> {
    self.pending.then(|| self.next_refresh.saturating_duration_since(now))
  }
}

fn retry_at_ms_after(delay: Duration) -> Option<i64> {
  SystemTime::now()
    .checked_add(delay)?
    .duration_since(UNIX_EPOCH)
    .ok()?
    .as_millis()
    .try_into()
    .ok()
}

/// A complete catalog must retry promptly when a provider could not be read
/// or its source tree changed during enumeration. The bounded scheduler retry
/// keeps a transient failure from leaving the notification center stale for a
/// full recovery interval without turning a persistent failure into a scan
/// loop.
fn full_catalog_needs_prompt_retry(refresh: &IndexRefresh) -> bool {
  refresh.retry_catalog_soon || refresh.has_catalog_errors
}

fn provider_catalog_needs_prompt_retry(refresh: &IndexRefresh) -> bool {
  refresh.retry_catalog_soon || refresh.catalog_attempt_has_errors
}

fn index_wake_from_watch_request(request: WatchRequest) -> SessionIndexWake {
  match request {
    WatchRequest::FullCatalog => SessionIndexWake::FullCatalog,
    WatchRequest::ChangedFiles(paths) => {
      let mut by_provider = BTreeMap::<_, BTreeSet<_>>::new();
      for (provider, path) in paths {
        by_provider.entry(provider).or_default().insert(path);
      }
      SessionIndexWake::ChangedFiles(by_provider)
    }
  }
}

/// A Notify backend error invalidates any individual-file request that happens
/// to arrive in the same scheduler wait. The full catalog is the only path
/// that can prove no source update was lost before the watcher is retired.
fn watcher_wake_after_backend_failure(request: WatchRequest, backend_failed: bool) -> SessionIndexWake {
  if backend_failed {
    SessionIndexWake::FullCatalog
  } else {
    index_wake_from_watch_request(request)
  }
}

/// Coalesce all scheduler requests observed before the next worker pass. A
/// topology-changing request always wins over individual file updates, since
/// a complete catalog is the only path allowed to move or tombstone sources.
fn merge_session_index_wake(current: &mut Option<SessionIndexWake>, incoming: SessionIndexWake) {
  match (current.as_mut(), incoming) {
    (Some(SessionIndexWake::FullCatalog), _) => {}
    (_, SessionIndexWake::FullCatalog) => *current = Some(SessionIndexWake::FullCatalog),
    (Some(SessionIndexWake::ChangedFiles(existing)), SessionIndexWake::ChangedFiles(next)) => {
      for (provider, paths) in next {
        existing.entry(provider).or_default().extend(paths);
      }
    }
    (None, wake) => *current = Some(wake),
    (Some(SessionIndexWake::ProviderCatalog(existing)), SessionIndexWake::ProviderCatalog(next)) => {
      existing.extend(next)
    }
    (Some(SessionIndexWake::ProviderCatalog(existing)), SessionIndexWake::ChangedFiles(next)) => {
      existing.extend(next.into_keys())
    }
    (Some(SessionIndexWake::ChangedFiles(existing)), SessionIndexWake::ProviderCatalog(mut next)) => {
      next.extend(existing.keys().copied());
      *current = Some(SessionIndexWake::ProviderCatalog(next));
    }
  }
}

fn drain_session_index_wakes(
  receiver: &mut tokio::sync::mpsc::UnboundedReceiver<SessionIndexWake>,
  current: &mut Option<SessionIndexWake>,
) {
  while let Ok(next) = receiver.try_recv() {
    merge_session_index_wake(current, next);
  }
}

/// One pass selected by the scheduler. Provider-local discovery preserves the
/// pre-watcher update cadence for SQLite and compressed-log providers without
/// making an active Codex/Pi append pay for a whole inventory scan.
enum SessionIndexWork {
  FullCatalog,
  ProviderCatalog(Vec<ViewerProvider>),
  ChangedFiles(BTreeMap<ViewerProvider, BTreeSet<PathBuf>>),
}

fn session_index_work_from_wake(wake: SessionIndexWake) -> SessionIndexWork {
  match wake {
    SessionIndexWake::FullCatalog => SessionIndexWork::FullCatalog,
    SessionIndexWake::ProviderCatalog(providers) => SessionIndexWork::ProviderCatalog(providers.into_iter().collect()),
    SessionIndexWake::ChangedFiles(paths) => SessionIndexWork::ChangedFiles(paths),
  }
}

fn providers_without_native_watch(watcher: &Option<SessionFileWatcher>) -> Vec<ViewerProvider> {
  let covered = watcher
    .as_ref()
    .map(SessionFileWatcher::covered_providers)
    .unwrap_or_default();
  ViewerProvider::ALL
    .into_iter()
    .filter(|provider| !covered.contains(provider))
    .collect()
}

fn index_wake_from_relay(
  hint: Result<(ViewerProvider, PathBuf), broadcast::error::RecvError>,
) -> Option<SessionIndexWake> {
  match hint {
    Ok((provider, path)) if matches!(provider, ViewerProvider::Codex | ViewerProvider::Pi) => Some(
      SessionIndexWake::ChangedFiles(BTreeMap::from([(provider, BTreeSet::from([path]))])),
    ),
    Ok((provider, _)) => Some(SessionIndexWake::ProviderCatalog(BTreeSet::from([provider]))),
    // Relay is advisory. Its historical replay can overflow this receiver;
    // watchers and periodic recovery retain correctness without an expensive
    // global rescan for records the indexer may already contain.
    Err(broadcast::error::RecvError::Lagged(_)) => None,
    Err(broadcast::error::RecvError::Closed) => None,
  }
}

/// Keep the debounce window across worker turns. In particular a ready
/// detail queue must not flush a live stream once per publication. The
/// scheduler can cancel `ready` safely because each receive is recorded
/// before the next await.
struct RelayIndexWakes {
  receiver: broadcast::Receiver<(ViewerProvider, PathBuf)>,
  pending: Option<SessionIndexWake>,
  deadline: tokio::time::Instant,
  max_deadline: tokio::time::Instant,
}

impl RelayIndexWakes {
  fn new(receiver: broadcast::Receiver<(ViewerProvider, PathBuf)>) -> Self {
    let now = tokio::time::Instant::now();
    Self {
      receiver,
      pending: None,
      deadline: now,
      max_deadline: now,
    }
  }

  fn discard(&mut self) {
    self.pending = None;
    self.receiver = self.receiver.resubscribe();
  }

  async fn ready(&mut self) {
    loop {
      let hint = if self.pending.is_none() {
        self.receiver.recv().await
      } else if tokio::time::Instant::now() >= self.deadline {
        return;
      } else {
        tokio::select! {
          biased;
          _ = tokio::time::sleep_until(self.deadline) => return,
          hint = self.receiver.recv() => hint,
        }
      };
      if matches!(hint, Err(broadcast::error::RecvError::Closed)) {
        if self.pending.is_some() {
          return;
        }
        return std::future::pending().await;
      }
      if let Some(wake) = index_wake_from_relay(hint) {
        let now = tokio::time::Instant::now();
        if self.pending.is_none() {
          self.max_deadline = now + RELAY_INDEX_MAX_BATCH_AGE;
        }
        self.deadline = (now + RELAY_INDEX_QUIET_PERIOD).min(self.max_deadline);
        merge_session_index_wake(&mut self.pending, wake);
      }
    }
  }

  fn flush_into(&mut self, current: &mut Option<SessionIndexWake>) {
    if let Some(wake) = self.pending.take() {
      merge_session_index_wake(current, wake);
    }
    // Only drain the batch already queued. New arrivals belong to the
    // next bounded wait even if a provider streams continuously.
    for _ in 0..self.receiver.len() {
      let hint = match self.receiver.try_recv() {
        Ok(hint) => hint,
        Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
        Err(_) => break,
      };
      if let Some(wake) = index_wake_from_relay(Ok(hint)) {
        merge_session_index_wake(current, wake);
      }
    }
  }
}

async fn next_index_wake(
  receiver: &mut tokio::sync::mpsc::UnboundedReceiver<SessionIndexWake>,
  watcher: &mut Option<SessionFileWatcher>,
  relay: &mut RelayIndexWakes,
) -> SessionIndexWake {
  let mut current = tokio::select! {
    biased;
    Some(wake) = next_header_wake(receiver, watcher) => Some(wake),
    _ = relay.ready() => None,
  };
  drain_session_index_wakes(receiver, &mut current);
  relay.flush_into(&mut current);
  current.expect("a ready watcher, scheduler or Relay batch always carries a wake")
}

async fn wait_for_session_index_work(
  receiver: &mut tokio::sync::mpsc::UnboundedReceiver<SessionIndexWake>,
  watcher: &mut Option<SessionFileWatcher>,
  relay: &mut RelayIndexWakes,
  delay: Duration,
) -> Option<SessionIndexWake> {
  // Poll inputs even with a permanently ready backlog. Zero never creates
  // a timer or cuts short the Relay quiet period.
  tokio::select! {
    biased;
    wake = next_index_wake(receiver, watcher, relay) => Some(wake),
    _ = async { if !delay.is_zero() { tokio::time::sleep(delay).await } } => {
      let mut pending = None;
      if !delay.is_zero() {
        relay.flush_into(&mut pending);
      }
      pending
    }
  }
}

async fn next_header_wake(
  receiver: &mut tokio::sync::mpsc::UnboundedReceiver<SessionIndexWake>,
  watcher: &mut Option<SessionFileWatcher>,
) -> Option<SessionIndexWake> {
  let Some(file_watcher) = watcher.as_mut() else {
    return receiver.recv().await;
  };
  tokio::select! {
    request = receiver.recv() => request,
    request = file_watcher.next_request() => Some(index_wake_from_watcher(request, watcher)),
  }
}

fn index_wake_from_watcher(
  request: Option<WatchRequest>,
  watcher: &mut Option<SessionFileWatcher>,
) -> SessionIndexWake {
  match request {
    Some(request) => {
      let backend_failed = watcher.as_mut().is_some_and(SessionFileWatcher::take_backend_failure);
      if backend_failed {
        // A single complete catalog reconciles anything lost with the failed
        // backend, then the scheduler downgrades to its bounded provider-local
        // cadence. Keeping an erroring watcher alive would turn every repeat
        // error into another immediate all-provider scan.
        *watcher = None;
      }
      // The callback that won the select can be an ordinary file write while
      // a backend error is already queued behind it. Do not let that race
      // retire the watcher without the promised recovery catalog.
      watcher_wake_after_backend_failure(request, backend_failed)
    }
    None => {
      // A closed watcher callback channel cannot be trusted for subsequent
      // file updates. Disable it and use one complete catalog to reconcile
      // anything it may have missed; the slow recovery cadence remains safe.
      *watcher = None;
      SessionIndexWake::FullCatalog
    }
  }
}

#[cfg(test)]
fn session_index_path_for_home(home: &std::path::Path) -> PathBuf {
  tokn_session_storage::SessionPaths::from_home(home).index_path()
}

pub fn session_index_path() -> Result<PathBuf, String> {
  Ok(tokn_session_storage::SessionPaths::discover()?.index_path())
}

#[cfg(test)]
mod tests {
  use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
  };

  use super::{
    INDEX_PENDING_BODY_REFRESH_INTERVAL, IndexRefresh, PendingBodySchedule, SessionIndexWake,
    full_catalog_needs_prompt_retry, index_wake_from_relay, index_wake_from_watch_request, merge_session_index_wake,
    session_index_path_for_home, wait_for_session_index_work, watcher_wake_after_backend_failure,
  };
  use crate::{model::ViewerProvider, watcher::WatchRequest};

  #[test]
  fn scoped_local_streams_share_payloads_and_reject_other_interests() {
    let event = super::ViewerEvent::new(
      "session-updated",
      serde_json::json!({
        "subscription_id":"screen:timeline","items":[{"text":"x".repeat(100_000)}]
      }),
    );
    let own = event.clone().for_local_subscriptions(Some("screen")).next().unwrap();
    assert!(std::sync::Arc::ptr_eq(&event.payload, &own.payload));
    for foreign in ["other", "scree", "screen2"] {
      assert!(event.clone().for_local_subscriptions(Some(foreign)).next().is_none());
    }

    for name in [
      "session-updated",
      "session-list-updated",
      "background-session-updated",
      "session-subscription-invalidated",
    ] {
      for payload in [
        serde_json::json!({}),
        serde_json::json!({"subscription_id":"screen"}),
        serde_json::json!({"subscription_id":42}),
      ] {
        let event = super::ViewerEvent::new(name, payload);
        assert!(event.for_local_subscriptions(Some("screen")).next().is_none());
      }
    }
    let reset = super::ViewerEvent::new("relay-changed", serde_json::json!({"session_key":null,"reset":true}));
    assert!(reset.for_local_subscriptions(Some("screen")).next().is_some());
  }

  #[test]
  fn managed_and_interaction_events_stay_on_the_native_stream() {
    for name in ["managed-session-changed", "session-interactions-changed"] {
      let event = super::ViewerEvent::new(name, serde_json::json!({"session_key":"private"}));
      assert!(event.clone().for_subscriptions(|_| true).next().is_none());
      assert_eq!(
        event.for_local_viewer().next().unwrap().payload["session_key"],
        "private"
      );
    }
  }

  #[test]
  fn app_tool_roster_hints_only_expose_an_opaque_key_or_reset_to_local_clients() {
    for (key, payload) in [
      (
        Some("opaque".to_owned()),
        serde_json::json!({ "session_key": "opaque" }),
      ),
      (None, serde_json::json!({ "session_key": null })),
    ] {
      let hint = super::ViewerEvent::app_tool_calls_changed(key);
      assert!(hint.clone().for_subscriptions(|_| true).next().is_none());
      let local = hint.for_local_viewer().next().unwrap();
      assert_eq!(
        serde_json::to_value(local).unwrap(),
        serde_json::json!({ "event": "session-app-tool-calls-changed", "payload": payload })
      );
    }
  }

  #[test]
  fn local_list_delivery_is_independent_of_subscription_id_spelling() {
    let update = crate::session_list::SessionListUpdate {
      subscription_id: String::new(),
      base_cursor: Some("before".into()),
      synced_through: "after".into(),
      sessions: Vec::new(),
      removed_keys: vec!["deleted".into()],
      next_cursor: None,
      pending_providers: Vec::new(),
      source_errors: Vec::new(),
    };
    let id = "viewer:sidebar";
    let local = super::ViewerEvent::session_list_batch(vec![id.into()], &update, true).unwrap();
    let http = super::ViewerEvent::session_list_batch(vec![id.into()], &update, false).unwrap();
    assert!(
      local
        .clone()
        .for_subscriptions(|candidate| candidate == id)
        .next()
        .is_none()
    );
    assert!(http.for_local_viewer().next().is_none());
    let mut delivered = local.for_local_viewer();
    let event = delivered.next().unwrap();
    assert_eq!(event.payload["subscription_id"], id);
    assert_eq!(event.payload["removed_keys"][0], "deleted");
    assert!(delivered.next().is_none());
  }

  #[tokio::test]
  async fn sidebar_metadata_refresh_does_not_reconcile_all_compact_interests() {
    let directory = tempfile::tempdir().unwrap();
    let service = crate::ViewerService::native(directory.path().join("index.sqlite")).unwrap();
    service
      .subscribe_background(crate::background::BackgroundUpdatesRequest {
        subscription_id: "all".into(),
        scope: crate::background::BackgroundScope::All,
        level: crate::background::BackgroundUpdateLevel::Messages,
        session_keys: Vec::new(),
        unsubscribe: false,
      })
      .unwrap();
    service.seed_background_notification(&serde_json::json!({
      "session_key":"remembered", "message_revision":"source:1", "latest_assistant_message":null,
      "is_running":false,
    }));
    let before = service.background_work_stats();
    let (events, mut receiver) = tokio::sync::broadcast::channel(8);

    super::publish_index_refresh(
      &service,
      &events,
      IndexRefresh {
        changed: true,
        catalog_refresh_required: true,
        ..Default::default()
      },
    )
    .await;

    assert_eq!(service.background_work_stats(), before);
    let event = receiver.try_recv().unwrap();
    assert_eq!(event.event, "session-index-changed");
    assert_eq!(event.payload["catalog_refresh_required"], true);
    assert!(event.payload.get("background_reconciliation_required").is_none());
    assert!(receiver.try_recv().is_err());
  }

  #[tokio::test(start_paused = true)]
  async fn short_live_checks_publish_the_final_state_without_flashing_the_queue() {
    let mut state = super::SessionIndexProgress::initial(8);
    state.catalog.pending_providers.clear();
    let (sender, receiver) = tokio::sync::watch::channel(state.clone());
    let (events, mut updates) = tokio::sync::broadcast::channel(8);
    let task = tokio::spawn(super::forward_index_progress(receiver, events));
    assert_eq!(updates.recv().await.unwrap().payload["activity"], "idle");
    state.activity = super::IndexActivity::Catalog;
    state.is_refreshing = true;
    sender.send_replace(state.clone());
    tokio::task::yield_now().await;
    state.activity = super::IndexActivity::Body;
    state.body.pending_jobs = 1;
    sender.send_replace(state.clone());
    tokio::task::yield_now().await;
    assert!(updates.try_recv().is_err());
    state.activity = super::IndexActivity::Idle;
    state.is_refreshing = false;
    state.body.pending_jobs = 0;
    state.revision = "3".into();
    sender.send_replace(state);
    let finished = updates.recv().await.unwrap();
    assert_eq!(finished.payload["revision"], "3");
    assert_eq!(finished.payload["activity"], "idle");
    assert!(updates.try_recv().is_err());
    drop(sender);
    task.await.unwrap();
  }

  #[test]
  fn ready_bodies_drain_without_a_timer_and_take_turns_with_live_changes() {
    let started = Instant::now();
    let mut schedule = PendingBodySchedule::new(false, started);
    schedule.update_pending(true, true, started);
    for _ in 0..100 {
      assert_eq!(schedule.delay(started), Some(Duration::ZERO));
      assert!(schedule.should_run_before_catalog(started, false));
      schedule.finish_body_refresh(started, true);
      assert!(!schedule.should_run_before_catalog(started, true));
      schedule.update_pending(true, true, started);
      assert!(schedule.should_run_before_catalog(started, true));
      schedule.finish_body_refresh(started, true);
    }
  }

  #[test]
  fn initial_catalog_precedes_bodies_but_repeated_full_catalogs_must_yield() {
    let started = Instant::now();
    let mut schedule = PendingBodySchedule::new(true, started);
    assert!(!schedule.should_run_before_catalog(started, true));

    // Even a long initial scan leaves the already queued body pass due.
    let catalog_finished = started + Duration::from_secs(20);
    schedule.update_pending(true, true, catalog_finished);
    assert!(schedule.should_run_before_catalog(catalog_finished, true));

    schedule.finish_body_refresh(catalog_finished, true);
    assert!(!schedule.should_run_before_catalog(catalog_finished, true));
    assert!(schedule.should_run_before_catalog(catalog_finished, true));

    // Taking over the index lease always reconciles the catalog first,
    // including after this runtime previously yielded a recovery slot.
    schedule.require_initial_catalog();
    assert!(!schedule.should_run_before_catalog(catalog_finished, true));
  }

  #[test]
  fn failed_body_attempts_keep_their_cooldown_during_catalog_retries() {
    let started = Instant::now();
    let mut schedule = PendingBodySchedule::new(true, started);
    assert!(schedule.should_run_before_catalog(started, false));
    schedule.finish_body_refresh(started, false);

    for seconds in 1..5 {
      let now = started + Duration::from_secs(seconds);
      schedule.update_pending(true, false, now);
      assert!(!schedule.should_run_before_catalog(now, true));
      assert_eq!(schedule.delay(now), Some(Duration::from_secs(5 - seconds)));
    }
    let due = started + INDEX_PENDING_BODY_REFRESH_INTERVAL;
    assert!(schedule.is_due(due));
  }

  #[test]
  fn newly_discovered_work_wakes_a_quiet_queue_immediately() {
    let started = Instant::now();
    let mut schedule = PendingBodySchedule::new(true, started);
    schedule.finish_body_refresh(started, false);
    let discovered = started + Duration::from_millis(10);
    assert!(!schedule.is_due(discovered));
    schedule.update_pending(true, true, discovered);
    assert_eq!(schedule.delay(discovered), Some(Duration::ZERO));
    schedule.update_pending(false, false, discovered);
    assert_eq!(schedule.delay(discovered), None);
  }

  #[tokio::test]
  async fn session_updates_do_not_repeat_status_but_errors_and_recovery_do() {
    let (events, mut receiver) = tokio::sync::broadcast::channel(128);
    let manager = crate::relay::ViewerRelay::new();
    let mut previous = None;
    let mut status = manager.status();
    for _ in 0..100 {
      super::emit(
        &events,
        "relay-changed",
        crate::relay::RelayChange {
          session_key: Some("active".into()),
          reset: false,
        },
      )
      .unwrap();
      super::emit_changed_relay_status(&events, &mut previous, status.clone());
    }
    status.error = Some("source unavailable".into());
    super::emit_changed_relay_status(&events, &mut previous, status.clone());
    status.error = None;
    super::emit_changed_relay_status(&events, &mut previous, status);
    let mut changes = 0;
    let mut statuses = Vec::new();
    while let Ok(event) = receiver.try_recv() {
      match event.event.as_str() {
        "relay-changed" => changes += 1,
        "relay-status" => statuses.push(std::sync::Arc::unwrap_or_clone(event.payload)),
        _ => panic!("unexpected event"),
      }
    }
    assert_eq!(changes, 100);
    assert_eq!(statuses.len(), 3);
    assert_eq!(statuses[1]["error"], "source unavailable");
    assert!(statuses[2]["error"].is_null());
  }

  #[test]
  fn lagged_relay_hints_do_not_force_a_global_catalog() {
    assert!(index_wake_from_relay(Err(tokio::sync::broadcast::error::RecvError::Lagged(500))).is_none());
  }

  #[tokio::test(start_paused = true)]
  async fn busy_worker_polls_live_and_manual_wakes_without_advancing_time() {
    let (retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel();
    let (relay_tx, relay_rx) = tokio::sync::broadcast::channel(8);
    let mut relay_rx = super::RelayIndexWakes::new(relay_rx);
    let start = tokio::time::Instant::now();
    assert_eq!(
      wait_for_session_index_work(&mut retry_rx, &mut None, &mut relay_rx, Duration::ZERO).await,
      None
    );
    let file = PathBuf::from("live.jsonl");
    for _ in 0..12 {
      relay_tx.send((ViewerProvider::Codex, file.clone())).unwrap();
      assert_eq!(
        wait_for_session_index_work(&mut retry_rx, &mut None, &mut relay_rx, Duration::ZERO).await,
        None
      );
    }
    assert_eq!(tokio::time::Instant::now(), start);
    tokio::time::advance(super::RELAY_INDEX_QUIET_PERIOD).await;
    assert_eq!(
      wait_for_session_index_work(&mut retry_rx, &mut None, &mut relay_rx, Duration::ZERO).await,
      Some(SessionIndexWake::ChangedFiles(BTreeMap::from([(
        ViewerProvider::Codex,
        BTreeSet::from([file])
      )])))
    );
    retry_tx.send(SessionIndexWake::FullCatalog).unwrap();
    assert_eq!(
      wait_for_session_index_work(&mut retry_rx, &mut None, &mut relay_rx, Duration::ZERO).await,
      Some(SessionIndexWake::FullCatalog)
    );
    assert_eq!(start.elapsed(), super::RELAY_INDEX_QUIET_PERIOD);
  }

  #[tokio::test(start_paused = true)]
  async fn relay_event_burst_produces_one_deduplicated_index_pass() {
    let (_retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel();
    let (relay_tx, relay_rx) = tokio::sync::broadcast::channel(256);
    let mut relay_rx = super::RelayIndexWakes::new(relay_rx);
    let paths = [
      PathBuf::from("/sessions/first.jsonl"),
      PathBuf::from("/sessions/second.jsonl"),
    ];
    let expected = BTreeSet::from(paths.clone());
    let producer = tokio::spawn(async move {
      for i in 0..40 {
        relay_tx.send((ViewerProvider::Codex, paths[i % 2].clone())).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
      relay_tx
    });
    let started = tokio::time::Instant::now();
    let mut watcher = None;
    let wake = wait_for_session_index_work(&mut retry_rx, &mut watcher, &mut relay_rx, Duration::from_secs(5)).await;
    let _relay_tx = producer.await.unwrap();
    assert_eq!(
      wake,
      Some(SessionIndexWake::ChangedFiles(BTreeMap::from([(
        ViewerProvider::Codex,
        expected
      )])))
    );
    assert_eq!(started.elapsed(), Duration::from_millis(395));
    assert!(
      wait_for_session_index_work(&mut retry_rx, &mut watcher, &mut relay_rx, Duration::from_millis(50))
        .await
        .is_none()
    );
  }

  #[tokio::test(start_paused = true)]
  async fn continuous_relay_hints_yield_at_the_maximum_batch_age() {
    let (_retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel();
    let (relay_tx, relay_rx) = tokio::sync::broadcast::channel(256);
    let mut relay_rx = super::RelayIndexWakes::new(relay_rx);
    let producer = tokio::spawn(async move {
      loop {
        relay_tx
          .send((ViewerProvider::Codex, PathBuf::from("/sessions/active.jsonl")))
          .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
      }
    });
    let started = tokio::time::Instant::now();
    let wake = wait_for_session_index_work(&mut retry_rx, &mut None, &mut relay_rx, Duration::from_secs(5)).await;
    producer.abort();
    assert!(matches!(wake, Some(SessionIndexWake::ChangedFiles(_))));
    assert_eq!(started.elapsed(), Duration::from_secs(1));
  }

  #[tokio::test(start_paused = true)]
  async fn relay_batch_does_not_postpone_a_scheduled_deadline() {
    let (_retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel();
    let (relay_tx, relay_rx) = tokio::sync::broadcast::channel(256);
    let mut relay_rx = super::RelayIndexWakes::new(relay_rx);
    relay_tx
      .send((ViewerProvider::Codex, PathBuf::from("/sessions/active.jsonl")))
      .unwrap();
    let started = tokio::time::Instant::now();
    let wake = wait_for_session_index_work(&mut retry_rx, &mut None, &mut relay_rx, Duration::from_millis(30)).await;
    assert!(matches!(wake, Some(SessionIndexWake::ChangedFiles(_))));
    assert_eq!(started.elapsed(), Duration::from_millis(30));
  }

  #[tokio::test(start_paused = true)]
  async fn explicit_recovery_interrupts_and_subsumes_a_relay_batch() {
    let (retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel();
    let (relay_tx, relay_rx) = tokio::sync::broadcast::channel(256);
    let mut relay_rx = super::RelayIndexWakes::new(relay_rx);
    relay_tx
      .send((ViewerProvider::Codex, PathBuf::from("/sessions/active.jsonl")))
      .unwrap();
    tokio::spawn(async move {
      tokio::time::sleep(Duration::from_millis(20)).await;
      retry_tx.send(SessionIndexWake::FullCatalog).unwrap();
    });
    let started = tokio::time::Instant::now();
    assert_eq!(
      wait_for_session_index_work(&mut retry_rx, &mut None, &mut relay_rx, Duration::from_secs(5)).await,
      Some(SessionIndexWake::FullCatalog)
    );
    assert_eq!(started.elapsed(), Duration::from_millis(20));
  }

  #[test]
  fn session_index_uses_the_shared_tokn_sessions_directory() {
    assert_eq!(
      session_index_path_for_home(Path::new("/example/home")),
      Path::new("/example/home/.tokn/sessions/index.sqlite"),
    );
  }

  #[test]
  fn scheduler_keeps_catalog_failures_in_a_waiting_state() {
    assert!(
      IndexRefresh {
        has_catalog_errors: true,
        ..Default::default()
      }
      .needs_retry()
    );
    assert!(!IndexRefresh::default().needs_retry());
    assert!(
      !IndexRefresh {
        has_pending_body_jobs: true,
        ..Default::default()
      }
      .needs_retry()
    );
  }

  #[test]
  fn scheduler_retries_catalog_errors_promptly_before_falling_back_to_recovery() {
    assert!(full_catalog_needs_prompt_retry(&IndexRefresh {
      has_catalog_errors: true,
      ..Default::default()
    }));
    assert!(full_catalog_needs_prompt_retry(&IndexRefresh {
      retry_catalog_soon: true,
      ..Default::default()
    }));
    assert!(!full_catalog_needs_prompt_retry(&IndexRefresh::default()));
  }

  #[test]
  fn scheduler_keeps_a_changed_file_retry_visible() {
    assert!(
      IndexRefresh {
        retry_changed_file_paths: BTreeMap::from([(
          ViewerProvider::Codex,
          BTreeSet::from([PathBuf::from("/sessions/codex/active.jsonl")]),
        )]),
        ..Default::default()
      }
      .needs_retry()
    );
  }

  #[test]
  fn watcher_wakes_deduplicate_files_and_a_full_catalog_wins() {
    let codex_path = PathBuf::from("/sessions/codex/active.jsonl");
    let pi_path = PathBuf::from("/sessions/pi/active.jsonl");
    let mut wake = Some(index_wake_from_watch_request(WatchRequest::ChangedFiles(vec![
      (ViewerProvider::Codex, codex_path.clone()),
      (ViewerProvider::Codex, codex_path.clone()),
    ])));
    merge_session_index_wake(
      &mut wake,
      index_wake_from_watch_request(WatchRequest::ChangedFiles(vec![(ViewerProvider::Pi, pi_path.clone())])),
    );
    assert_eq!(
      wake,
      Some(SessionIndexWake::ChangedFiles(BTreeMap::from([
        (ViewerProvider::Codex, BTreeSet::from([codex_path])),
        (ViewerProvider::Pi, BTreeSet::from([pi_path])),
      ])))
    );

    merge_session_index_wake(&mut wake, SessionIndexWake::FullCatalog);
    merge_session_index_wake(
      &mut wake,
      SessionIndexWake::ChangedFiles(BTreeMap::from([(
        ViewerProvider::Codex,
        BTreeSet::from([PathBuf::from("/sessions/codex/later.jsonl")]),
      )])),
    );
    assert_eq!(wake, Some(SessionIndexWake::FullCatalog));
  }

  #[test]
  fn scheduler_upgrades_a_file_wake_when_the_watcher_backend_failed() {
    let request = WatchRequest::ChangedFiles(vec![(
      ViewerProvider::Codex,
      PathBuf::from("/sessions/codex/active.jsonl"),
    )]);

    assert_eq!(
      watcher_wake_after_backend_failure(request, true),
      SessionIndexWake::FullCatalog,
    );
  }
}
