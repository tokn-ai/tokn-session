use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, stdin, stdout};
use tokn_interaction_core::CoordinatorToolEndpoint;

pub const COORDINATOR_BRIDGE_ARG: &str = "__tokn-opencode-coordinator-mcp";
pub const COORDINATOR_BRIDGE_ENV: &str = "TOKN_OPENCODE_COORDINATOR_SCOPE";
const MAX_CONFIG_BYTES: usize = 20 * 1024;
const MAX_FRAME_BYTES: usize = 128 * 1024;
const SESSION_ID_KEY: &str = "ai.opencode/sessionID";

/// Private settings supplied to the stdio helper by the dedicated runtime.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorBridgeConfig {
  pub endpoint: CoordinatorToolEndpoint,
  pub native_id: String,
}

impl CoordinatorBridgeConfig {
  fn validate(&self) -> Result<(), String> {
    self.endpoint.validate()?;
    let id = self
      .native_id
      .strip_prefix("ses_")
      .and_then(|id| uuid::Uuid::parse_str(id).ok());
    if id.is_none_or(|id| id.is_nil() || format!("ses_{id}") != self.native_id) {
      return Err("Invalid reserved OpenCode coordinator session".into());
    }
    Ok(())
  }
}

/// Run the private OpenCode MCP child over stdin and stdout.
pub fn run_coordinator_bridge() -> Result<(), String> {
  let raw = std::env::var(COORDINATOR_BRIDGE_ENV).map_err(|_| "Missing OpenCode coordinator scope")?;
  if raw.len() > MAX_CONFIG_BYTES {
    return Err("OpenCode coordinator scope is too large".into());
  }
  let config: CoordinatorBridgeConfig = serde_json::from_str(&raw).map_err(|_| "Invalid OpenCode coordinator scope")?;
  config.validate()?;
  tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|_| "Could not start the coordinator bridge runtime")?
    .block_on(serve(config))
}

async fn serve(config: CoordinatorBridgeConfig) -> Result<(), String> {
  let certificate = reqwest::Certificate::from_der(&config.endpoint.certificate_der)
    .map_err(|_| "Invalid coordinator tool certificate")?;
  let client = reqwest::Client::builder()
    .use_rustls_tls()
    .tls_built_in_root_certs(false)
    .add_root_certificate(certificate)
    .https_only(true)
    .http1_only()
    .no_proxy()
    .redirect(reqwest::redirect::Policy::none())
    .retry(reqwest::retry::never())
    .connect_timeout(Duration::from_secs(2))
    .timeout(Duration::from_secs(15))
    .build()
    .map_err(|_| "Could not configure the private coordinator tool client")?;
  let mut input = BufReader::new(stdin());
  let mut output = stdout();
  let mut frame = Vec::new();
  loop {
    frame.clear();
    let length = (&mut input)
      .take((MAX_FRAME_BYTES + 1) as u64)
      .read_until(b'\n', &mut frame)
      .await
      .map_err(|_| "Could not read the coordinator MCP stream")?;
    if length == 0 {
      return Ok(());
    }
    if length > MAX_FRAME_BYTES {
      return Err("Coordinator MCP frame exceeds its limit".into());
    }
    let message: Value = match serde_json::from_slice(&frame) {
      Ok(message) => message,
      Err(_) => {
        write_reply(&mut output, error(Value::Null, -32700, "Invalid JSON")).await?;
        continue;
      }
    };
    match request(message, &config.native_id) {
      Request::Ignore => {}
      Request::Reject(reply) => write_reply(&mut output, reply).await?,
      Request::Forward(message) => {
        let reply = forward(&client, &config.endpoint, &message).await.unwrap_or_else(|| {
          error(
            message["id"].clone(),
            -32603,
            "The coordinator tool service could not confirm the result",
          )
        });
        write_reply(&mut output, reply).await?;
      }
    }
  }
}

async fn write_reply(output: &mut (impl tokio::io::AsyncWrite + Unpin), message: Value) -> Result<(), String> {
  let mut reply = serde_json::to_vec(&message).map_err(|_| "Could not serialize the coordinator MCP reply")?;
  reply.push(b'\n');
  output
    .write_all(&reply)
    .await
    .map_err(|_| "Could not write the coordinator MCP reply")?;
  output
    .flush()
    .await
    .map_err(|_| "Could not flush the coordinator MCP reply".into())
}

