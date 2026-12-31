//! Passive access is a history source only. It never enters the interaction
//! coordinator, takes a session lease, or supplies a callback or Stop target.
use super::*;
use crate::model::{SessionLocator, ViewerProvider, encode_session_key};
use std::{path::Path, time::Duration};
use tokn_codex_adapter::{CliHistoryObserver, CliHistorySocket, ObservedThread, ThreadHistory};

const RETRY: Duration = Duration::from_secs(2);
const HEADER_RETRY: Duration = Duration::from_millis(500);

fn observes_shared_daemon(snapshot: &RpcRuntimeProfilesSnapshot, home: &Path) -> bool {
  matches!(
    resolver::select_profile(snapshot, Provider::Codex, home),
    Ok(None)
      | Ok(Some(RpcRuntimeProfile {
        mode: RpcRuntimeMode::CodexDaemon,
        ..
      }))
  )
}

impl RpcRuntimeManager {
  pub(crate) async fn observe_cli_history(&self) {
    loop {
      if let Some(identity) = self.observer_identity().await {
        tokio::select! {
          _ = self.follow_cli(&identity) => {}
          _ = async {
            loop {
              tokio::time::sleep(RETRY).await;
              if self.observer_identity().await.as_ref() != Some(&identity) {
                return;
              }
            }
          } => {}
        }
        self.publish_observed(BTreeMap::new());
      }
      tokio::time::sleep(RETRY).await;
    }
  }

  // A private, ambiguous or externally attached runtime setting must never
  // cause a connection to a different server. No launcher is executed here.
  async fn observer_identity(&self) -> Option<CliHistorySocket> {
    let profiles = self.0.resolver.profiles.clone();
    tokio::task::spawn_blocking(move || {
      let home = tokn_session_codex::session_source::default_codex_home()
        .ok()?
        .canonicalize()
        .ok()?;
      let socket = CliHistorySocket::discover(&home)?;
      let snapshot = profiles.snapshot().ok()?;
      observes_shared_daemon(&snapshot, &home).then_some(socket)
    })
    .await
    .ok()
    .flatten()
  }

  async fn follow_cli(&self, socket: &CliHistorySocket) {
    let Ok(mut observer) = CliHistoryObserver::connect(socket).await else {
      return;
    };
    let bound = |id: &str| {
      !self
        .native_bindings(Provider::Codex, id)
        .is_ok_and(|bindings| bindings.is_empty())
    };
    let sessions = socket.home().join("sessions");
    let mut roster = observer.next(bound).await;
    while let Ok(threads) = roster {
      let complete = self.publish_verified(&sessions, &threads).await;
      let next = observer.next(bound);
      tokio::pin!(next);
      // A thread can become active before its first header reaches disk.
      // Keep processing notifications during the short registration retry.
      if !complete {
        if let Ok(newer) = tokio::time::timeout(HEADER_RETRY, &mut next).await {
          roster = newer;
          continue;
        }
        self.publish_verified(&sessions, &threads).await;
      }
      roster = next.await;
    }
  }

  async fn publish_verified(&self, sessions: &Path, threads: &[ObservedThread]) -> bool {
    let sessions = sessions.to_owned();
    let roster = threads.to_vec();
    let verified = tokio::task::spawn_blocking(move || {
      roster
        .into_iter()
        .filter_map(|thread| {
          let key = verified_key(&sessions, &thread.path, &thread.id)?;
          Some((key, thread.history))
        })
        .collect::<BTreeMap<_, _>>()
    })
    .await
    .unwrap_or_default();
    let complete = verified.len() == threads.len();
    self.publish_observed(verified);
    complete
  }

  fn publish_observed(&self, next: BTreeMap<String, ThreadHistory>) {
    self.0.observed.send_if_modified(move |current| {
      if current.len() == next.len()
        && next.iter().all(|(key, stream)| {
          current
            .get(key)
            .is_some_and(|old| old.stream_id() == stream.stream_id())
        })
      {
        return false;
      }
      *current = next;
      true
    });
  }
}

fn verified_key(sessions: &Path, path: &Path, id: &str) -> Option<String> {
  let path = path.canonicalize().ok()?;
  if !path.starts_with(sessions) || path.extension()? != "jsonl" || !path.is_file() {
    return None;
  }
  let header = tokn_session_codex::history_header(&path).ok()?;
  if header.native()["payload"]["id"].as_str()? != id {
    return None;
  }
  encode_session_key(&SessionLocator {
    version: 1,
    provider: ViewerProvider::Codex,
    session_id: id.to_owned(),
    source_path: path,
  })
  .ok()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::model::decode_session_key;
  use std::fs;

  #[test]
  fn only_local_matching_headers_can_publish_an_observed_stream() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let sessions = root.join("sessions");
    fs::create_dir(&sessions).unwrap();
    let path = sessions.join("thread.jsonl");
    let header = r#"{"type":"session_meta","payload":{"id":"peer","cwd":"/work"}}"#;
    assert!(verified_key(&sessions, &path, "peer").is_none());
    fs::write(&path, header).unwrap();
    let key = verified_key(&sessions, &path, "peer").unwrap();
    let locator = decode_session_key(&key).unwrap();
    assert_eq!(locator.source_path, path);
    assert_eq!(locator.session_id, "peer");
    assert!(verified_key(&sessions, &path, "another").is_none());
    let other = root.join("outside.jsonl");
    fs::rename(&path, &other).unwrap();
    std::os::unix::fs::symlink(other, &path).unwrap();
    assert!(verified_key(&sessions, &path, "peer").is_none());
  }

  #[test]
  fn private_external_or_ambiguous_profiles_disable_the_shared_observer() {
    let home = Path::new("/test");
    let mut snapshot = RpcRuntimeProfilesSnapshot {
      version: 1,
      revision: 0,
      profiles: Vec::new(),
    };
    assert!(observes_shared_daemon(&snapshot, home));
    let profile = RpcRuntimeProfile {
      profile_id: "one".into(),
      name: "Shared".into(),
      provider: Provider::Codex,
      mode: RpcRuntimeMode::CodexDaemon,
      executable: None,
      arguments: vec![],
      working_directory: None,
      endpoint: None,
      environment_keys: vec![],
      credential_kind: None,
      grok_web_policy: Default::default(),
      codex_web_search_policy: Default::default(),
      codex_view_image_policy: Default::default(),
      codex_mcp_servers: vec![],
      codex_subagent_names: vec![],
      is_default: false,
    };
    snapshot.profiles.push(profile.clone());
    assert!(observes_shared_daemon(&snapshot, home));
    for mode in [RpcRuntimeMode::Managed, RpcRuntimeMode::Attached] {
      snapshot.profiles[0].mode = mode;
      assert!(!observes_shared_daemon(&snapshot, home));
    }
    snapshot.profiles.push(RpcRuntimeProfile {
      profile_id: "two".into(),
      ..profile
    });
    assert!(!observes_shared_daemon(&snapshot, home));
    snapshot.profiles[1].is_default = true;
    assert!(observes_shared_daemon(&snapshot, home));
  }
}
