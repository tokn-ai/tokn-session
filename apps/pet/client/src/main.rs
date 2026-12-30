//! Private, duplex interface to the Bun workers. The Rust SDK owns daemon
//! discovery, session keys, observation, and admission of explicit input.
mod activity;
mod observe;

use serde::{Deserialize, Serialize};
use std::{
  collections::VecDeque,
  io::{self, BufRead, Read, Write},
  path::PathBuf,
  time::Duration,
};
use tokio::{
  sync::{mpsc, watch},
  task::JoinSet,
};
use tokn_session_sdk::{Client, DaemonError, Error, InputDeliveryStatus, Message, Uuid};

const MAX_COMMAND: u64 = 256 * 1024;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
  Ack,
  Send {
    request_id: Uuid,
    session_key: String,
    text: String,
  },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
  Ready,
  Disconnected,
  Activity {
    session_key: String,
    session: std::sync::Arc<tokn_session_sdk::SessionContext>,
    event: serde_json::Value,
  },
  Receipt {
    request_id: Uuid,
    status: InputDeliveryStatus,
    message: String,
  },
}

fn commands() -> mpsc::Receiver<Command> {
  let (tx, rx) = mpsc::channel(16);
  std::thread::spawn(move || {
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    loop {
      line.clear();
      if (&mut input).take(MAX_COMMAND + 1).read_until(b'\n', &mut line).is_err()
        || line.len() as u64 > MAX_COMMAND
        || line.last() != Some(&b'\n')
      {
        break;
      }
      let Ok(command) = serde_json::from_slice(&line) else {
        break;
      };
      if tx.blocking_send(command).is_err() {
        break;
      }
    }
  });
  rx
}

fn write(frame: &Frame) -> io::Result<()> {
  let mut out = io::stdout().lock();
  serde_json::to_writer(&mut out, frame)?;
  out.write_all(b"\n")?;
  out.flush()
}

