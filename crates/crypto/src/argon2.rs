use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, anyhow};
use argon2::{
	Algorithm, Argon2, Params, PasswordHasher, PasswordVerifier, Version, password_hash,
	password_hash::phc::PasswordHash,
};
use tokio::{sync::Semaphore, task};
use zeroize::Zeroizing;

/// One hash or verification at a time, so a sign-in never costs the server more than the
/// 64 MiB of a single hash, however many arrive at once and whatever the machine: one
/// permit per core let a 16-core host spend 1 GiB on a burst. The others wait their turn,
/// about 100 ms per hash ahead of them.
static LIMIT: Semaphore = Semaphore::const_new(1);

/// The same for hashing a new account's password, a permit of its own: registration is open to
/// anyone on an open instance, and a flood of it must not make sign-in wait behind its hashes.
static SIGNUP_LIMIT: Semaphore = Semaphore::const_new(1);

/// Registrations that may wait for [`SIGNUP_LIMIT`] (one more is hashing); a further one is
/// turned away at once instead of queueing without bound.
pub const SIGNUP_QUEUE: usize = 32;

static SIGNUP_WAITING: AtomicUsize = AtomicUsize::new(0);

/// A place in the registration queue, given back when dropped (also when the request is).
struct Queued;

impl Queued {
	fn join() -> Option<Self> {
		if SIGNUP_WAITING.fetch_add(1, Ordering::AcqRel) > SIGNUP_QUEUE {
			SIGNUP_WAITING.fetch_sub(1, Ordering::AcqRel);
			return None;
		}
		Some(Self)
	}
}

impl Drop for Queued {
	fn drop(&mut self) {
		SIGNUP_WAITING.fetch_sub(1, Ordering::AcqRel);
	}
}

#[cfg(all(feature = "weak-hashing", not(debug_assertions)))]
compile_error!("`weak-hashing` is for tests: a release build must hash passwords with full cost");

/// What a password hash costs: KiB of memory, iterations and lanes.
type Cost = (u32, u32, u32);

const HARDENED: Cost = (64 * 1024, 3, 4);

const COST: Cost = if cfg!(feature = "weak-hashing") {
	(32, 1, 4)
} else {
	HARDENED
};

fn argon2((memory, iterations, lanes): Cost) -> anyhow::Result<Argon2<'static>> {
	Ok(Argon2::new(
		Algorithm::Argon2id,
		Version::V0x13,
		Params::new(memory, iterations, lanes, None).map_err(|e| anyhow!(e))?,
	))
}

/// A valid Argon2id hash nobody knows the password of, for [`verify_unknown`]. An invalid
/// PHC string would short-circuit `PasswordHash::new` and return in microseconds instead of
/// the full ~100 ms argon2 window.
static DUMMY_HASH: LazyLock<String> = LazyLock::new(|| {
	argon2(COST)
		.expect("valid argon2 params")
		.hash_password(b"__podkit_timing_sentinel__")
		.expect("failed to compute dummy hash")
		.to_string()
});

/// Hashes a password using Argon2id and a cryptographically random salt.
///
/// The password is zeroed from memory after hashing. The returned string is a
/// PHC-formatted hash safe to store directly in the database.
///
/// Runs on a blocking thread pool to avoid stalling the async runtime.
///
/// # Errors
/// Fails if the Argon2 parameters are invalid or the hashing operation fails.
pub async fn hash(password: Zeroizing<String>) -> anyhow::Result<String> {
	hash_under(&LIMIT, password).await
}

/// [`hash`] for the password of a new account, under its own permit and a bounded queue of
/// [`SIGNUP_QUEUE`] waiters, so registrations never hold up sign-in. `None` when the queue is
/// full: the caller turns the request away.
///
/// # Errors
/// As [`hash`].
pub async fn hash_signup(password: Zeroizing<String>) -> anyhow::Result<Option<String>> {
	let Some(_place) = Queued::join() else {
		return Ok(None);
	};
	hash_under(&SIGNUP_LIMIT, password).await.map(Some)
}

