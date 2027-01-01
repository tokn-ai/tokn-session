//! Enrolled machines, trusted devices and single-use codes.
use super::*;
use rand::{RngCore, rngs::OsRng};
use sha2::{Digest, Sha256};
use tokn_hub_client_core::private::{DeviceGrant, MAX_GRANTS, Machine, Roster};
use zeroize::Zeroizing;

pub(crate) const ENROLL_REQUIRED: &str = "Enroll this host with a private Hub enrollment code first";
pub(crate) const INVALID_INVITE: &str = "Invalid or expired code. Ask the Hub owner for a new code.";
pub(crate) const DEVICE_DENIED: &str = "Pair this device with the private Hub";
pub(crate) const ALREADY_PAIRED: &str = "This device is already paired. Revoke it before pairing again.";
const CODE_SECONDS: i64 = 5 * 60;
pub(crate) const BROWSER_SECONDS: i64 = 90 * 86400;
const TAB_SECONDS: i64 = 8 * 3600;
const MAX_DEVICES: u32 = 64;
const MAX_TABS: u32 = 8;
const MAX_INVITES: u32 = 32;
const _: () = assert!(MAX_GRANTS >= (MAX_DEVICES * MAX_TABS) as usize);

#[derive(Deserialize, Serialize, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PrivateInvitation {
  Host,
  Viewer,
}

impl PrivateInvitation {
  fn as_str(self) -> &'static str {
    match self {
      Self::Host => "host",
      Self::Viewer => "viewer",
    }
  }
}

#[derive(Serialize, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PrivateKind {
  Browser,
  Native,
}
impl PrivateKind {
  fn as_str(self) -> &'static str {
    match self {
      Self::Browser => "browser",
      Self::Native => "native",
    }
  }
}

pub(crate) struct PrivateRegistration<'a> {
  pub code: &'a str,
  pub machine_name: &'a str,
  pub noise_key: &'a str,
  pub now: i64,
}

#[derive(Serialize)]
pub(crate) struct PrivateDevice {
  pub device_id: String,
  pub name: String,
  pub kind: String,
  pub created_at: i64,
}

pub(crate) struct ViewerAccess {
  pub roster: Roster,
  pub token: Option<Zeroizing<String>>,
  pub changed: bool,
}

fn digest(value: &str) -> [u8; 32] {
  Sha256::digest(value.as_bytes()).into()
}

fn consume(tx: &Connection, purpose: PrivateInvitation, code: &str, now: i64) -> Result<(), String> {
  let changed = tx
    .execute(
      "DELETE FROM private_invitations WHERE digest=?1 AND purpose=?2 AND expires_at>?3",
      params![digest(code.trim()).as_slice(), purpose.as_str(), now],
    )
    .map_err(database_error)?;
  if changed != 1 {
    return Err(INVALID_INVITE.into());
  }
  Ok(())
}

pub(super) fn is_enrolled(tx: &Connection, host_id: &str) -> Result<bool, String> {
  tx.query_row(
    "SELECT EXISTS(SELECT 1 FROM private_machines WHERE host_id=?1)",
    [host_id],
    |row| row.get(0),
  )
  .map_err(database_error)
}

pub(super) fn enroll(tx: &Connection, host_id: &str, input: PrivateRegistration<'_>) -> Result<(), String> {
  consume(tx, PrivateInvitation::Host, input.code, input.now)?;
  tokn_hub_client_core::address::parse_machine_address(&format!("private:{}", input.machine_name))?;
  crate::secure::decode_noise_public_key(input.noise_key)?;
  if is_enrolled(tx, host_id)? {
    let same: bool = tx
      .query_row(
        "SELECT machine_name=?2 AND noise_key=?3 FROM private_machines WHERE host_id=?1",
        params![host_id, input.machine_name, input.noise_key],
        |r| r.get(0),
      )
      .map_err(database_error)?;
    if !same {
      return Err("This machine is already enrolled under another name or key".into());
    }
  } else {
    let changed = tx
      .execute(
        "INSERT OR IGNORE INTO private_machines(host_id,machine_name,noise_key) VALUES (?1,?2,?3)",
        params![host_id, input.machine_name, input.noise_key],
      )
      .map_err(database_error)?;
    if changed != 1 {
      return Err("Private machine name or key already in use".into());
    }
  }
  Ok(())
}

struct NewDevice {
  id: String,
  token: Zeroizing<String>,
  expires: i64,
}

