//! Read-only Grok Build summaries and durable ACP/xAI update logs.
mod normalize;
mod session_source;
mod storage;

pub use session_source::{
  GrokDecoder, GrokSessionSource, is_root_session, read_session_header_exact, verify_session_path,
};
pub use storage::{default_session_root, encode_cwd_dirname, session_path, storage_dependency_paths};

#[cfg(test)]
mod tests;
