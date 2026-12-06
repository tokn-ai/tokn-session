//! Small native HTTP/event peers for testing viewer factory dispatch. Full
//! native payload compatibility is independently covered by adapter replays.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OPENCODE_SESSION: &str = "ses_viewer_fixture";

pub(super) struct HttpPeer {
  pub endpoint: String,
  pub requests: Arc<Mutex<Vec<String>>>,
  prompts: Arc<Mutex<Vec<Value>>>,
  task: tokio::task::JoinHandle<()>,
}

impl HttpPeer {
  pub async fn start(provider: Provider, directory: String) -> Self {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let recorded_prompts = prompts.clone();
    let task = tokio::spawn(async move {
      let mut peers = JoinSet::new();
      loop {
        let Ok((mut socket, _)) = listener.accept().await else {
          break;
        };
        let directory = directory.clone();
        let recorded = recorded.clone();
        let recorded_prompts = recorded_prompts.clone();
        peers.spawn(async move {
          let mut preview = [0u8; 8192];
          loop {
            let Ok(count) = socket.peek(&mut preview).await else {
              return;
            };
            if count == 0 || count == preview.len() {
              return;
            }
            if preview[..count].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
              break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
          }
          let preview = String::from_utf8_lossy(&preview);
          let route = preview
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_owned();
          let path = route.split('?').next().unwrap().to_owned();
          recorded.lock().unwrap().push(path.clone());
          if path.starts_with("/api/events.") {
            let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await else {
              return;
            };
            while let Some(Ok(frame)) = ws.next().await {
              match frame {
                tokio_tungstenite::tungstenite::Message::Ping(bytes) => {
                  if ws
                    .send(tokio_tungstenite::tungstenite::Message::Pong(bytes))
                    .await
                    .is_err()
                  {
                    break;
                  }
                }
                tokio_tungstenite::tungstenite::Message::Close(_) => break,
                _ => {}
              }
            }
            return;
          }
          let mut bytes = Vec::new();
          let header_end = loop {
            let mut chunk = [0u8; 4096];
            let Ok(count) = socket.read(&mut chunk).await else {
              return;
            };
            if count == 0 {
              return;
            }
            bytes.extend_from_slice(&chunk[..count]);
            if bytes.len() > 64 * 1024 {
              return;
            }
            if let Some(index) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
              break index + 4;
            }
          };
          let headers = String::from_utf8_lossy(&bytes[..header_end]);
          let content_length: usize = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.trim().parse().unwrap())
            .unwrap_or(0);
          assert!(content_length < 64 * 1024);
          while bytes.len() < header_end + content_length {
            let mut chunk = [0u8; 4096];
            let Ok(count) = socket.read(&mut chunk).await else {
              return;
            };
            if count == 0 {
              return;
            }
            bytes.extend_from_slice(&chunk[..count]);
          }
          if path == "/api/event" {
            let _ = socket
              .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n")
              .await;
            // Keep the native stream alive until the adapter closes it.
            let _ = socket.read(&mut [0u8; 1]).await;
            return;
          }
          let request: Value =
            serde_json::from_slice(&bytes[header_end..header_end + content_length]).unwrap_or(Value::Null);
          if provider == Provider::Dsh && path == "/api/remote.mux" {
            let _ = socket
              .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
              .await;
            return;
          }
          let result = match provider {
            Provider::OpenCode => match path.as_str() {
              "/api/health" => json!({"healthy":true}),
              "/global/health" => json!({"version":"viewer-test-opencode"}),
              "/doc" => {
                let mut document = json!({"paths":{}});
                for route in [
                  "/api/event",
                  "/api/session/active",
                  "/api/model",
                  "/api/agent",
                  "/api/provider",
                  "/api/command",
                  "/api/session/{sessionID}/question",
                  "/api/session/{sessionID}/permission",
                ] {
                  document["paths"][route] = json!({"get":{}});
                }
                document["paths"]["/api/session/{sessionID}/prompt"] = json!({"post":{}});
                document
              }
              "/api/model" | "/api/command" | "/api/agent" | "/api/provider" => {
                json!({"location":{"directory":directory},"data":[]})
              }
              "/api/session/ses_viewer_fixture" => json!({"data":{
                "id": OPENCODE_SESSION, "location": {"directory":directory}, "title": "Fixture",
              }}),
              "/session/ses_viewer_fixture/message" => json!([]),
              "/api/session/active" => json!({"data":{}}),
              "/api/session/ses_viewer_fixture/question" | "/api/session/ses_viewer_fixture/permission" => {
                json!({"data":[]})
              }
              "/api/session/ses_viewer_fixture/prompt" => {
                recorded_prompts.lock().unwrap().push(request.clone());
                json!({"data":{
                  "id": request["id"], "sessionID": OPENCODE_SESSION, "prompt": request["prompt"],
                  "delivery": request["delivery"], "admittedSeq": 1,
                }})
              }
              route => panic!("unexpected OpenCode native route {route}"),
            },
            Provider::Dsh => {
              let value = match path.as_str() {
                "/api/host.describe" => {
                  json!({"version":"viewer-test-dsh","cwd":directory,"attachedSessions":0,"canOpenPath":false})
                }
                "/api/llm.models" => json!({"groups":[]}),
                route => panic!("unexpected DSH native route {route}"),
              };
              json!({"type":"server-response","rpcId":request["rpcId"],"result":{"ok":true,"value":value}})
            }
            _ => unreachable!(),
          };
          let body = result.to_string();
          let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
          );
          let _ = socket.write_all(head.as_bytes()).await;
          let _ = socket.write_all(body.as_bytes()).await;
        });
      }
    });
    Self {
      endpoint,
      requests,
      prompts,
      task,
    }
  }
}

