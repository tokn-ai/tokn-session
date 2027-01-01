//! A local enrollment receipt opts this connector into the private Hub's
//! device directory. The tunnel alone cannot change the source of trust.
use crate::{
  connector::{ConnectorConfig, load_key},
  onboarding::{canonical_hub, read_optional, save_configuration},
  protocol,
  secure::{NoiseIdentity, decode_public_key},
};
use ed25519_dalek::{Signature, Signer, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::{path::Path, time::Duration};
use tokn_hub_client_core::address::{parse_machine_address, validate_machine_name};
use url::Url;
use zeroize::{Zeroize, Zeroizing};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Enrollment {
  pub host_id: String,
  pub public_key: String,
  pub host_public_key: String,
  pub name: String,
  pub machine_name: String,
  pub allow_control: bool,
  pub code: String,
  signature: String,
}

impl Drop for Enrollment {
  fn drop(&mut self) {
    self.code.zeroize()
  }
}

impl Enrollment {
  fn proof(&self, hub: &str) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(
      serde_json::to_vec(&(
        "tokn-hub-private-host-v1",
        hub,
        &self.host_id,
        &self.public_key,
        &self.host_public_key,
        &self.machine_name,
        &self.name,
        self.allow_control,
        &self.code,
      ))
      .expect("serialize private host enrollment"),
    )
  }

  pub(crate) fn verify(&self, hub: &str) -> Result<Membership, String> {
    let membership = Membership {
      hub_origin: hub.into(),
      host_id: self.host_id.clone(),
      host_public_key: self.host_public_key.clone(),
      machine_address: format!("private:{}", self.machine_name),
    };
    membership.validate(&self.host_id)?;
    validate_machine_name(&self.name)?;
    let key = VerifyingKey::from_bytes(&decode_public_key(&self.public_key)?).map_err(|_| "Invalid host key")?;
    let signature =
      Signature::from_slice(&protocol::decode(&self.signature, 64)?).map_err(|_| "Invalid host signature")?;
    key
      .verify_strict(&self.proof(hub), &signature)
      .map_err(|_| "Invalid host enrollment proof")?;
    Ok(membership)
  }
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Membership {
  pub hub_origin: String,
  pub host_id: String,
  pub host_public_key: String,
  pub machine_address: String,
}

impl Membership {
  pub(crate) fn validate(&self, host_id: &str) -> Result<(), String> {
    if self.host_id != host_id
      || !protocol::valid_host_uuid(host_id)
      || parse_machine_address(&self.machine_address).is_err()
    {
      return Err("Invalid private Hub assignment".into());
    }
    crate::secure::decode_noise_public_key(&self.host_public_key)?;
    Ok(())
  }
}

pub(crate) const RECEIPT: &str = "host-enrollment.json";

pub fn saved_address(state_dir: &Path, hub_url: &str, host_id: &str) -> Result<Option<String>, String> {
  Ok(read_assignment(state_dir, hub_url, host_id)?.map(|saved| saved.machine_address))
}

pub(crate) fn read_assignment(state_dir: &Path, hub_url: &str, host_id: &str) -> Result<Option<Membership>, String> {
  let Some(saved) = read_optional::<Membership>(&state_dir.join(RECEIPT))? else {
    return Ok(None);
  };
  let hub = canonical_hub(&Url::parse(hub_url).map_err(|_| "Invalid saved Hub URL")?)?;
  if saved.hub_origin != hub {
    return Err("This machine is enrolled with a different Hub. Use a separate state directory.".into());
  }
  saved.validate(host_id)?;
  Ok(Some(saved))
}

/// Use an owner-issued, single-use code. Only the assignment is persisted.
pub async fn enroll(config: &ConnectorConfig, machine_name: &str, code: &str) -> Result<String, String> {
  config.validate()?;
  parse_machine_address(&format!("private:{machine_name}"))?;
  let path = config.host.state_file.with_file_name(RECEIPT);
  let hub = canonical_hub(&config.hub_url)?;
  let key_file = config.key_file.clone();
  let noise_file = config.host.noise_key_file.clone();
  let (key, noise) = tokio::task::spawn_blocking(move || -> Result<_, String> {
    Ok((load_key(&key_file)?, NoiseIdentity::load(&noise_file)?.public_key()))
  })
  .await
  .map_err(|_| "Could not load host identity")??;
  let mut request = Enrollment {
    host_id: config.host.host_id.clone(),
    public_key: protocol::encode(key.verifying_key().as_bytes()),
    host_public_key: noise,
    name: config.name.clone(),
    machine_name: machine_name.into(),
    allow_control: config.allow_control,
    code: code.trim().into(),
    signature: String::new(),
  };
  request.signature = protocol::encode(&key.sign(&request.proof(&hub)).to_bytes());
  let expected = request.verify(&hub)?;
  let mut client = reqwest::Client::builder()
    .no_proxy()
    .redirect(reqwest::redirect::Policy::none())
    .retry(reqwest::retry::never())
    .connect_timeout(Duration::from_secs(5))
    .timeout(Duration::from_secs(12));
  if let Some(ip) = config.hub_ip {
    let name = config.hub_url.domain().ok_or("Expected a named Hub")?;
    let port = config.hub_url.port_or_known_default().unwrap_or(443);
    client = client.resolve(name, (ip, port).into());
  }
  let client = client.build().map_err(|_| "Could not prepare host enrollment")?;
  let response = client
    .post(format!("{hub}hub/v1/private/enroll"))
    .header(reqwest::header::CONTENT_TYPE, "application/json")
    .body(serde_json::to_vec(&request).map_err(|_| "Could not encode host enrollment")?)
    .send()
    .await
    .map_err(|_| "Could not contact the private Hub")?;
  let assignment: Membership = bounded_json(response).await?;
  if assignment != expected {
    return Err("Hub returned a different machine assignment".into());
  }
  tokio::task::spawn_blocking(move || save_configuration(&path, &assignment))
    .await
    .map_err(|_| "Could not save machine assignment")??;
  Ok(expected.machine_address)
}

async fn bounded_json(mut response: reqwest::Response) -> Result<Membership, String> {
  let status = response.status();
  let mut bytes = Zeroizing::new(Vec::new());
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|_| "Could not read Hub enrollment response")?
  {
    if bytes.len() + chunk.len() > 4096 {
      return Err("Hub enrollment response is too large".into());
    }
    bytes.extend_from_slice(&chunk);
  }
  if !status.is_success() {
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let message = value
      .get("error")
      .and_then(serde_json::Value::as_str)
      .filter(|message| message.len() <= 256 && !message.chars().any(char::is_control));
    return Err(
      message
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Hub enrollment request failed ({status})")),
    );
  }
  serde_json::from_slice(&bytes).map_err(|_| "Hub returned an invalid enrollment response".into())
}
