//! The visible project marker is create-only. Updates publish new private generations.

use std::path::PathBuf;
use tokn_grok_protocol::subagents::GrokBuiltinSubagent;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Marker {
  Absent,
  Candidate(Uuid),
  Conflict,
}

pub(super) struct Generation {
  pub id: Uuid,
  pub state: Vec<u8>,
  pub markdown: Option<Vec<u8>>,
}

pub(super) fn marker_path(role: GrokBuiltinSubagent) -> PathBuf {
  PathBuf::from(".grok/agents").join(format!("{}.md", role.name()))
}

pub(super) use platform::{PrivateStore, Project};

#[cfg(unix)]
mod platform {
  use super::*;
  use std::{
    ffi::{CStr, CString},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
      fd::{AsRawFd, FromRawFd},
      unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
      },
    },
    path::{Component, Path},
  };
  use tokn_interaction_core::{ErrorKind, InteractionError};

  const STATE_LIMIT: usize = 2 * 1024;
  const MARKDOWN_LIMIT: usize = 64 * 1024;
  const IGNORE: &[u8] = b"*\n";
  const OPEN: libc::c_int = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;

  pub(crate) struct Project {
    path: PathBuf,
    directory: File,
    identity: (u64, u64),
  }

  pub(crate) struct PrivateStore<'a> {
    project: &'a Project,
    name: CString,
    directory: File,
  }

  impl Project {
    pub(crate) fn open(path: &Path) -> Result<Self, InteractionError> {
      let directory = open_root(path)?;
      let identity = identity(&directory)?;
      Ok(Self {
        path: path.to_owned(),
        directory,
        identity,
      })
    }

    pub(crate) fn identity(&self) -> (u64, u64) {
      self.identity
    }

    pub(crate) fn verify_current(&self) -> Result<(), InteractionError> {
      let current = open_root(&self.path).map_err(|_| conflict("The Grok project directory changed"))?;
      if identity(&current)? != self.identity {
        return Err(conflict("The Grok project directory changed"));
      }
      Ok(())
    }

    pub(crate) fn inspect(&self, role: GrokBuiltinSubagent) -> Result<Marker, InteractionError> {
      self.verify_current()?;
      let Some(grok) = project_subdir(&self.directory, c".grok", false)? else {
        return Ok(Marker::Absent);
      };
      let Some(agents) = project_subdir(&grok, c"agents", false)? else {
        return Ok(Marker::Absent);
      };
      let result = match read_link(&agents, &role_filename(role))? {
        Link::Absent => Marker::Absent,
        Link::Target(target) => parse_marker(&target).map_or(Marker::Conflict, Marker::Candidate),
        Link::Other => Marker::Conflict,
      };
      self.verify_agents(&grok, &agents)?;
      Ok(result)
    }

    pub(crate) fn open_private(&self, id: Uuid) -> Result<Option<PrivateStore<'_>>, InteractionError> {
      self.verify_current()?;
      let Some(grok) = project_subdir(&self.directory, c".grok", false)? else {
        return Ok(None);
      };
      let name = private_name(id);
      let Some(directory) = private_subdir(&grok, &name)? else {
        return Ok(None);
      };
      let store = PrivateStore {
        project: self,
        name,
        directory,
      };
      store.verify_ignore()?;
      check_file(
        &required(optional_open(&store.directory, c"write.lock", libc::O_RDONLY)?)?,
        0o600,
      )?;
      store.verify_current_directory()?;
      Ok(Some(store))
    }

    pub(crate) fn create_private(&self, id: Uuid) -> Result<PrivateStore<'_>, InteractionError> {
      self.verify_current()?;
      let grok = required(project_subdir(&self.directory, c".grok", true)?)?;
      let name = private_name(id);
      create_directory(&grok, &name)?;
      let directory = required(private_subdir(&grok, &name)?)?;
      finish_private_creation(&directory)?;
      sync_directory(&grok)?;
      let store = PrivateStore {
        project: self,
        name,
        directory,
      };
      store.verify_current_directory()?;
      Ok(store)
    }

    /// Finish creating storage for a UUID already owned by a durable host intent.
    pub(crate) fn recover_private(&self, id: Uuid) -> Result<PrivateStore<'_>, InteractionError> {
      self.verify_current()?;
      let grok = required(project_subdir(&self.directory, c".grok", true)?)?;
      let name = private_name(id);
      let Some(directory) = private_subdir(&grok, &name)? else {
        return self.create_private(id);
      };
      let store = PrivateStore {
        project: self,
        name,
        directory,
      };
      store.verify_current_directory()?;
      finish_private_creation(&store.directory)?;
      sync_directory(&grok)?;
      store.verify_current_directory()?;
      Ok(store)
    }

    pub(crate) fn install_marker(&self, role: GrokBuiltinSubagent, id: Uuid) -> Result<(), InteractionError> {
      let store = required(self.open_private(id)?)?;
      let grok = required(project_subdir(&self.directory, c".grok", false)?)?;
      let agents = required(project_subdir(&grok, c"agents", true)?)?;
      self.verify_agents(&grok, &agents)?;
      store.verify_current_directory()?;
      let target = CString::new(format!("../.tokn-grok-{id}/current/agent.md")).expect("UUID marker is valid");
      create_link(&agents, &role_filename(role), &target)?;
      if sync_directory(&agents).is_err()
        || self.verify_agents(&grok, &agents).is_err()
        || self.inspect(role).ok() != Some(Marker::Candidate(id))
      {
        return Err(InteractionError::uncertain(
          "Could not confirm the Grok project marker installation",
        ));
      }
      Ok(())
    }

    fn verify_agents(&self, grok: &File, agents: &File) -> Result<(), InteractionError> {
      self.verify_current()?;
      let current_grok = required(project_subdir(&self.directory, c".grok", false)?)?;
      let current_agents = required(project_subdir(&current_grok, c"agents", false)?)?;
      if identity(&current_grok)? != identity(grok)? || identity(&current_agents)? != identity(agents)? {
        return Err(conflict("The Grok project agent directory changed"));
      }
      Ok(())
    }
  }

  impl PrivateStore<'_> {
    pub(crate) fn read_current(&self) -> Result<Option<Generation>, InteractionError> {
      self.verify_current_directory()?;
      self.verify_ignore()?;
      let Some(id) = self.current_id()? else {
        return Ok(None);
      };
      let directory = required(private_subdir(&self.directory, &generation_name(id))?)?;
      let state = required(read_file(&directory, c"state.json", STATE_LIMIT)?)?;
      let markdown = read_file(&directory, c"agent.md", MARKDOWN_LIMIT)?;
      if self.current_id()? != Some(id) {
        return Err(conflict("The Grok project override changed while reading it"));
      }
      self.verify_current_directory()?;
      Ok(Some(Generation { id, state, markdown }))
    }

    pub(crate) fn publish(
      &self,
      expected: Option<Uuid>,
      state: &[u8],
      markdown: Option<&[u8]>,
      before_commit: impl FnOnce() -> Result<(), InteractionError>,
    ) -> Result<Uuid, InteractionError> {
      if state.is_empty() || state.len() > STATE_LIMIT || markdown.is_some_and(|value| value.len() > MARKDOWN_LIMIT) {
        return Err(InteractionError::invalid(
          "The Grok project override exceeds its storage limits",
        ));
      }
      self.verify_current_directory()?;
      self.verify_ignore()?;
      let _lock = lock(&self.directory)?;
      self.check_expected(expected)?;
      let id = Uuid::new_v4();
      let generation = generation_name(id);
      create_directory(&self.directory, &generation)?;
      let directory = required(private_subdir(&self.directory, &generation)?)?;
      write_new_file(&directory, c"state.json", state)?;
      if let Some(markdown) = markdown {
        write_new_file(&directory, c"agent.md", markdown)?;
      }
      sync_directory(&directory)?;
      sync_directory(&self.directory)?;
      before_commit()?;
      self.verify_current_directory()?;
      self.verify_ignore()?;
      self.check_expected(expected)?;
      let prepared = CString::new(format!(".current-{id}")).expect("UUID marker is valid");
      create_link(&self.directory, &prepared, &generation)?;
      // SAFETY: both names are NUL-terminated single components under the
      // same verified private directory. The visible project marker is untouched.
      let result = unsafe {
        libc::renameat(
          self.directory.as_raw_fd(),
          prepared.as_ptr(),
          self.directory.as_raw_fd(),
          c"current".as_ptr(),
        )
      };
      if result != 0 {
        return Err(InteractionError::uncertain(
          "Could not confirm publication of the Grok project override",
        ));
      }
      if sync_directory(&self.directory).is_err()
        || self.verify_current_directory().is_err()
        || self.current_id().ok().flatten() != Some(id)
      {
        return Err(InteractionError::uncertain(
          "Could not confirm publication of the Grok project override",
        ));
      }
      Ok(id)
    }

    fn verify_current_directory(&self) -> Result<(), InteractionError> {
      self.project.verify_current()?;
      let grok = required(project_subdir(&self.project.directory, c".grok", false)?)?;
      let current = required(private_subdir(&grok, &self.name)?)?;
      if identity(&current)? != identity(&self.directory)? {
        return Err(conflict("The private Grok override directory changed"));
      }
      Ok(())
    }

    fn verify_ignore(&self) -> Result<(), InteractionError> {
      if read_file(&self.directory, c".gitignore", IGNORE.len())?.as_deref() != Some(IGNORE) {
        return Err(conflict(
          "The private Grok override directory does not have its expected ignore rule",
        ));
      }
      Ok(())
    }

    fn current_id(&self) -> Result<Option<Uuid>, InteractionError> {
      match read_link(&self.directory, c"current")? {
        Link::Absent => Ok(None),
        Link::Target(target) => {
          let id = std::str::from_utf8(&target)
            .ok()
            .and_then(|target| target.strip_prefix("v-"))
            .and_then(parse_id);
          id.map(Some)
            .ok_or_else(|| conflict("The private Grok override generation marker is invalid"))
        }
        Link::Other => Err(conflict("The private Grok override generation marker is invalid")),
      }
    }

    fn check_expected(&self, expected: Option<Uuid>) -> Result<(), InteractionError> {
      if self.current_id()? != expected {
        return Err(conflict("The Grok project override generation changed"));
      }
      Ok(())
    }
  }

  fn open_root(path: &Path) -> Result<File, InteractionError> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
      return Err(InteractionError::invalid(
        "A Grok project override requires an absolute project directory",
      ));
    }
    let mut directory = OpenOptions::new()
      .read(true)
      .custom_flags(OPEN | libc::O_DIRECTORY)
      .open("/")
      .map_err(|error| filesystem_error(error, "Could not open the Grok project directory"))?;
    for component in components {
      let Component::Normal(name) = component else {
        return Err(InteractionError::invalid(
          "A Grok project override requires a resolved project directory",
        ));
      };
      let name = CString::new(name.as_bytes())
        .map_err(|_| InteractionError::invalid("The Grok project directory is invalid"))?;
      directory = open_at(&directory, &name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
        .map_err(|error| filesystem_error(error, "Could not open the Grok project directory"))?;
    }
    check_directory(&directory, false)?;
    Ok(directory)
  }

  fn project_subdir(directory: &File, name: &CStr, create: bool) -> Result<Option<File>, InteractionError> {
    if let Some(child) = subdir(directory, name, false)? {
      return Ok(Some(child));
    }
    if !create {
      return Ok(None);
    }
    match mkdir_at(directory, name) {
      Ok(()) => sync_directory(directory)?,
      Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
      Err(error) => return Err(filesystem_error(error, "Could not create a Grok project directory")),
    }
    subdir(directory, name, false)
  }

  fn private_subdir(directory: &File, name: &CStr) -> Result<Option<File>, InteractionError> {
    subdir(directory, name, true)
  }

  fn subdir(directory: &File, name: &CStr, private: bool) -> Result<Option<File>, InteractionError> {
    let child = optional_open(directory, name, libc::O_RDONLY | libc::O_DIRECTORY)?;
    if let Some(child) = &child {
      check_directory(child, private)?;
    }
    Ok(child)
  }

  fn check_directory(file: &File, private: bool) -> Result<(), InteractionError> {
    let metadata = metadata(file)?;
    let mode = metadata.mode() & 0o7777;
    if !metadata.is_dir() || metadata.uid() != owner() || mode & 0o022 != 0 || (private && mode != 0o700) {
      return Err(conflict(
        "A Grok project override directory has unexpected ownership or permissions",
      ));
    }
    Ok(())
  }

  fn check_file(file: &File, mode: u32) -> Result<std::fs::Metadata, InteractionError> {
    let metadata = metadata(file)?;
    if !metadata.is_file() || metadata.uid() != owner() || metadata.mode() & 0o7777 != mode || metadata.nlink() != 1 {
      return Err(conflict(
        "A private Grok override file has unexpected ownership or permissions",
      ));
    }
    Ok(metadata)
  }

  fn metadata(file: &File) -> Result<std::fs::Metadata, InteractionError> {
    file
      .metadata()
      .map_err(|_| InteractionError::unavailable("Could not inspect Grok project override storage"))
  }

  fn identity(file: &File) -> Result<(u64, u64), InteractionError> {
    let metadata = metadata(file)?;
    Ok((metadata.dev(), metadata.ino()))
  }

  fn owner() -> u32 {
    // SAFETY: geteuid returns the effective process user and takes no pointers.
    unsafe { libc::geteuid() }
  }

  fn create_directory(directory: &File, name: &CStr) -> Result<(), InteractionError> {
    mkdir_at(directory, name).map_err(|error| filesystem_error(error, "Could not create private Grok override storage"))
  }

  fn mkdir_at(directory: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: name is NUL-terminated and the directory descriptor remains open.
    syscall(unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) })
  }

  fn finish_private_creation(directory: &File) -> Result<(), InteractionError> {
    match read_file(directory, c".gitignore", IGNORE.len())? {
      None => write_new_file(directory, c".gitignore", IGNORE)?,
      Some(contents) if contents == IGNORE => {}
      Some(_) => {
        return Err(conflict(
          "The private Grok override directory does not have its expected ignore rule",
        ));
      }
    }
    let lock = match optional_open(directory, c"write.lock", libc::O_RDWR)? {
      Some(lock) => lock,
      None => open_at(
        directory,
        c"write.lock",
        libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
        0o600,
      )
      .map_err(|error| filesystem_error(error, "Could not create the Grok override lock"))?,
    };
    check_file(&lock, 0o600)?;
    lock
      .sync_all()
      .map_err(|_| InteractionError::unavailable("Could not persist the Grok override lock"))?;
    sync_directory(directory)
  }

  fn lock(directory: &File) -> Result<File, InteractionError> {
    let lock = required(optional_open(directory, c"write.lock", libc::O_RDWR)?)?;
    check_file(&lock, 0o600)?;
    match lock.try_lock() {
      Ok(()) => Ok(lock),
      Err(std::fs::TryLockError::WouldBlock) => Err(conflict("The Grok project override is being updated")),
      Err(_) => Err(InteractionError::unavailable(
        "Could not lock the Grok project override",
      )),
    }
  }

  fn read_file(directory: &File, name: &CStr, limit: usize) -> Result<Option<Vec<u8>>, InteractionError> {
    let Some(file) = optional_open(directory, name, libc::O_RDONLY)? else {
      return Ok(None);
    };
    let metadata = check_file(&file, 0o400)?;
    if metadata.len() > limit as u64 {
      return Err(conflict("A private Grok override file exceeds its storage limit"));
    }
    let mut bytes = Vec::new();
    file
      .take(limit as u64 + 1)
      .read_to_end(&mut bytes)
      .map_err(|_| InteractionError::unavailable("Could not read the private Grok override"))?;
    if bytes.len() > limit {
      return Err(conflict("A private Grok override file exceeds its storage limit"));
    }
    Ok(Some(bytes))
  }

  fn write_new_file(directory: &File, name: &CStr, bytes: &[u8]) -> Result<(), InteractionError> {
    let mut file = open_at(directory, name, libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY, 0o400)
      .map_err(|error| filesystem_error(error, "Could not create a private Grok override file"))?;
    check_file(&file, 0o400)?;
    file
      .write_all(bytes)
      .and_then(|_| file.sync_all())
      .map_err(|_| InteractionError::unavailable("Could not persist a private Grok override file"))
  }

  fn optional_open(directory: &File, name: &CStr, flags: libc::c_int) -> Result<Option<File>, InteractionError> {
    match open_at(directory, name, flags, 0) {
      Ok(file) => Ok(Some(file)),
      Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
      Err(error) => Err(filesystem_error(error, "Could not open Grok project override storage")),
    }
  }

  fn open_at(directory: &File, name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
    // SAFETY: name is NUL-terminated, and O_NOFOLLOW confines the open to this
    // entry relative to the held descriptor.
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags | OPEN, mode as libc::c_uint) };
    if fd < 0 {
      return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor which this File now owns.
    Ok(unsafe { File::from_raw_fd(fd) })
  }

  enum Link {
    Absent,
    Target(Vec<u8>),
    Other,
  }

  fn read_link(directory: &File, name: &CStr) -> Result<Link, InteractionError> {
    let mut target = [0_u8; 128];
    // SAFETY: name is NUL-terminated, and target has the supplied capacity.
    let count = unsafe {
      libc::readlinkat(
        directory.as_raw_fd(),
        name.as_ptr(),
        target.as_mut_ptr().cast(),
        target.len(),
      )
    };
    if count < 0 {
      let error = io::Error::last_os_error();
      return match error.raw_os_error() {
        Some(libc::ENOENT) => Ok(Link::Absent),
        Some(libc::EINVAL) => Ok(Link::Other),
        _ => Err(filesystem_error(
          error,
          "Could not inspect the Grok project override marker",
        )),
      };
    }
    let count = count as usize;
    if count == target.len() {
      return Ok(Link::Other);
    }
    Ok(Link::Target(target[..count].to_vec()))
  }

  fn create_link(directory: &File, name: &CStr, target: &CStr) -> Result<(), InteractionError> {
    // SAFETY: both strings are NUL-terminated and name is a single component
    // under the held directory. symlinkat cannot replace an existing entry.
    syscall(unsafe { libc::symlinkat(target.as_ptr(), directory.as_raw_fd(), name.as_ptr()) })
      .map_err(|error| filesystem_error(error, "Could not create the Grok project override marker"))
  }

  fn sync_directory(directory: &File) -> Result<(), InteractionError> {
    directory
      .sync_all()
      .map_err(|_| InteractionError::unavailable("Could not sync Grok project override storage"))
  }

  fn parse_marker(target: &[u8]) -> Option<Uuid> {
    parse_id(
      std::str::from_utf8(target)
        .ok()?
        .strip_prefix("../.tokn-grok-")?
        .strip_suffix("/current/agent.md")?,
    )
  }

  fn parse_id(value: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(value).ok()?;
    (id.to_string() == value).then_some(id)
  }

  fn private_name(id: Uuid) -> CString {
    CString::new(format!(".tokn-grok-{id}")).expect("UUID directory name is valid")
  }

  fn generation_name(id: Uuid) -> CString {
    CString::new(format!("v-{id}")).expect("UUID directory name is valid")
  }

  fn role_filename(role: GrokBuiltinSubagent) -> CString {
    CString::new(format!("{}.md", role.name())).expect("built-in agent name is valid")
  }

  fn syscall(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
      Ok(())
    } else {
      Err(io::Error::last_os_error())
    }
  }

  fn required<T>(value: Option<T>) -> Result<T, InteractionError> {
    value.ok_or_else(|| conflict("Grok project override storage changed"))
  }

  fn filesystem_error(error: io::Error, message: &str) -> InteractionError {
    match error.raw_os_error() {
      Some(libc::EEXIST | libc::ELOOP | libc::ENOTDIR) => conflict(message),
      _ => InteractionError::unavailable(message),
    }
  }

  fn conflict(message: &str) -> InteractionError {
    InteractionError::new(ErrorKind::Conflict, message)
  }
}

