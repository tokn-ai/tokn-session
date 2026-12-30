//! Authenticate a loopback listener before handing it a bearer or a request body.
//! A port number alone does not identify a service, particularly across WSL.

use axum::{
  Router,
  body::Body,
  extract::Path,
  http::{Request, StatusCode, header},
  routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rand::{RngCore, rngs::OsRng};
use sha2::Sha256;
use std::{net::Ipv4Addr, time::Duration};

pub fn random_secret() -> Result<String, String> {
  let mut secret = [0; 32];
  OsRng.try_fill_bytes(&mut secret).map_err(|error| error.to_string())?;
  Ok(URL_SAFE_NO_PAD.encode(secret))
}

// The client can encounter a stale registration whose port has been reused.
// Prove server identity before sending the bearer or any request content.
pub fn readiness_proof(token: &str, challenge: &str) -> String {
  let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC accepts keys of every length");
  mac.update(b"tokn-session-daemon/ready/v1:");
  mac.update(challenge.as_bytes());
  URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

pub fn readiness_router(token: String) -> Router {
  Router::new().route(
    "/daemon/ready/{challenge}",
    get(move |Path(challenge): Path<String>| {
      let token = token.clone();
      async move {
        if challenge.len() != 43
          || !challenge
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
          return Err(StatusCode::BAD_REQUEST);
        }
        Ok(readiness_proof(&token, &challenge))
      }
    }),
  )
}

/// A single request on the very socket that answered the challenge.
/// The sender cannot reconnect, follow a redirect or replay a command.
pub struct VerifiedConnection {
  sender: http1::SendRequest<Body>,
  authorization: header::HeaderValue,
}

impl VerifiedConnection {
  pub async fn connect(port: u16, token: &str) -> Result<Self, String> {
    let challenge = random_secret()?;
    let expected = readiness_proof(token, &challenge);
    tokio::time::timeout(Duration::from_secs(2), async {
      let socket = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| "Could not connect to the Tokn service")?;
      let (mut sender, connection) = http1::handshake(TokioIo::new(socket))
        .await
        .map_err(|_| "Invalid Tokn connection")?;
      tokio::spawn(async move {
        let _ = connection.await;
      });
      let probe = Request::get(format!("/daemon/ready/{challenge}"))
        .header(header::HOST, "127.0.0.1")
        .body(Body::empty())
        .map_err(|error| error.to_string())?;
      let response = sender
        .send_request(probe)
        .await
        .map_err(|_| "Tokn readiness check failed")?;
      if response.status() != StatusCode::OK
        || axum::body::to_bytes(Body::new(response.into_body()), expected.len())
          .await
          .as_deref()
          .ok()
          != Some(expected.as_bytes())
      {
        return Err("Could not verify the Tokn service on this port. Reconnect to the current host.".to_owned());
      }
      sender
        .ready()
        .await
        .map_err(|_| "Tokn connection closed during verification")?;
      let mut authorization =
        header::HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| "Invalid Tokn credential")?;
      authorization.set_sensitive(true);
      Ok(Self { sender, authorization })
    })
    .await
    .map_err(|_| "Timed out verifying the Tokn service")?
  }

  pub async fn send(mut self, mut request: Request<impl Into<Body>>) -> Result<reqwest::Response, String> {
    let headers = request.headers_mut();
    headers.insert(header::HOST, header::HeaderValue::from_static("127.0.0.1"));
    headers.insert(header::AUTHORIZATION, self.authorization);
    self
      .sender
      .send_request(request.map(Into::into))
      .await
      .map(|response| response.map(reqwest::Body::wrap).into())
      .map_err(|_| "Lost the daemon response. Check the current state before retrying a change".into())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn a_reused_port_only_receives_an_anonymous_challenge() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let wrong_secret = random_secret().unwrap();
    let router = Router::new().route(
      "/daemon/ready/{challenge}",
      get(
        move |Path(challenge): Path<String>, request: Request<Body>| async move {
          assert!(!request.headers().contains_key(header::AUTHORIZATION));
          assert!(axum::body::to_bytes(request.into_body(), 0).await.unwrap().is_empty());
          readiness_proof(&wrong_secret, &challenge)
        },
      ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let token = random_secret().unwrap();
    let error = VerifiedConnection::connect(port, &token).await.err().unwrap();
    assert!(error.contains("Could not verify"));
    assert!(!error.contains(&token));
    server.abort();
  }
}
