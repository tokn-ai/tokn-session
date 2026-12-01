mod archive;
mod npm;

use crate::{ToolId, store::StagedTool};
use reqwest::Client;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::{
  path::{Path, PathBuf},
  process::Stdio,
  sync::Arc,
  time::Duration,
};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  process::Command,
};
use url::Url;

const METADATA_LIMIT: usize = 4 * 1024 * 1024;
const DOWNLOAD_LIMIT: u64 = 512 * 1024 * 1024;

pub(crate) fn supports(tool: ToolId) -> bool {
  native_recipe(
    tool,
    std::env::consts::OS,
    std::env::consts::ARCH,
    cfg!(target_env = "musl"),
  )
  .is_some()
    || (cfg!(any(target_os = "macos", target_os = "linux")) && npm::recipe(tool).is_some())
}

pub(crate) async fn stage_tool(tool: ToolId, stage: &Arc<tempfile::TempDir>) -> Result<StagedTool, String> {
  if let Some(recipe) = native_recipe(
    tool,
    std::env::consts::OS,
    std::env::consts::ARCH,
    cfg!(target_env = "musl"),
  ) {
    install_native(tool, &recipe, stage).await
  } else if cfg!(any(target_os = "macos", target_os = "linux"))
    && let Some(recipe) = npm::recipe(tool)
  {
    npm::install(stage.path(), recipe).await
  } else {
    Err("There is no managed installation recipe for this tool on this host".into())
  }
}

#[derive(Clone)]
struct NativeRecipe {
  repo: &'static str,
  asset: String,
  target: String,
}

fn native_recipe(tool: ToolId, os: &str, arch: &str, musl: bool) -> Option<NativeRecipe> {
  if !matches!(arch, "x86_64" | "aarch64") {
    return None;
  }
  match tool {
    ToolId::Codex => {
      let target = match os {
        "macos" => format!("{arch}-apple-darwin"),
        "linux" => format!("{arch}-unknown-linux-musl"),
        "windows" => format!("{arch}-pc-windows-msvc"),
        _ => return None,
      };
      Some(NativeRecipe {
        repo: "openai/codex",
        asset: format!("codex-package-{target}.tar.gz"),
        target,
      })
    }
    ToolId::OpenCode => {
      let arch = if arch == "aarch64" { "arm64" } else { "x64-baseline" };
      let (target, extension) = match os {
        "macos" => ("darwin", "zip"),
        "linux" => ("linux", "tar.gz"),
        "windows" => ("windows", "zip"),
        _ => return None,
      };
      let suffix = if os == "linux" && musl { "-musl" } else { "" };
      Some(NativeRecipe {
        repo: "anomalyco/opencode",
        asset: format!("opencode-{target}-{arch}{suffix}.{extension}"),
        target: target.into(),
      })
    }
    _ => None,
  }
}

#[derive(serde::Deserialize)]
struct Release {
  tag_name: String,
  assets: Vec<Asset>,
}

#[derive(serde::Deserialize)]
struct Asset {
  name: String,
  browser_download_url: Url,
  size: u64,
  digest: Option<String>,
}

#[derive(serde::Deserialize)]
struct CodexManifest {
  version: String,
  target: String,
  entrypoint: PathBuf,
}

