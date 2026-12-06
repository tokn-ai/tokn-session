//! Configure and verify the stock image viewer before exposing a live binding.
use super::*;

const VIEW_IMAGE_FEATURE: &str = "view_image";
const VIEW_IMAGE_OVERRIDE: &str = "features.view_image";
const FEATURE_LIST_LIMIT: u16 = 256;
pub(super) const MAX_UNVERIFIED_POLICY_OPENS: usize = 8;

impl CodexAdapter {
  pub(super) fn apply_view_image_policy(
    &self,
    config: &mut BTreeMap<String, Value>,
    policy: wire::CodexViewImagePolicy,
  ) -> Result<(), InteractionError> {
    if policy.is_inherited() {
      return Ok(());
    }
    if self.inner.descriptor.ownership != Ownership::Managed {
      return Err(InteractionError::unsupported(
        "A Codex image viewer policy requires a locally managed app-server",
      ));
    }
    let supported = Version::parse("0.163.0-alpha.11").expect("valid Codex version");
    if !self.inner.server_version().is_some_and(|version| version >= supported) {
      return Err(InteractionError::unsupported(
        "This Codex app-server does not support a verified image viewer policy",
      ));
    }
    if config
      .keys()
      .any(|key| key == VIEW_IMAGE_OVERRIDE || key.starts_with("features.view_image."))
    {
      return Err(conflicting_override());
    }
    if let Some(features) = config.remove("features") {
      let Value::Object(features) = features else {
        return Err(conflicting_override());
      };
      // The native override map is unordered. A whole-table `features` entry
      // could overwrite a sibling dotted key, including the policy leaf.
      for (name, value) in features {
        let key = format!("features.{name}");
        if name.is_empty()
          || name.contains('.')
          || name == VIEW_IMAGE_FEATURE
          || config.keys().any(|existing| {
            existing == &key
              || existing
                .strip_prefix(&key)
                .is_some_and(|suffix| suffix.starts_with('.'))
          })
        {
          return Err(conflicting_override());
        }
        config.insert(key, value);
      }
    }
    config.insert(VIEW_IMAGE_OVERRIDE.into(), json!(false));
    Ok(())
  }

  pub(super) fn require_view_image_resume_scope(
    &self,
    id: &str,
    policy: wire::CodexViewImagePolicy,
  ) -> Result<(), InteractionError> {
    let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    if snapshot.staged_threads.contains(id) || (!policy.is_inherited() && snapshot.bound.contains(id)) {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "The Codex image viewer policy requires a fresh runtime attachment for this thread",
      ));
    }
    Ok(())
  }

  pub(super) async fn prepare_view_image_open(
    &self,
    policy: wire::CodexViewImagePolicy,
  ) -> Result<(), InteractionError> {
    if policy.is_inherited() {
      return Ok(());
    }
    let unavailable = || InteractionError::unavailable("Could not read Codex managed image viewer requirements");
    let value = self
      .inner
      .transport
      .rpc_private(wire::CONFIG_REQUIREMENTS_READ, Value::Null)
      .await
      .map_err(|_| unavailable())?;
    let response: Option<wire::FeatureRequirementsResponse> =
      serde_json::from_value(value).map_err(|_| unavailable())?;
    if response
      .and_then(|value| value.requirements)
      .and_then(|requirements| requirements.feature_requirements)
      .is_some_and(|flags| flags.get(VIEW_IMAGE_FEATURE) == Some(&true))
    {
      return Err(InteractionError::new(
        ErrorKind::Conflict,
        "Codex managed requirements require the stock image viewer",
      ));
    }
    let mut snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    if snapshot.unverified_policy_opens >= MAX_UNVERIFIED_POLICY_OPENS {
      return Err(InteractionError::unavailable(
        "Too many Codex image viewer policy opens remain unverified. Reconnect the managed runtime before opening another thread with this policy",
      ));
    }
    // Reserve before a native write. An interrupted reply can conceal the ID
    // of an opened thread, so an unresolved attempt keeps its reservation.
    snapshot.unverified_policy_opens += 1;
    Ok(())
  }

  pub(super) fn release_unactivated_view_image_open(&self) {
    self
      .inner
      .snapshot
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .unverified_policy_opens -= 1;
  }

  pub(super) async fn verify_disabled_view_image(&self, target: &SessionTarget) -> Result<(), InteractionError> {
    let id = target.session_id.as_deref().ok_or_else(unverified_view_image)?;
    self.inner.check_identity(target).map_err(|_| unverified_view_image())?;
    {
      let snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
      self.require_staged_thread(&snapshot, id)?;
    }
    let value = self
      .inner
      .transport
      .rpc_private(
        wire::EXPERIMENTAL_FEATURE_LIST,
        json!(wire::ThreadFeatureListParams {
          thread_id: id,
          limit: FEATURE_LIST_LIMIT
        }),
      )
      .await
      .map_err(|_| unverified_view_image())?;
    // The pinned native implementation honors the requested page size, and
    // the policy requires a complete bounded answer with an unambiguous row.
    if value.get("nextCursor") != Some(&Value::Null) {
      return Err(unverified_view_image());
    }
    let page: wire::ThreadFeatureList = serde_json::from_value(value).map_err(|_| unverified_view_image())?;
    if page.data.len() > usize::from(FEATURE_LIST_LIMIT) {
      return Err(unverified_view_image());
    }
    let mut viewer = page.data.iter().filter(|feature| feature.name == VIEW_IMAGE_FEATURE);
    if !viewer
      .next()
      .is_some_and(|feature| feature.stage == wire::ThreadFeatureStage::Stable && !feature.enabled)
      || viewer.next().is_some()
    {
      return Err(unverified_view_image());
    }
    // Check while holding the same lock used by thread/closed and archived.
    let mut snapshot = self.inner.snapshot.lock().unwrap_or_else(|error| error.into_inner());
    self.require_staged_thread(&snapshot, id)?;
    snapshot.staged_threads.remove(id);
    snapshot.unverified_policy_opens -= 1;
    snapshot.bound.insert(id.to_owned());
    Ok(())
  }

  fn require_staged_thread(&self, snapshot: &Snapshot, id: &str) -> Result<(), InteractionError> {
    if self.inner.transport.is_closed()
      || self.inner.disconnected.load(Ordering::Acquire)
      || !snapshot.staged_threads.contains(id)
    {
      return Err(unverified_view_image());
    }
    Ok(())
  }
}

fn conflicting_override() -> InteractionError {
  InteractionError::invalid("Codex image viewer policy conflicts with a thread feature override")
}

fn unverified_view_image() -> InteractionError {
  InteractionError::uncertain("Codex did not confirm that the stock image viewer is disabled on the opened thread")
}
