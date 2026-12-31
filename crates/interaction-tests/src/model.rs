use crate::TestResult;
use axum::{
  Json, Router,
  extract::State,
  response::{IntoResponse, Sse, sse::Event},
  routing::{get, post},
};
use serde_json::{Value, json};
use std::{
  collections::VecDeque,
  convert::Infallible,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
  time::Duration,
};
use tokio::{
  sync::{Notify, watch},
  task::JoinHandle,
};

#[derive(Clone, Default)]
pub struct ModelGate(Arc<Gate>);
#[derive(Default)]
struct Gate {
  released: AtomicBool,
  open_streams: AtomicUsize,
  notify: Notify,
  continuation: Option<(String, ModelGate)>,
}
impl ModelGate {
  pub fn release(&self) {
    self.0.released.store(true, Ordering::Release);
    self.0.notify.notify_waiters();
  }

  /// Observe whether the provider still holds a gated inference stream.
  pub fn stream_is_open(&self) -> bool {
    self.0.open_streams.load(Ordering::Acquire) != 0
  }

  fn stream(&self) -> OpenModelStream {
    self.0.open_streams.fetch_add(1, Ordering::AcqRel);
    OpenModelStream(self.0.clone())
  }

  async fn wait(&self) {
    loop {
      let notified = self.0.notify.notified();
      tokio::pin!(notified);
      notified.as_mut().enable();
      if self.0.released.load(Ordering::Acquire) {
        return;
      }
      notified.await;
    }
  }
}

struct OpenModelStream(Arc<Gate>);

impl Drop for OpenModelStream {
  fn drop(&mut self) {
    self.0.open_streams.fetch_sub(1, Ordering::AcqRel);
  }
}

pub struct ModelToolCall {
  pub id: Option<String>,
  pub namespace: Option<String>,
  pub name: String,
  pub arguments: Value,
}

fn fallback_tool_call_id(request_number: usize, index: usize) -> String {
  if index == 0 {
    format!("call_local_fixture_{request_number}")
  } else {
    format!("call_local_fixture_{request_number}_{index}")
  }
}

pub enum ModelStep {
  Text {
    text: String,
    delay: Duration,
    gate: Option<ModelGate>,
  },
  ToolCalls(Vec<ModelToolCall>),
  Stall,
}
impl ModelStep {
  pub fn text(text: &str) -> Self {
    Self::delayed_text(text, Duration::ZERO)
  }
  pub fn delayed_text(text: &str, delay: Duration) -> Self {
    Self::Text {
      text: text.into(),
      delay,
      gate: None,
    }
  }
  pub fn tool_call(name: &str, arguments: Value) -> Self {
    Self::ToolCalls(vec![ModelToolCall {
      id: None,
      namespace: None,
      name: name.into(),
      arguments,
    }])
  }
  /// Supply a native fixture ID to exercise providers that reuse one across sessions.
  pub fn tool_call_with_id(id: &str, name: &str, arguments: Value) -> Self {
    Self::ToolCalls(vec![ModelToolCall {
      id: Some(id.into()),
      namespace: None,
      name: name.into(),
      arguments,
    }])
  }
  pub fn responses_tool_call(namespace: &str, name: &str, arguments: Value) -> Self {
    Self::ToolCalls(vec![ModelToolCall {
      id: None,
      namespace: Some(namespace.into()),
      name: name.into(),
      arguments,
    }])
  }
  pub fn stall() -> Self {
    Self::Stall
  }
  pub fn gated_text(text: &str) -> (Self, ModelGate) {
    let gate = ModelGate::default();
    (
      Self::Text {
        text: text.into(),
        delay: Duration::ZERO,
        gate: Some(gate.clone()),
      },
      gate,
    )
  }

  /// Hold a Responses stream both before and after a second text delta.
  /// A late subscriber can join, see a new delta, and only then see completion.
  pub fn gated_delta(delta: &str, text: &str) -> (Self, ModelGate, ModelGate) {
    let last = ModelGate::default();
    let first = ModelGate(Arc::new(Gate {
      continuation: Some((delta.into(), last.clone())),
      ..Default::default()
    }));
    (
      Self::Text {
        text: text.into(),
        delay: Duration::ZERO,
        gate: Some(first.clone()),
      },
      first,
      last,
    )
  }

  fn gated_stream(&self) -> Option<OpenModelStream> {
    match self {
      Self::Text { gate: Some(gate), .. } => Some(gate.stream()),
      _ => None,
    }
  }
}

struct Inner {
  steps: Mutex<VecDeque<ModelStep>>,
  override_step: Box<dyn Fn(&Value) -> Option<ModelStep> + Send + Sync>,
  requests: Mutex<Vec<Value>>,
  notify: Notify,
}
pub struct ModelServer {
  url: String,
  inner: Arc<Inner>,
  stop: watch::Sender<bool>,
  task: JoinHandle<()>,
}
impl ModelServer {
  pub async fn start(steps: Vec<ModelStep>) -> TestResult<Self> {
    Self::start_with_request_override(steps, |_| None).await
  }

