use tokn_session_core::{Provider, SessionRecords, select_session};
use tokn_session_dsh::DshSessionSource;

pub trait SelectFixture {
  fn read_id(&self, selector: &str) -> Result<SessionRecords, String>;
}
impl SelectFixture for DshSessionSource {
  fn read_id(&self, selector: &str) -> Result<SessionRecords, String> {
    let sessions = self.list_session_relations()?;
    let session = select_session(Provider::Dsh, &sessions, selector, |s| &s.id)?;
    self.load_session_records_path_with_id(&session.path, &session.id, false, 128 * 1024 * 1024)
  }
}
