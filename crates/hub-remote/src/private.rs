//! Private Hub discovery. Device credentials stay on this side of the UI bridge.
use crate::{
  RemoteManager,
  directory::{directory_client, request_body},
};
use reqwest::{StatusCode, header::CONTENT_TYPE};
use std::time::Duration;
use tokn_hub_client_core::private::{Access, DeviceRequest, MAX_RESPONSE, NATIVE_PATH, NativeReply};
use zeroize::Zeroizing;

const TIMEOUT: Duration = Duration::from_secs(12);

impl RemoteManager {
  /// Close sessions immediately when this device loses access to a machine.
  async fn close_missing(&self, origin: &str, roster: Option<&tokn_hub_client_core::private::Roster>) {
    let prefix = format!("{origin}/machines/");
    let stale: Vec<_> = self
      .connections
      .lock()
      .await
      .values()
      .filter_map(|connection| {
        let info = &connection.info;
        let current = roster.is_some_and(|roster| {
          roster
            .machines
            .iter()
            .any(|m| m.host_id == info.host_id && m.host_public_key == info.host_public_key)
        });
        (info.endpoint.starts_with(&prefix) && !current).then(|| info.connection_id.clone())
      })
      .collect();
    for id in stale {
      self.close(&id).await;
    }
  }

  pub async fn private_access(
    &self,
    hub_url: &str,
    code: Option<String>,
    name: Option<String>,
    forget: bool,
  ) -> Result<Access, String> {
    let (mut hub, store, identity) = self.stored(hub_url).await?;
    let origin = hub.origin().ascii_serialization();
    let request = DeviceRequest {
      public_key: identity.public_key(),
      code,
      name,
    };
    let token = store.private_token()?;
    let previous = token.as_ref().map(|t| t.as_str());
    let unpaired = Access { roster: None };
    if previous.is_none() {
      if request.code.is_none() || forget {
        self.close_missing(&origin, None).await;
        return Ok(unpaired);
      }
    } else if request.code.is_some() {
      return Err("This device already has a private Hub credential".into());
    }
    hub.set_path(if forget {
      "/hub/v1/private/native/forget"
    } else {
      NATIVE_PATH
    });
    let mut http = directory_client()?.post(hub);
    if let Some(token) = previous {
      http = http.bearer_auth(token);
    }
    if forget {
      let response = http
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|_| "Could not reach the private Hub")?;
      if response.status() != StatusCode::NO_CONTENT {
        return Err("Could not forget this device on the private Hub".into());
      }
      store.update_private(previous, None, None)?;
      self.close_missing(&origin, None).await;
      return Ok(unpaired);
    }
    let http = http
      .header(CONTENT_TYPE, "application/json")
      .body(serde_json::to_vec(&request).map_err(|_| "Could not encode private Hub request")?);
    let Some(bytes) = request_body(http, MAX_RESPONSE, TIMEOUT, Some(StatusCode::UNAUTHORIZED)).await? else {
      store.update_private(previous, None, None)?;
      self.close_missing(&origin, None).await;
      return Ok(unpaired);
    };
    let bytes = Zeroizing::new(bytes);
    let reply: NativeReply = serde_json::from_slice(&bytes).map_err(|_| "Invalid private Hub response")?;
    let issued = reply.token.map(Zeroizing::new);
    if issued.is_some() != request.code.is_some() {
      return Err("Unexpected private Hub credential".into());
    }
    store.update_private(
      previous,
      issued.as_ref().map(|s| s.as_str()).or(previous),
      Some(&reply.roster),
    )?;
    self.close_missing(&origin, Some(&reply.roster)).await;
    Ok(Access {
      roster: Some(reply.roster),
    })
  }
}
