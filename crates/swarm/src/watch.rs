use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokn_session_daemon::DaemonEvent;

use crate::dispatch::current_receipt;
use crate::managed::{Attention, Live, Managed, Receipt};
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

pub(crate) async fn watch(binding: &ManagedRun, mut emit: impl FnMut(WatchUpdate) -> Result<()>) -> Result<()> {
  let mut last: Option<Value> = None;
  let mut delay = Duration::from_millis(250);
  loop {
    if let Ok(Some(daemon)) = Managed::existing().await
      && let Ok(mut stream) = daemon.events().await
    {
      let mut activity = None;
      let mut snapshot = load_snapshot(&daemon, binding, &activity).await;
      if snapshot.is_ok() {
        delay = Duration::from_millis(250);
      }
      while let Ok(current) = snapshot {
        let session_key = current.receipt.as_ref().and_then(|receipt| receipt.session_key.clone());
        emit_changed(&mut last, WatchUpdate::Snapshot(Box::new(current)), &mut emit)?;
        let invalidated = loop {
          match stream.next().await {
            Ok(Some(event)) if relevant(&event, binding.daemon_request_id, session_key.as_deref()) => {
              if event.event == "session-notification" {
                activity = session_key.clone().zip(serde_json::from_value(event.payload).ok());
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
        snapshot = load_snapshot(&daemon, binding, &activity).await;
      }
    }
    emit_changed(&mut last, WatchUpdate::Disconnected, &mut emit)?;
    tokio::time::sleep(delay).await;
    delay = (delay * 2).min(Duration::from_secs(5));
  }
}

async fn load_snapshot(
  daemon: &Managed,
  binding: &ManagedRun,
  activity: &Option<(String, Activity)>,
) -> Result<Snapshot> {
  let receipt = current_receipt(daemon, binding).await?;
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

pub(crate) fn relevant(event: &DaemonEvent, request_id: uuid::Uuid, session_key: Option<&str>) -> bool {
  match event.event.as_str() {
    "managed-session-changed" => {
      event.payload["request_id"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        == Some(request_id)
    }
    "session-notification" => session_key.is_some_and(|key| event.payload["session_key"].as_str() == Some(key)),
    "rpc-runtimes-changed" => session_key.is_some(),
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
  use uuid::Uuid;

  #[test]
  fn watches_only_the_requested_creation_and_exact_native_key() {
    let request_id = Uuid::new_v4();
    let creation = DaemonEvent {
      event: "managed-session-changed".into(),
      payload: json!({"request_id": request_id}),
    };
    assert!(relevant(&creation, request_id, None));
    assert!(!relevant(&creation, Uuid::new_v4(), Some("same-key")));

    let notice = DaemonEvent {
      event: "session-notification".into(),
      payload: json!({"session_key": "same-key"}),
    };
    assert!(relevant(&notice, request_id, Some("same-key")));
    assert!(!relevant(&notice, request_id, Some("same-key-similar")));
    assert!(!relevant(&notice, request_id, None));
  }
}
