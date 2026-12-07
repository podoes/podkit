//! A few short-lived helper containers (a gateway chat, an MCP tool listing, an HTTP probe) run
//! on request from the control plane. A tenant can ask for them as fast as it likes, so each
//! kind may run a couple at once; more get a busy answer instead of another container.

use tokio::sync::{Semaphore, SemaphorePermit};

/// Gateway chat requests in flight.
pub static CHAT: Semaphore = Semaphore::const_new(2);
/// MCP tool listings in flight.
pub static TOOLS: Semaphore = Semaphore::const_new(2);
/// HTTP probes in flight.
pub static PROBES: Semaphore = Semaphore::const_new(2);

/// What the control plane shows when a kind is at its bound.
pub const MESSAGE: &str = "this server is already running as many of these helper requests as it allows; try again in a moment";

/// A place for one request, or `None` when `kind` is at its bound.
#[must_use]
pub fn take(kind: &'static Semaphore) -> Option<SemaphorePermit<'static>> {
	kind.try_acquire().ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_third_request_is_refused_until_one_finishes() {
		static KIND: Semaphore = Semaphore::const_new(2);
		let first = take(&KIND).unwrap();
		let _second = take(&KIND).unwrap();
		assert!(take(&KIND).is_none());
		drop(first);
		assert!(take(&KIND).is_some());
	}
}