async fn send(client: Option<Client>, request_id: Uuid, key: String, text: String) -> Frame {
  let rejected = |message: String| Frame::Receipt {
    request_id,
    status: InputDeliveryStatus::NotSent,
    message,
  };
  let Some(client) = client else {
    return rejected("The session daemon is disconnected or input is disabled".into());
  };
  let session = client.session_by_key(key);
  let status = match session.input_status().await {
    Ok(status) if status.available => status,
    Ok(status) => return rejected(status.message),
    Err(error) => return rejected(error.to_string()),
  };
  if text.trim().is_empty() || text.chars().count() > status.max_length {
    return rejected(format!("Enter 1 to {} characters", status.max_length));
  }
  let message = Message::new(request_id, text);
  // A lost acknowledgement is ambiguous. Query this UUID once, never
  // dispatch it a second time or select a different provider transport.
  let receipt = match tokio::time::timeout(Duration::from_secs(60), session.send(&message)).await {
    Ok(Ok(receipt)) => Some(receipt),
    Ok(Err(
      Error::InvalidRequest(reason)
      | Error::Daemon(
        DaemonError::InvalidRequest(reason)
        | DaemonError::Unavailable(reason)
        | DaemonError::Rejected { message: reason, .. },
      ),
    )) => return rejected(reason),
    _ => session.input_receipt(&message).await.ok(),
  };
  match receipt {
    Some(receipt) => Frame::Receipt {
      request_id,
      status: receipt.status,
      message: receipt.message,
    },
    None => Frame::Receipt {
      request_id,
      status: InputDeliveryStatus::Unknown,
      message: "Delivery could not be confirmed. Check the session before sending again.".into(),
    },
  }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
  let mut args = std::env::args_os().skip(1);
  let cli = PathBuf::from(args.next().ok_or("Missing tokn-session executable")?);
  let interactive = match args.next() {
    None => false,
    Some(arg) if arg == "--input" => true,
    Some(_) => return Err("Unknown pet client option".into()),
  };
  if args.next().is_some() {
    return Err("Unexpected pet client arguments".into());
  }
  let mut observed = VecDeque::<String>::new();
  let mut input = commands();
  let (current, client) = watch::channel(None);
  let (activity, mut frames) = mpsc::channel(1);
  let mut monitor = tokio::spawn(observe::run(cli, current, activity));
  let mut sends = JoinSet::new();
  let mut waiting = false;
  loop {
    tokio::select! {
      result = &mut monitor => return result?.map_err(Into::into),
      command = input.recv() => match command {
        None => break,
        Some(Command::Ack) => waiting = false,
        Some(Command::Send { request_id, session_key, text }) => {
          if !interactive || !observed.contains(&session_key) {
            write(&Frame::Receipt { request_id, status: InputDeliveryStatus::NotSent, message: "Select an observed session to send input".into() })?;
          } else if sends.len() >= 4 {
            write(&Frame::Receipt { request_id, status: InputDeliveryStatus::NotSent, message: "Too many pending inputs".into() })?;
          } else {
            let connected = client.borrow().clone();
            sends.spawn(send(connected, request_id, session_key, text));
          }
        }
      },
      Some(receipt) = sends.join_next(), if !sends.is_empty() => write(&receipt?)?,
      Some(frame) = frames.recv(), if !waiting => {
        // At most one activity may be in the Bun dispatcher. Slow workers
        // exert backpressure without blocking an independent input receipt.
        match &frame {
          Frame::Activity { session_key, .. } => {
            waiting = true;
            if interactive {
              observed.retain(|key| key != session_key);
              observed.push_front(session_key.clone());
              observed.truncate(observe::SESSION_LIMIT);
            }
          }
          Frame::Ready | Frame::Disconnected => observed.clear(),
          Frame::Receipt { .. } => unreachable!(),
        }
        write(&frame)?;
      }
    }
  }
  monitor.abort();
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  use std::sync::{Arc, Mutex};
  use tokn_session_sdk::SDK_PROTOCOL_VERSION;

  async fn mock(available: bool, calls: Arc<Mutex<Vec<&'static str>>>) -> Client {
    Client::connect_remote(move |command, payload| {
      let calls = calls.clone();
      async move {
        if command == "sdk_info" {
          return Ok(json!({"protocol_version": SDK_PROTOCOL_VERSION}));
        }
        calls.lock().unwrap().push(command);
        let request = &payload["request"];
        assert_eq!(request["session_key"], "opaque-key");
        match command {
          "get_session_input_status" => Ok(json!({
            "available": available, "message": "not writable", "max_length": 20,
            "images_available": false, "images_stageable": false, "max_images": 0,
            "max_image_bytes": 0, "max_total_image_bytes": 0, "image_mime_types": []
          })),
          "submit_session_input" if request["text"] == "denied" => Err(DaemonError::Rejected {
            status: 403,
            message: "Read-only connection".into(),
          }),
          "submit_session_input" => {
            assert_eq!(request["text"], "hello");
            Err(DaemonError::DeliveryUnknown("lost acknowledgement".into()))
          }
          "lookup_session_input_receipt" => {
            assert!(request.get("text").is_none());
            assert!(request["fingerprint"].is_array());
            Ok(json!({"request_id": request["request_id"], "status":"accepted", "message":"delivered"}))
          }
          _ => panic!("Unexpected command {command}"),
        }
      }
    })
    .await
    .unwrap()
  }

  #[tokio::test]
  async fn lost_acknowledgement_looks_up_the_same_input_without_resubmitting() {
    let calls = Arc::default();
    let client = mock(true, Arc::clone(&calls)).await;
    let id = Uuid::new_v4();
    let frame = send(Some(client), id, "opaque-key".into(), "hello".into()).await;
    assert!(
      matches!(frame, Frame::Receipt { request_id, status: InputDeliveryStatus::Accepted, .. } if request_id == id)
    );
    assert_eq!(
      *calls.lock().unwrap(),
      [
        "get_session_input_status",
        "submit_session_input",
        "lookup_session_input_receipt"
      ]
    );
  }

  #[tokio::test]
  async fn a_definitive_rejection_is_reported_without_an_ambiguous_receipt_lookup() {
    let calls = Arc::default();
    let client = mock(true, Arc::clone(&calls)).await;
    let frame = send(Some(client), Uuid::new_v4(), "opaque-key".into(), "denied".into()).await;
    assert!(
      matches!(frame, Frame::Receipt { status: InputDeliveryStatus::NotSent, message, .. } if message == "Read-only connection")
    );
    assert_eq!(
      *calls.lock().unwrap(),
      ["get_session_input_status", "submit_session_input"]
    );
  }

  #[tokio::test]
  async fn no_dispatch_to_unavailable_sessions_or_for_invalid_text() {
    for (available, text) in [(false, "hello"), (true, " "), (true, "this text is too long to admit")] {
      let calls = Arc::default();
      let client = mock(available, Arc::clone(&calls)).await;
      let frame = send(Some(client), Uuid::new_v4(), "opaque-key".into(), text.into()).await;
      assert!(matches!(
        frame,
        Frame::Receipt {
          status: InputDeliveryStatus::NotSent,
          ..
        }
      ));
      assert_eq!(*calls.lock().unwrap(), ["get_session_input_status"]);
    }
  }
}
