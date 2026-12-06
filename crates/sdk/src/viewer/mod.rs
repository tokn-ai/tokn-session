//! Typed Viewer API operations for interactive clients that keep session lists,
//! history windows, subscription leases, and session drafts.
//!
//! Each operation uses the same connection and authorization as [`Client`].
//! Machine-local operations require permission on the selected Viewer API.

mod history;
mod runtime;
mod session;

pub use history::*;
pub use runtime::*;
pub use session::*;

use crate::Client;

/// Operations that expose the Viewer API's full request and response types.
pub struct ViewerClient<'a> {
  client: &'a Client,
}

impl Client {
  pub fn viewer(&self) -> ViewerClient<'_> {
    ViewerClient { client: self }
  }
}

#[cfg(test)]
fn run<T>(future: impl std::future::Future<Output = T>) -> T {
  use std::task::{Context, Poll, Waker};

  let mut context = Context::from_waker(Waker::noop());
  match std::pin::pin!(future).poll(&mut context) {
    Poll::Ready(result) => result,
    Poll::Pending => panic!("The fake Viewer transport must respond immediately"),
  }
}
