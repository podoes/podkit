//! "One pass at a time" flags for background tasks. A claim is released when it is dropped, so a
//! pass that panics cannot leave the flag set and stop every later pass.

use std::sync::atomic::{AtomicBool, Ordering};

pub struct RunFlag(AtomicBool);

/// Holds a [`RunFlag`] until dropped.
#[must_use = "the flag is released as soon as the claim is dropped"]
pub struct Claim(&'static RunFlag);

impl RunFlag {
	pub const fn new() -> Self {
		Self(AtomicBool::new(false))
	}

	/// Takes the flag, or returns `None` while another pass holds it.
	pub fn claim(&'static self) -> Option<Claim> {
		(!self.0.swap(true, Ordering::AcqRel)).then_some(Claim(self))
	}
}

impl Default for RunFlag {
	fn default() -> Self {
		Self::new()
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		self.0.0.store(false, Ordering::Release);
	}
}

#[cfg(test)]
mod tests {
	use super::RunFlag;

	static FLAG: RunFlag = RunFlag::new();

	#[tokio::test]
	async fn a_pass_that_panics_releases_the_flag() {
		let claim = FLAG.claim().expect("a free flag is claimed");
		assert!(FLAG.claim().is_none(), "a held flag is not claimed twice");
		let pass = tokio::spawn(async move {
			let _claim = claim;
			let text = "a\u{e9}b";
			let _ = &text[..2];
		});
		assert!(pass.await.unwrap_err().is_panic());
		assert!(FLAG.claim().is_some(), "the panic released the flag");
	}
}