async fn hash_under(
	limit: &'static Semaphore,
	password: Zeroizing<String>,
) -> anyhow::Result<String> {
	let _permit = limit.acquire().await.context("argon2 limiter closed")?;
	task::spawn_blocking(move || {
		Ok(argon2(COST)?
			.hash_password(password.as_bytes())
			.map_err(|e| anyhow!(e).context("failed to hash password"))?
			.to_string())
	})
	.await
	.context("panic in hash()")?
}

/// Verifies a plaintext password against an Argon2id PHC hash.
///
/// Returns `true` if the password matches, `false` if it does not.
/// The password is zeroed from memory after verification.
///
/// Runs on a blocking thread pool to avoid stalling the async runtime.
///
/// # Errors
/// Fails if `hash` is not a valid PHC string or the Argon2 operation fails.
pub async fn verify(password: Zeroizing<String>, hash: String) -> anyhow::Result<bool> {
	check(password, move || hash).await
}

/// Spends the time a [`verify`] takes, for a sign-in whose user does not exist: the
/// response time then does not say which emails have an account.
///
/// # Errors
/// Fails if the Argon2 operation fails.
pub async fn verify_unknown(password: Zeroizing<String>) -> anyhow::Result<()> {
	check(password, || DUMMY_HASH.clone()).await.map(drop)
}

/// `hash` runs on the blocking thread with the permit held, so the first [`DUMMY_HASH`],
/// itself a full hash, is neither on an async worker nor outside the limit.
async fn check(
	password: Zeroizing<String>,
	hash: impl FnOnce() -> String + Send + 'static,
) -> anyhow::Result<bool> {
	let _permit = LIMIT.acquire().await.context("argon2 limiter closed")?;
	task::spawn_blocking(move || {
		let hash = hash();
		let hash =
			PasswordHash::new(&hash).map_err(|e| anyhow!(e).context("invalid password hash"))?;

		match argon2(COST)?.verify_password(password.as_bytes(), &hash) {
			Ok(()) => Ok(true),
			Err(password_hash::Error::PasswordInvalid) => Ok(false),
			Err(e) => Err(anyhow!(e).context("failed to verify password")),
		}
	})
	.await
	.context("panic in verify()")?
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	/// What a server hashes with, whatever `weak-hashing` does to this build.
	#[test]
	fn a_password_costs_64_mib_and_three_passes() {
		let hash = argon2(HARDENED).unwrap().hash_password(b"x").unwrap();
		assert!(
			hash.to_string()
				.starts_with("$argon2id$v=19$m=65536,t=3,p=4$"),
			"{hash}"
		);
	}

	/// Tests that count the registration queue, fill it or hold a permit run one at a time.
	static QUEUE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

	#[tokio::test]
	async fn the_signup_queue_holds_one_hashing_and_a_few_waiting_and_turns_the_rest_away() {
		let _alone = QUEUE_TESTS.lock().await;
		let places: Vec<_> = (0..=SIGNUP_QUEUE)
			.map(|_| Queued::join().unwrap())
			.collect();
		assert!(Queued::join().is_none(), "one more than the queue holds");
		drop(places);
		assert_eq!(
			SIGNUP_WAITING.load(Ordering::Acquire),
			0,
			"places given back"
		);
		assert!(Queued::join().is_some());
	}

	/// The shared sign-in permit is held, as a burst of sign-ins holds it: a registration still
	/// hashes. (The reverse is the next test.)
	#[tokio::test]
	async fn a_sign_in_holding_its_permit_does_not_hold_up_registration() {
		let _alone = QUEUE_TESTS.lock().await;
		let _signin = LIMIT.acquire().await.unwrap();
		let hashed = tokio::time::timeout(
			Duration::from_secs(20),
			hash_signup(Zeroizing::new("correct horse".to_owned())),
		)
		.await;
		assert!(hashed.is_ok(), "registration waited for the sign-in permit");
	}

	#[tokio::test]
	async fn a_registration_holding_its_permit_does_not_hold_up_sign_in() {
		let _alone = QUEUE_TESTS.lock().await;
		let _signup = SIGNUP_LIMIT.acquire().await.unwrap();
		let verified = tokio::time::timeout(
			Duration::from_secs(20),
			verify_unknown(Zeroizing::new("whatever".to_owned())),
		)
		.await;
		assert!(
			verified.is_ok(),
			"sign-in waited for the registration permit"
		);
	}
}
