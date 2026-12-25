//! Containers that do one job: whoever made them, they are removed when the job ends, fails or
//! is abandoned.

use crate::podman::{Podman, PodmanError};

/// Says that a removal failed. Each job passes its own, so the log line names the job and comes
/// from its module.
pub(crate) type Failed = fn(&str, &PodmanError);

/// Force-removes its containers when dropped.
pub(crate) struct OneOff {
	podman: Podman,
	names: Vec<String>,
	failed: Failed,
}

impl OneOff {
	pub(crate) fn new(podman: Podman, failed: Failed) -> Self {
		Self {
			podman,
			names: Vec::new(),
			failed,
		}
	}

	/// Adds a container to remove.
	pub(crate) fn arm(&mut self, name: String) {
		self.names.push(name);
	}

	/// Nothing is left to remove.
	pub(crate) fn disarm(&mut self) {
		self.names.clear();
	}

	/// Removes them now and waits for it, so that their volume mounts are gone when this
	/// returns.
	pub(crate) async fn finish(mut self) {
		remove(&self.podman, std::mem::take(&mut self.names), self.failed).await;
	}
}

impl Drop for OneOff {
	fn drop(&mut self) {
		if self.names.is_empty() {
			return;
		}
		if let Ok(runtime) = tokio::runtime::Handle::try_current() {
			let (podman, names, failed) = (
				self.podman.clone(),
				std::mem::take(&mut self.names),
				self.failed,
			);
			runtime.spawn(async move { remove(&podman, names, failed).await });
		}
	}
}

async fn remove(podman: &Podman, names: Vec<String>, failed: Failed) {
	for name in names {
		if let Err(e) = podman.remove(&name).await {
			failed(&name, &e);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::test_podman::{Behaviour, Fake};

	#[tokio::test]
	async fn it_removes_every_armed_container_and_none_once_disarmed() {
		let fake = Fake::new(Behaviour::default());
		let mut guard = OneOff::new(fake.podman.clone(), |_, _| {});
		guard.arm("kept".to_owned());
		guard.disarm();
		drop(guard);
		let mut guard = OneOff::new(fake.podman.clone(), |_, _| {});
		guard.arm("a".to_owned());
		guard.arm("b".to_owned());
		drop(guard);
		assert_eq!(fake.await_removed(2).await, ["a", "b"]);
	}
}