#[cfg(not(unix))]
mod platform {
  use super::*;
  use std::{marker::PhantomData, path::Path};
  use tokn_interaction_core::InteractionError;

  pub(crate) enum Project {}
  pub(crate) struct PrivateStore<'a>(PhantomData<&'a Project>, std::convert::Infallible);

  impl Project {
    pub(crate) fn open(_: &Path) -> Result<Self, InteractionError> {
      Err(unsupported())
    }
    pub(crate) fn identity(&self) -> (u64, u64) {
      match *self {}
    }
    pub(crate) fn verify_current(&self) -> Result<(), InteractionError> {
      Err(unsupported())
    }
    pub(crate) fn inspect(&self, _: GrokBuiltinSubagent) -> Result<Marker, InteractionError> {
      Err(unsupported())
    }
    pub(crate) fn open_private(&self, _: Uuid) -> Result<Option<PrivateStore<'_>>, InteractionError> {
      Err(unsupported())
    }
    pub(crate) fn create_private(&self, _: Uuid) -> Result<PrivateStore<'_>, InteractionError> {
      Err(unsupported())
    }
    pub(crate) fn recover_private(&self, _: Uuid) -> Result<PrivateStore<'_>, InteractionError> {
      Err(unsupported())
    }
    pub(crate) fn install_marker(&self, _: GrokBuiltinSubagent, _: Uuid) -> Result<(), InteractionError> {
      Err(unsupported())
    }
  }

  impl PrivateStore<'_> {
    pub(crate) fn read_current(&self) -> Result<Option<Generation>, InteractionError> {
      Err(unsupported())
    }
    pub(crate) fn publish(
      &self,
      _: Option<Uuid>,
      _: &[u8],
      _: Option<&[u8]>,
      _: impl FnOnce() -> Result<(), InteractionError>,
    ) -> Result<Uuid, InteractionError> {
      Err(unsupported())
    }
  }

  fn unsupported() -> InteractionError {
    InteractionError::unsupported("Grok project overrides require a Unix workspace")
  }
}