async fn install_native(
  tool: ToolId,
  recipe: &NativeRecipe,
  stage: &Arc<tempfile::TempDir>,
) -> Result<StagedTool, String> {
  let staging = stage.path();
  let client = distribution_client(Source::GitHub)?;
  let release_url = format!("https://api.github.com/repos/{}/releases/latest", recipe.repo);
  let release: Release = fetch_json(&client, &release_url).await?;
  let tag = release.tag_name.as_str();
  let version = tag
    .strip_prefix("rust-v")
    .or_else(|| tag.strip_prefix('v'))
    .unwrap_or(tag);
  semver::Version::parse(version).map_err(|_| "The official release does not have a valid version")?;
  let mut assets = release.assets.iter().filter(|asset| asset.name == recipe.asset);
  let asset = assets
    .next()
    .ok_or("The official release has no package for this host")?;
  if assets.next().is_some() {
    return Err("The official release has ambiguous packages for this host".into());
  }
  let digest = asset
    .digest
    .as_deref()
    .and_then(|value| value.strip_prefix("sha256:"))
    .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .ok_or("The official package lacks a valid SHA-256 digest")?
    .to_ascii_lowercase();
  let expected_url = format!(
    "https://github.com/{}/releases/download/{tag}/{}",
    recipe.repo, recipe.asset
  );
  if asset.browser_download_url.as_str() != expected_url {
    return Err("The official package has an unexpected download URL".into());
  }
  let download = staging.join("package.download");
  let observed =
    download_digest::<Sha256>(&client, asset.browser_download_url.clone(), &download, Some(asset.size)).await?;
  if hex_digest(&observed) != digest {
    return Err("The official package failed SHA-256 verification".into());
  }

  let payload = staging.join("package");
  let destination = payload.clone();
  let stage_guard = Arc::clone(stage);
  let asset_name = recipe.asset.clone();
  tokio::task::spawn_blocking(move || {
    let _stage_guard = stage_guard;
    archive::unpack(&download, &asset_name, &destination)
  })
  .await
  .map_err(|_| "Could not unpack the official package")??;
  std::fs::remove_file(staging.join("package.download")).map_err(|_| "Could not clean up the downloaded archive")?;

  let entrypoint = match tool {
    ToolId::Codex => {
      let manifest: CodexManifest = read_json_file(&payload.join("codex-package.json"))?;
      let expected = Path::new(if cfg!(windows) { "bin/codex.exe" } else { "bin/codex" });
      if manifest.version != version || manifest.target != recipe.target || manifest.entrypoint != expected {
        return Err("The Codex package metadata does not match the selected release and target".into());
      }
      manifest.entrypoint
    }
    ToolId::OpenCode => {
      let name = if cfg!(windows) { "opencode.exe" } else { "opencode" };
      let mut available = [PathBuf::from(name), Path::new("opencode").join(name)]
        .into_iter()
        .filter(|path| payload.join(path).is_file());
      let entrypoint = available
        .next()
        .ok_or("The official OpenCode package has no CLI entrypoint")?;
      if available.next().is_some() {
        return Err("The official OpenCode package has ambiguous CLI entrypoints".into());
      }
      archive::mark_executable(&payload.join(&entrypoint))?;
      entrypoint
    }
    _ => return Err("This tool is not supplied as a native release".into()),
  };

  verify_version(&payload.join(&entrypoint), version).await?;
  Ok(StagedTool {
    version: version.into(),
    entrypoint: Path::new("package").join(entrypoint),
    artifact_digest: format!("sha256:{digest}"),
  })
}

enum Source {
  GitHub,
  Npm,
}

fn distribution_client(source: Source) -> Result<Client, String> {
  Client::builder()
    .user_agent("tokn-session-tool-installer")
    .connect_timeout(Duration::from_secs(20))
    .timeout(Duration::from_secs(10 * 60))
    .redirect(reqwest::redirect::Policy::custom(move |attempt| {
      let allowed = match source {
        Source::GitHub => matches!(
          attempt.url().host_str(),
          Some(
            "github.com" | "api.github.com" | "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
          )
        ),
        Source::Npm => attempt.url().host_str() == Some("registry.npmjs.org"),
      };
      if attempt.previous().len() >= 5
        || attempt.url().scheme() != "https"
        || !attempt.url().username().is_empty()
        || attempt.url().password().is_some()
        || !allowed
      {
        attempt.error("Unapproved tool distribution redirect")
      } else {
        attempt.follow()
      }
    }))
    .build()
    .map_err(|_| "Could not initialize tool distribution networking".into())
}

async fn fetch_json<T: DeserializeOwned>(client: &Client, url: &str) -> Result<T, String> {
  let mut response = client
    .get(url)
    .send()
    .await
    .and_then(reqwest::Response::error_for_status)
    .map_err(|_| "Could not read official tool distribution metadata")?;
  let mut bytes = Vec::new();
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|_| "Could not read official tool distribution metadata")?
  {
    if bytes.len().saturating_add(chunk.len()) > METADATA_LIMIT {
      return Err("Official tool distribution metadata exceeds its size limit".into());
    }
    bytes.extend_from_slice(&chunk);
  }
  serde_json::from_slice(&bytes).map_err(|_| "Official tool distribution metadata is invalid".into())
}

fn read_json_file<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
  use std::io::Read;
  let mut bytes = Vec::new();
  std::fs::File::open(path)
    .map_err(|_| "The installed package metadata is missing")?
    .take(METADATA_LIMIT as u64 + 1)
    .read_to_end(&mut bytes)
    .map_err(|_| "Could not read installed package metadata")?;
  if bytes.len() > METADATA_LIMIT {
    return Err("Installed package metadata exceeds its size limit".into());
  }
  serde_json::from_slice(&bytes).map_err(|_| "Installed package metadata is invalid".into())
}

