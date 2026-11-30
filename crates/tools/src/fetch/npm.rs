use super::{
  Source, StagedTool, disposable_environment, disposable_home, distribution_client, download_digest, fetch_json,
  read_json_file, verify_version,
};
use crate::{ToolId, store::relative_path};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use sha2::Sha512;
use std::{
  fs::{self, File},
  path::{Path, PathBuf},
  process::Stdio,
  time::Duration,
};
use tokn_session_storage::find_executable;
use url::Url;

#[derive(Clone, Copy)]
pub(super) struct Recipe {
  package: &'static str,
  command: &'static str,
}

pub(super) fn recipe(tool: ToolId) -> Option<Recipe> {
  let (package, command) = match tool {
    ToolId::Pi => ("@earendil-works/pi-coding-agent", "pi"),
    ToolId::Dsh => ("@deepseek-ai/dsh", "dsh"),
    _ => return None,
  };
  Some(Recipe { package, command })
}

#[derive(Deserialize)]
struct Metadata {
  name: String,
  version: String,
  bin: serde_json::Value,
  dist: Distribution,
}

#[derive(Deserialize)]
struct Distribution {
  integrity: String,
  tarball: Url,
}

#[derive(Deserialize)]
struct InstalledPackage {
  name: String,
  version: String,
  bin: serde_json::Value,
}

fn entrypoint(bin: &serde_json::Value, name: &str) -> Result<PathBuf, String> {
  let entrypoint = bin
    .get(name)
    .or_else(|| bin.as_str().map(|_| bin))
    .and_then(serde_json::Value::as_str)
    .map(|path| PathBuf::from(path.strip_prefix("./").unwrap_or(path)))
    .ok_or("The npm package does not advertise the expected CLI entrypoint")?;
  if !relative_path(&entrypoint) {
    return Err("The npm package has an unsafe CLI entrypoint".into());
  }
  Ok(entrypoint)
}

fn node_tools() -> Result<(PathBuf, PathBuf), String> {
  let path = std::env::var_os("PATH");
  // Node version managers can expose binaries through temporary per-shell
  // directories. The managed wrapper needs a path that survives those shells.
  let node = find_executable(Path::new("node"), path.as_deref())
    .and_then(|node| node.canonicalize().ok())
    .ok_or("Install Node.js and npm before installing this tool")?;
  let npm = find_executable(Path::new("npm"), path.as_deref())
    .and_then(|npm| npm.canonicalize().ok())
    .ok_or("Install Node.js and npm before installing this tool")?;
  let cli = if npm.extension().is_some_and(|extension| extension == "js") {
    npm
  } else {
    let directory = npm.parent().ok_or("The host npm CLI is unavailable")?;
    directory.join("node_modules/npm/bin/npm-cli.js")
  };
  if !cli.is_file() {
    return Err("The host npm launcher does not expose npm-cli.js; use a standard Node/npm installation".into());
  }
  Ok((node, cli))
}