  /// Reply to explicitly matched auxiliary requests using their own script.
  /// These requests remain visible and leave the main scripted steps intact.
  pub async fn start_with_request_override(
    steps: Vec<ModelStep>,
    override_step: impl Fn(&Value) -> Option<ModelStep> + Send + Sync + 'static,
  ) -> TestResult<Self> {
    let inner = Arc::new(Inner {
      steps: Mutex::new(steps.into()),
      override_step: Box::new(override_step),
      requests: Mutex::new(Vec::new()),
      notify: Notify::new(),
    });
    let app = Router::new()
      .route("/v1/chat/completions", post(completion))
      .route("/chat/completions", post(completion))
      .route("/v1/responses", post(responses))
      .route("/responses", post(responses))
      .route(
        "/v1/models",
        get(|| async {
          Json(json!({"object":"list","data":[{"id":"rpc-test-model","object":"model","owned_by":"local"}]}))
        }),
      )
      .with_state(inner.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/v1", listener.local_addr()?);
    let (stop, mut receiver) = watch::channel(false);
    let task = tokio::spawn(async move {
      let _ = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
          let _ = receiver.changed().await;
        })
        .await;
    });
    Ok(Self { url, inner, stop, task })
  }
  pub fn url(&self) -> String {
    self.url.clone()
  }
  pub fn requests(&self) -> Vec<Value> {
    self.inner.requests.lock().unwrap().clone()
  }
  pub async fn wait_for_requests(&self, count: usize) -> TestResult {
    self
      .wait_for_requests_with_timeout(count, Duration::from_secs(20))
      .await
  }
  pub async fn wait_for_requests_with_timeout(&self, count: usize, timeout: Duration) -> TestResult {
    tokio::time::timeout(timeout, async {
      loop {
        let notified = self.inner.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.inner.requests.lock().unwrap().len() >= count {
          return;
        }
        notified.await;
      }
    })
    .await
    .map_err(|_| {
      format!(
        "Expected {count} local model requests; received {}",
        self.requests().len()
      )
    })?;
    Ok(())
  }
  pub async fn close(self) {
    let _ = self.stop.send(true);
    self.task.abort();
  }
}
impl Drop for ModelServer {
  fn drop(&mut self) {
    let _ = self.stop.send(true);
    self.task.abort();
  }
}

impl Inner {
  fn record_and_answer(&self, request: &Value) -> (usize, Option<ModelStep>) {
    let mut requests = self.requests.lock().unwrap();
    requests.push(request.clone());
    let step = (self.override_step)(request).or_else(|| self.steps.lock().unwrap().pop_front());
    self.notify.notify_waiters();
    (requests.len(), step)
  }
}

