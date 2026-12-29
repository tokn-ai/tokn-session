//! Bridge the embedded history reader to the exact Codex actor that owns
//! this indexed session. Neither the reader nor its watches own the actor.
use super::*;
use crate::codex_history::{Read, Reply, Request};
use crate::model::{SessionLocator, ViewerProvider, decode_session_key, encode_session_key};
use tokn_session_service::HistoryResolver;
use tokn_session_source::{
  codex::{self, Batch, Thread, ThreadTurnsPage},
  native::HistoryHandle,
};

impl RpcRuntimeManager {
  pub(crate) fn codex_sources(&self) -> Vec<(SessionLocator, tokn_codex_adapter::ThreadHistory)> {
    self
      .0
      .runtimes
      .native_history_keys(Provider::Codex)
      .into_iter()
      .filter_map(|key| {
        let locator = decode_session_key(&key).ok()?;
        let history = self.codex_history(&locator)?;
        Some((locator, history))
      })
      .collect()
  }

  pub(crate) fn history_resolver(&self) -> HistoryResolver {
    let host = Arc::downgrade(&self.0);
    Arc::new(move |locator| match host.upgrade() {
      Some(inner) => Self(inner).native_history(locator),
      None => Ok(None),
    })
  }

  pub(crate) fn native_history(&self, locator: &SessionLocator) -> Result<Option<HistoryHandle>, String> {
    self
      .native_thread(locator)
      .map(|thread| codex::history(locator.clone(), Arc::new(thread)))
      .transpose()
  }

  fn native_thread(&self, locator: &SessionLocator) -> Option<NativeThread> {
    Some(NativeThread {
      history: self.codex_history(locator)?,
      manager: Arc::downgrade(&self.0),
      locator: locator.clone(),
    })
  }

  fn codex_history(&self, locator: &SessionLocator) -> Option<tokn_codex_adapter::ThreadHistory> {
    if locator.provider != ViewerProvider::Codex {
      return None;
    }
    let key = encode_session_key(locator).ok()?;
    self
      .0
      .runtimes
      .native_history_reader(&key, Provider::Codex, |target, handle| {
        if target.session_id.as_ref() != Some(&locator.session_id) {
          return None;
        }
        let factory::Handle::Codex { adapter, .. } = factory::concrete_handle(handle)? else {
          return None;
        };
        adapter.managed_history(target)
      })
  }
}

impl crate::ViewerService {
  /// Authenticated local reads only. Resolve the exact published key again
  /// for every call, including after awaiting a native page.
  pub async fn read_managed_codex_history(&self, request: Request) -> Result<Reply, String> {
    self.check_session_scope(&request.session_key)?;
    let locator = decode_session_key(&request.session_key)?;
    let Some(thread) = self.sessions.runtimes.native_thread(&locator) else {
      return Ok(Reply::Unowned);
    };
    let history = &thread.history;
    let id = history.stream_id();
    match request.read {
      Read::Owner => Ok(Reply::Owner {
        stream: id.into(),
        revision: *history.changes().borrow(),
      }),
      Read::Events { stream, after } if stream == id => {
        let batch = history.events_after(after).map_err(|e| e.to_string())?;
        let events = batch
          .events
          .iter()
          .map(|row| {
            std::str::from_utf8(row)
              .map(str::to_owned)
              .map_err(|_| "Invalid Codex history record")
          })
          .collect::<Result<_, _>>()?;
        Ok(Reply::Events {
          context: batch.context,
          revision: batch.revision,
          requires_page: batch.requires_page,
          events,
        })
      }
      Read::Turns { stream, cursor, limit } if stream == id => {
        let page = thread.page(cursor.as_deref(), limit).await?;
        Ok(Reply::Turns { page })
      }
      _ => Err("Codex history owner changed".into()),
    }
  }
}

struct NativeThread {
  history: tokn_codex_adapter::ThreadHistory,
  manager: Weak<Inner>,
  locator: SessionLocator,
}

impl NativeThread {
  fn check_owner(&self) -> Result<(), String> {
    let current = self
      .manager
      .upgrade()
      .and_then(|host| RpcRuntimeManager(host).codex_history(&self.locator));
    if current.is_some_and(|thread| thread.stream_id() == self.history.stream_id()) {
      Ok(())
    } else {
      Err("Codex history owner changed".into())
    }
  }

  async fn page(&self, cursor: Option<&str>, limit: usize) -> Result<ThreadTurnsPage, String> {
    let page = self
      .history
      .turns(cursor, limit)
      .await
      .map_err(|_| "Failed to read managed Codex turns")?;
    // The adapter may still be alive after the host has retired its binding.
    self.check_owner()?;
    Ok(page)
  }
}

impl Thread for NativeThread {
  fn changes(&self) -> watch::Receiver<u64> {
    self.history.changes()
  }

  fn events_after(&self, revision: Option<u64>) -> Result<Batch, String> {
    let batch = self.history.events_after(revision).map_err(|e| e.to_string())?;
    Ok(Batch {
      context: batch.context,
      revision: batch.revision,
      requires_page: batch.requires_page,
      events: batch.events,
    })
  }

  fn turns(&self, cursor: Option<&str>, limit: usize) -> Result<ThreadTurnsPage, String> {
    // Session service opens, polls and seeks on blocking workers. The
    // adapter bounds the request using the connection's own timeout.
    self.check_owner()?;
    tokio::runtime::Handle::try_current()
      .map_err(|_| "Codex history requires the host runtime")?
      .block_on(self.page(cursor, limit))
  }
}