pub(super) async fn install(staging: &Path, recipe: Recipe) -> Result<StagedTool, String> {
  let (node, cli) = node_tools()?;
  let client = distribution_client(Source::Npm)?;
  let metadata: Metadata = fetch_json(
    &client,
    &format!("https://registry.npmjs.org/{}/latest", recipe.package),
  )
  .await?;
  semver::Version::parse(&metadata.version).map_err(|_| "The official npm package version is invalid")?;
  if metadata.name != recipe.package {
    return Err("The registry returned an unexpected package".into());
  }
  let expected_entrypoint = entrypoint(&metadata.bin, recipe.command)?;
  let integrity = metadata
    .dist
    .integrity
    .strip_prefix("sha512-")
    .and_then(|value| STANDARD.decode(value).ok())
    .filter(|digest| digest.len() == 64)
    .ok_or("The official npm package does not have valid SHA-512 integrity")?;
  let name = recipe.package.rsplit('/').next().expect("fixed npm recipe");
  let expected_url = format!(
    "https://registry.npmjs.org/{}/-/{}-{}.tgz",
    recipe.package, name, metadata.version
  );
  if metadata.dist.tarball.as_str() != expected_url {
    return Err("The official npm package has an unexpected tarball URL".into());
  }

  let home = disposable_home()?;
  let tarball = home.path().join("verified-package.tgz");
  let actual = download_digest::<Sha512>(&client, metadata.dist.tarball, &tarball, None).await?;
  if actual != integrity {
    return Err("The official npm package failed SHA-512 verification".into());
  }
  let payload = staging.join("package");
  fs::create_dir(&payload).map_err(|_| "Could not create local npm package storage")?;
  fs::write(
    payload.join("package.json"),
    br#"{"name":"tokn-managed-tool","version":"1.0.0","private":true}"#,
  )
  .map_err(|_| "Could not prepare the local npm package")?;

  let user_config = home.path().join("user.npmrc");
  let global_config = home.path().join("global.npmrc");
  fs::write(&user_config, b"")
    .and_then(|_| fs::write(&global_config, b""))
    .map_err(|_| "Could not prepare isolated npm configuration")?;
  let mut command = tokio::process::Command::new(&node);
  disposable_environment(&mut command, home.path());
  let paths = [
    node.parent().ok_or("Node.js has no directory")?,
    Path::new("/usr/bin"),
    Path::new("/bin"),
  ];
  command
    .env(
      "PATH",
      std::env::join_paths(paths).map_err(|_| "Could not prepare isolated npm command search")?,
    )
    .current_dir(&payload)
    .arg(cli)
    .args([
      "install",
      "--ignore-scripts",
      "--global=false",
      "--location=project",
      "--omit=dev",
      "--engine-strict",
      "--no-audit",
      "--no-fund",
      "--package-lock=true",
      "--registry=https://registry.npmjs.org/",
    ])
    .arg("--userconfig")
    .arg(&user_config)
    .arg("--globalconfig")
    .arg(&global_config)
    .arg("--cache")
    .arg(home.path().join("cache"))
    .arg(tarball)
    .stdout(Stdio::null());
  let status = tokio::time::timeout(Duration::from_secs(10 * 60), command.status())
    .await
    .map_err(|_| "The isolated npm installation timed out")?
    .map_err(|_| "Could not start the host npm installer")?;
  if !status.success() {
    return Err("The isolated npm package installation failed; check Node.js, network and free space".into());
  }

  let relative_package = Path::new("node_modules").join(recipe.package);
  let package_path = payload.join(&relative_package);
  let manifest: InstalledPackage = read_json_file(&package_path.join("package.json"))?;
  if manifest.name != recipe.package
    || manifest.version != metadata.version
    || entrypoint(&manifest.bin, recipe.command)? != expected_entrypoint
  {
    return Err("The installed npm package metadata did not match the verified package".into());
  }
  let lock: serde_json::Value = read_json_file(&payload.join("package-lock.json"))?;
  if lock["packages"][format!("node_modules/{}", recipe.package)]["integrity"].as_str()
    != Some(metadata.dist.integrity.as_str())
  {
    return Err("The installed npm package did not match the verified integrity value".into());
  }
  let relative_script = Path::new("package").join(relative_package).join(expected_entrypoint);
  if !staging.join(&relative_script).is_file() {
    return Err("The verified npm CLI entrypoint was not installed".into());
  }
  let path = staging.to_path_buf();
  tokio::task::spawn_blocking(move || validate_and_sync(&path))
    .await
    .map_err(|_| "Could not validate the installed npm package")??;

  let launcher = staging.join(recipe.command);
  let wrapper = launcher_script(&node, &relative_script)?;
  fs::write(&launcher, wrapper).map_err(|_| "Could not write the managed npm launcher")?;
  super::archive::mark_executable(&launcher)?;
  File::open(&launcher)
    .and_then(|file| file.sync_all())
    .map_err(|_| "Could not persist the managed npm launcher")?;
  verify_version(&launcher, &metadata.version).await?;
  Ok(StagedTool {
    entrypoint: PathBuf::from(recipe.command),
    version: metadata.version,
    artifact_digest: metadata.dist.integrity,
  })
}

