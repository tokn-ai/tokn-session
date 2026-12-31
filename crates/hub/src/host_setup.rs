//! Prepare connector keys and local policy. Enrollment is a separate, one-use operation.
use crate::{
  connector::{self, ConnectorConfig, HostIdentityConfig},
  onboarding::{self, HostProfile},
  secure::NoiseIdentity,
};
use std::path::PathBuf;
use url::Url;

pub struct PreparedHost {
  pub config: ConnectorConfig,
  pub machine_address: Option<String>,
}

/// Suggest a canonical address suffix from a display name and saved machine identity.
pub fn suggest_machine_name(name: &str, host_id: &str) -> String {
  let mut slug = String::new();
  for character in name.chars() {
    if slug.len() == 63 {
      break;
    }
    if character.is_ascii_alphanumeric() {
      slug.push(character.to_ascii_lowercase());
    } else if !slug.is_empty() && !slug.ends_with('-') {
      slug.push('-');
    }
  }
  let slug = slug.trim_end_matches('-');
  if !slug.is_empty() {
    return slug.into();
  }
  let suffix: String = host_id.chars().filter(char::is_ascii_alphanumeric).take(8).collect();
  format!("computer-{suffix}").trim_end_matches('-').into()
}

pub struct HostOptions {
  pub hub: Option<Url>,
  pub name: Option<String>,
  pub viewer_url: Option<Url>,
  pub state_dir: PathBuf,
  pub viewer_token: Option<String>,
  pub allow_control: Option<bool>,
  pub insecure_loopback: bool,
  pub ice_servers: Option<Vec<String>>,
}

pub fn prepare_host(options: HostOptions) -> Result<PreparedHost, String> {
  let profile_path = options.state_dir.join("host.json");
  let previous = HostProfile::load(&profile_path)?;
  let hub = options
    .hub
    .or_else(|| previous.as_ref().and_then(|profile| Url::parse(&profile.hub_url).ok()))
    .ok_or("First setup requires --hub https://your-hub.example")?;
  let local_url = options
    .viewer_url
    .or_else(|| {
      previous
        .as_ref()
        .and_then(|profile| Url::parse(&profile.viewer_url).ok())
    })
    .unwrap_or_else(|| Url::parse("http://127.0.0.1:5558").unwrap());
  let profile = HostProfile {
    version: 2,
    host_id: previous
      .as_ref()
      .map(|profile| profile.host_id.clone())
      .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    hub_url: onboarding::canonical_hub(&hub)?,
    name: options
      .name
      .or_else(|| previous.as_ref().map(|profile| profile.name.clone()))
      .unwrap_or_else(|| "Session host".into()),
    viewer_url: local_url.to_string(),
    allow_control: options
      .allow_control
      .unwrap_or_else(|| previous.as_ref().is_some_and(|profile| profile.allow_control)),
    insecure_loopback: options.insecure_loopback || previous.as_ref().is_some_and(|profile| profile.insecure_loopback),
    ice_servers: options.ice_servers.unwrap_or_else(|| {
      previous
        .as_ref()
        .map(|profile| profile.ice_servers.clone())
        .unwrap_or_default()
    }),
  };
  let key_file = options.state_dir.join("host-enrollment.key");
  let noise_key_file = options.state_dir.join("host-noise.key");
  let state_file = options.state_dir.join("host-access.json");
  if previous.is_none() {
    for path in [&key_file, &noise_key_file, &state_file] {
      if path.try_exists().map_err(|error| error.to_string())? {
        return Err(
          "Host configuration is missing for existing identity or access policy; restore host.json before reconnecting"
            .into(),
        );
      }
    }
  }
  let config = ConnectorConfig {
    hub_url: hub,
    local_url,
    key_file: key_file.clone(),
    name: profile.name.clone(),
    local_token: options.viewer_token,
    viewer_dispatch: None,
    hub_ip: None,
    allow_control: profile.allow_control,
    insecure_loopback: profile.insecure_loopback,
    ice_servers: profile.ice_servers.clone(),
    host: HostIdentityConfig {
      host_id: profile.host_id.clone(),
      noise_key_file: noise_key_file.clone(),
      state_file: state_file.clone(),
    },
  };
  config.validate()?;
  if previous.is_some()
    && [&key_file, &noise_key_file, &state_file]
      .iter()
      .any(|path| !path.is_file())
  {
    return Err("Saved host keys or access policy are missing; restore them before reconnecting".into());
  }
  let receipt = crate::private_host::read_assignment(&options.state_dir, &profile.hub_url, &profile.host_id)?;
  if previous.is_some() {
    onboarding::runtime_management_enabled(&state_file)?;
    connector::validate_existing_identity(&key_file)?;
    let identity = NoiseIdentity::load(&noise_key_file)?;
    if receipt
      .as_ref()
      .is_some_and(|saved| saved.host_public_key != identity.public_key())
    {
      return Err("Host encryption identity does not match Hub enrollment".into());
    }
  } else {
    connector::initialize_identity(&key_file)?;
    NoiseIdentity::load_or_create(&noise_key_file)?;
    onboarding::initialize_host_access(&state_file)?;
  }
  profile.save(&profile_path)?;
  Ok(PreparedHost {
    config,
    machine_address: receipt.map(|saved| saved.machine_address),
  })
}

