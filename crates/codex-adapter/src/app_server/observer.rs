//! A read-only connection to an already running Codex CLI daemon. It has no
//! InteractionAdapter, control binding, callback broker or process handle.
//! Global thread notifications are hints: only the loaded roster plus a
//! matching metadata read can identify an observable local thread.
use super::*;
use futures_util::{StreamExt, stream};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use tokio::{sync::watch, time::Instant};

#[cfg(test)]
mod tests;

const RECONCILE: Duration = Duration::from_secs(15);
const ACTIVE_CHECK: Duration = Duration::from_secs(1);
const COALESCE: Duration = Duration::from_millis(75);
const TIMEOUT: Duration = Duration::from_secs(5);
const SOCKET: &str = "app-server-control/app-server-control.sock";

/// Identity of the CLI's well-known local socket. Replacement or removal
/// invalidates an observer even when its old connection is still alive.
#[derive(PartialEq, Eq)]
pub struct CliHistorySocket {
  home: PathBuf,
  device: u64,
  inode: u64,
  uid: u32,
}

impl CliHistorySocket {
  pub fn discover(home: &Path) -> Option<Self> {
    if !home.is_absolute() {
      return None;
    }
    // Codex may link this path to a per-user socket under /tmp to stay
    // within Unix socket path limits. Pin the destination's identity.
    let meta = home.join(SOCKET).metadata().ok()?;
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    (meta.file_type().is_socket() && meta.uid() == uid).then(|| Self {
      home: home.to_owned(),
      device: meta.dev(),
      inode: meta.ino(),
      uid,
    })
  }

  pub fn home(&self) -> &Path {
    &self.home
  }
}

/// Display only. The host must match this identity to its local catalog.
#[derive(Clone)]
pub struct ObservedThread {
  pub id: String,
  pub path: PathBuf,
  pub history: ThreadHistory,
}

struct Resident {
  thread: ObservedThread,
  context: Arc<wire::ThreadHistoryContext>,
  revision: watch::Sender<u64>,
  active: bool,
  head: Option<wire::ThreadRevisionPage>,
}

impl Resident {
  fn polling(&self) -> bool {
    // The idle notification can precede the final page commit.
    self.active
      || self
        .head
        .as_ref()
        .and_then(|page| page.data.first())
        .is_some_and(|turn| turn.status == "inProgress")
  }
}

struct Notice {
  id: String,
  retire: bool,
}

impl Notice {
  fn parse(method: &str, params: &Value) -> Option<Self> {
    let id = match method {
      "thread/started" => params["thread"]["id"].as_str()?,
      "thread/status/changed"
      | "thread/readState/changed"
      | "thread/closed"
      | "thread/deleted"
      | "thread/archived"
      | "thread/reverted"
      | "turn/started"
      | "turn/completed"
      | "item/completed" => params["threadId"].as_str()?,
      _ => return None,
    };
    roster::native_thread_id(id).then(|| Self {
      id: id.to_owned(),
      retire: matches!(method, "thread/closed" | "thread/deleted" | "thread/archived"),
    })
  }
}

fn unavailable() -> InteractionError {
  InteractionError::unavailable("Codex CLI daemon history is unavailable")
}

/// The observer owns the sole senders for its per-thread revision channels.
/// Dropping it retires all cursors, including in-flight reads.
pub struct CliHistoryObserver {
  transport: Arc<Transport>,
  notices: mpsc::Receiver<Notice>,
  sessions: PathBuf,
  residents: BTreeMap<String, Resident>,
  reconcile: Instant,
  probe: Instant,
}

