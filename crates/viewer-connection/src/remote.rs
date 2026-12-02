use crate::release::RELEASE_TAG;
use tokn_session_storage::viewer_host::VIEWER_PROTOCOL_VERSION;

// OpenSSH passes a command string to the remote account's shell. Quote the
// fixed POSIX program and each positional argument separately.
fn command(script: &str, args: &[&str]) -> String {
  let mut command = String::from("sh -c");
  let script = format!("{}\n{script}", include_str!("remote/private.sh"));
  for arg in std::iter::once(script.as_str())
    .chain(std::iter::once("sh"))
    .chain(args.iter().copied())
  {
    command.push_str(" '");
    command.push_str(&arg.replace('\'', "'\\''"));
    command.push('\'');
  }
  command
}

pub(super) fn registration() -> String {
  command(include_str!("remote/registration.sh"), &[])
}

pub(super) fn bootstrap() -> String {
  command(
    include_str!("remote/bootstrap.sh"),
    &[RELEASE_TAG, &VIEWER_PROTOCOL_VERSION.to_string()],
  )
}

pub(super) fn install(digest: &str) -> String {
  command(include_str!("remote/install.sh"), &[RELEASE_TAG, digest])
}

pub(super) fn release_target(platform: &[u8]) -> Result<&'static str, String> {
  let platform = std::str::from_utf8(platform).map_err(|_| "Invalid SSH host platform information")?;
  let (host, details) = platform
    .split_once('\n')
    .ok_or("Invalid SSH host platform information")?;
  let target = match host {
    "Linux x86_64" => "x86_64-unknown-linux-gnu",
    "Linux aarch64" | "Linux arm64" => "aarch64-unknown-linux-gnu",
    "Darwin x86_64" => "x86_64-apple-darwin",
    "Darwin arm64" => "aarch64-apple-darwin",
    _ => return Err("Tokn has no prebuilt SSH server for this remote platform".into()),
  };
  if host.starts_with("Linux ") {
    let glibc = details
      .strip_prefix("glibc ")
      .and_then(|version| version.strip_suffix('\n'))
      .and_then(|version| version.split_once('.'))
      .and_then(|(major, minor)| Some((major.parse::<u16>().ok()?, minor.parse::<u16>().ok()?)));
    if !glibc.is_some_and(|version| version >= (2, 35)) {
      return Err("Prebuilt Tokn SSH servers for Linux require glibc 2.35 or later".into());
    }
  } else {
    let macos = details.strip_suffix('\n').and_then(|version| version.split('.').next());
    let major = macos.and_then(|major| major.parse::<u16>().ok());
    if !major.is_some_and(|major| major >= 13) {
      return Err("Prebuilt Tokn SSH servers for macOS require macOS 13 or later".into());
    }
  }
  Ok(target)
}