async fn download_digest<D: Digest>(
  client: &Client,
  url: Url,
  path: &Path,
  expected: Option<u64>,
) -> Result<Vec<u8>, String> {
  if expected.is_some_and(|bytes| bytes == 0 || bytes > DOWNLOAD_LIMIT) {
    return Err("The official tool package exceeds its size limit".into());
  }
  let mut response = client
    .get(url)
    .send()
    .await
    .and_then(reqwest::Response::error_for_status)
    .map_err(|_| "Could not download the official tool package")?;
  let mut file = tokio::fs::OpenOptions::new()
    .write(true)
    .create_new(true)
    .open(path)
    .await
    .map_err(|_| "Could not open private tool download storage")?;
  let mut digest = D::new();
  let mut bytes = 0u64;
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|_| "The tool download was interrupted")?
  {
    bytes = bytes.saturating_add(chunk.len() as u64);
    if bytes > expected.unwrap_or(DOWNLOAD_LIMIT) {
      return Err("The official tool package exceeds its size limit".into());
    }
    file
      .write_all(&chunk)
      .await
      .map_err(|_| "Could not save the downloaded tool package")?;
    digest.update(chunk);
  }
  if bytes == 0 || expected.is_some_and(|expected| bytes != expected) {
    return Err("The official tool package did not match its expected size".into());
  }
  file
    .sync_all()
    .await
    .map_err(|_| "Could not persist the downloaded tool package")?;
  Ok(digest.finalize().to_vec())
}

fn hex_digest(bytes: &[u8]) -> String {
  bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn disposable_environment(command: &mut Command, home: &Path) {
  command
    .env_clear()
    .env("HOME", home)
    .env("USERPROFILE", home)
    .env("XDG_CONFIG_HOME", home)
    .env("XDG_CACHE_HOME", home)
    .env("XDG_DATA_HOME", home)
    .env("CODEX_HOME", home)
    .env("TMPDIR", home)
    .env("TEMP", home)
    .env("TMP", home)
    .current_dir(home)
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);
  #[cfg(unix)]
  command.env("PATH", "/usr/bin:/bin");
  #[cfg(windows)]
  for name in ["SystemRoot", "WINDIR"] {
    if let Some(value) = std::env::var_os(name) {
      command.env(name, value);
    }
  }
}

fn disposable_home() -> Result<tempfile::TempDir, String> {
  let mut builder = tempfile::Builder::new();
  builder.prefix("tokn-tool-");
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    builder.permissions(std::fs::Permissions::from_mode(0o700));
  }
  builder
    .tempdir()
    .map_err(|_| "Could not create private temporary tool state".into())
}

async fn verify_version(executable: &Path, expected: &str) -> Result<(), String> {
  let home = disposable_home()?;
  let mut command = Command::new(executable);
  disposable_environment(&mut command, home.path());
  command.arg("--version").stdout(Stdio::piped());
  let mut child = command.spawn().map_err(|_| "The downloaded tool could not start")?;
  let mut stdout = child
    .stdout
    .take()
    .ok_or("The downloaded tool's version output is unavailable")?;
  let mut bytes = Vec::new();
  let status = tokio::time::timeout(Duration::from_secs(20), async {
    (&mut stdout).take(16 * 1024 + 1).read_to_end(&mut bytes).await?;
    drop(stdout);
    child.wait().await
  })
  .await
  .map_err(|_| "The downloaded tool did not finish its version check")?
  .map_err(|_| "Could not read the downloaded tool version")?;
  let reported = std::str::from_utf8(&bytes).map_err(|_| "The downloaded tool returned invalid version output")?;
  if bytes.len() > 16 * 1024 || !status.success() || !reported.split_whitespace().any(|word| word == expected) {
    return Err("The downloaded tool did not report the verified release version".into());
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn recipes_select_the_complete_codex_package_and_arch_specific_opencode() {
    let codex = native_recipe(ToolId::Codex, "macos", "aarch64", false).unwrap();
    assert_eq!(codex.asset, "codex-package-aarch64-apple-darwin.tar.gz");
    let opencode = native_recipe(ToolId::OpenCode, "linux", "x86_64", true).unwrap();
    assert_eq!(opencode.asset, "opencode-linux-x64-baseline-musl.tar.gz");
    assert!(native_recipe(ToolId::Codex, "linux", "riscv64", false).is_none());
  }
}
