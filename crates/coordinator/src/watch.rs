use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokn_session_sdk::Event;
use uuid::Uuid;

use crate::dispatch::current_receipt;
use crate::managed::{Attention, Live, Managed, Receipt, ReceiptMismatch, is_incompatible_daemon, verify_receipt};
use crate::runs::ManagedRun;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WatchUpdate {
  Disconnected,
  Snapshot(Box<Snapshot>),
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
  pub(crate) receipt: Option<Receipt>,
  pub(crate) live: Option<Live>,
  pub(crate) attention: Option<Attention>,
  pub(crate) agent_error: Option<String>,
  pub(crate) activity: Option<Activity>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Activity {
  pub(crate) latest_assistant_message: Option<ReplyPreview>,
  pub(crate) is_running: Option<bool>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ReplyPreview {
  pub(crate) preview: String,
}

pub(crate) async fn watch(
  binding: &ManagedRun,
  observed: &mut Option<Receipt>,
  emit: impl FnMut(WatchUpdate) -> Result<()>,
) -> Result<()> {
  watch_receipt(
    binding.daemon_request_id,
    async |daemon: &Managed| {
      let receipt = current_receipt(daemon, binding).await?;
      if let Some(receipt) = &receipt {
        if let Some(previous) = observed.as_ref().or(binding.receipt.as_ref()) {
          verify_receipt(previous, receipt).map_err(|error| ReceiptMismatch(error.to_string()))?;
        }
        *observed = Some(receipt.clone());
      }
      Ok(receipt)
    },
    emit,
  )
  .await
}

pub(crate) async fn watch_receipt(
  request_id: Uuid,
  mut lookup: impl AsyncFnMut(&Managed) -> Result<Option<Receipt>>,
  mut emit: impl FnMut(WatchUpdate) -> Result<()>,
) -> Result<()> {
  let mut last: Option<Value> = None;
  let mut delay = Duration::from_millis(250);
  loop {
    let daemon = match Managed::existing().await {
      Ok(daemon) => daemon,
      Err(error) if is_incompatible_daemon(&error) => return Err(error),
      Err(_) => None,
    };
    if let Some(daemon) = daemon
      && let Ok(mut stream) = daemon.events().await
    {
      let mut activity = None;
      loop {
        let current = match load_snapshot(&daemon, &mut lookup, &activity).await {
          Ok(snapshot) => snapshot,
          Err(error) if error.is::<ReceiptMismatch>() => return Err(error),
          Err(_) => break,
        };
        delay = Duration::from_millis(250);
        let session_key = current.receipt.as_ref().and_then(|receipt| receipt.session_key.clone());
        emit_changed(&mut last, WatchUpdate::Snapshot(Box::new(current)), &mut emit)?;
        let invalidated = loop {
          match stream.next().await {
            Ok(Some(event)) if relevant(&event, request_id, session_key.as_deref()) => {
              if let Event::SessionNotification(notice) = event {
                activity = Some((
                  notice.session_key,
                  Activity {
                    latest_assistant_message: notice
                      .latest_assistant_message
                      .and_then(|message| message.preview)
                      .map(|preview| ReplyPreview { preview }),
                    is_running: Some(notice.is_running),
                  },
                ));
              }
              break true;
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break false,
          }
        };
        if !invalidated {
          break;
        }
      }
    }
    emit_changed(&mut last, WatchUpdate::Disconnected, &mut emit)?;
    tokio::time::sleep(delay).await;
    delay = (delay * 2).min(Duration::from_secs(5));
  }
}

async fn load_snapshot(
  daemon: &Managed,
  lookup: &mut impl AsyncFnMut(&Managed) -> Result<Option<Receipt>>,
  activity: &Option<(String, Activity)>,
) -> Result<Snapshot> {
  let receipt = lookup(daemon).await?;
  let (live, attention, agent_error) = if let Some(receipt) = &receipt {
    let (live, attention) = tokio::join!(daemon.live(receipt), daemon.attention(receipt));
    match (live, attention) {
      (Ok(live), Ok(attention)) => (live, Some(attention), None),
      (Err(error), Ok(attention)) => (None, Some(attention), Some(format!("{error:#}"))),
      (Ok(live), Err(error)) => (live, None, Some(format!("{error:#}"))),
      (Err(live), Err(attention)) => (None, None, Some(format!("{live:#}\n{attention:#}"))),
    }
  } else {
    (None, None, None)
  };
  let activity = activity.as_ref().and_then(|(key, activity)| {
    (receipt.as_ref().and_then(|receipt| receipt.session_key.as_ref()) == Some(key)).then(|| activity.clone())
  });
  Ok(Snapshot {
    receipt,
    live,
    attention,
    agent_error,
    activity,
  })
}

pub(crate) fn relevant(event: &Event, request_id: Uuid, session_key: Option<&str>) -> bool {
  match event {
    Event::ManagedSessionChanged(snapshot) => snapshot.request_id == request_id,
    Event::SessionNotification(notice) => session_key == Some(notice.session_key.as_str()),
    Event::InteractionsChanged { session_key: changed } => {
      session_key.is_some_and(|key| changed.as_deref().is_none_or(|changed| key == changed))
    }
    Event::RuntimesChanged => session_key.is_some(),
    _ => false,
  }
}

fn emit_changed(
  last: &mut Option<Value>,
  update: WatchUpdate,
  emit: &mut impl FnMut(WatchUpdate) -> Result<()>,
) -> Result<()> {
  let value = serde_json::to_value(&update).context("could not serialize job update")?;
  if last.as_ref() != Some(&value) {
    emit(update)?;
    *last = Some(value);
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  use tokn_session_sdk::SessionNotification;

  #[test]
  fn watches_only_the_requested_creation_and_exact_native_key() {
    let request_id = Uuid::new_v4();
    let creation = Event::ManagedSessionChanged(
      serde_json::from_value(json!({
        "request_id": request_id,
        "project_id": "fixture",
        "revision": 1,
        "provider": "grok",
        "status": "running",
      }))
      .unwrap(),
    );
    assert!(relevant(&creation, request_id, None));
    assert!(!relevant(&creation, Uuid::new_v4(), Some("same-key")));

    let notice = Event::SessionNotification(SessionNotification {
      session_key: "same-key".into(),
      is_running: true,
      latest_assistant_message: None,
      message_revision: None,
    });
    assert!(relevant(&notice, request_id, Some("same-key")));
    assert!(!relevant(&notice, request_id, Some("same-key-similar")));
    assert!(!relevant(&notice, request_id, None));

    let pending = Event::InteractionsChanged {
      session_key: Some("same-key".into()),
    };
    assert!(relevant(&pending, request_id, Some("same-key")));
    assert!(!relevant(&pending, request_id, Some("other-key")));
    assert!(relevant(
      &Event::InteractionsChanged { session_key: None },
      request_id,
      Some("same-key"),
    ));
  }
}
