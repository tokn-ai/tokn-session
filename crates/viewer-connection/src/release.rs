use reqwest::{Client, StatusCode, redirect::Policy};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{fs::File, io::SeekFrom, time::Duration};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

const REPOSITORY: &str = "tokn-ai/tokn-session";
pub(super) const RELEASE_TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));
const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;

pub(super) struct DownloadedServer {
  file: File,
  sha256: String,
}

impl DownloadedServer {
  pub(super) fn into_parts(self) -> (File, String) {
    (self.file, self.sha256)
  }

  #[cfg(test)]
  pub(super) fn test_fixture(source: &std::path::Path) -> Result<Self, String> {
    use std::io::{Seek, Write};

    let bytes = std::fs::read(source).map_err(|error| error.to_string())?;
    let mut file = tempfile::tempfile().map_err(|error| error.to_string())?;
    file.write_all(&bytes).map_err(|error| error.to_string())?;
    file.rewind().map_err(|error| error.to_string())?;
    Ok(Self {
      sha256: format!("{:x}", Sha256::digest(&bytes)),
      file,
    })
  }
}

#[derive(Deserialize)]
struct ReleaseMetadata {
  tag_name: String,
  draft: bool,
  prerelease: bool,
  assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
  name: String,
  browser_download_url: String,
  state: String,
  digest: Option<String>,
  size: u64,
}

struct Artifact {
  url: String,
  sha256: String,
  size: u64,
}

pub(super) async fn download(target: &str) -> Result<DownloadedServer, String> {
  if !matches!(
    target,
    "x86_64-unknown-linux-gnu" | "aarch64-unknown-linux-gnu" | "x86_64-apple-darwin" | "aarch64-apple-darwin"
  ) {
    return Err("Tokn does not publish an SSH server for this platform".into());
  }

  let metadata_client = client(Policy::none())?;
  let release = fetch_release(&metadata_client).await?;
  let artifact = select_artifact(release, target)?;
  let asset_client = client(Policy::custom(|redirect| {
    let url = redirect.url();
    if redirect.previous().len() >= 5
      || url.scheme() != "https"
      || url.port_or_known_default() != Some(443)
      || !url.username().is_empty()
      || url.password().is_some()
      || !matches!(
        url.host_str(),
        Some("github.com" | "objects.githubusercontent.com" | "release-assets.githubusercontent.com")
      )
    {
      redirect.error("Unapproved Tokn release download redirect")
    } else {
      redirect.follow()
    }
  }))?;
  save_artifact(&asset_client, artifact).await
}

fn client(redirect: Policy) -> Result<Client, String> {
  Client::builder()
    .user_agent(concat!("tokn-session/", env!("CARGO_PKG_VERSION")))
    .https_only(true)
    .connect_timeout(Duration::from_secs(15))
    .read_timeout(Duration::from_secs(30))
    .timeout(Duration::from_secs(10 * 60))
    .redirect(redirect)
    .build()
    .map_err(|_| "Could not initialize Tokn release networking".into())
}

async fn fetch_release(client: &Client) -> Result<ReleaseMetadata, String> {
  let mut response = client
    .get(format!(
      "https://api.github.com/repos/{REPOSITORY}/releases/tags/{RELEASE_TAG}"
    ))
    .header(reqwest::header::ACCEPT, "application/vnd.github+json")
    .timeout(Duration::from_secs(30))
    .send()
    .await
    .map_err(|_| "Could not reach the official Tokn release registry")?;
  if response.status() == StatusCode::NOT_FOUND {
    return Err(format!("Tokn {RELEASE_TAG} has no published SSH server release"));
  }
  if !response.status().is_success() {
    return Err("Could not read official Tokn release metadata".into());
  }
  let mut bytes = Vec::new();
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|_| "Could not read official Tokn release metadata")?
  {
    if chunk.len() > MAX_METADATA_BYTES - bytes.len() {
      return Err("Tokn release metadata exceeds its size limit".into());
    }
    bytes.extend_from_slice(&chunk);
  }
  serde_json::from_slice(&bytes).map_err(|_| "Invalid Tokn release metadata".into())
}

fn select_artifact(release: ReleaseMetadata, target: &str) -> Result<Artifact, String> {
  if release.tag_name != RELEASE_TAG || release.draft || release.prerelease {
    return Err("Tokn release metadata does not match the client release".into());
  }
  let name = format!("tokn-viewer-api-{target}");
  let mut found = release.assets.into_iter().filter(|asset| asset.name == name);
  let asset = found
    .next()
    .ok_or_else(|| format!("Tokn {RELEASE_TAG} has no prebuilt SSH server for {target}"))?;
  if found.next().is_some() || asset.state != "uploaded" || !(1..=MAX_BINARY_BYTES).contains(&asset.size) {
    return Err("Invalid Tokn SSH server release asset".into());
  }
  let url = format!("https://github.com/{REPOSITORY}/releases/download/{RELEASE_TAG}/{name}");
  if asset.browser_download_url != url {
    return Err("Unexpected Tokn SSH server download URL".into());
  }
  let sha256 = asset
    .digest
    .as_deref()
    .and_then(|digest| digest.strip_prefix("sha256:"))
    .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .ok_or("The official Tokn SSH server is missing a valid SHA-256 digest")?
    .to_ascii_lowercase();
  Ok(Artifact {
    url,
    sha256,
    size: asset.size,
  })
}

