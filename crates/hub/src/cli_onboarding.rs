use serde::{Deserialize, Serialize};
use std::{
  io::{BufRead, IsTerminal, Read},
  path::Path,
};
use tokn_session_hub::{
  connector::ConnectorConfig,
  host_setup::{self, HostOptions},
  onboarding::{self, HostProfile},
  private_host,
  store::Store,
};
use url::Url;
use zeroize::Zeroizing;

pub async fn prepare_enrollment(
  options: HostOptions,
  machine: Option<String>,
  read_code: bool,
  hub_ip: Option<std::net::IpAddr>,
  register_only: bool,
) -> Result<ConnectorConfig, String> {
  let prepared = host_setup::prepare_host(options)?;
  let mut config = prepared.config;
  config.hub_ip = hub_ip;
  config.validate()?;
  let address = if let Some(address) = prepared.machine_address {
    if read_code || register_only {
      return Err("This computer is already enrolled. Reconnect without an enrollment code.".into());
    }
    if machine.is_some_and(|name| format!("private:{name}") != address) {
      return Err(format!(
        "This computer is enrolled as {address}. Omit --machine to reconnect."
      ));
    }
    address
  } else {
    let name = machine.unwrap_or_else(|| host_setup::suggest_machine_name(&config.name, &config.host.host_id));
    let line = read_host_code(read_code)?;
    private_host::enroll(&config, &name, &line).await?
  };
  eprintln!("Hub machine: {address}");
  Ok(config)
}

fn read_host_code(read_code: bool) -> Result<Zeroizing<String>, String> {
  let stdin = std::io::stdin();
  if stdin.is_terminal() {
    eprint!("Paste the single-use host enrollment code from Hub administration: ");
  } else if !read_code {
    return Err("Pipe the host enrollment code to --enrollment-code-stdin".into());
  }
  let mut line = Zeroizing::new(String::new());
  stdin
    .lock()
    .take(128)
    .read_line(&mut line)
    .map_err(|_| "Could not read the host enrollment code")?;
  if line.len() >= 128 || line.trim().len() != 22 {
    return Err("Enter a host enrollment code from Hub administration".into());
  }

  Ok(line)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientProfile {
  version: u8,
  hub_url: String,
  insecure_loopback: bool,
}

fn load_client_profile(path: &Path) -> Result<Option<ClientProfile>, String> {
  let previous: Option<ClientProfile> = onboarding::read_optional(path)?;
  if previous.as_ref().is_some_and(|value| value.version != 1) {
    return Err("Unsupported client configuration version".into());
  }
  Ok(previous)
}

pub fn saved_hub_url(state_dir: &Path) -> Result<String, String> {
  let host = HostProfile::load(&state_dir.join("host.json"))?.map(|profile| profile.hub_url);
  let client = load_client_profile(&state_dir.join("client.json"))?.map(|profile| profile.hub_url);
  let server = Store::saved_public_url(&state_dir.join("state.sqlite"))?;
  let mut urls = [host, client, server].into_iter().flatten();
  let first = urls.next().ok_or("No saved Hub. Pass --hub https://hub.example.com")?;
  if urls.any(|url| url != first) {
    return Err("Multiple Hub URLs are saved. Choose one with --hub https://hub.example.com".into());
  }
  Ok(first)
}

pub fn prepare_client(state_dir: &Path, hub: Option<Url>, insecure_loopback: bool) -> Result<(Url, bool), String> {
  let path = state_dir.join("client.json");
  let previous = load_client_profile(&path)?;
  let hub = hub
    .or_else(|| previous.as_ref().and_then(|profile| Url::parse(&profile.hub_url).ok()))
    .ok_or("First setup requires --hub https://your-hub.example")?;
  let insecure_loopback = insecure_loopback || previous.as_ref().is_some_and(|profile| profile.insecure_loopback);
  let hub_url = onboarding::canonical_hub(&hub)?;
  let loopback = match hub.host() {
    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
    Some(url::Host::Domain("localhost")) => true,
    _ => false,
  };
  if !matches!(hub.scheme(), "https" | "wss") && !(insecure_loopback && loopback) {
    return Err("Hub requires HTTPS; unencrypted access requires --insecure-loopback and a loopback address".into());
  }
  onboarding::save_configuration(
    &path,
    &ClientProfile {
      version: 1,
      hub_url,
      insecure_loopback,
    },
  )?;
  Ok((hub, insecure_loopback))
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;
  fn prepare_host(options: HostOptions) -> Result<ConnectorConfig, String> {
    host_setup::prepare_host(options).map(|prepared| prepared.config)
  }
  #[test]
  fn saved_host_reconnects_without_options_and_missing_keys_do_not_reset_trust() {
    let directory = tempfile::tempdir().unwrap();
    let setup = |hub| HostOptions {
      hub,
      name: None,
      viewer_url: None,
      ice_servers: None,
      state_dir: directory.path().into(),
      viewer_token: None,
      allow_control: None,
      insecure_loopback: false,
    };
    let first = prepare_host(setup(Some(Url::parse("https://hub.example").unwrap()))).unwrap();
    let second = prepare_host(setup(None)).unwrap();
    assert_eq!(first.host.host_id, second.host.host_id);
    assert_eq!(first.hub_url, second.hub_url);
    let mut direct = setup(None);
    direct.ice_servers = Some(vec!["stun:stun.example:3478".into()]);
    assert_eq!(
      prepare_host(direct).unwrap().ice_servers,
      vec!["stun:stun.example:3478"]
    );
    assert_eq!(
      prepare_host(setup(None)).unwrap().ice_servers,
      vec!["stun:stun.example:3478"]
    );
    let mut clear = setup(None);
    clear.ice_servers = Some(Vec::new());
    assert!(prepare_host(clear).unwrap().ice_servers.is_empty());
    assert!(prepare_host(setup(None)).unwrap().ice_servers.is_empty());

    let mut enable = setup(None);
    enable.allow_control = Some(true);
    assert!(prepare_host(enable).unwrap().allow_control);
    assert!(prepare_host(setup(None)).unwrap().allow_control);
    let mut disable = setup(None);
    disable.allow_control = Some(false);
    assert!(!prepare_host(disable).unwrap().allow_control);
    assert!(!prepare_host(setup(None)).unwrap().allow_control);
    fs::remove_file(&first.host.noise_key_file).unwrap();
    assert!(prepare_host(setup(None)).is_err());
    fs::remove_file(directory.path().join("host-access.json")).unwrap();
    assert!(prepare_host(setup(None)).is_err());
    assert!(!directory.path().join("host-access.json").exists());
    fs::remove_file(directory.path().join("host.json")).unwrap();
    assert!(prepare_host(setup(Some(Url::parse("https://hub.example").unwrap()))).is_err());
  }
}
