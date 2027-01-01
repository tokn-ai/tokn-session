//! Print the public Hub address without starting a server or pairing a device.
use crate::cli_onboarding;
use qrcode::{QrCode, render::unicode::Dense1x2};
use std::{
  io::{self, IsTerminal, Write},
  path::Path,
};
use tokn_session_hub::{auth::validate_public_url, storage};
use url::Url;

pub fn show(hub: Option<&str>, state_dir: Option<&Path>) -> Result<(), String> {
  let url = phone_url(hub, state_dir)?;
  let stdout = io::stdout();
  let color = stdout.is_terminal()
    && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
    && std::env::var_os("TERM").is_none_or(|term| term != "dumb");
  render(stdout.lock(), &url, color)
}

fn phone_url(hub: Option<&str>, state_dir: Option<&Path>) -> Result<Url, String> {
  let url = match hub {
    Some(value) => validate_public_url(value)?,
    None => {
      let directory = match state_dir {
        Some(path) => path.to_owned(),
        None => storage::default_state_dir()?,
      };
      validate_public_url(&cli_onboarding::saved_hub_url(&directory)?)?
    }
  };
  let host = url.domain().unwrap_or_default().trim_end_matches('.');
  if host == "localhost" || host.ends_with(".localhost") {
    return Err("On a phone, localhost points to the phone itself. Pass --hub with the Hub's public HTTPS URL.".into());
  }
  Ok(url)
}

fn render(mut output: impl Write, url: &Url, color: bool) -> Result<(), String> {
  let code = QrCode::new(url.as_str()).map_err(|_| "The Hub URL is too long for a QR code")?;
  // Keep the four-module border and force dark modules on a light background
  // even in a dark terminal. Reset each line so the background ends at the QR.
  let (start, end) = if color { ("\x1b[30;107m", "\x1b[0m") } else { ("", "") };
  writeln!(output, "Scan to open Tokn Hub on your phone").map_err(|e| e.to_string())?;
  for line in code.render::<Dense1x2>().build().lines() {
    writeln!(output, "{start}{line}{end}").map_err(|e| e.to_string())?;
  }
  writeln!(output, "{url}").map_err(|e| e.to_string())
}