/// Check the saved Hub before starting so the app cannot displace another connector.
pub async fn existing_host_online(profile: &HostProfile) -> Result<bool, String> {
  let mut url = Url::parse(&profile.hub_url).map_err(|_| "Saved Hub URL is invalid")?;
  let scheme = match url.scheme() {
    "https" => "wss",
    "http" if profile.insecure_loopback && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) => "ws",
    _ => return Err("Saved Hub requires HTTPS".into()),
  };
  url.set_scheme(scheme).map_err(|_| "Saved Hub URL is invalid")?;
  url.set_path(&format!("/hub/v1/secure/{}", profile.host_id));
  let result = tokio::time::timeout(
    std::time::Duration::from_secs(5),
    tokio_tungstenite::connect_async(url.as_str()),
  )
  .await
  .map_err(|_| "Could not check whether another connector is online: Hub check timed out")?;
  match result {
    Ok((socket, _)) => {
      drop(socket);
      Ok(true)
    }
    Err(tokio_tungstenite::tungstenite::Error::Http(response))
      if response.status().as_u16() == 404
        || (response.status().as_u16() == 502
          && response.body().as_ref().is_some_and(|body| {
            serde_json::from_slice::<serde_json::Value>(body)
              .ok()
              .is_some_and(|value| value["error"].as_str() == Some("Host is offline"))
          })) =>
    {
      Ok(false)
    }
    Err(tokio_tungstenite::tungstenite::Error::Http(response)) => Err(format!(
      "Could not check whether another connector is online: Hub returned HTTP {}. Check the saved Hub connection and retry.",
      response.status().as_u16()
    )),
    Err(_) => {
      Err("Could not check whether another connector is online. Check the saved Hub connection and retry.".into())
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use axum::{Router, extract::WebSocketUpgrade, http::StatusCode, response::IntoResponse, routing::get};
  use std::{fs, path::Path};

  #[test]
  fn suggested_names_are_canonical_for_display_labels_and_empty_transliterations() {
    for display in ["Workstation", "  My Computer!  ", "电脑", "---", &"A".repeat(200)] {
      let suggested = suggest_machine_name(display, "11111111-1111-4111-8111-111111111111");
      tokn_hub_client_core::address::parse_machine_address(&format!("private:{suggested}")).unwrap();
    }
    assert_eq!(suggest_machine_name(" My Computer ", ""), "my-computer");
    assert_eq!(
      suggest_machine_name("电脑", "11111111-1111-4111-8111-111111111111"),
      "computer-11111111"
    );
  }

  fn host_options(path: &Path) -> HostOptions {
    HostOptions {
      hub: Some(Url::parse("https://hub.example").unwrap()),
      name: Some("Test host".into()),
      viewer_url: None,
      state_dir: path.to_owned(),
      viewer_token: None,
      allow_control: None,
      insecure_loopback: false,
      ice_servers: None,
    }
  }

  #[test]
  fn setup_reuses_identity_and_local_policy_and_rejects_bad_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let first = prepare_host(host_options(directory.path())).unwrap();
    let access = &first.config.host.state_file;
    onboarding::set_runtime_management_enabled(access, true).unwrap();
    let before = fs::read(access).unwrap();
    let saved = prepare_host(host_options(directory.path())).unwrap();
    assert!(saved.machine_address.is_none());
    assert_eq!(first.config.host.host_id, saved.config.host.host_id);
    assert!(onboarding::runtime_management_enabled(access).unwrap());
    let profile_path = directory.path().join("host.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&profile_path).unwrap()).unwrap();
    json["unknown_setting"] = serde_json::json!(true);
    onboarding::save_configuration(&profile_path, &json).unwrap();
    let invalid = fs::read(&profile_path).unwrap();
    assert!(prepare_host(host_options(directory.path())).is_err());
    assert_eq!(fs::read(&profile_path).unwrap(), invalid);
    assert_eq!(fs::read(access).unwrap(), before);
  }

  #[test]
  fn a_different_hub_cannot_overwrite_an_enrolled_profile() {
    let directory = tempfile::tempdir().unwrap();
    let config = prepare_host(host_options(directory.path())).unwrap().config;
    let receipt = crate::private_host::Membership {
      hub_origin: onboarding::canonical_hub(&config.hub_url).unwrap(),
      host_id: config.host.host_id,
      host_public_key: NoiseIdentity::load(&config.host.noise_key_file).unwrap().public_key(),
      machine_address: "private:workstation".into(),
    };
    onboarding::save_configuration(&directory.path().join(crate::private_host::RECEIPT), &receipt).unwrap();
    let mut options = host_options(directory.path());
    options.hub = Some("https://other.example".parse().unwrap());
    assert!(prepare_host(options).is_err());
    let saved = prepare_host(host_options(directory.path())).unwrap();
    assert_eq!(saved.machine_address.as_deref(), Some("private:workstation"));
    assert_eq!(saved.config.hub_url, config.hub_url);
  }

  #[test]
  fn orphan_access_policy_cannot_start_with_new_host_keys() {
    let directory = tempfile::tempdir().unwrap();
    let access = directory.path().join("host-access.json");
    onboarding::initialize_host_access(&access).unwrap();
    let original = fs::read(&access).unwrap();
    let result = prepare_host(HostOptions {
      hub: Some(Url::parse("https://hub.example").unwrap()),
      name: None,
      viewer_url: None,
      state_dir: directory.path().to_owned(),
      viewer_token: None,
      allow_control: None,
      insecure_loopback: false,
      ice_servers: None,
    });
    assert!(result.err().unwrap().contains("restore host.json"));
    assert_eq!(fs::read(&access).unwrap(), original);
    assert!(!directory.path().join("host-enrollment.key").exists());
    assert!(!directory.path().join("host-noise.key").exists());
  }

  #[tokio::test]
  async fn hub_offline_response_is_distinct_from_gateway_failure() {
    use std::sync::{
      Arc,
      atomic::{AtomicBool, Ordering},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let offline = Arc::new(AtomicBool::new(true));
    let state = offline.clone();
    let router = Router::new().fallback(get(move || {
      let offline = state.load(Ordering::Acquire);
      async move {
        if offline {
          (
            StatusCode::BAD_GATEWAY,
            axum::Json(serde_json::json!({"error": "Host is offline"})),
          )
            .into_response()
        } else {
          (StatusCode::BAD_GATEWAY, "nginx upstream unavailable").into_response()
        }
      }
    }));
    let task = tokio::spawn(async move {
      axum::serve(listener, router).await.unwrap();
    });
    let profile = HostProfile {
      version: 2,
      host_id: "550e8400-e29b-41d4-a716-446655440000".into(),
      hub_url: format!("http://{address}"),
      name: "Test".into(),
      viewer_url: "http://127.0.0.1:5558".into(),
      allow_control: false,
      insecure_loopback: true,
      ice_servers: Vec::new(),
    };
    assert!(!existing_host_online(&profile).await.unwrap());
    offline.store(false, Ordering::Release);
    assert!(existing_host_online(&profile).await.unwrap_err().contains("HTTP 502"));
    task.abort();
  }
  #[tokio::test]
  async fn online_connector_is_detected_without_replacing_it() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host_id = "550e8400-e29b-41d4-a716-446655440000";
    let path = format!("/hub/v1/secure/{host_id}");
    let router = Router::new()
      .route(
        &path,
        get(|socket: WebSocketUpgrade| async move { socket.on_upgrade(|_socket| async {}).into_response() }),
      )
      .fallback(|| async { StatusCode::NOT_FOUND });
    let task = tokio::spawn(async move {
      axum::serve(listener, router).await.unwrap();
    });
    let mut profile = HostProfile {
      version: 2,
      host_id: host_id.into(),
      hub_url: format!("http://{address}"),
      name: "Test".into(),
      viewer_url: "http://127.0.0.1:5558".into(),
      allow_control: false,
      insecure_loopback: true,
      ice_servers: Vec::new(),
    };
    assert!(existing_host_online(&profile).await.unwrap());
    profile.host_id = "550e8400-e29b-41d4-a716-446655440001".into();
    assert!(!existing_host_online(&profile).await.unwrap());
    profile.insecure_loopback = false;
    assert!(existing_host_online(&profile).await.is_err());
    task.abort();
  }
}