fn create_device(tx: &Connection, name: &str, native_key: Option<&str>, now: i64) -> Result<NewDevice, String> {
  let count: u32 = tx
    .query_row("SELECT count(*) FROM private_devices", [], |r| r.get(0))
    .map_err(database_error)?;
  if count >= MAX_DEVICES {
    return Err("Device limit reached. Revoke an unused device first.".into());
  }
  let id = Uuid::new_v4().to_string();
  let mut raw = Zeroizing::new([0u8; 32]);
  OsRng.fill_bytes(raw.as_mut());
  let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(raw.as_slice()));
  let (kind, expires) = if native_key.is_some() {
    (PrivateKind::Native, i64::MAX)
  } else {
    (PrivateKind::Browser, now + BROWSER_SECONDS)
  };
  let n = tx
    .execute(
      "INSERT OR IGNORE INTO private_devices VALUES (?1,?2,?3,?4,?5,?6,?7)",
      params![
        id,
        name,
        kind.as_str(),
        digest(&token).as_slice(),
        native_key,
        now,
        expires
      ],
    )
    .map_err(database_error)?;
  if n == 0 {
    return Err(ALREADY_PAIRED.into());
  }
  Ok(NewDevice { id, token, expires })
}

impl Store {
  pub(crate) fn create_invitation(&self, purpose: PrivateInvitation, now: i64) -> Result<(String, i64), String> {
    let mut c = self.connection()?;
    Self::insert_invitation(&mut c, purpose, now)
  }

  /// Local administration for headless hosts. The operator must own an
  /// existing private Hub database. This command can only enroll a host.
  pub fn local_host_code(path: &Path) -> Result<Zeroizing<String>, String> {
    use rusqlite::OpenFlags;
    let meta = fs::symlink_metadata(path).map_err(|_| "An existing private Hub database is required")?;
    if !meta.is_file() {
      return Err("Expected a regular private Hub database file".into());
    }
    #[cfg(unix)]
    {
      use std::os::unix::fs::MetadataExt;
      // SAFETY: geteuid has no preconditions.
      if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err("The private Hub database must be owned by this user and private to them".into());
      }
    }
    let mut c = Connection::open_with_flags(
      path,
      OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(database_error)?;
    c.busy_timeout(Duration::from_secs(5)).map_err(database_error)?;
    let configured: bool = c
      .query_row(
        "SELECT EXISTS(SELECT 1 FROM metadata WHERE key='private_hub' AND value='1')
         AND EXISTS(SELECT 1 FROM passkeys)",
        [],
        |r| r.get(0),
      )
      .map_err(database_error)?;
    if !configured {
      return Err("Set up the private Hub with an owner passkey before enrolling machines".into());
    }
    let (code, _) = Self::insert_invitation(&mut c, PrivateInvitation::Host, crate::private::now()?)?;
    Ok(Zeroizing::new(code))
  }

  fn insert_invitation(c: &mut Connection, purpose: PrivateInvitation, now: i64) -> Result<(String, i64), String> {
    let mut raw = [0u8; 16];
    OsRng.fill_bytes(&mut raw);
    let code = URL_SAFE_NO_PAD.encode(raw);
    let tx = c
      .transaction_with_behavior(TransactionBehavior::Immediate)
      .map_err(database_error)?;
    tx.execute("DELETE FROM private_invitations WHERE expires_at<=?1", [now])
      .map_err(database_error)?;
    let count: u32 = tx
      .query_row("SELECT count(*) FROM private_invitations", [], |r| r.get(0))
      .map_err(database_error)?;
    if count >= MAX_INVITES {
      return Err("Too many outstanding pairing codes. Try again in five minutes.".into());
    }
    let expires_at = now + CODE_SECONDS;
    tx.execute(
      "INSERT INTO private_invitations VALUES(?1,?2,?3)",
      params![digest(&code).as_slice(), purpose.as_str(), expires_at],
    )
    .map_err(database_error)?;
    tx.commit().map_err(database_error)?;
    Ok((code, expires_at))
  }

  pub(crate) fn enroll_private_host(&self, host: HostRecord, binding: PrivateRegistration<'_>) -> Result<(), String> {
    self.register_host_inner(host, Some(binding)).map(|_| ())
  }

