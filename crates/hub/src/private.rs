//! Private Hub API. An owner passkey authorizes administrative changes.
//! Viewer credentials authorize only directory reads and the viewer's own keys.
use crate::{
  auth::{self, AuthenticationFinish, LoginPurpose},
  private_host::Enrollment,
  secure_client::unix_time,
  server::{ApiError, HubState, error, internal},
  store::{
    BROWSER_SECONDS, DEVICE_DENIED, HostRecord, INVALID_INVITE, PrivateInvitation, PrivateKind, PrivateRegistration,
  },
};
use axum::{
  Json, Router,
  extract::{DefaultBodyLimit, Path, State},
  http::{HeaderMap, HeaderValue, StatusCode, header},
  response::{IntoResponse, Response},
  routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokn_hub_client_core::private::{DeviceRequest, NATIVE_PATH, NativeReply};
use zeroize::Zeroizing;

pub(crate) fn now() -> Result<i64, String> {
  i64::try_from(unix_time()?).map_err(|_| "Invalid Hub clock".into())
}

pub(crate) fn owner_routes() -> Router<HubState> {
  Router::new()
    .route("/hub/v1/private/invitations", post(invite))
    .route("/hub/v1/private/owner-browser", post(owner_browser))
    .route("/hub/v1/private/devices", get(devices))
    .route("/hub/v1/private/devices/{id}", delete(revoke))
    .layer(DefaultBodyLimit::max(1024))
}

pub(crate) fn routes() -> Router<HubState> {
  Router::new()
    .route("/hub/v1/private/enroll", post(enroll))
    .route("/hub/v1/private/browser", post(browser))
    .route("/hub/v1/private/browser/forget", post(forget_browser))
    .route(NATIVE_PATH, post(native))
    .route("/hub/v1/private/native/forget", post(forget_native))
    .layer(DefaultBodyLimit::max(4096))
    .route("/hub/v1/private/passkey/start", post(viewer_login_start))
    .route(
      "/hub/v1/private/passkey/finish",
      post(viewer_login_finish).layer(DefaultBodyLimit::max(64 * 1024)),
    )
}

// The Viewer gets a device cookie only. Passkeys used on /admin instead
// create the usual scoped administrator session, which can trust its browser.
async fn viewer_login_start(State(state): State<HubState>, headers: HeaderMap) -> Response {
  auth::begin_login(&state.auth, &headers, LoginPurpose::Viewer).into_response()
}

async fn viewer_login_finish(
  State(state): State<HubState>,
  headers: HeaderMap,
  Json(request): Json<AuthenticationFinish>,
) -> Response {
  if let Err(e) = auth::verify_login(&state.auth, &headers, request, LoginPurpose::Viewer) {
    return e.into_response();
  }
  trust_browser(&state, &headers).into_response()
}

async fn owner_browser(State(state): State<HubState>, headers: HeaderMap) -> Response {
  if let Err(e) = state.auth.check_origin(&headers) {
    return e.into_response();
  }
  trust_browser(&state, &headers).into_response()
}

fn trust_browser(state: &HubState, headers: &HeaderMap) -> Result<Response, ApiError> {
  let current = browser_token(state, headers);
  let (id, issued) = state
    .store
    .trust_owner_browser(current.as_ref().map(|s| s.as_str()), now().map_err(internal)?)
    .map_err(private_error)?;
  let mut response = Json(json!({"device_id": id})).into_response();
  if let Some(token) = issued {
    response
      .headers_mut()
      .insert(header::SET_COOKIE, cookie(state, Some(&token))?);
  }
  Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invite {
  purpose: PrivateInvitation,
}

async fn invite(State(state): State<HubState>, Json(request): Json<Invite>) -> Result<Json<Value>, ApiError> {
  let (code, expires_at) = state
    .store
    .create_invitation(request.purpose, now().map_err(internal)?)
    .map_err(private_error)?;
  Ok(Json(json!({"code":code,"expires_at":expires_at})))
}

async fn devices(State(state): State<HubState>) -> Result<Json<Value>, ApiError> {
  let devices = state
    .store
    .private_devices(now().map_err(internal)?)
    .map_err(internal)?;
  Ok(Json(json!({"devices":devices})))
}

async fn revoke(State(state): State<HubState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
  state.store.revoke_device(&id).map_err(internal)?;
  state.tunnels.sync_private();
  Ok(StatusCode::NO_CONTENT)
}

fn private_error(message: String) -> ApiError {
  match message.as_str() {
    DEVICE_DENIED => error(StatusCode::UNAUTHORIZED, message),
    INVALID_INVITE => error(StatusCode::FORBIDDEN, message),
    crate::store::ALREADY_PAIRED
    | "Device limit reached. Revoke an unused device first."
    | "Too many outstanding pairing codes. Try again in five minutes."
    | "Private machine name or key already in use"
    | "This machine is already enrolled under another name or key"
    | "Host UUID registration is revoked or belongs to a different identity"
    | "Encrypted host registration capacity reached; a Hub administrator can revoke unused hosts" => {
      error(StatusCode::CONFLICT, message)
    }
    _ => internal(message),
  }
}

fn native_only(headers: &HeaderMap) -> Result<(), ApiError> {
  if headers.contains_key(header::ORIGIN) || headers.contains_key(header::COOKIE) {
    return Err(error(StatusCode::FORBIDDEN, "Native clients only"));
  }
  Ok(())
}

async fn enroll(
  State(state): State<HubState>,
  headers: HeaderMap,
  Json(request): Json<Enrollment>,
) -> Result<Json<crate::private_host::Membership>, ApiError> {
  native_only(&headers)?;
  let assignment = request
    .verify(&state.public_origin)
    .map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid machine enrollment"))?;
  let host = HostRecord {
    host_id: request.host_id.clone(),
    public_key: request.public_key.clone(),
    name: request.name.clone(),
    access: if request.allow_control { "control" } else { "view" }.into(),
  };
  tokio::task::spawn_blocking(move || {
    state.store.enroll_private_host(
      host,
      PrivateRegistration {
        code: &request.code,
        machine_name: &request.machine_name,
        noise_key: &request.host_public_key,
        now: now()?,
      },
    )
  })
  .await
  .map_err(|e| internal(e.to_string()))?
  .map_err(private_error)?;
  Ok(Json(assignment))
}

fn cookie_name(state: &HubState) -> &'static str {
  if state.public_origin.starts_with("https://") {
    "__Host-tokn-device"
  } else {
    "tokn-dev-device"
  }
}

fn cookie(state: &HubState, token: Option<&str>) -> Result<HeaderValue, ApiError> {
  let name = cookie_name(state);
  let secure = if state.public_origin.starts_with("https://") {
    "; Secure"
  } else {
    ""
  };
  let age = if token.is_some() { BROWSER_SECONDS } else { 0 };
  let mut value = HeaderValue::from_str(&format!(
    "{name}={}; HttpOnly; Path=/; SameSite=Strict; Max-Age={age}{secure}",
    token.unwrap_or_default()
  ))
  .map_err(|_| internal("Invalid cookie".into()))?;
  value.set_sensitive(true);
  Ok(value)
}

fn browser_token(state: &HubState, headers: &HeaderMap) -> Option<Zeroizing<String>> {
  let name = cookie_name(state);
  let mut tokens = headers
    .get_all(header::COOKIE)
    .iter()
    .filter_map(|h| h.to_str().ok())
    .flat_map(|s| s.split(';'))
    .filter_map(|s| s.trim().split_once('='))
    .filter_map(|(key, value)| (key == name).then_some(value));
  let token = tokens.next()?;
  (tokens.next().is_none() && token.len() == 43).then(|| Zeroizing::new(token.into()))
}

fn native_token(headers: &HeaderMap) -> Option<Zeroizing<String>> {
  let mut headers = headers.get_all(header::AUTHORIZATION).iter();
  let token = headers.next()?.to_str().ok()?.strip_prefix("Bearer ")?;
  (headers.next().is_none() && token.len() == 43).then(|| Zeroizing::new(token.into()))
}

async fn browser(State(state): State<HubState>, headers: HeaderMap, Json(request): Json<DeviceRequest>) -> Response {
  if let Err(e) = state.auth.check_origin(&headers) {
    return e.into_response();
  }
  let token = browser_token(&state, &headers);
  access(state, PrivateKind::Browser, token, request)
    .await
    .into_response()
}

async fn native(
  State(state): State<HubState>,
  headers: HeaderMap,
  Json(request): Json<DeviceRequest>,
) -> Result<Response, ApiError> {
  native_only(&headers)?;
  access(state, PrivateKind::Native, native_token(&headers), request).await
}

async fn access(
  state: HubState,
  kind: PrivateKind,
  token: Option<Zeroizing<String>>,
  request: DeviceRequest,
) -> Result<Response, ApiError> {
  if request.code.is_none() && token.is_none() {
    return Err(private_error(DEVICE_DENIED.into()));
  }
  crate::secure::decode_noise_public_key(&request.public_key)
    .map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid device public key"))?;
  if request.code.is_some() {
    tokn_hub_client_core::address::validate_machine_name(request.name.as_deref().unwrap_or_default())
      .map_err(|_| error(StatusCode::BAD_REQUEST, "Enter a device name up to 128 bytes"))?;
  }
  let refresh = state.clone();
  let access = tokio::task::spawn_blocking(move || {
    let result = refresh
      .store
      .private_access(kind, token.as_ref().map(|t| t.as_str()), &request, now()?)?;
    // Publish in the same blocking job even if the HTTP client disconnects.
    if result.changed {
      refresh.tunnels.sync_private();
    }
    Ok::<_, String>(result)
  })
  .await
  .map_err(|e| internal(e.to_string()))?
  .map_err(private_error)?;
  match kind {
    PrivateKind::Native => Ok(
      Json(NativeReply {
        roster: access.roster,
        token: access.token.map(|t| t.to_string()),
      })
      .into_response(),
    ),
    PrivateKind::Browser => {
      let mut response = Json(access.roster).into_response();
      if let Some(token) = access.token {
        response
          .headers_mut()
          .insert(header::SET_COOKIE, cookie(&state, Some(&token))?);
      }
      Ok(response)
    }
  }
}

async fn forget_browser(State(state): State<HubState>, headers: HeaderMap) -> Response {
  if let Err(e) = state.auth.check_origin(&headers) {
    return e.into_response();
  }
  let token = browser_token(&state, &headers);
  forget(state, PrivateKind::Browser, token).into_response()
}

async fn forget_native(State(state): State<HubState>, headers: HeaderMap) -> Result<Response, ApiError> {
  native_only(&headers)?;
  forget(state, PrivateKind::Native, native_token(&headers))
}

fn forget(state: HubState, kind: PrivateKind, token: Option<Zeroizing<String>>) -> Result<Response, ApiError> {
  if let Some(token) = token {
    state.store.forget_private_device(kind, &token).map_err(internal)?;
    state.tunnels.sync_private();
  }
  let mut response = StatusCode::NO_CONTENT.into_response();
  if kind == PrivateKind::Browser {
    response.headers_mut().insert(header::SET_COOKIE, cookie(&state, None)?);
  }
  Ok(response)
}
