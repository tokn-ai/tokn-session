//! Viewer-specific materialization for the shared subscription service.
use crate::ViewerService;
use serde_json::{Value, json};
use std::sync::Arc;
use tokn_session_service::delivery::*;
pub(crate) use tokn_session_service::delivery::{ProjectionCursor, UpdateStore};

#[cfg(test)]
mod incremental_tests;

impl Projector for ViewerService {
  fn prepare(&self, key: &str, opening: bool) -> Result<(), String> {
    let locator = self.validated_session(key, opening)?;
    if self.reader.configured() {
      self.reader.load(&locator)?;
    }
    Ok(())
  }

  fn project(
    &self,
    scope: &SessionScope,
    session_key: &str,
    include_all: bool,
    history_cursor: Option<&str>,
    previous: Option<&ProjectionCursor>,
  ) -> Result<Projection, String> {
    let _stage = tokn_session_source::timing::stage("prepare_projection");
    let projected = if scope == &self.session_scope {
      self.project_timeline(session_key, history_cursor, include_all, previous)?
    } else {
      let mut scoped = self.clone();
      scoped.session_scope = scope.clone();
      scoped.project_timeline(session_key, history_cursor, include_all, previous)?
    };
    encode(projected.0, projected.1, projected.2)
  }

  fn current(&self, key: &str, image: &DisplayImage, attention: Option<&str>) -> bool {
    self.display_is_current(key, image, attention)
  }
}

impl ViewerService {
  pub(crate) fn session_service(
    &self,
  ) -> tokn_session_service::SessionService<crate::service::SessionHost<'_>, tokn_session_service::Publication<'_>> {
    tokn_session_service::SessionService::new(self.session_scope.clone())
      .with_publication(self, &self.updates)
      .with_interactions(crate::service::SessionHost(self))
  }

  pub(crate) fn valid_subscription_id(&self, id: &str) -> bool {
    self.session_service().valid_subscription_id(id)
  }

  pub fn open_session(&self, request: OpenSessionRequest) -> Result<SessionUpdate, String> {
    self.session_service().open_session(request)
  }
  pub fn release_session(&self, request: SessionReleaseRequest) -> Result<SessionReleaseResponse, String> {
    self.session_service().release_session(request)
  }
  pub fn renew_session_subscriptions(&self, ids: &[String]) -> Result<SessionSubscriptionRenewal, String> {
    self.session_service().renew_session_subscriptions(ids)
  }
  pub(crate) fn invalidate_session_subscriptions(&self, key: Option<&str>) -> Vec<SessionReleaseRequest> {
    self.session_service().invalidate_session_subscriptions(key)
  }
  pub(crate) fn publish_session_updates(&self, key: Option<&str>) -> Vec<SessionUpdate> {
    self.session_service().publish_session_updates(key)
  }
  #[cfg(test)]
  pub(crate) fn all_displays_current(&self, key: &str) -> bool {
    self.session_service().all_displays_current(key)
  }
}
/// An All response already owns the bounded JSON bodies. Serialize the
/// smaller typed fields and move both trees into the resulting envelope.
fn encode_detail(mut detail: crate::model::EventDetail) -> Result<Value, String> {
  let event = detail.event.take();
  let native = detail.native.take();
  let mut encoded = serde_json::to_value(detail).map_err(|e| e.to_string())?;
  encoded["event"] = event;
  if let Some(native) = native {
    encoded["native"] = native;
  }
  Ok(encoded)
}

