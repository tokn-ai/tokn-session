#[path = "../../tests/support/mod.rs"]
mod support;

use super::{AuthState, Router};
pub(crate) use support::post_json;
use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};

pub(crate) async fn login_for_test(app: Router, auth: &AuthState) -> String {
  let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
  register_for_test(app, auth, &mut authenticator).await
}

pub(crate) async fn register_for_test(
  app: Router,
  auth: &AuthState,
  authenticator: &mut WebauthnAuthenticator<SoftPasskey>,
) -> String {
  let bootstrap_token = auth.bootstrap_token().unwrap().expect("fresh test installation");
  support::register_owner(app, &auth.inner.origin, bootstrap_token, authenticator).await
}
