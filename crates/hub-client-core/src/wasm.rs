//! Thin browser bindings over the same native Noise state machines.
use crate::secure::{InnerMessage, MAX_PLAINTEXT, NoiseIdentity, NoiseInitiator, SecureChannel};
use wasm_bindgen::prelude::*;

fn error(message: String) -> JsValue {
  JsValue::from_str(&message)
}

/// Ephemeral browser identity scoped to the current document.
#[wasm_bindgen(js_name = DeviceIdentity)]
pub struct WasmDeviceIdentity(NoiseIdentity);

#[wasm_bindgen(js_class = DeviceIdentity)]
impl WasmDeviceIdentity {
  pub fn generate() -> Result<Self, JsValue> {
    Ok(Self(NoiseIdentity::generate().map_err(error)?))
  }

  pub fn public_key(&self) -> String {
    self.0.public_key()
  }
}

#[wasm_bindgen(js_name = NoiseInitiator)]
pub struct WasmNoiseInitiator {
  inner: NoiseInitiator,
  record: Vec<u8>,
}

#[wasm_bindgen(js_class = NoiseInitiator)]
impl WasmNoiseInitiator {
  pub fn start(identity: &WasmDeviceIdentity, host_public_key: &str) -> Result<Self, JsValue> {
    let mut inner = NoiseInitiator::new(&identity.0, host_public_key).map_err(error)?;
    let record = inner.start().map_err(error)?;
    Ok(Self { inner, record })
  }

  pub fn record(&self) -> Vec<u8> {
    self.record.clone()
  }

  pub fn finish(self, host_record: &[u8]) -> Result<WasmNoiseChannel, JsValue> {
    Ok(WasmNoiseChannel(self.inner.finish(host_record).map_err(error)?))
  }
}

/// Noncloneable ordered transport. Any bad incoming record permanently closes it.
#[wasm_bindgen(js_name = NoiseChannel)]
pub struct WasmNoiseChannel(SecureChannel);

#[wasm_bindgen(js_class = NoiseChannel)]
impl WasmNoiseChannel {
  pub fn remote_public_key(&self) -> String {
    self.0.remote_public_key().into()
  }

  pub fn encrypt_json(&mut self, json: &str) -> Result<Vec<u8>, JsValue> {
    if json.len() > MAX_PLAINTEXT {
      return Err(error("Secure message exceeds the Noise record limit".into()));
    }
    let message: InnerMessage =
      serde_json::from_str(json).map_err(|_| error("Invalid secure protocol message".into()))?;
    self.0.encrypt(&message).map_err(error)
  }

  pub fn decrypt_json(&mut self, record: &[u8]) -> Result<String, JsValue> {
    let message = self.0.decrypt(record).map_err(error)?;
    serde_json::to_string(&message).map_err(|failure| error(failure.to_string()))
  }

  pub fn encrypt_bytes(&mut self, bytes: &[u8]) -> Result<Vec<u8>, JsValue> {
    self.0.encrypt_bytes(bytes).map_err(error)
  }

  pub fn decrypt_bytes(&mut self, record: &[u8]) -> Result<Vec<u8>, JsValue> {
    self.0.decrypt_bytes(record).map_err(error)
  }
}
