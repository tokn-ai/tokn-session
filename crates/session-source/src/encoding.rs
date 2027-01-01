//! Bounded encoding shared by the raw feed and the service journal.
use sha2::{Digest, Sha256};
use std::io::Write;
use tokn_session_core::NormalizedRecord;

pub fn fingerprint(record: &NormalizedRecord) -> Result<[u8; 32], String> {
  Ok(Sha256::digest(encode_bounded(record, crate::MAX_NORMALIZED_RECORD_BYTES)?).into())
}

pub fn encode_bounded(value: &impl serde::Serialize, limit: usize) -> Result<Vec<u8>, String> {
  encode_into(value, limit, Vec::new())
}

pub fn encode_into(value: &impl serde::Serialize, limit: usize, mut bytes: Vec<u8>) -> Result<Vec<u8>, String> {
  struct BoundedBytes {
    bytes: Vec<u8>,
    limit: usize,
  }
  impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
      if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
        return Err(std::io::Error::other("History record exceeds the encoding size limit"));
      }
      self.bytes.extend_from_slice(bytes);
      Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }
  bytes.clear();
  let mut writer = BoundedBytes { bytes, limit };
  serde_json::to_writer(&mut writer, value).map_err(|error| error.to_string())?;
  Ok(writer.bytes)
}
