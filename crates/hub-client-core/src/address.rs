//! Canonical addresses in a single Hub's machine directory.

/// Only the Hub's local namespace is accepted. Account addresses are retired.
pub fn parse_machine_address(value: &str) -> Result<&str, String> {
  let name = value
    .strip_prefix("private:")
    .ok_or("Expected an enrolled machine address")?;
  if !valid_slug(name) {
    return Err("Machine names require 1–63 lowercase letters, digits or internal hyphens".into());
  }
  Ok(name)
}

fn valid_slug(value: &str) -> bool {
  let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
  (1..=63).contains(&value.len())
    && value.bytes().all(|byte| alphanumeric(byte) || byte == b'-')
    && value.as_bytes().first().copied().is_some_and(alphanumeric)
    && value.as_bytes().last().copied().is_some_and(alphanumeric)
}

pub fn validate_machine_name(value: &str) -> Result<(), String> {
  if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
    return Err("Machine name must contain 1–128 bytes and no control characters".into());
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn addresses_only_accept_canonical_machine_slugs() {
    for name in ["a", "workstation", "host-2", &"a".repeat(63)] {
      assert_eq!(parse_machine_address(&format!("private:{name}")).unwrap(), name);
    }
    for value in [
      "a:b",
      "alice:host",
      "",
      "private:",
      "private:hello:host",
      "Private:host",
      "private:Host",
      "private:host ",
      "private:host\n",
      "private:-host",
      "private:host-",
      "private:host_name",
      "private:host.example",
      "private:host/path",
      "private:host%20",
      "private:host@key",
      "private:équipe",
      &format!("private:{}", "b".repeat(64)),
    ] {
      assert!(parse_machine_address(value).is_err(), "{value:?}");
    }
  }
}