enum Request {
  Forward(Value),
  Reject(Value),
  Ignore,
}

fn request(mut message: Value, native_id: &str) -> Request {
  let valid_id = message
    .get("id")
    .filter(|id| id.is_i64() || id.is_u64() || id.as_str().is_some_and(|id| !id.is_empty() && id.len() <= 256))
    .cloned();
  if message["jsonrpc"] != "2.0"
    || message.get("params").is_some_and(|params| !params.is_object())
    || message.get("result").is_some()
    || message.get("error").is_some()
  {
    return Request::Reject(error(
      valid_id.unwrap_or(Value::Null),
      -32600,
      "Invalid coordinator MCP request",
    ));
  }
  let method = message["method"].as_str();
  if matches!(method, Some("notifications/initialized" | "notifications/cancelled")) && message.get("id").is_none() {
    return Request::Ignore;
  }
  let Some(id) = valid_id else {
    return Request::Reject(error(Value::Null, -32600, "Coordinator MCP request ID is required"));
  };
  match method {
    Some("initialize" | "ping" | "tools/list") => Request::Forward(message),
    Some("tools/call") => {
      let params = message.get_mut("params").and_then(Value::as_object_mut);
      let Some(params) = params.filter(|params| {
        params
          .get("_meta")
          .and_then(|meta| meta.get(SESSION_ID_KEY))
          .and_then(Value::as_str)
          == Some(native_id)
          && params.get("name").is_some_and(Value::is_string)
          && params.get("arguments").is_none_or(Value::is_object)
      }) else {
        return Request::Reject(error(
          id,
          -32602,
          "Tool call does not belong to this OpenCode coordinator",
        ));
      };
      params.remove("_meta");
      Request::Forward(message)
    }
    _ => Request::Reject(error(id, -32601, "Coordinator MCP method is unavailable")),
  }
}

async fn forward(client: &reqwest::Client, endpoint: &CoordinatorToolEndpoint, message: &Value) -> Option<Value> {
  let body = serde_json::to_vec(message).ok()?;
  if body.len() > MAX_FRAME_BYTES {
    return None;
  }
  let mut response = client
    .post(format!("https://127.0.0.1:{}/v1/tool", endpoint.port))
    .bearer_auth(&endpoint.token)
    .header(reqwest::header::CONTENT_TYPE, "application/json")
    .body(body)
    .send()
    .await
    .ok()?;
  if !response.status().is_success()
    || response
      .content_length()
      .is_some_and(|length| length > MAX_FRAME_BYTES as u64)
  {
    return None;
  }
  let mut reply = Vec::new();
  while let Some(chunk) = response.chunk().await.ok()? {
    if chunk.len() > MAX_FRAME_BYTES - reply.len() {
      return None;
    }
    reply.extend_from_slice(&chunk);
  }
  let reply: Value = serde_json::from_slice(&reply).ok()?;
  if reply["jsonrpc"] != "2.0" || reply.get("id") != message.get("id") || reply.get("method").is_some() {
    return None;
  }
  match (reply.get("result"), reply.get("error")) {
    (Some(_), None) => Some(reply),
    (None, Some(error)) if error["code"].is_i64() && error["message"].is_string() => Some(reply),
    _ => None,
  }
}

fn error(id: Value, code: i32, message: &str) -> Value {
  json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn forwards_only_the_intended_native_sessions_tool_call() {
    let native = crate::new_session_id();
    let call = |id: &str| {
      json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"read_task","arguments":{"task":"example"},"_meta":{(SESSION_ID_KEY): id}
      }})
    };
    let Request::Forward(body) = request(call(&native), &native) else {
      panic!("exact coordinator input should be forwarded");
    };
    assert_eq!(
      body,
      json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"read_task","arguments":{"task":"example"}
      }})
    );
    for id in ["", &crate::new_session_id()] {
      let Request::Reject(error) = request(call(id), &native) else {
        panic!("foreign coordinator input must be denied");
      };
      assert_eq!(error["error"]["code"], -32602);
    }
    assert!(matches!(
      request(
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_task"}}),
        &native
      ),
      Request::Reject(_)
    ));
  }
}