  pub fn host(&self, id: &str) -> Result<Option<HostRecord>, String> {
    self
      .connection()?
      .query_row(
        "SELECT h.host_id,h.name,h.public_key,h.access FROM hosts h JOIN private_machines m USING(host_id)
       JOIN encrypted_hosts e ON e.host_id=h.host_id AND e.public_key=h.public_key WHERE h.host_id=?1 AND e.revoked=0",
        [id],
        host_from_row,
      )
      .optional()
      .map_err(database_error)
  }

  pub(crate) fn host_catalog(&self) -> Result<Vec<HostCatalogEntry>, String> {
    let c = self.connection()?;
    let mut s = c
      .prepare(
        "SELECT h.host_id,h.name,h.access,'private:'||m.machine_name FROM hosts h
         JOIN private_machines m USING(host_id)
         JOIN encrypted_hosts e ON e.host_id=h.host_id AND e.public_key=h.public_key
         WHERE e.revoked=0 ORDER BY h.name,h.host_id",
      )
      .map_err(database_error)?;
    s.query_map([], |r| {
      Ok(HostCatalogEntry {
        host_id: r.get(0)?,
        name: r.get(1)?,
        access: r.get(2)?,
        machine_address: r.get(3)?,
      })
    })
    .map_err(database_error)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(database_error)
  }

  pub(crate) fn private_keys(&self, host_id: &str, now: i64) -> Result<(String, Vec<DeviceGrant>), String> {
    let c = self.connection()?;
    let noise_key = c
      .query_row(
        "SELECT m.noise_key FROM private_machines m JOIN encrypted_hosts e USING(host_id)
      WHERE m.host_id=?1 AND e.revoked=0",
        [host_id],
        |r| r.get(0),
      )
      .map_err(database_error)?;
    let mut s = c
      .prepare("SELECT public_key,expires_at FROM private_grants WHERE expires_at>?1")
      .map_err(database_error)?;
    let grants = s
      .query_map([now], |r| {
        Ok(DeviceGrant {
          public_key: r.get(0)?,
          expires_at: r.get::<_, i64>(1)? as u64,
        })
      })
      .map_err(database_error)?
      .collect::<Result<Vec<_>, _>>()
      .map_err(database_error)?;
    Ok((noise_key, grants))
  }

  pub(crate) fn private_devices(&self, now: i64) -> Result<Vec<PrivateDevice>, String> {
    let c = self.connection()?;
    let mut s = c
      .prepare(
        "SELECT device_id,name,kind,created_at FROM private_devices WHERE expires_at>?1 ORDER BY created_at,device_id",
      )
      .map_err(database_error)?;
    s.query_map([now], |r| {
      Ok(PrivateDevice {
        device_id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        created_at: r.get(3)?,
      })
    })
    .map_err(database_error)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(database_error)
  }

  pub(crate) fn revoke_device(&self, id: &str) -> Result<(), String> {
    self
      .connection()?
      .execute("DELETE FROM private_devices WHERE device_id=?1", [id])
      .map_err(database_error)?;
    Ok(())
  }

  pub(crate) fn forget_private_device(&self, kind: PrivateKind, token: &str) -> Result<(), String> {
    self
      .connection()?
      .execute(
        "DELETE FROM private_devices WHERE token_hash=?1 AND kind=?2",
        params![digest(token).as_slice(), kind.as_str()],
      )
      .map_err(database_error)?;
    Ok(())
  }

  /// Called only after owner authentication. Preserve a live browser's
  /// identity, including when it was first paired by code. Normal browser
  /// access separately binds the short-lived encryption key of each tab.
  pub(crate) fn trust_owner_browser(
    &self,
    token: Option<&str>,
    now: i64,
  ) -> Result<(String, Option<Zeroizing<String>>), String> {
    let mut c = self.connection()?;
    let tx = c
      .transaction_with_behavior(TransactionBehavior::Immediate)
      .map_err(database_error)?;
    if let Some(token) = token
      && let Some(id) = tx
        .query_row(
          "SELECT device_id FROM private_devices WHERE token_hash=?1 AND kind='browser' AND expires_at>?2",
          params![digest(token).as_slice(), now],
          |r| r.get(0),
        )
        .optional()
        .map_err(database_error)?
    {
      return Ok((id, None));
    }
    tx.execute("DELETE FROM private_devices WHERE expires_at<=?1", [now])
      .map_err(database_error)?;
    let device = create_device(&tx, "Owner’s browser", None, now)?;
    tx.commit().map_err(database_error)?;
    Ok((device.id, Some(device.token)))
  }