async fn completion(State(inner): State<Arc<Inner>>, Json(request): Json<Value>) -> axum::response::Response {
  let (request_number, step) = inner.record_and_answer(&request);
  let Some(step) = step else {
    return (
      axum::http::StatusCode::INTERNAL_SERVER_ERROR,
      Json(json!({"error":{"message":"Local model script exhausted","type":"test_script_error"}})),
    )
      .into_response();
  };
  let model = request["model"].as_str().unwrap_or("rpc-test-model").to_owned();
  let stream = async_stream::stream! {
    let _gated_stream = step.gated_stream();
    let event = |delta: Value, finish: Value| Event::default().data(json!({"id":"chatcmpl-local-fixture","object":"chat.completion.chunk","created":0,"model":model,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]}).to_string());
    yield Ok::<_, Infallible>(event(json!({"role":"assistant"}), Value::Null));
    match step {
      ModelStep::Text { text, delay, gate } => {
        if let Some(gate) = gate { yield Ok(event(json!({"content":"working "}), Value::Null)); gate.wait().await; }
        tokio::time::sleep(delay).await;
        yield Ok(event(json!({"content":text}), Value::Null));
        yield Ok(event(json!({}), json!("stop")));
      }
      ModelStep::ToolCalls(calls) => {
        let calls: Vec<_> = calls.into_iter().enumerate().map(|(index, call)| {
          let id = call.id.unwrap_or_else(|| fallback_tool_call_id(request_number, index));
          json!({"index":index,"id":id,"type":"function","function":{"name":call.name,"arguments":call.arguments.to_string()}})
        }).collect();
        yield Ok(event(json!({"tool_calls":calls}), Value::Null));
        yield Ok(event(json!({}), json!("tool_calls")));
      }
      ModelStep::Stall => {
        yield Ok(event(json!({"content":"working"}), Value::Null));
        std::future::pending::<()>().await;
      }
    }
    yield Ok(Event::default().data(json!({"id":"chatcmpl-local-fixture","object":"chat.completion.chunk","created":0,"model":model,"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}).to_string()));
    yield Ok(Event::default().data("[DONE]"));
  };
  Sse::new(stream).into_response()
}

/// Codex uses the Responses wire API. Only inference is scripted: the real
/// app-server still constructs prompts, executes tools and handles RPC input.
async fn responses(State(inner): State<Arc<Inner>>, Json(request): Json<Value>) -> axum::response::Response {
  let (request_number, step) = inner.record_and_answer(&request);
  let Some(step) = step else {
    return (
      axum::http::StatusCode::INTERNAL_SERVER_ERROR,
      Json(json!({"error":{"message":"Local model script exhausted","type":"test_script_error"}})),
    )
      .into_response();
  };
  let stream = async_stream::stream! {
    let _gated_stream = step.gated_stream();
    let event = |body: Value| Event::default()
      .event(body["type"].as_str().expect("Responses event type"))
      .data(body.to_string());
    let response_id = format!("resp_local_fixture_{request_number}");
    let item_id = format!("msg_local_fixture_{request_number}");
    yield Ok::<_, Infallible>(event(json!({"type":"response.created","response":{"id":response_id}})));
    match step {
      ModelStep::Text { text, delay, gate } => {
        yield Ok(event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","phase":"final_answer","id":item_id,"content":[]}})));
        let mut output = String::new();
        if let Some(gate) = gate {
          output.push_str("working ");
          yield Ok(event(json!({"type":"response.output_text.delta","item_id":item_id,"output_index":0,"content_index":0,"delta":"working "})));
          gate.wait().await;
          if let Some((delta, last)) = &gate.0.continuation {
            output.push_str(delta);
            yield Ok(event(json!({"type":"response.output_text.delta","item_id":item_id,"output_index":0,"content_index":0,"delta":delta})));
            last.wait().await;
          }
        }
        tokio::time::sleep(delay).await;
        output.push_str(&text);
        yield Ok(event(json!({"type":"response.output_text.delta","item_id":item_id,"output_index":0,"content_index":0,"delta":text})));
        yield Ok(event(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","phase":"final_answer","id":item_id,"content":[{"type":"output_text","text":output}]}})));
      }
      ModelStep::ToolCalls(calls) => {
        for (index, call) in calls.into_iter().enumerate() {
          let mut item = json!({
            "type": "function_call",
            "call_id": call.id.unwrap_or_else(|| fallback_tool_call_id(request_number, index)),
            "name": call.name,
            "arguments": call.arguments.to_string(),
          });
          if let Some(namespace) = call.namespace {
            item["namespace"] = json!(namespace);
          }
          yield Ok(event(json!({"type":"response.output_item.done","output_index":index,"item":item})));
        }
      }
      ModelStep::Stall => {
        yield Ok(event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","id":item_id,"content":[]}})));
        yield Ok(event(json!({"type":"response.output_text.delta","item_id":item_id,"output_index":0,"content_index":0,"delta":"working"})));
        std::future::pending::<()>().await;
      }
    }
    yield Ok(event(json!({"type":"response.completed","response":{"id":response_id,"usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}})));
  };
  Sse::new(stream).into_response()
}

#[cfg(test)]
mod tests {
  use super::*;
  use futures_util::StreamExt;

  #[tokio::test]
  async fn responses_stream_waits_for_gate_and_preserves_tool_arguments() -> TestResult {
    let (step, gate) = ModelStep::gated_text("finished");
    let arguments = json!({"questions":[{"id":"choice","question":"Choose","options":[]}]});
    let server = ModelServer::start(vec![
      step,
      ModelStep::tool_call_with_id("shared_fixture_call", "request_user_input", arguments.clone()),
    ])
    .await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let response = client
      .post(format!("{}/responses", server.url()))
      .json(&json!({"model":"fixture-model","input":[{"role":"user","content":"hello"}],"stream":true}))
      .send()
      .await?
      .error_for_status()?;
    let mut stream = response.bytes_stream();
    let mut output = String::new();
    while !output.contains("working ") {
      let bytes = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await?
        .ok_or("Responses stream ended before the gate")??;
      output.push_str(std::str::from_utf8(&bytes)?);
    }
    assert!(!output.contains("response.completed"));
    gate.release();
    while let Some(bytes) = stream.next().await {
      output.push_str(std::str::from_utf8(&bytes?)?);
    }
    assert!(output.contains("working finished"));
    assert!(output.contains("event: response.completed"));

    let output = client
      .post(format!("{}/responses", server.url()))
      .json(&json!({"model":"fixture-model","input":[],"stream":true}))
      .send()
      .await?
      .error_for_status()?
      .text()
      .await?;
    let call: Value = output
      .lines()
      .filter_map(|line| line.strip_prefix("data: "))
      .map(serde_json::from_str::<Value>)
      .collect::<Result<Vec<_>, _>>()?
      .into_iter()
      .find(|value| value["item"]["type"] == "function_call")
      .ok_or("Responses stream omitted its function call")?;
    assert_eq!(call["item"]["name"], "request_user_input");
    assert_eq!(call["item"]["call_id"], "shared_fixture_call");
    assert_eq!(
      serde_json::from_str::<Value>(call["item"]["arguments"].as_str().unwrap())?,
      arguments
    );
    assert_eq!(server.requests().len(), 2);
    Ok(())
  }
}