impl Drop for HttpPeer {
  fn drop(&mut self) {
    self.task.abort();
  }
}

#[tokio::test]
async fn opencode_explicit_queue_reaches_the_native_session_and_preserves_the_default() {
  use crate::{
    input::{Admission, InputTarget},
    model::{SubmitSessionInputRequest, ViewerProvider},
    session_supervisor::{SessionSupervisor, SessionTransport, VerifiedSession},
  };

  let directory = tempfile::tempdir().unwrap();
  let cwd = directory.path().canonicalize().unwrap();
  let native = HttpPeer::start(Provider::OpenCode, cwd.to_string_lossy().into_owned()).await;
  let supervisor = SessionSupervisor::new(None, InteractionService::default()).unwrap();
  let mut profile = attached_profile(native.endpoint.clone());
  profile.name = "OpenCode queue fixture".into();
  profile.provider = Provider::OpenCode;
  profile.working_directory = Some(cwd.to_string_lossy().into_owned());
  save_profile(&supervisor.runtimes, profile);

  for (delivery, expected) in [(Some(DeliveryMode::Queue), "queue"), (None, "steer")] {
    let target = VerifiedSession {
      session_key: "verified-opencode-fixture".into(),
      input: InputTarget {
        provider: ViewerProvider::OpenCode,
        session_id: OPENCODE_SESSION.into(),
        session_file: cwd.join("history.sqlite"),
      },
      cwd: cwd.clone(),
    };
    let request = SubmitSessionInputRequest {
      session_key: target.session_key.clone(),
      request_id: uuid::Uuid::new_v4().to_string(),
      delivery,
      text: format!("Fixture input for {expected}"),
      image_ids: Vec::new(),
      model_selection: None,
      hidden_tools: Default::default(),
    };
    let admission = supervisor
      .submit(target, request.clone(), Vec::new(), SessionTransport::Rpc)
      .await
      .unwrap();
    assert!(matches!(
      (delivery, admission),
      (Some(DeliveryMode::Queue), Admission::Queued) | (None, Admission::Accepted)
    ));
    let prompts = native.prompts.lock().unwrap();
    assert_eq!(
      prompts.last().unwrap(),
      &json!({
        "id": format!("msg_tokn_{}", request.request_id),
        "prompt": {"text": request.text},
        "delivery": expected,
        "resume": true,
      })
    );
  }
  assert_eq!(native.prompts.lock().unwrap().len(), 2);
  supervisor.shutdown().await;
}
