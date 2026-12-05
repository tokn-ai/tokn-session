use super::SessionCreateRequest;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;

const MAX_ACTIONS: usize = 128;
const MAX_ACTION_BYTES: usize = 128;

/// Exact native action names to deny for a new OpenCode Current V2 session.
/// The rules apply to all resources. Names are sorted and duplicate names are coalesced.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "Vec<String>")]
pub struct SessionToolDenials(Vec<String>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionToolDenialsError {
  TooManyActions,
  InvalidAction,
  UnexpectedNativePermissions,
}

impl fmt::Display for SessionToolDenialsError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(match self {
      Self::TooManyActions => "Too many OpenCode tool denial actions",
      Self::InvalidAction => "OpenCode tool denial actions must be bounded literal ASCII names",
      Self::UnexpectedNativePermissions => "OpenCode session returned unexpected tool permission rules",
    })
  }
}

impl std::error::Error for SessionToolDenialsError {}

impl TryFrom<Vec<String>> for SessionToolDenials {
  type Error = SessionToolDenialsError;

  fn try_from(actions: Vec<String>) -> Result<Self, Self::Error> {
    Self::new(actions)
  }
}

impl SessionToolDenials {
  pub fn new(actions: impl IntoIterator<Item = impl Into<String>>) -> Result<Self, SessionToolDenialsError> {
    let mut names = Vec::new();
    for action in actions {
      if names.len() == MAX_ACTIONS {
        return Err(SessionToolDenialsError::TooManyActions);
      }
      let action = action.into();
      if action.is_empty()
        || action.len() > MAX_ACTION_BYTES
        || !action
          .bytes()
          .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
      {
        return Err(SessionToolDenialsError::InvalidAction);
      }
      names.push(action);
    }
    names.sort_unstable();
    names.dedup();
    Ok(Self(names))
  }

  pub fn is_empty(&self) -> bool {
    self.0.is_empty()
  }

  pub fn actions(&self) -> &[String] {
    &self.0
  }

  /// A versioned digest of the canonical action set for persisted exact verification.
  pub fn fingerprint(&self) -> [u8; 32] {
    let mut fingerprint = Sha256::new();
    fingerprint.update(b"tokn-opencode-session-tool-denials-v1\0");
    for action in &self.0 {
      fingerprint.update([action.len() as u8]);
      fingerprint.update(action.as_bytes());
    }
    fingerprint.finalize().into()
  }

  /// Decode the complete native session permissions array. Every row must be
  /// an exact tool denial, because additional native rules can change precedence.
  pub fn from_native_permissions(value: &Value) -> Result<Self, SessionToolDenialsError> {
    use SessionToolDenialsError::UnexpectedNativePermissions;

    let rules = value.as_array().ok_or(UnexpectedNativePermissions)?;
    if rules.len() > MAX_ACTIONS {
      return Err(UnexpectedNativePermissions);
    }
    let mut actions = Vec::with_capacity(rules.len());
    for rule in rules {
      let rule = NativeRule::deserialize(rule).map_err(|_| UnexpectedNativePermissions)?;
      if rule.resource != "*" || rule.effect != "deny" {
        return Err(UnexpectedNativePermissions);
      }
      actions.push(rule.action.to_owned());
    }
    let denials = Self::new(actions).map_err(|_| UnexpectedNativePermissions)?;
    if denials.0.len() != rules.len() {
      return Err(UnexpectedNativePermissions);
    }
    Ok(denials)
  }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeRule<'a> {
  action: &'a str,
  resource: &'a str,
  effect: &'a str,
}

/// Current V2 creation with native persisted tool denials.
#[derive(Serialize)]
pub struct SessionCreateWithToolDenialsRequest<'a> {
  #[serde(flatten)]
  request: SessionCreateRequest,
  permissions: Vec<NativeRule<'a>>,
}

impl<'a> SessionCreateWithToolDenialsRequest<'a> {
  pub fn new(request: SessionCreateRequest, denials: &'a SessionToolDenials) -> Self {
    Self {
      request,
      permissions: denials
        .actions()
        .iter()
        .map(|action| NativeRule {
          action,
          resource: "*",
          effect: "deny",
        })
        .collect(),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn action_set_is_literal_bounded_and_canonical_on_construction_and_deserialization() {
    let canonical = SessionToolDenials::new(["webfetch", "Mcp_read-file"]).unwrap();
    let decoded: SessionToolDenials = serde_json::from_value(json!(["webfetch", "Mcp_read-file", "webfetch"])).unwrap();
    assert_eq!(decoded, canonical);
    assert_eq!(
      serde_json::to_value(&decoded).unwrap(),
      json!(["Mcp_read-file", "webfetch"])
    );
    assert_eq!(decoded.fingerprint(), canonical.fingerprint());
    assert_eq!(
      canonical
        .fingerprint()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>(),
      "91c303784fec4c5d454c406ed6ac39448dfe35e64e2fce8aeabe38702693d559"
    );
    assert_ne!(decoded.fingerprint(), SessionToolDenials::default().fingerprint());
    for invalid in ["", "web*", "web?", "[abc]", "mcp tool", "tool\n", "工具"] {
      assert!(serde_json::from_value::<SessionToolDenials>(json!([invalid])).is_err());
    }
    assert!(SessionToolDenials::new(vec!["a".repeat(MAX_ACTION_BYTES + 1)]).is_err());
    assert!(SessionToolDenials::new(std::iter::repeat("a")).is_err());
  }

  #[test]
  fn native_permission_readback_requires_a_complete_exact_deny_only_ruleset() {
    let rules = json!([
      {"action":"webfetch","resource":"*","effect":"deny"},
      {"action":"sdk_fetch_read","resource":"*","effect":"deny"}
    ]);
    assert_eq!(
      SessionToolDenials::from_native_permissions(&rules).unwrap(),
      SessionToolDenials::new(["sdk_fetch_read", "webfetch"]).unwrap()
    );
    for invalid in [
      Value::Null,
      json!([{"action":"webfetch","resource":"https://example.invalid/*","effect":"deny"}]),
      json!([{"action":"webfetch","resource":"*","effect":"allow"}]),
      json!([{"action":"web*","resource":"*","effect":"deny"}]),
      json!([rules[0].clone(), rules[0].clone()]),
    ] {
      assert_eq!(
        SessionToolDenials::from_native_permissions(&invalid),
        Err(SessionToolDenialsError::UnexpectedNativePermissions)
      );
    }
  }
}
