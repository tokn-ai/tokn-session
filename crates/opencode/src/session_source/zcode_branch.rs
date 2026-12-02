use super::{Connection, HashMap, OpenCodeCapabilities, SessionDatabaseFlavor};

/// ZCode persists old conversation branches and records the active branch in
/// `session.revert`. Order retained IDs as recorded, followed by the appended
/// suffix in native message order.
pub(super) struct ActiveBranch {
  positions: HashMap<String, usize>,
}

#[derive(serde::Deserialize)]
struct Revert {
  #[serde(rename = "targetMessageID")]
  target: Option<String>,
  #[serde(rename = "keptMessageIDs")]
  kept: Option<Vec<String>>,
  #[serde(rename = "branchCutAfterMessageID")]
  cut_after: Option<String>,
  #[serde(rename = "createdMessageID")]
  created: Option<String>,
}

impl ActiveBranch {
  pub(super) fn supported(capabilities: OpenCodeCapabilities, flavor: SessionDatabaseFlavor) -> bool {
    matches!(flavor, SessionDatabaseFlavor::ZCode) && capabilities.has_session_revert
  }

  pub(super) fn load(
    connection: &Connection,
    capabilities: OpenCodeCapabilities,
    flavor: SessionDatabaseFlavor,
    session_id: &str,
  ) -> Result<Option<Self>, String> {
    if !Self::supported(capabilities, flavor) {
      return Ok(None);
    }
    let revert = connection
      .query_row("select revert from session where id = ?1", [session_id], |row| {
        row.get::<_, Option<String>>(0)
      })
      .map_err(|error| format!("failed to read ZCode conversation branch: {error}"))?;
    match revert {
      Some(revert) => Self::from_revert(connection, capabilities, session_id, &revert),
      None => Ok(None),
    }
  }

  pub(super) fn from_revert(
    connection: &Connection,
    capabilities: OpenCodeCapabilities,
    session_id: &str,
    revert: &str,
  ) -> Result<Option<Self>, String> {
    let Ok(revert) = serde_json::from_str::<Revert>(revert) else {
      return Ok(None);
    };
    let Some(target) = revert.target.as_deref().filter(|id| !id.is_empty()) else {
      return Ok(None);
    };
    let mut statement = connection
      .prepare(&format!(
        "select id from message where session_id = ?1 order by {}",
        SessionDatabaseFlavor::ZCode.message_order(capabilities)
      ))
      .map_err(|error| format!("failed to prepare ZCode conversation branch: {error}"))?;
    let ids = statement
      .query_map([session_id], |row| row.get(0))
      .and_then(|rows| rows.collect::<rusqlite::Result<Vec<String>>>())
      .map_err(|error| format!("failed to read ZCode conversation branch messages: {error}"))?;
    Ok(Some(Self::project(ids, &revert, target)))
  }

  fn project(ids: Vec<String>, revert: &Revert, target: &str) -> Self {
    let physical: HashMap<&str, usize> = ids.iter().enumerate().map(|(index, id)| (id.as_str(), index)).collect();
    let index = |id: &str| physical.get(id).copied();
    let target = index(target);
    let mut positions = HashMap::new();
    let mut keep = |id: &str| {
      let position = positions.len();
      positions.entry(id.to_owned()).or_insert(position);
    };
    if let Some(kept) = &revert.kept {
      for id in kept.iter().filter(|id| physical.contains_key(id.as_str())) {
        keep(id);
      }
    } else {
      for id in &ids[..target.unwrap_or(ids.len())] {
        keep(id);
      }
    }

    // The current cut points at the last pre-edit message. A legacy marker
    // points at the first replacement. A missing anchor keeps just the prefix.
    let suffix = if let Some(cut) = revert.cut_after.as_deref().filter(|id| !id.is_empty()) {
      index(cut).map(|position| position + 1)
    } else if revert.kept.is_some() || target.is_some() {
      revert.created.as_deref().filter(|id| !id.is_empty()).and_then(index)
    } else {
      None
    };
    if let Some(suffix) = suffix {
      for id in &ids[suffix..] {
        keep(id);
      }
    }
    Self { positions }
  }

  pub(super) fn position(&self, id: &str) -> Option<usize> {
    self.positions.get(id).copied()
  }

  pub(super) fn len(&self) -> usize {
    self.positions.len()
  }
}