impl CliHistoryObserver {
  /// Never execute a launcher, create a socket, or connect to a profile URL.
  pub async fn connect(socket: &CliHistorySocket) -> Result<Self, InteractionError> {
    let home = socket.home();
    let path = home.join(SOCKET).canonicalize().map_err(|_| unavailable())?;
    let (transport, mut incoming) = Transport::unix_socket(&path, TIMEOUT, Some(socket.uid)).await?;
    let (sender, notices) = mpsc::channel(256);
    transport.track(tokio::spawn(async move {
      while let Some(message) = incoming.recv().await {
        match message {
          Incoming::Response { result, reply, .. } => {
            let _ = reply.send(result);
          }
          Incoming::Notification { method, params, .. } => {
            if let Some(notice) = Notice::parse(&method, &params)
              && sender.try_send(notice).is_err()
            {
              // Never silently drop retirement of a previous activation.
              break;
            }
          }
          Incoming::Native(_) => {}
          // This connection cannot answer or resolve a writer's requests.
          Incoming::Request { .. } | Incoming::Disconnected { .. } => break,
        }
      }
    }));
    let info = transport
      .rpc_private(
        "initialize",
        json!({
          "clientInfo":{"name":"tokn_session_observer","version":env!("CARGO_PKG_VERSION")},
          "capabilities":{"experimentalApi":true}
        }),
      )
      .await?;
    let info = serde_json::from_value::<wire::InitializeResponse>(info).map_err(|_| unavailable())?;
    if info.codex_home.as_deref().map(Path::new) != Some(home)
      || CliHistorySocket::discover(home).as_ref() != Some(socket)
    {
      return Err(unavailable());
    }
    transport.notify("initialized", json!({})).await?;
    Ok(Self {
      transport,
      notices,
      sessions: home.join("sessions"),
      residents: BTreeMap::new(),
      reconcile: Instant::now(),
      probe: Instant::now(),
    })
  }

  /// Return the new roster on discovery, retirement or periodic repair.
  /// Existing readers receive changes directly via their own revision watch.
  pub async fn next(&mut self, is_bound: impl Fn(&str) -> bool) -> Result<Vec<ObservedThread>, InteractionError> {
    loop {
      let mut dirty = BTreeSet::new();
      let mut retired = false;
      tokio::select! {
        notice = self.notices.recv() => {
          let first = notice.ok_or_else(unavailable)?;
          tokio::time::sleep(COALESCE).await;
          let mut notice = Some(first);
          while let Some(event) = notice {
            if event.retire {
              retired |= self.residents.remove(&event.id).is_some();
              dirty.remove(&event.id);
            } else {
              dirty.insert(event.id);
            }
            notice = self.notices.try_recv().ok();
          }
        }
        _ = tokio::time::sleep_until(self.reconcile) => {}
        _ = tokio::time::sleep_until(self.probe), if self.residents.values().any(Resident::polling) => {}
      }
      if self.transport.is_closed() || self.notices.is_closed() {
        return Err(unavailable());
      }
      let publish = tokio::time::timeout(roster::METADATA_QUERY_TIMEOUT, self.update(dirty, &is_bound))
        .await
        .map_err(|_| unavailable())??;
      if publish || retired {
        return Ok(self.residents.values().map(|r| r.thread.clone()).collect());
      }
    }
  }

  async fn update(
    &mut self,
    mut dirty: BTreeSet<String>,
    is_bound: &impl Fn(&str) -> bool,
  ) -> Result<bool, InteractionError> {
    let full = Instant::now() >= self.reconcile;
    let mut publish = full;
    if full || !dirty.is_empty() {
      publish |= self.refresh(full, &mut dirty).await?;
      if full {
        self.reconcile = Instant::now() + RECONCILE;
      }
    }
    // Codex sends lifecycle notifications to peers and item deltas to
    // joined clients. Poll just the opaque revision of the newest turn.
    let due = Instant::now() >= self.probe;
    let reads = self
      .residents
      .iter()
      .filter(|(id, r)| ((due && r.polling()) || dirty.contains(*id) || r.head.is_none()) && !is_bound(id))
      .map(|(id, _)| id.clone())
      .collect::<Vec<_>>();
    let transport = &self.transport;
    let mut pending = stream::iter(reads)
      .map(|id| async move {
        let result = head(transport, &id).await;
        (id, result)
      })
      .buffer_unordered(roster::READ_CONCURRENCY);
    while let Some((id, result)) = pending.next().await {
      let Some(page) = result else {
        self.residents.remove(&id);
        publish = true;
        continue;
      };
      let resident = self.residents.get_mut(&id).expect("single observer");
      if resident.head.as_ref() != Some(&page) {
        resident.head = Some(page);
        resident.revision.send_modify(|value| *value += 1);
      }
    }
    if due {
      self.probe = Instant::now() + ACTIVE_CHECK;
    }
    Ok(publish)
  }

