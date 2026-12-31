use crate::{connection, host};
use futures_util::lock::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use tokn_hub_client_core::{
  presence::{MAX_PRESENCE_RESPONSE, PRESENCE_VERSIONS_HEADER, PresenceRequest, PresenceResult},
  private::{Access, DeviceRequest, MAX_RESPONSE, NATIVE_PATH, NativeReply},
  protocol,
  secure::{NoiseIdentity, decode_noise_public_key, decode_public_key},
};
use url::Url;
use zeroize::Zeroize;
use zeroize::Zeroizing;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedHost {
  pub host_id: String,
  pub host_public_key: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  private_token: Option<String>,
  version: u8,
  identity: String,
  hosts: Vec<SavedHost>,
  selected_host_id: Option<String>,
}
pub struct Store {
  pub hub: Url,
  pub identity: NoiseIdentity,
  saved: RefCell<Saved>,
}
thread_local! {
  static STORES:RefCell<BTreeMap<String,Rc<Store>>>=RefCell::new(BTreeMap::new());
  static GATE:Rc<Mutex<()>>=Rc::new(Mutex::new(()));
}
pub fn canonical_hub(value: &str) -> Result<Url, String> {
  if value.len() > 4096 {
    return Err("Hub address is too long".into());
  }
  let url = Url::parse(value.trim()).map_err(|_| "Enter a valid Hub URL")?;
  let local = match url.host() {
    Some(url::Host::Domain("localhost")) => true,
    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
    _ => false,
  };
  if url.path() != "/"
    || !url.username().is_empty()
    || url.password().is_some()
    || url.query().is_some()
    || url.fragment().is_some()
    || !(url.scheme() == "https" || url.scheme() == "http" && local)
    || url.port() == Some(0)
  {
    return Err("Hub must be an HTTPS origin; HTTP is available only on loopback".into());
  }
  Ok(url)
}
pub fn endpoint(hub: &Url, id: &str) -> Result<String, String> {
  if !protocol::valid_host_uuid(id) {
    return Err("Enter a canonical machine UUID".into());
  }
  let mut url = hub.clone();
  url
    .set_scheme(if hub.scheme() == "https" { "wss" } else { "ws" })
    .map_err(|_| "Invalid Hub scheme")?;
  url.set_path(&format!("/hub/v1/secure/{id}"));
  Ok(url.into())
}
fn key(hub: &Url) -> String {
  format!("viewer-{:x}", Sha256::digest(hub.as_str().as_bytes()))
}
pub async fn load(value: &str) -> Result<Rc<Store>, String> {
  let hub = canonical_hub(value)?;
  let gate = GATE.with(Clone::clone);
  let _guard = gate.lock().await;
  if let Some(store) = STORES.with(|stores| stores.borrow().get(hub.as_str()).cloned()) {
    return Ok(store);
  }
  if STORES.with(|stores| stores.borrow().len()) >= 16 {
    return Err("Saved Hub limit reached".into());
  }
  let value: Value = host::call("secrets.get", json!({"key":key(&hub)})).await?;
  let saved = match value.get("value") {
    Some(Value::String(secret)) => {
      let raw = Zeroizing::new(secret.clone());
      if raw.len() > 16 * 1024 {
        return Err("Saved device trust exceeds its limit".into());
      }
      serde_json::from_str::<Saved>(&raw).map_err(|_| "Saved device trust is invalid; it was not replaced")?
    }
    Some(Value::Null) => {
      let identity = NoiseIdentity::from_secret(host::entropy().await?)?;
      let saved = Saved {
        private_token: None,
        version: 1,
        identity: identity.export_secret(),
        hosts: Vec::new(),
        selected_host_id: None,
      };
      save(&hub, &saved).await?;
      saved
    }
    _ => return Err("Invalid secure storage response".into()),
  };
  validate(&saved)?;
  let identity = NoiseIdentity::import_secret(&saved.identity)?;
  let store = Rc::new(Store {
    hub: hub.clone(),
    identity,
    saved: RefCell::new(saved),
  });
  STORES.with(|stores| stores.borrow_mut().insert(hub.into(), store.clone()));
  Ok(store)
}
fn validate(saved: &Saved) -> Result<(), String> {
  if let Some(token) = &saved.private_token {
    decode_public_key(token).map_err(|_| "Invalid saved private device credential")?;
  }
  if saved.version != 1 || saved.hosts.len() > tokn_hub_client_core::private::MAX_MACHINES {
    return Err("Saved device trust is invalid".into());
  }
  let mut ids = std::collections::BTreeSet::new();
  for host in &saved.hosts {
    if !protocol::valid_host_uuid(&host.host_id) || !ids.insert(&host.host_id) {
      return Err("Saved machine identity is invalid".into());
    }
    decode_noise_public_key(&host.host_public_key)?;
  }
  if saved.selected_host_id.as_ref().is_some_and(|id| !ids.contains(id)) {
    return Err("Saved selected machine is invalid".into());
  }
  Ok(())
}
async fn save(hub: &Url, saved: &Saved) -> Result<(), String> {
  validate(saved)?;
  let encoded = Zeroizing::new(serde_json::to_string(saved).map_err(|_| "Could not encode device trust")?);
  if encoded.len() > 16 * 1024 {
    return Err("Saved device trust exceeds its limit".into());
  }
  host::call::<Value>("secrets.set", json!({"key":key(hub),"value":encoded.as_str()}))
    .await
    .map(|_| ())
}
impl Store {
  pub fn hosts(&self) -> Vec<SavedHost> {
    self.saved.borrow().hosts.clone()
  }
  pub fn selected(&self) -> Option<String> {
    self.saved.borrow().selected_host_id.clone()
  }
  pub async fn select(&self, id: &str) -> Result<(), String> {
    let gate = GATE.with(Clone::clone);
    let _guard = gate.lock().await;
    let mut saved = self.saved.borrow().clone();
    if saved.private_token.is_none() {
      return Err("The Hub no longer trusts this viewer".into());
    }
    saved.selected_host_id = Some(id.into());
    save(&self.hub, &saved).await?;
    *self.saved.borrow_mut() = saved;
    Ok(())
  }
}

