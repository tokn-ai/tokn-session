//! Bind a connector to the current daemon's hosted endpoint. The private
//! daemon credential never enters the connector or the saved host profile.
use crate::connector::{self, ConnectorConfig, HostLease};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use tokn_session_daemon::{DaemonClient, discover};

pub async fn bind(config: &mut ConnectorConfig, client: &DaemonClient) -> Result<(), String> {
  let endpoint = client.hosted_client().await?;
  config.local_url = url::Url::parse(&format!("http://127.0.0.1:{}", endpoint.port())).map_err(|e| e.to_string())?;
  config.local_token = None;
  config.viewer_dispatch = Some(Arc::new(move |method, path, body| {
    let endpoint = endpoint.clone();
    Box::pin(async move { endpoint.request(method, &path, body).await })
  }));
  Ok(())
}

const POLL: Duration = Duration::from_secs(2);

/// The command-line connector has no Desktop lifecycle notifications. Follow
/// the authenticated registry, retiring all channels when the daemon changes.
pub async fn run(config: ConnectorConfig, shutdown: CancellationToken, lease: HostLease) -> Result<(), String> {
  loop {
    let next = tokio::select! {
      _ = shutdown.cancelled() => return Ok(()),
      result = discover() => result?,
    };
    let Some(client) = next else {
      tokio::select! {
        _ = shutdown.cancelled() => return Ok(()),
        _ = tokio::time::sleep(POLL) => continue,
      }
    };
    let mut bound = config.clone();
    bind(&mut bound, &client).await?;
    let instance = shutdown.child_token();
    let connector = connector::run_owned(bound, instance.clone(), &lease, None);
    tokio::pin!(connector);
    // Keep polling tunnel frames even while a registry probe is pending.
    tokio::select! {
      result = &mut connector => return result,
      _ = wait_for_replacement(&client) => {
        instance.cancel();
        connector.await?;
      }
    }
  }
}

async fn wait_for_replacement(expected: &DaemonClient) {
  loop {
    tokio::time::sleep(POLL).await;
    if !matches!(discover().await, Ok(Some(current)) if current.same_instance(expected)) {
      return;
    }
  }
}
