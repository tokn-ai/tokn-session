use crate::delivery::{Projector, SessionScope, UpdateStore};
use std::sync::Mutex;

/// A host can publish history, offer explicit interactions, or do both.
/// Only the installed capabilities are callable. Both use the same access scope.
pub struct SessionService<H = (), P = ()> {
  pub(crate) session_scope: SessionScope,
  pub(crate) host: H,
  pub(crate) publication: P,
}

pub struct Publication<'a> {
  pub(crate) projector: &'a dyn Projector,
  pub(crate) updates: &'a Mutex<UpdateStore>,
}

impl SessionService {
  pub fn new(scope: SessionScope) -> Self {
    Self {
      session_scope: scope,
      host: (),
      publication: (),
    }
  }
}

impl<H> SessionService<H> {
  pub fn with_publication<'a>(
    self,
    projector: &'a dyn Projector,
    updates: &'a Mutex<UpdateStore>,
  ) -> SessionService<H, Publication<'a>> {
    SessionService {
      session_scope: self.session_scope,
      host: self.host,
      publication: Publication { projector, updates },
    }
  }
}

impl<P> SessionService<(), P> {
  pub fn with_interactions<H: crate::interaction::SessionHost>(self, host: H) -> SessionService<H, P> {
    SessionService {
      session_scope: self.session_scope,
      host,
      publication: self.publication,
    }
  }
}
