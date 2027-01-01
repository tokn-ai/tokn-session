//! Endpoint-owned identities and authenticated Noise records.
//!
//! Hosts check the peer key against current device grants from their enrolled Hub.
mod identity;
mod noise;

pub use identity::{NoiseIdentity, decode_noise_public_key, decode_public_key};
pub use noise::{
  InnerMessage, MAX_CHUNK, MAX_DIRECT_SDP, MAX_ICE_SERVERS, MAX_PLAINTEXT, MAX_RECORD, MAX_REQUEST_BODY, MAX_STREAMS,
  NoiseInitiator, NoiseResponder, SecureChannel, validate_ice_servers,
};