  pub(crate) fn private_access(
    &self,
    kind: PrivateKind,
    token: Option<&str>,
    req: &tokn_hub_client_core::private::DeviceRequest,
    now: i64,
  ) -> Result<ViewerAccess, String> {
    use tokn_hub_client_core::address::validate_machine_name;
    crate::secure::decode_noise_public_key(&req.public_key)?;
    let mut c = self.connection()?;
    let tx = c
      .transaction_with_behavior(TransactionBehavior::Immediate)
      .map_err(database_error)?;
    let mut changed = tx
      .execute("DELETE FROM private_devices WHERE expires_at<=?1", [now])
      .map_err(database_error)?
      > 0;
    changed |= tx
      .execute("DELETE FROM private_grants WHERE expires_at<=?1", [now])
      .map_err(database_error)?
      > 0;
    let mut issued = None;
    // Another tab may have paired since the form opened. Never replace a
    // live cookie with a second device or spend its one-time code.
    let existing = match token {
      Some(token) => tx
        .query_row(
          "SELECT device_id,name,expires_at FROM private_devices
           WHERE token_hash=?1 AND kind=?2 AND (native_key IS NULL OR native_key=?3)",
          params![digest(token).as_slice(), kind.as_str(), req.public_key],
          |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(database_error)?,
      None => None,
    };
    let (id, name, expires): (String, String, i64) = if let Some(code) = req.code.as_deref() {
      if existing.is_some() {
        return Err(ALREADY_PAIRED.into());
      }
      let name = req.name.as_deref().unwrap_or_default().trim();
      validate_machine_name(name)?;
      consume(&tx, PrivateInvitation::Viewer, code, now)?;
      let native_key = (kind == PrivateKind::Native).then_some(req.public_key.as_str());
      let new = create_device(&tx, name, native_key, now)?;
      issued = Some(new.token);
      (new.id, name.into(), new.expires)
    } else {
      existing.ok_or(DEVICE_DENIED)?
    };
    let deadline = if kind == PrivateKind::Browser {
      expires.min(now + TAB_SECONDS)
    } else {
      expires
    };
    let prior: Option<(String, i64)> = tx
      .query_row(
        "SELECT device_id,expires_at FROM private_grants WHERE public_key=?1",
        [&req.public_key],
        |r| Ok((r.get(0)?, r.get(1)?)),
      )
      .optional()
      .map_err(database_error)?;
    match prior {
      Some((owner, _)) if owner != id => return Err(DEVICE_DENIED.into()),
      Some((_, old)) if old < now + TAB_SECONDS / 2 && deadline > old => {
        tx.execute(
          "UPDATE private_grants SET expires_at=?1 WHERE public_key=?2",
          params![deadline, req.public_key],
        )
        .map_err(database_error)?;
        changed = true;
      }
      None => {
        let tabs: u32 = tx
          .query_row("SELECT count(*) FROM private_grants WHERE device_id=?1", [&id], |r| {
            r.get(0)
          })
          .map_err(database_error)?;
        if tabs >= MAX_TABS {
          tx.execute(
            "DELETE FROM private_grants WHERE public_key=(
               SELECT public_key FROM private_grants WHERE device_id=?1 ORDER BY expires_at,rowid LIMIT 1
             )",
            [&id],
          )
          .map_err(database_error)?;
        }
        tx.execute(
          "INSERT INTO private_grants VALUES (?1,?2,?3)",
          params![req.public_key, id, deadline],
        )
        .map_err(database_error)?;
        changed = true;
      }
      _ => {}
    }
    let machines = {
      let mut s = tx
        .prepare(
          "SELECT h.host_id,m.noise_key,'private:'||m.machine_name,h.name FROM hosts h
           JOIN private_machines m USING(host_id)
           JOIN encrypted_hosts e ON e.host_id=h.host_id AND e.public_key=h.public_key
           WHERE e.revoked=0 ORDER BY h.name,h.host_id",
        )
        .map_err(database_error)?;
      s.query_map([], |r| {
        Ok(Machine {
          host_id: r.get(0)?,
          host_public_key: r.get(1)?,
          machine_address: r.get(2)?,
          name: r.get(3)?,
        })
      })
      .map_err(database_error)?
      .collect::<Result<Vec<_>, _>>()
      .map_err(database_error)?
    };
    let roster = Roster {
      device_id: id,
      device_name: name,
      machines,
    };
    roster.validate()?;
    tx.commit().map_err(database_error)?;
    Ok(ViewerAccess {
      roster,
      token: issued,
      changed,
    })
  }
}