#[derive(Deserialize)]
struct HttpHeader {
  name: String,
  value: String,
}

#[derive(Deserialize)]
struct HttpResponse {
  status: u16,
  headers: Vec<HttpHeader>,
  body: Vec<u8>,
}

impl HttpResponse {
  fn json<T: DeserializeOwned>(&self, maximum: usize) -> Result<T, String> {
    if self.status != 200 {
      return Err(format!("Unexpected Hub response (HTTP {})", self.status));
    }
    let json_type = self.headers.iter().any(|header| {
      header.name.eq_ignore_ascii_case("content-type")
        && header
          .value
          .split(';')
          .next()
          .is_some_and(|mime| mime.trim() == "application/json")
    });
    if !json_type || self.body.len() > maximum {
      return Err("Hub returned an unsupported or too large device response".into());
    }
    serde_json::from_slice(&self.body).map_err(|_| "Hub returned an invalid device response".into())
  }
}

impl Drop for HttpResponse {
  fn drop(&mut self) {
    self.body.zeroize();
  }
}

async fn post_device(hub: &Url, path: &str, body: &DeviceRequest, token: Option<&str>) -> Result<HttpResponse, String> {
  let mut url = hub.clone();
  url.set_path(path);
  let mut headers = vec![
    json!({"name":"Accept","value":"application/json"}),
    json!({"name":"Content-Type","value":"application/json"}),
  ];
  if let Some(token) = token {
    headers.push(json!({"name":"Authorization","value":format!("Bearer {token}")}));
  }
  let body = serde_json::to_vec(body).map_err(|_| "Could not encode the device request")?;
  host::call(
    "http.request",
    json!({
      "url":url.as_str(),"method":"POST","headers":headers,"body":body,"timeout_ms":10000
    }),
  )
  .await
  .map_err(|_| "Could not reach the Hub".into())
}

pub async fn private_access(params: Value) -> Result<Value, String> {
  let store = load(host::string(&params, "hub_url")?).await?;
  Ok(json!(refresh_access(&store, &params).await?))
}

pub async fn refresh_access(store: &Store, params: &Value) -> Result<Access, String> {
  let input = DeviceRequest {
    public_key: store.identity.public_key(),
    code: params.get("code").and_then(Value::as_str).map(str::to_owned),
    name: params.get("name").and_then(Value::as_str).map(str::to_owned),
  };
  let forget = params["forget"].as_bool().unwrap_or(false);
  let previous = store.saved.borrow().private_token.clone().map(Zeroizing::new);
  let token = previous.as_ref().map(|v| v.as_str());
  let unpaired = Access { roster: None };
  if token.is_none() {
    if forget || input.code.is_none() {
      return Ok(unpaired);
    }
  } else if input.code.is_some() {
    return Err("This device already has a private Hub credential".into());
  }
  let path = if forget {
    "/hub/v1/private/native/forget"
  } else {
    NATIVE_PATH
  };
  let response = post_device(&store.hub, path, &input, token).await?;
  let reply = match response.status {
    204 if forget => None,
    401 if !forget => None,
    403 => return Err("Invalid or expired code. Ask the Hub owner for a new code.".into()),
    200 if !forget => Some(response.json::<NativeReply>(MAX_RESPONSE)?),
    _ => return Err("Could not update private Hub access".into()),
  };
  let gate = GATE.with(Clone::clone);
  let _guard = gate.lock().await;
  let mut saved = store.saved.borrow().clone();
  if saved.private_token.as_deref() != token {
    return Err("Private device access changed. Refresh the Hub.".into());
  }
  let Some(reply) = reply else {
    saved.private_token = None;
    saved.selected_host_id = None;
    save(&store.hub, &saved).await?;
    store.saved.replace(saved);
    drop(_guard);
    connection::close_missing(store.hub.as_str(), None).await;
    return Ok(unpaired);
  };
  reply.roster.validate()?;
  if reply.token.is_some() != input.code.is_some() {
    return Err("Unexpected Hub credential".into());
  }
  let mut changed = reply.token.is_some();
  if saved
    .selected_host_id
    .as_ref()
    .is_some_and(|id| !reply.roster.machines.iter().any(|m| &m.host_id == id))
  {
    saved.selected_host_id = None;
    changed = true;
  }
  if reply.token.is_some() {
    saved.private_token = reply.token;
  }
  for machine in &reply.roster.machines {
    if let Some(pin) = saved.hosts.iter().find(|h| h.host_id == machine.host_id) {
      if pin.host_public_key != machine.host_public_key {
        return Err("Host identity changed. The saved key was preserved.".into());
      }
      continue;
    }
    saved.hosts.push(SavedHost {
      host_id: machine.host_id.clone(),
      host_public_key: machine.host_public_key.clone(),
    });
    changed = true;
  }
  if changed {
    save(&store.hub, &saved).await?;
    store.saved.replace(saved);
  }

  drop(_guard);
  connection::close_missing(store.hub.as_str(), Some(&reply.roster)).await;
  Ok(Access {
    roster: Some(reply.roster),
  })
}

