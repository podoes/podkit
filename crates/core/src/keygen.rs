//! `podkit generate-key`: prints a new secrets key, needing no configuration.

use std::io::Write;

const WARNING: &str = "Keep this key somewhere other than this host: without it every sealed secret in the database is unreadable.";

/// Runs the subcommand when `argv` asks for it and returns its exit code; `None` otherwise.
#[must_use]
pub fn cli() -> Option<i32> {
	if std::env::args().nth(1).as_deref() != Some("generate-key") {
		return None;
	}
	let wrote = writeln!(std::io::stdout(), "{}", crypto::age::generate_identity());
	eprintln!("{WARNING}");
	Some(i32::from(wrote.is_err()))
}

#[cfg(test)]
mod tests {
	use crypto::age::{SecretBox, generate_identity};

	#[test]
	fn generated_identity_is_a_pq_key_the_server_accepts() {
		let key = generate_identity();
		assert!(key.starts_with("AGE-SECRET-KEY-PQ-1"));
		assert!(!key.contains(char::is_whitespace));
		SecretBox::from_identity_str(&key).unwrap();
	}
}