#[cfg(test)]
mod tests {
  use super::*;
  use sha2::{Digest, Sha256};
  use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output, Stdio},
  };

  fn run(program: String, home: &Path, input: &[u8]) -> Output {
    let mut child = Command::new("sh")
      .args(["-c", &program])
      .env_clear()
      .env("HOME", home)
      .env("PATH", "/usr/bin:/bin")
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn()
      .unwrap();
    if let Err(error) = child.stdin.take().unwrap().write_all(input) {
      assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
  }

  fn fixture(protocol: u32) -> String {
    format!(
      "#!/bin/sh\ncase \"$1\" in\nssh-info) echo {protocol} ;;\nssh-bootstrap) echo 'fixture started' ;;\n*) exit 1 ;;\nesac\n"
    )
  }

  #[test]
  fn verifies_upload_before_publishing_and_reuses_compatible_cached_server() {
    let home = tempfile::Builder::new().prefix("space and ' quote").tempdir().unwrap();
    let servers = home.path().join(".tokn/sessions/viewer/ssh");
    let binary = servers.join(RELEASE_TAG).join("tokn-viewer-api");
    let cold = run(bootstrap(), home.path(), b"");
    assert!(cold.status.success());
    assert!(cold.stdout.starts_with(b"install\n"));

    let server = fixture(VIEWER_PROTOCOL_VERSION);
    let digest = format!("{:x}", Sha256::digest(&server));
    let truncated = run(install(&digest), home.path(), &server.as_bytes()[..3]);
    assert_eq!(truncated.status.code(), Some(73));
    assert!(!binary.exists());
    assert_eq!(fs::read_dir(binary.parent().unwrap()).unwrap().count(), 0);

    for _ in 0..2 {
      let uploaded = run(install(&digest), home.path(), server.as_bytes());
      assert!(
        uploaded.status.success(),
        "{}",
        String::from_utf8_lossy(&uploaded.stderr)
      );
    }
    assert_eq!(fs::metadata(&binary).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(run(bootstrap(), home.path(), b"").stdout, b"fixture started\n");

    let older_release = servers.join("v0.0.0");
    fs::rename(binary.parent().unwrap(), &older_release).unwrap();
    assert_eq!(run(bootstrap(), home.path(), b"").stdout, b"fixture started\n");

    fs::write(
      older_release.join("tokn-viewer-api"),
      fixture(VIEWER_PROTOCOL_VERSION + 1),
    )
    .unwrap();
    assert!(run(bootstrap(), home.path(), b"").stdout.starts_with(b"install\n"));
  }

  #[test]
  fn refuses_to_replace_a_conflicting_managed_binary() {
    let home = tempfile::tempdir().unwrap();
    let location = home.path().join(".tokn/sessions/viewer/ssh").join(RELEASE_TAG);
    fs::create_dir_all(&location).unwrap();
    let binary = location.join("tokn-viewer-api");
    fs::create_dir(&binary).unwrap();
    let server = fixture(VIEWER_PROTOCOL_VERSION);
    let digest = format!("{:x}", Sha256::digest(&server));
    assert_eq!(
      run(install(&digest), home.path(), server.as_bytes()).status.code(),
      Some(72)
    );
    assert_eq!(fs::read_dir(binary).unwrap().count(), 0);
  }

  #[test]
  fn ignores_shared_managed_files_and_requires_a_private_registration() {
    let home = tempfile::tempdir().unwrap();
    let viewer = home.path().join(".tokn/sessions/viewer");
    let location = viewer.join("ssh").join(RELEASE_TAG);
    fs::create_dir_all(&location).unwrap();
    let binary = location.join("tokn-viewer-api");
    fs::write(&binary, fixture(VIEWER_PROTOCOL_VERSION)).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o722)).unwrap();
    assert!(run(bootstrap(), home.path(), b"").stdout.starts_with(b"install\n"));

    let descriptor = viewer.join("viewer-host.json");
    fs::write(&descriptor, "fixture registration").unwrap();
    fs::set_permissions(&descriptor, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(run(registration(), home.path(), b"").stdout.is_empty());
    fs::set_permissions(&descriptor, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(run(registration(), home.path(), b"").stdout, b"fixture registration");
    fs::hard_link(&descriptor, viewer.join("another-link.json")).unwrap();
    assert!(run(registration(), home.path(), b"").stdout.is_empty());
  }

  #[test]
  fn matches_release_platform_and_minimum_linux_abi() {
    assert_eq!(
      release_target(b"Linux x86_64\nglibc 2.35\n").unwrap(),
      "x86_64-unknown-linux-gnu"
    );
    assert_eq!(
      release_target(b"Linux aarch64\nglibc 2.42\n").unwrap(),
      "aarch64-unknown-linux-gnu"
    );
    assert_eq!(release_target(b"Darwin arm64\n13.0\n").unwrap(), "aarch64-apple-darwin");
    assert!(release_target(b"Darwin arm64\n12.7\n").is_err());
    assert!(release_target(b"Linux x86_64\nglibc 2.34\n").is_err());
    assert!(release_target(b"Linux x86_64\nlibc unknown\n").is_err());
    assert!(release_target(b"FreeBSD arm64\n").is_err());
  }
}