pub async fn status(hub: &str) -> Result<Value, String> {
  let store = load(hub).await?;
  Ok(
    json!({"hub_url":store.hub.origin().ascii_serialization(),"device_public_key":store.identity.public_key(),"hosts":store.hosts(),"selected_host_id":store.selected()}),
  )
}

pub async fn presence(params: Value) -> Result<Value, String> {
  let request = presence_request(&params)?;
  let mut endpoint = canonical_hub(host::string(&params, "hub_url")?)?;
  if request.host_ids.is_empty() {
    return Ok(json!({"machines":[]}));
  }
  endpoint.set_path("/hub/v1/presence");
  let body = serde_json::to_vec(&request).map_err(|_| "Could not encode Hub presence request")?;
  let response: Value = host::call(
    "http.request",
    json!({
      "url": endpoint.as_str(),
      "method": "POST",
      "headers": [
        {"name": "Content-Type", "value": "application/json"},
        {"name": "Accept", "value": "application/json"},
        {"name": PRESENCE_VERSIONS_HEADER, "value": "1"},
      ],
      "body": body,
      "timeout_ms": 10000,
    }),
  )
  .await?;
  let bytes = directory_body(response, MAX_PRESENCE_RESPONSE)?;
  let result: PresenceResult = serde_json::from_slice(&bytes).map_err(|_| "Invalid Hub presence metadata")?;
  result.validate_for(&request.host_ids)?;
  serde_json::to_value(result).map_err(|_| "Invalid Hub presence metadata".into())
}

fn presence_request(params: &Value) -> Result<PresenceRequest, String> {
  let host_ids = params.get("host_ids").ok_or("Missing host_ids")?;
  let request = PresenceRequest {
    host_ids: serde_json::from_value(host_ids.clone()).map_err(|_| "Invalid presence host_ids")?,
  };
  request.validate()?;
  Ok(request)
}

fn directory_body(mut response: Value, maximum: usize) -> Result<Vec<u8>, String> {
  if response["status"] != 200 {
    return Err("Could not load machine directory through the Hub".into());
  }
  let body = response.get_mut("body").ok_or("Missing Hub directory response body")?;
  if !body.as_array().is_some_and(|bytes| bytes.len() <= maximum) {
    return Err("Hub directory response exceeds its size limit".into());
  }
  serde_json::from_value(body.take()).map_err(|_| "Invalid Hub directory response".into())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn presence_parameters_require_a_bounded_unique_list_of_canonical_machine_ids() {
    let host_id = "550e8400-e29b-41d4-a716-446655440000";
    assert_eq!(
      presence_request(&json!({"host_ids":[host_id]})).unwrap().host_ids,
      [host_id]
    );
    assert!(presence_request(&json!({"host_ids":[]})).unwrap().host_ids.is_empty());
    for params in [
      json!({}),
      json!({"host_ids":"not an array"}),
      json!({"host_ids":["invalid"]}),
      json!({"host_ids":[host_id,host_id]}),
      json!({"host_ids":vec![host_id;129]}),
    ] {
      assert!(presence_request(&params).is_err());
    }
  }

  #[test]
  fn hub_origin_never_accepts_embedded_trust_or_remote_plaintext() {
    assert!(canonical_hub("https://hub.example").is_ok());
    assert!(canonical_hub("http://127.0.0.1:8080").is_ok());
    for value in [
      "http://hub.example",
      "https://user@hub.example",
      "https://hub.example/path",
      "https://hub.example?secret=x",
    ] {
      assert!(canonical_hub(value).is_err());
    }
  }

  #[test]
  fn directory_bodies_are_bounded_before_decoding_bytes() {
    assert_eq!(
      directory_body(json!({"status":200,"body":[123,125]}), 2).unwrap(),
      b"{}"
    );
    assert!(directory_body(json!({"status":200,"body":[123,125]}), 1).is_err());
    assert!(directory_body(json!({"status":200,"body":[256]}), 1).is_err());
    assert!(directory_body(json!({"status":302,"body":[]}), 2).is_err());
  }
}