fn encode(
  mut page: crate::model::TimelineWindow,
  semantic: Vec<crate::service::SemanticRow>,
  payloads: crate::service::UpdatePayloads,
) -> Result<Projection, String> {
  use crate::service::SemanticRow;
  let mut rows = page
    .events
    .drain(..)
    .map(|summary| serde_json::to_value(summary).map(DisplayRow::Summary))
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| e.to_string())?;
  let semantic = semantic
    .into_iter()
    .map(|entry| match entry {
      SemanticRow::Folded(step) => Ok(Semantic::Folded(Arc::new(step))),
      SemanticRow::Inline(summary) => serde_json::to_value(summary)
        .map(Semantic::Ready)
        .map_err(|e| e.to_string()),
      SemanticRow::Visible(index) => {
        let row = &mut rows[index];
        let DisplayRow::Summary(summary) = row else {
          return Err("Repeated semantic row".to_owned());
        };
        let id = summary["event_key"].as_str().expect("summary key").to_owned();
        let value = summary.take();
        *row = DisplayRow::Semantic(id);
        Ok(Semantic::Ready(value))
      }
    })
    .collect::<Result<Vec<_>, _>>()?;
  let mut page = serde_json::to_value(page).map_err(|e| e.to_string())?;
  page.as_object_mut().unwrap().remove("events");
  page["is_running"] = json!(payloads.is_running);
  if let Some(revision) = payloads.source_revision {
    page["source_revision"] = json!(revision);
  }
  Ok(Projection {
    source: payloads.revision,
    image: payloads.image,
    reading: payloads.reading,
    suffix: payloads.suffix,
    invalidated_keys: payloads.invalidated_keys,
    page,
    rows,
    semantic,
    details: payloads
      .details
      .into_iter()
      .map(|detail| {
        let key = detail.event_key.clone();
        encode_detail(detail).map(|detail| (key, detail))
      })
      .collect::<Result<_, _>>()?,
    events: payloads
      .events
      .into_iter()
      .map(encode_detail)
      .collect::<Result<_, _>>()?,
  })
}
#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn all_detail_moves_json_bodies_without_changing_the_wire_shape() {
    for native in [None, Some(Value::Null), Some(json!({"body":["δ",{"native":true}]}))] {
      let detail = crate::model::EventDetail {
        event_key: "event.v1.0".into(),
        event: json!({"type":"tool_call","output":"first\nsecond"}),
        content_revision: native.as_ref().map(|_| "revision".into()),
        native,
        is_hidden: false,
        tool_output: Some(crate::model::ToolOutputPreview {
          sections: Vec::new(),
          truncated: false,
          original_size_bytes: 12,
          source_event_key: "event.v1.1".into(),
        }),
      };
      let expected = json!(detail);
      assert_eq!(encode_detail(detail).unwrap(), expected);
    }
  }

  #[tokio::test]
  async fn source_resets_emit_one_owner_signal_and_only_active_grant_invalidations() {
    let root = tempfile::tempdir().unwrap();
    let service = ViewerService::native(root.path().join("index.sqlite")).unwrap();
    let (events, mut received) = tokio::sync::broadcast::channel(16);
    {
      let mut store = service.updates.lock().unwrap();
      for (id, key, guest, dormant) in [
        ("owner", "replaced", false, false),
        ("guest", "replaced", true, false),
        ("away", "replaced", true, true),
        ("other", "unchanged", false, false),
        ("other-away", "unchanged", false, true),
      ] {
        store.seed(id, key, guest, dormant);
      }
    }
    let change = |session_key| crate::reader::HistoryChange {
      session_key,
      reset: true,
    };
    crate::runtime::publish_history_change(service.clone(), &events, change(Some("replaced".into()))).await;
    let guest = received.try_recv().unwrap();
    assert_eq!(guest.event, "session-subscription-invalidated");
    assert_eq!(
      *guest.payload,
      json!({"subscription_id":"guest","session_key":"replaced"})
    );
    let owner = received.try_recv().unwrap();
    assert_eq!(owner.event, "history-changed");
    assert_eq!(*owner.payload, json!({"session_key":"replaced","reset":true}));
    assert!(received.try_recv().is_err());
    {
      let store = service.updates.lock().unwrap();
      assert_eq!(store.ids(), (vec!["other"], vec!["other-away"]));
    }
    crate::runtime::publish_history_change(service.clone(), &events, change(None)).await;
    assert_eq!(received.try_recv().unwrap().event, "history-changed");
    assert!(received.try_recv().is_err());
    let store = service.updates.lock().unwrap();
    assert_eq!(store.ids(), (Vec::new(), Vec::new()));
  }
}