async fn save_artifact(client: &Client, artifact: Artifact) -> Result<DownloadedServer, String> {
  let mut response = client
    .get(&artifact.url)
    .send()
    .await
    .map_err(|_| "Could not download the official Tokn SSH server")?;
  if !response.status().is_success() {
    return Err("Could not download the official Tokn SSH server".into());
  }
  if response.content_length().is_some_and(|length| length != artifact.size) {
    return Err("The Tokn SSH server does not match its expected download size".into());
  }
  // Keep the verified file open so the upload never reopens a path that
  // could have been replaced in a shared temporary directory.
  let file = tempfile::tempfile().map_err(|_| "Could not create private Tokn download storage")?;
  let mut file = tokio::fs::File::from_std(file);
  let mut size = 0;
  let mut digest = Sha256::new();
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|_| "The Tokn SSH server download was interrupted")?
  {
    if chunk.len() as u64 > artifact.size - size {
      return Err("The Tokn SSH server exceeds its expected download size".into());
    }
    size += chunk.len() as u64;
    digest.update(&chunk);
    file
      .write_all(&chunk)
      .await
      .map_err(|_| "Could not save the downloaded Tokn SSH server")?;
  }
  verify_download(&artifact, size, digest)?;
  file
    .flush()
    .await
    .map_err(|_| "Could not finish saving the downloaded Tokn SSH server")?;
  file
    .seek(SeekFrom::Start(0))
    .await
    .map_err(|_| "Could not rewind the verified Tokn SSH server for upload")?;
  Ok(DownloadedServer {
    file: file.into_std().await,
    sha256: artifact.sha256,
  })
}

fn verify_download(artifact: &Artifact, size: u64, digest: Sha256) -> Result<(), String> {
  if size != artifact.size {
    return Err("The Tokn SSH server does not match its expected download size".into());
  }
  if format!("{:x}", digest.finalize()) != artifact.sha256 {
    return Err("The Tokn SSH server failed SHA-256 verification".into());
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  const TARGET: &str = "aarch64-apple-darwin";
  const HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

  fn metadata() -> ReleaseMetadata {
    let name = format!("tokn-viewer-api-{TARGET}");
    ReleaseMetadata {
      tag_name: RELEASE_TAG.into(),
      draft: false,
      prerelease: false,
      assets: vec![ReleaseAsset {
        browser_download_url: format!("https://github.com/{REPOSITORY}/releases/download/{RELEASE_TAG}/{name}"),
        name,
        state: "uploaded".into(),
        digest: Some(format!("sha256:{HASH}")),
        size: 3,
      }],
    }
  }

  #[test]
  fn selects_exact_published_asset_with_digest() {
    let artifact = select_artifact(metadata(), TARGET).unwrap();
    assert_eq!(artifact.sha256, HASH);
    assert_eq!(artifact.size, 3);
    assert!(select_artifact(metadata(), "x86_64-apple-darwin").is_err());

    let mut release = metadata();
    release.tag_name = "v0.0.0".into();
    assert!(select_artifact(release, TARGET).is_err());
    let mut release = metadata();
    release.prerelease = true;
    assert!(select_artifact(release, TARGET).is_err());
  }

  #[test]
  fn refuses_unverifiable_artifact_metadata() {
    let mut release = metadata();
    release.assets[0].digest = None;
    assert!(select_artifact(release, TARGET).is_err());
    let mut release = metadata();
    release.assets[0].browser_download_url.push_str("?other=asset");
    assert!(select_artifact(release, TARGET).is_err());
    let mut release = metadata();
    release.assets[0].size = MAX_BINARY_BYTES + 1;
    assert!(select_artifact(release, TARGET).is_err());
    let mut release = metadata();
    release.assets.append(&mut metadata().assets);
    assert!(select_artifact(release, TARGET).is_err());
  }

  #[test]
  fn refuses_truncated_or_modified_binary() {
    let artifact = select_artifact(metadata(), TARGET).unwrap();
    let mut original = Sha256::new();
    original.update(b"abc");
    assert!(verify_download(&artifact, 3, original).is_ok());
    let mut short = Sha256::new();
    short.update(b"ab");
    assert!(verify_download(&artifact, 2, short).is_err());
    let mut modified = Sha256::new();
    modified.update(b"abd");
    assert!(verify_download(&artifact, 3, modified).is_err());
  }
}