fn launcher_script(node: &Path, script: &Path) -> Result<String, String> {
  let node = node
    .to_str()
    .ok_or("The Node.js executable path is not valid Unicode")?;
  let script = script.to_str().ok_or("The npm executable path is not valid Unicode")?;
  let quoted = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
  let resolve = r#"#!/bin/sh
launcher=$0
case "$launcher" in
  /*) ;;
  *) launcher=./$launcher ;;
esac
hops=0
while [ -L "$launcher" ]; do
  if [ "$hops" -eq 40 ]; then
    printf '%s\n' 'Too many symlinks in the managed npm launcher' >&2
    exit 1
  fi
  hops=$((hops + 1))
  # Preserve any trailing newlines in the link target.
  target=$(command -p readlink -n "$launcher" && printf '.') || exit 1
  target=${target%.}
  case "$target" in
    /*) launcher=$target ;;
    *) launcher=${launcher%/*}/$target ;;
  esac
done
root=${launcher%/*}
"#;
  Ok(format!(
    "{resolve}exec {} \"$root\"/{} \"$@\"\n",
    quoted(node),
    quoted(script)
  ))
}

fn validate_and_sync(staging: &Path) -> Result<(), String> {
  let canonical = staging
    .canonicalize()
    .map_err(|_| "The installed npm package is unavailable")?;
  let mut pending = vec![(canonical.clone(), 0usize)];
  let mut files = 0usize;
  let mut bytes = 0u64;
  while let Some((directory, depth)) = pending.pop() {
    if depth > 64 {
      return Err("The npm package contains too many nested directories".into());
    }
    for entry in fs::read_dir(&directory).map_err(|_| "Could not validate local npm files")? {
      let entry = entry.map_err(|_| "Could not inspect a local npm file")?;
      let path = entry.path();
      let metadata = fs::symlink_metadata(&path).map_err(|_| "Could not inspect a local npm file")?;
      files += 1;
      bytes = bytes.saturating_add(metadata.len());
      if files > 200_000 || bytes > 2 * 1024 * 1024 * 1024 {
        return Err("The installed npm package exceeds its storage limit".into());
      }
      if metadata.is_dir() {
        pending.push((path, depth + 1));
      } else if metadata.file_type().is_symlink() {
        if !path.canonicalize().is_ok_and(|target| target.starts_with(&canonical)) {
          return Err("The installed npm package contains an invalid link".into());
        }
      } else if metadata.is_file() {
        File::open(path)
          .and_then(|file| file.sync_all())
          .map_err(|_| "Could not persist the installed npm files")?;
      } else {
        return Err("The installed npm package contains an unsupported file type".into());
      }
    }
    #[cfg(unix)]
    File::open(directory)
      .and_then(|file| file.sync_all())
      .map_err(|_| "Could not persist local npm package directories")?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn only_relative_npm_entrypoints_are_accepted() {
    assert_eq!(
      entrypoint(&json!({"pi": "./bin/pi.js"}), "pi").unwrap(),
      Path::new("bin/pi.js")
    );
    assert!(entrypoint(&json!({"pi": "../outside"}), "pi").is_err());
    assert!(entrypoint(&json!({"another": "bin/pi.js"}), "pi").is_err());
  }

  #[cfg(any(target_os = "macos", target_os = "linux"))]
  #[test]
  fn npm_launcher_follows_an_external_link_chain_into_the_published_package() {
    use std::{os::unix::fs::symlink, process::Command};

    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join("staging");
    let published = root.path().join("published package's folder");
    let interpreter = root.path().join("node's executable");
    let relative_script = Path::new("package/cli's folder/pi.js");
    let script = staging.join(relative_script);
    fs::create_dir_all(script.parent().unwrap()).unwrap();
    fs::write(
      &script,
      "[ -f working-directory-marker ] || exit 1\nprintf '%s\\000' \"$@\"\n",
    )
    .unwrap();
    fs::write(&interpreter, "#!/bin/sh\nexec /bin/sh \"$@\"\n").unwrap();
    super::super::archive::mark_executable(&interpreter).unwrap();
    let launcher = staging.join("pi");
    fs::write(&launcher, launcher_script(&interpreter, relative_script).unwrap()).unwrap();
    super::super::archive::mark_executable(&launcher).unwrap();
    fs::rename(staging, &published).unwrap();

    let outside = root.path().join("outside bin");
    let links = root.path().join("intermediate bin");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&links).unwrap();
    fs::write(root.path().join("working-directory-marker"), b"").unwrap();
    symlink("../intermediate bin/first\n", outside.join("pi")).unwrap();
    symlink(links.join("second"), links.join("first\n")).unwrap();
    symlink("../published package's folder/pi", links.join("second")).unwrap();

    let output = Command::new("/bin/sh")
      .args(["-c", r#"exec "./outside bin/pi" "$@""#, "test"])
      .current_dir(root.path())
      .env_clear()
      .args(["--", "", "a quoted ' value", "line one\nline two", "*"])
      .output()
      .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"--\0\0a quoted ' value\0line one\nline two\0*\0");
  }
}