#[cfg(all(test, unix))]
mod tests {
  use super::*;
  use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
  };
  use tokn_interaction_core::ErrorKind;

  const EXPLORE: GrokBuiltinSubagent = GrokBuiltinSubagent::Explore;

  #[test]
  fn inspection_is_readonly_and_the_visible_leaf_is_create_only() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let project = Project::open(&root).unwrap();
    let id = Uuid::new_v4();
    assert_eq!(project.inspect(EXPLORE).unwrap(), Marker::Absent);
    assert!(project.open_private(id).unwrap().is_none());
    assert!(!root.join(".grok").exists());

    project.create_private(id).unwrap();
    let path = root.join(marker_path(EXPLORE));
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::write(&path, "external editor owns this path").unwrap();
    assert_eq!(project.inspect(EXPLORE).unwrap(), Marker::Conflict);
    assert_eq!(
      project.install_marker(EXPLORE, id).unwrap_err().kind,
      ErrorKind::Conflict
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "external editor owns this path");
  }

  #[test]
  fn staged_publication_and_clear_keep_the_visible_link_and_generation_files() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let project = Project::open(&root).unwrap();
    let id = Uuid::new_v4();
    let store = project.create_private(id).unwrap();
    let visible = root.join(marker_path(EXPLORE));
    let private = root.join(format!(".grok/.tokn-grok-{id}"));
    assert_eq!(fs::metadata(&private).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::read(private.join(".gitignore")).unwrap(), b"*\n");
    let initial = store
      .publish(None, b"{\"revision\":1}", Some(b"private fixture"), || {
        assert!(store.read_current()?.is_none());
        project.install_marker(EXPLORE, id)
      })
      .unwrap();
    let marker = fs::symlink_metadata(&visible).unwrap();
    assert_eq!(
      fs::read_link(&visible).unwrap(),
      Path::new(&format!("../.tokn-grok-{id}/current/agent.md"))
    );
    assert_eq!(project.inspect(EXPLORE).unwrap(), Marker::Candidate(id));
    assert_eq!(fs::read(&visible).unwrap(), b"private fixture");
    let first_path = private.join(format!("v-{initial}/agent.md"));
    let cleared = store
      .publish(Some(initial), b"{\"revision\":2}", None, || Ok(()))
      .unwrap();
    assert!(!visible.exists());
    assert_eq!(project.inspect(EXPLORE).unwrap(), Marker::Candidate(id));
    assert_eq!(fs::symlink_metadata(&visible).unwrap().ino(), marker.ino());
    let current = store.read_current().unwrap().unwrap();
    assert_eq!(current.id, cleared);
    assert_eq!(current.state, b"{\"revision\":2}");
    assert!(current.markdown.is_none());
    assert_eq!(fs::read(first_path).unwrap(), b"private fixture");
    assert_eq!(
      store
        .publish(Some(initial), b"{}", None, || panic!(
          "stale generations must fail before the callback"
        ))
        .unwrap_err()
        .kind,
      ErrorKind::Conflict
    );
  }

  #[test]
  fn fd_walk_rejects_symlink_ancestors_and_moved_project_roots() {
    let temporary = tempfile::tempdir().unwrap();
    let parent = temporary.path().canonicalize().unwrap();
    let root = parent.join("checkout");
    let foreign = parent.join("foreign");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&foreign).unwrap();
    symlink(&foreign, parent.join("different-checkout")).unwrap();
    assert!(Project::open(&parent.join("different-checkout")).is_err());
    let project = Project::open(&root).unwrap();
    let grok = root.join(".grok");
    symlink(&foreign, &grok).unwrap();
    assert_eq!(project.inspect(EXPLORE).unwrap_err().kind, ErrorKind::Conflict);
    assert!(project.create_private(Uuid::new_v4()).is_err());
    assert_eq!(fs::read_dir(&foreign).unwrap().count(), 0);
    fs::rename(&root, parent.join("moved")).unwrap();
    fs::create_dir(&root).unwrap();
    assert_eq!(project.verify_current().unwrap_err().kind, ErrorKind::Conflict);
    assert!(project.create_private(Uuid::new_v4()).is_err());
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
  }

  #[test]
  fn private_file_reads_reject_symlinks_and_hardlinks() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let project = Project::open(&root).unwrap();
    let id = Uuid::new_v4();
    let store = project.create_private(id).unwrap();
    let generation = store.publish(None, b"{}", Some(b"private fixture"), || Ok(())).unwrap();
    let private = root.join(format!(".grok/.tokn-grok-{id}/v-{generation}"));
    let agent = private.join("agent.md");
    let foreign = root.join("foreign");
    fs::hard_link(&agent, &foreign).unwrap();
    assert_eq!(store.read_current().err().unwrap().kind, ErrorKind::Conflict);
    fs::remove_file(&agent).unwrap();
    symlink(&foreign, &agent).unwrap();
    assert_eq!(store.read_current().err().unwrap().kind, ErrorKind::Conflict);
    assert_eq!(fs::read(foreign).unwrap(), b"private fixture");
  }

  #[test]
  fn known_intent_recovers_incomplete_private_files_without_changing_existing_permissions() {
    use std::os::unix::fs::DirBuilderExt;

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let project = Project::open(&root).unwrap();
    let id = Uuid::new_v4();
    let grok = root.join(".grok");
    fs::DirBuilder::new().mode(0o750).create(&grok).unwrap();
    let private = grok.join(format!(".tokn-grok-{id}"));
    fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
    assert!(project.open_private(id).is_err());
    assert!(!private.join(".gitignore").exists());
    let store = project.recover_private(id).unwrap();
    assert!(store.read_current().unwrap().is_none());
    assert_eq!(fs::read(private.join(".gitignore")).unwrap(), b"*\n");
    assert_eq!(fs::metadata(&grok).unwrap().permissions().mode() & 0o777, 0o750);

    let bad = Uuid::new_v4();
    let other = grok.join(format!(".tokn-grok-{bad}"));
    fs::DirBuilder::new().mode(0o700).create(&other).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(project.recover_private(bad).err().unwrap().kind, ErrorKind::Conflict);
    assert_eq!(fs::metadata(other).unwrap().permissions().mode() & 0o777, 0o755);
  }
}
