//! Persisted native device identity, per-Hub host pins, and remembered selection.
use crate::persistence::{lock, read_optional, read_required, write_atomic};
use serde::{Deserialize, Serialize};
use std::{
  collections::BTreeMap,
  path::{Path, PathBuf},
};
use tokn_hub_client_core::secure::{decode_noise_public_key, decode_public_key};
use url::Url;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SavedHost {
  pub host_id: String,
  pub host_public_key: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HubHosts {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  private_token: Option<String>,
  hosts: Vec<SavedHost>,
  selected_host: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientHosts {
  version: u8,
  client_id: String,
  hubs: BTreeMap<String, HubHosts>,
}

#[derive(Clone)]
pub struct ClientStore {
  state_dir: PathBuf,
  hub: String,
}

impl ClientStore {
  pub fn load_or_create(state_dir: &Path, hub: &Url) -> Result<Self, String> {
    let store = Self {
      state_dir: state_dir.into(),
      hub: canonical_hub(hub)?,
    };
    let path = store.path();
    let _lock = lock(&path)?;
    match read_optional::<ClientHosts>(&path)? {
      Some(state) => {
        validate_client_state(&state)?;
        if !store.identity_file().is_file() {
          return Err("Saved client identity is missing; restore its key before reconnecting".into());
        }
      }
      None => {
        if store.identity_file().try_exists().map_err(|e| e.to_string())? {
          return Err(
            "Saved host pins are missing for an existing client identity; restore client-hosts.json before connecting"
              .into(),
          );
        }
        tokn_hub_client_core::secure::NoiseIdentity::load_or_create(&store.identity_file())?;
        write_atomic(
          &path,
          &ClientHosts {
            version: 1,
            client_id: Uuid::new_v4().to_string(),
            hubs: BTreeMap::new(),
          },
        )?;
      }
    }
    Ok(store)
  }

  fn path(&self) -> PathBuf {
    self.state_dir.join("client-hosts.json")
  }

  pub fn identity_file(&self) -> PathBuf {
    self.state_dir.join("client-noise.key")
  }

  fn read(&self) -> Result<ClientHosts, String> {
    let state = read_required(&self.path())?;
    validate_client_state(&state)?;
    Ok(state)
  }

  pub fn hosts(&self) -> Result<Vec<SavedHost>, String> {
    Ok(
      self
        .read()?
        .hubs
        .get(&self.hub)
        .map(|hub| hub.hosts.clone())
        .unwrap_or_default(),
    )
  }

  pub(crate) fn private_token(&self) -> Result<Option<zeroize::Zeroizing<String>>, String> {
    Ok(
      self
        .read()?
        .hubs
        .remove(&self.hub)
        .and_then(|hub| hub.private_token)
        .map(zeroize::Zeroizing::new),
    )
  }

  // Keep existing pins even when a directory update omits a machine. A
  // response from a request racing with "forget" cannot restore a credential.
  pub(crate) fn update_private(
    &self,
    previous: Option<&str>,
    token: Option<&str>,
    roster: Option<&tokn_hub_client_core::private::Roster>,
  ) -> Result<(), String> {
    let path = self.path();
    let _lock = lock(&path)?;
    let mut state = self.read()?;
    let hub = state.hubs.entry(self.hub.clone()).or_default();
    if hub.private_token.as_deref() != previous {
      return Err("Private device access changed. Refresh the Hub.".into());
    }
    let mut changed = previous != token;
    if hub
      .selected_host
      .as_ref()
      .is_some_and(|id| !roster.is_some_and(|r| r.machines.iter().any(|m| &m.host_id == id)))
    {
      hub.selected_host = None;
      changed = true;
    }
    hub.private_token = token.map(str::to_owned);
    if let Some(roster) = roster {
      roster.validate()?;
      for machine in &roster.machines {
        if let Some(existing) = hub.hosts.iter().find(|h| h.host_id == machine.host_id) {
          if existing.host_public_key != machine.host_public_key {
            return Err("Host identity changed. The saved key was preserved.".into());
          }
          continue;
        }
        // The current roster provides display metadata. A reused display
        // name never transfers trust from one machine identity to another.
        hub.hosts.push(SavedHost {
          host_id: machine.host_id.clone(),
          host_public_key: machine.host_public_key.clone(),
        });
        changed = true;
      }
    }
    if changed {
      validate_client_state(&state)?;
      write_atomic(&path, &state)?;
    }
    Ok(())
  }

  pub fn selected_host(&self) -> Result<Option<String>, String> {
    Ok(
      self
        .read()?
        .hubs
        .get(&self.hub)
        .and_then(|hub| hub.selected_host.clone()),
    )
  }

  pub fn select_host(&self, host_id: &str) -> Result<(), String> {
    let path = self.path();
    let _lock = lock(&path)?;
    let mut state = self.read()?;
    let hub = state
      .hubs
      .get_mut(&self.hub)
      .ok_or("This device has no Hub enrollment")?;
    if hub.private_token.is_none() || !hub.hosts.iter().any(|host| host.host_id == host_id) {
      return Err("This machine is not available on this Hub".into());
    }
    hub.selected_host = Some(host_id.into());
    write_atomic(&path, &state)
  }
}

fn validate_client_state(state: &ClientHosts) -> Result<(), String> {
  if state.version != 1 || state.hubs.len() > 32 {
    return Err("Invalid saved client configuration".into());
  }
  validate_uuid(&state.client_id)?;
  for hub in state.hubs.values() {
    if let Some(token) = &hub.private_token {
      decode_public_key(token).map_err(|_| "Invalid saved Hub device credential")?;
    }
    // Preserve pins for revoked machines up to the Hub registration limit.
    if hub.hosts.len() > tokn_hub_client_core::private::MAX_MACHINE_PINS {
      return Err("Too many saved hosts".into());
    }
    let mut ids = std::collections::HashSet::new();
    for host in &hub.hosts {
      validate_uuid(&host.host_id)?;
      decode_noise_public_key(&host.host_public_key)?;
      if !ids.insert(&host.host_id) {
        return Err("Duplicate saved host identity".into());
      }
    }
    if hub
      .selected_host
      .as_ref()
      .is_some_and(|selected| !ids.contains(selected))
    {
      return Err("Selected host has no saved identity".into());
    }
  }
  Ok(())
}

pub fn validate_uuid(value: &str) -> Result<(), String> {
  let uuid = Uuid::parse_str(value).map_err(|_| "Host ID must be a UUID")?;
  if uuid.is_nil() || uuid.to_string() != value {
    return Err("Host ID must be a canonical nonzero UUID".into());
  }
  Ok(())
}

pub fn canonical_hub(hub: &Url) -> Result<String, String> {
  if !hub.username().is_empty()
    || hub.password().is_some()
    || hub.query().is_some()
    || hub.fragment().is_some()
    || hub.path() != "/"
    || hub.host_str().is_none()
  {
    return Err("Hub URL must be an origin without credentials, paths, queries, or fragments".into());
  }
  let mut result = hub.clone();
  match hub.scheme() {
    "https" | "wss" => result.set_scheme("https").map_err(|_| "Invalid Hub origin")?,
    "http" | "ws" => result.set_scheme("http").map_err(|_| "Invalid Hub origin")?,
    _ => return Err("Hub URL must use HTTPS (or explicit loopback HTTP for development)".into()),
  }
  Ok(result.to_string())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;
  use tokn_hub_client_core::secure::NoiseIdentity;

  #[test]
  fn private_directory_pins_survive_omissions_and_a_late_refresh_cannot_undo_forget() {
    use tokn_hub_client_core::private::{Machine, Roster};
    let directory = tempfile::tempdir().unwrap();
    let hub = Url::parse("https://hub.example").unwrap();
    let store = ClientStore::load_or_create(directory.path(), &hub).unwrap();
    let token = NoiseIdentity::generate().unwrap().public_key();
    let machine = Machine {
      host_id: Uuid::new_v4().to_string(),
      host_public_key: NoiseIdentity::generate().unwrap().public_key(),
      machine_address: "private:studio".into(),
      name: "Studio".into(),
    };
    let mut roster = Roster {
      device_id: Uuid::new_v4().to_string(),
      device_name: "Viewer".into(),
      machines: vec![machine.clone()],
    };
    store.update_private(None, Some(&token), Some(&roster)).unwrap();
    let other = ClientStore::load_or_create(directory.path(), &hub).unwrap();
    roster.machines.clear();
    other.update_private(Some(&token), Some(&token), Some(&roster)).unwrap();
    roster.machines.push(Machine {
      host_public_key: NoiseIdentity::generate().unwrap().public_key(),
      ..machine.clone()
    });
    assert!(store.update_private(Some(&token), Some(&token), Some(&roster)).is_err());
    assert_eq!(other.hosts().unwrap()[0].host_public_key, machine.host_public_key);
    other.update_private(Some(&token), None, None).unwrap();
    roster.machines[0] = machine;
    assert!(store.update_private(Some(&token), Some(&token), Some(&roster)).is_err());
    assert!(store.private_token().unwrap().is_none());
  }

  #[tokio::test]
  async fn native_manager_never_replaces_damaged_or_partial_device_state() {
    use crate::RemoteManager;

    let directory = tempfile::tempdir().unwrap();
    let hub = "https://hub.example";
    let manager = RemoteManager::new(directory.path().to_owned());
    let initial = manager.status(hub).await.unwrap();
    let key = directory.path().join("client-noise.key");
    let pins = directory.path().join("client-hosts.json");
    let original_key = fs::read(&key).unwrap();
    let original_pins = fs::read(&pins).unwrap();

    let reopened = RemoteManager::new(directory.path().to_owned());
    assert_eq!(
      reopened.status(hub).await.unwrap().device_public_key,
      initial.device_public_key
    );
    fs::write(&key, b"broken identity").unwrap();
    assert!(reopened.status(hub).await.is_err());
    assert_eq!(fs::read(&key).unwrap(), b"broken identity");
    assert_eq!(fs::read(&pins).unwrap(), original_pins);

    fs::write(&key, &original_key).unwrap();
    fs::write(&pins, b"broken pins").unwrap();
    assert!(reopened.status(hub).await.is_err());
    assert_eq!(fs::read(&pins).unwrap(), b"broken pins");
    assert_eq!(fs::read(&key).unwrap(), original_key);

    fs::remove_file(&pins).unwrap();
    assert!(reopened.status(hub).await.is_err());
    assert!(!pins.exists());
    assert_eq!(fs::read(&key).unwrap(), original_key);
    fs::write(&pins, &original_pins).unwrap();
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      fs::set_permissions(&pins, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::remove_file(&key).unwrap();
    assert!(reopened.status(hub).await.is_err());
    assert!(!key.exists());
    assert_eq!(fs::read(&pins).unwrap(), original_pins);
  }
}
