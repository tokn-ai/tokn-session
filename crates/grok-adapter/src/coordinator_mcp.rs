use super::*;
use std::time::Duration;

const SERVER_NAME: &str = "swarm";
const MAX_MCP_BYTES: usize = 128 * 1024;

pub(super) struct CoordinatorMcp {
  endpoint: CoordinatorToolEndpoint,
  http: reqwest::Client,
  server_id: String,
  binding_started: AtomicBool,
}

impl CoordinatorMcp {
  pub(super) fn new(endpoint: CoordinatorToolEndpoint) -> Result<Self, InteractionError> {
    endpoint.validate().map_err(InteractionError::invalid)?;
    let certificate = reqwest::Certificate::from_der(&endpoint.certificate_der)
      .map_err(|_| InteractionError::invalid("Invalid coordinator tool certificate"))?;
    let http = reqwest::Client::builder()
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
      .map_err(|_| InteractionError::unavailable("Could not configure the private coordinator tool client"))?;
    Ok(Self {
      endpoint,
      http,
      server_id: uuid::Uuid::new_v4().to_string(),
      binding_started: AtomicBool::new(false),
    })
  }

  pub(super) fn begin_binding(&self) -> Result<grok_acp::SdkMcpServer<'_>, InteractionError> {
    if self.binding_started.swap(true, Ordering::AcqRel) {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "This Grok coordinator runtime is reserved for one session",
      ));
    }
    Ok(grok_acp::SdkMcpServer {
      name: SERVER_NAME,
      server_id: &self.server_id,
    })
  }

  async fn forward(&self, message: &Value) -> Option<Value> {
    let input = serde_json::to_vec(message).ok()?;
    if input.len() > MAX_MCP_BYTES {
      return None;
    }
    let url = format!("https://127.0.0.1:{}/v1/tool", self.endpoint.port);
    let mut response = self
      .http
      .post(url)
      .bearer_auth(&self.endpoint.token)
      .header(reqwest::header::CONTENT_TYPE, "application/json")
      .body(input)
      .send()
      .await
      .ok()?;
    if !response.status().is_success()
      || response
        .content_length()
        .is_some_and(|length| length > MAX_MCP_BYTES as u64)
    {
      return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
      if chunk.len() > MAX_MCP_BYTES - body.len() {
        return None;
      }
      body.extend_from_slice(&chunk);
    }
    decode_reply(message.get("id"), &body)
  }
}

impl Inner {
  pub(super) async fn receive_coordinator_mcp(
    &self,
    coordinator: &CoordinatorMcp,
    envelope: Value,
    params: Value,
  ) -> Result<(), InteractionError> {
    let call = serde_json::from_value::<grok_acp::SdkMcpCall>(params)
      .ok()
      .filter(|call| coordinator.binding_started.load(Ordering::Acquire) && call.server_id == coordinator.server_id);
    let valid = call.as_ref().filter(|call| valid_request(&call.message));
    let reply = match valid {
      Some(call) if call.message["method"] != "tools/call" || self.coordinator_prompt_is_running() => {
        match coordinator.forward(&call.message).await {
          Some(result) => json!({"jsonrpc": "2.0", "id": envelope, "result": result}),
          None => json!({"jsonrpc": "2.0", "id": envelope, "error": {
            "code": -32603, "message": "The private coordinator tool service could not confirm the result"
          }}),
        }
      }
      _ => json!({"jsonrpc": "2.0", "id": envelope, "error": {
        "code": -32602, "message": "Invalid or inactive coordinator tool request"
      }}),
    };
    self.transport.send(reply, false).await
  }

  fn coordinator_prompt_is_running(&self) -> bool {
    self
      .sessions
      .lock()
      .unwrap()
      .values()
      .next()
      .is_some_and(|session| session.prompt.is_some() && session.state.status == ExecutionState::Running)
  }
}

fn valid_request(message: &Value) -> bool {
  if message["jsonrpc"] != "2.0"
    || message.get("params").is_some_and(|params| !params.is_object())
    || message.get("result").is_some()
    || message.get("error").is_some()
  {
    return false;
  }
  let id = message.get("id");
  match message["method"].as_str() {
    Some("server/discover" | "initialize" | "tools/list" | "tools/call" | "ping") => {
      id.is_some_and(|id| id.is_i64() || id.is_u64() || id.as_str().is_some_and(|id| !id.is_empty() && id.len() <= 256))
    }
    Some("notifications/initialized" | "notifications/cancelled") => id.is_none(),
    _ => false,
  }
}

fn decode_reply(id: Option<&Value>, bytes: &[u8]) -> Option<Value> {
  let Some(id) = id else {
    return (bytes.is_empty() || serde_json::from_slice::<Value>(bytes).ok() == Some(Value::Null))
      .then_some(Value::Null);
  };
  let value: Value = serde_json::from_slice(bytes).ok()?;
  if value["jsonrpc"] != "2.0" || value.get("id") != Some(id) || value.get("method").is_some() {
    return None;
  }
  match (value.get("result"), value.get("error")) {
    (Some(_), None) => Some(value),
    (None, Some(error)) if error["code"].is_i64() && error["message"].is_string() => Some(value),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_native_registration_is_opaque_and_cannot_bind_a_second_session() {
    let port = 32421;
    let token = "a".repeat(64);
    let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let coordinator = CoordinatorMcp::new(CoordinatorToolEndpoint {
      port,
      token: token.clone(),
      certificate_der: certificate.cert.der().to_vec(),
    })
    .unwrap();
    let registration = serde_json::to_value(coordinator.begin_binding().unwrap()).unwrap();
    assert_eq!(registration["name"], "swarm");
    assert_eq!(registration.as_object().unwrap().len(), 2);
    assert!(uuid::Uuid::parse_str(registration["serverId"].as_str().unwrap()).is_ok());
    assert!(!registration.to_string().contains(&token));
    assert!(coordinator.begin_binding().is_err());
  }

  #[test]
  fn coordinator_callbacks_require_valid_requests_and_keep_the_nested_identity() {
    assert!(valid_request(
      &json!({"jsonrpc":"2.0","id":0,"method":"tools/call","params":{"name":"project_status"}})
    ));
    assert!(!valid_request(&json!({"jsonrpc":"2.0","method":"tools/call"})));
    assert!(!valid_request(
      &json!({"jsonrpc":"2.0","id":0,"method":"resources/read"})
    ));
    assert!(valid_request(
      &json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    ));
    assert_eq!(decode_reply(None, b"null"), Some(Value::Null));
    assert_eq!(decode_reply(None, b""), Some(Value::Null));
    assert!(decode_reply(None, br#"{"jsonrpc":"2.0","id":0,"result":{}}"#).is_none());
    assert!(decode_reply(Some(&json!(0)), br#"{"jsonrpc":"2.0","id":1,"result":{}}"#).is_none());
    let reply = json!({"jsonrpc":"2.0","id":0,"error":{"code":-32601,"message":"fallback"}});
    assert_eq!(
      decode_reply(Some(&json!(0)), &serde_json::to_vec(&reply).unwrap()),
      Some(reply)
    );
  }
}