  async fn refresh(&mut self, full: bool, dirty: &mut BTreeSet<String>) -> Result<bool, InteractionError> {
    let loaded = roster::loaded_thread_ids(&self.transport, MAX_SESSIONS).await?;
    let previous = self.residents.len();
    self.residents.retain(|id, _| loaded.contains(id));
    let mut changed = self.residents.len() != previous;
    let transport = &self.transport;
    let sessions = &self.sessions;
    let ids = loaded
      .into_iter()
      .filter(|id| full || dirty.contains(id))
      .collect::<Vec<_>>();
    let mut pending = stream::iter(ids)
      .map(|id| async move {
        let result = metadata(transport, sessions, &id).await;
        (id, result)
      })
      .buffer_unordered(roster::READ_CONCURRENCY);
    while let Some((id, result)) = pending.next().await {
      let Some((context, path, active)) = result else {
        changed |= self.residents.remove(&id).is_some();
        continue;
      };
      if let Some(existing) = self.residents.get_mut(&id)
        && existing.thread.path == path
        && existing.context.as_ref() == &context
      {
        if existing.active != active {
          changed = true;
          dirty.insert(id);
        }
        existing.active = active;
        continue;
      }
      // A peer can change models between turns. Retire the old reader
      // before publishing the new display context for the same thread ID.
      let replacing = self.residents.remove(&id).is_some();
      // Do not hydrate every dormant thread on startup. A live thread stays
      // readable after completion until Codex unloads it.
      if !replacing && !active && !dirty.contains(&id) {
        continue;
      }
      let (revision, changes) = watch::channel(0);
      let context = Arc::new(context);
      let history = ThreadHistory::observed(transport, context.clone(), changes);
      changed = true;
      self.residents.insert(
        id.clone(),
        Resident {
          thread: ObservedThread { id, path, history },
          context,
          revision,
          active,
          head: None,
        },
      );
    }
    Ok(changed)
  }
}

async fn metadata(
  transport: &Transport,
  sessions: &Path,
  id: &str,
) -> Option<(wire::ThreadHistoryContext, PathBuf, bool)> {
  let mut reply = transport
    .rpc_private("thread/read", json!({"threadId":id,"includeTurns":false}))
    .await
    .ok()?;
  let thread: wire::ObservedThreadMetadata = serde_json::from_value(reply.get_mut("thread")?.take()).ok()?;
  if thread.ephemeral || thread.context.id != id {
    return None;
  }
  let active = match thread.status {
    wire::ThreadRosterStatus::Idle => false,
    wire::ThreadRosterStatus::Active { .. } => true,
    _ => return None,
  };
  let path = thread.path?;
  if !path.is_absolute()
    || !path.starts_with(sessions)
    || path.extension()? != "jsonl"
    || path.components().any(|part| part == std::path::Component::ParentDir)
  {
    return None;
  }
  Some((thread.context, path, active))
}

async fn head(transport: &Transport, id: &str) -> Option<wire::ThreadRevisionPage> {
  let params = json!({"threadId":id,"limit":1,"sortDirection":"desc","itemsView":"notLoaded"});
  let reply = transport.rpc_private("thread/turns/list", params).await.ok()?;
  if reply.get("threadId").is_some_and(|thread| thread != id) {
    return None;
  }
  let page: wire::ThreadRevisionPage = serde_json::from_value(reply).ok()?;
  if page.data.len() > 1
    || page.data.iter().any(|turn| {
      !mapping::valid_id(&turn.id)
        || turn.thread_id.as_deref().is_some_and(|thread| thread != id)
        || turn.items_view != "notLoaded"
        || !page.items_revision.as_deref().is_some_and(mapping::valid_id)
    })
  {
    return None;
  }
  Some(page)
}
