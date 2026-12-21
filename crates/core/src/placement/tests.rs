use super::*;

fn server(id: i64, name: &str, memory_mb: u64, reserved_mb: u64) -> Candidate {
	Candidate {
		id: ServerId(id),
		name: name.to_string(),
		health: State::Healthy,
		draining: false,
		memory_mb: Some(memory_mb),
		cpu_threads: Some(8),
		gpus: 0,
		reserved_memory_mb: reserved_mb,
		reserved_cpu: 0.0,
		live_memory: Some(0.3),
	}
}

fn need(memory_mb: u64) -> Requirements {
	Requirements {
		memory_mb,
		cpu: 0.5,
		gpu: false,
	}
}

fn fleet() -> Vec<Candidate> {
	vec![
		server(1, "small-busy", 4096, 3072),
		server(2, "big-idle", 16384, 2048),
		server(3, "mid", 8192, 4096),
	]
}

#[test]
fn spread_takes_the_lowest_reserved_share_and_binpack_the_highest_that_fits() {
	let spread = decide(&fleet(), &need(512), Policy::Spread).unwrap();
	assert_eq!(spread.server, ServerId(2));
	let packed = decide(&fleet(), &need(512), Policy::Binpack).unwrap();
	assert_eq!(packed.server, ServerId(1));
	assert_eq!(
		packed.why,
		"small-busy: the fullest that still fits of 3 fitting (3072 of 4096 MB reserved, needs 512 MB)."
	);
}

#[test]
fn binpack_skips_the_fullest_server_when_the_resource_does_not_fit_there() {
	let packed = decide(&fleet(), &need(2048), Policy::Binpack).unwrap();
	assert_eq!(packed.server, ServerId(3));
}

#[test]
fn ties_go_to_the_lower_id_under_both_policies() {
	let twins = vec![server(9, "b", 8192, 1024), server(4, "a", 8192, 1024)];
	assert_eq!(
		decide(&twins, &need(256), Policy::Spread).unwrap().server,
		ServerId(4)
	);
	assert_eq!(
		decide(&twins, &need(256), Policy::Binpack).unwrap().server,
		ServerId(4)
	);
}

#[test]
fn a_server_that_is_not_healthy_or_is_draining_is_never_picked() {
	let mut fleet = fleet();
	fleet[1].health = State::Suspect;
	fleet[2].draining = true;
	assert_eq!(
		decide(&fleet, &need(256), Policy::Spread).unwrap().server,
		ServerId(1)
	);
	fleet[0].health = State::Recovering;
	assert_eq!(
		decide(&fleet, &need(256), Policy::Spread).unwrap_err().0,
		"Every healthy server in the pool is being drained."
	);
	fleet[2].health = State::Down;
	assert_eq!(
		decide(&fleet, &need(256), Policy::Spread).unwrap_err().0,
		"No server in the pool is healthy."
	);
}

#[test]
fn the_gpu_filter_needs_a_server_with_a_gpu() {
	let mut fleet = fleet();
	let gpu = Requirements {
		gpu: true,
		..need(256)
	};
	assert_eq!(
		decide(&fleet, &gpu, Policy::Spread).unwrap_err().0,
		"No server in the pool that is up has a GPU."
	);
	fleet[2].gpus = 1;
	assert_eq!(
		decide(&fleet, &gpu, Policy::Binpack).unwrap().server,
		ServerId(3)
	);
	assert_eq!(
		decide(&fleet, &need(256), Policy::Spread).unwrap().server,
		ServerId(2)
	);
}

#[test]
fn a_server_without_a_hardware_snapshot_is_not_picked_and_the_error_says_why() {
	let mut unknown = server(1, "new", 0, 0);
	unknown.memory_mb = None;
	unknown.cpu_threads = None;
	assert_eq!(
		decide(&[unknown], &need(256), Policy::Spread)
			.unwrap_err()
			.0,
		"No server in the pool has reported its hardware yet, so its room is unknown."
	);
}

#[test]
fn no_fit_names_the_memory_or_the_live_use_that_removed_the_last_server() {
	assert_eq!(
		decide(&fleet(), &need(20000), Policy::Spread)
			.unwrap_err()
			.0,
		"No server in the pool has 20000 MB and 0.5 CPU unreserved."
	);
	let mut cpu_bound = fleet();
	for c in &mut cpu_bound {
		c.reserved_cpu = 7.9;
	}
	assert_eq!(
		decide(&cpu_bound, &need(256), Policy::Spread)
			.unwrap_err()
			.0,
		"No server in the pool has 256 MB and 0.5 CPU unreserved."
	);
	let mut hot = fleet();
	for c in &mut hot {
		c.live_memory = Some(0.95);
	}
	assert_eq!(
		decide(&hot, &need(256), Policy::Spread).unwrap_err().0,
		"Every server in the pool that has room is above 90 % memory use."
	);
	assert_eq!(
		decide(&[], &need(256), Policy::Spread).unwrap_err().0,
		"The environment's pool has no servers."
	);
}

/// A small deterministic generator, so the property runs the same on every machine.
struct Lcg(u64);

impl Lcg {
	fn pick<T: Copy>(&mut self, items: &[T]) -> T {
		items[usize::try_from(self.next(items.len() as u64)).unwrap()]
	}

	fn next(&mut self, below: u64) -> u64 {
		self.0 = self
			.0
			.wrapping_mul(6_364_136_223_846_793_005)
			.wrapping_add(1_442_695_040_888_963_407);
		(self.0 >> 33) % below
	}
}

#[test]
fn whatever_the_fleet_a_choice_never_overcommits_and_is_the_same_for_the_same_input() {
	let mut rng = Lcg(7);
	for round in 0..2000 {
		let fleet: Vec<Candidate> = (0..=rng.next(6))
			.map(|i| {
				let memory = 1024 * (1 + rng.next(32));
				let mut c = server(
					i64::try_from(i).unwrap() + 1,
					"s",
					memory,
					rng.next(memory + 1),
				);
				c.reserved_cpu = rng.next(9) as f64;
				c.health = rng.pick(&[State::Healthy, State::Healthy, State::Suspect, State::Down]);
				c.draining = rng.next(5) == 0;
				c.gpus = u32::try_from(rng.next(2)).unwrap();
				c.live_memory = rng.pick(&[None, Some(0.5), Some(0.95)]);
				c
			})
			.collect();
		let wanted = Requirements {
			memory_mb: 128 * (1 + rng.next(64)),
			cpu: 0.25 * (1 + rng.next(8)) as f64,
			gpu: rng.next(4) == 0,
		};
		for policy in [Policy::Spread, Policy::Binpack] {
			let first = decide(&fleet, &wanted, policy);
			assert_eq!(first, decide(&fleet, &wanted, policy), "round {round}");
			if let Ok(choice) = first {
				let picked = fleet.iter().find(|c| c.id == choice.server).unwrap();
				assert!(
					picked.reserved_memory_mb + wanted.memory_mb <= picked.memory_mb.unwrap(),
					"round {round}"
				);
				assert!(
					picked.reserved_cpu + wanted.cpu <= f64::from(picked.cpu_threads.unwrap()),
					"round {round}"
				);
				assert_eq!(picked.health, State::Healthy, "round {round}");
				assert!(!picked.draining, "round {round}");
				assert!(!wanted.gpu || picked.gpus > 0, "round {round}");
				assert!(
					picked.live_memory.is_none_or(|m| m <= MAX_LIVE_MEMORY),
					"round {round}"
				);
			}
		}
	}
}

/// `decide` as it was before `verified::placement` took over the choice: the checks as a list
/// of filters and the order of servers by `f64` division. The kernel must agree with it.
fn decide_f64(
	candidates: &[Candidate],
	need: &Requirements,
	policy: Policy,
) -> Result<Choice, NoFit> {
	type Keep = fn(&Candidate, &Requirements) -> bool;
	type Stage = (Keep, fn(&Requirements) -> String);
	if candidates.is_empty() {
		return Err(NoFit("The environment's pool has no servers.".to_string()));
	}
	let stages: [Stage; 6] = [
		(
			|c, _| c.health == State::Healthy,
			|_| "No server in the pool is healthy.".to_string(),
		),
		(
			|c, _| !c.draining,
			|_| "Every healthy server in the pool is being drained.".to_string(),
		),
		(
			|c, n| !n.gpu || c.gpus > 0,
			|_| "No server in the pool that is up has a GPU.".to_string(),
		),
		(
			|c, _| c.memory_mb.is_some() && c.cpu_threads.is_some(),
			|_| {
				"No server in the pool has reported its hardware yet, so its room is unknown."
					.to_string()
			},
		),
		(
			|c, n| {
				let (Some(memory), Some(threads)) = (c.memory_mb, c.cpu_threads) else {
					return false;
				};
				c.reserved_memory_mb + n.memory_mb <= memory
					&& c.reserved_cpu + n.cpu <= f64::from(threads)
			},
			|n| {
				format!(
					"No server in the pool has {} MB and {} CPU unreserved.",
					n.memory_mb, n.cpu
				)
			},
		),
		(
			|c, _| c.live_memory.is_none_or(|m| m <= MAX_LIVE_MEMORY),
			|_| "Every server in the pool that has room is above 90 % memory use.".to_string(),
		),
	];
	let mut left: Vec<&Candidate> = candidates.iter().collect();
	for (keep, refusal) in stages {
		left.retain(|c| keep(c, need));
		if left.is_empty() {
			return Err(NoFit(refusal(need)));
		}
	}
	let ratio =
		|c: &Candidate| c.reserved_memory_mb as f64 / c.memory_mb.unwrap_or(1).max(1) as f64;
	let best = match policy {
		Policy::Binpack => left
			.iter()
			.copied()
			.max_by(|a, b| ratio(a).total_cmp(&ratio(b)).then(b.id.0.cmp(&a.id.0))),
		Policy::Spread | Policy::Pinned => left
			.iter()
			.copied()
			.min_by(|a, b| ratio(a).total_cmp(&ratio(b)).then(a.id.0.cmp(&b.id.0))),
	}
	.expect("left is not empty");
	let verdict = match policy {
		Policy::Binpack => "the fullest that still fits",
		Policy::Spread | Policy::Pinned => "the least reserved",
	};
	Ok(Choice {
		server: best.id,
		why: format!(
			"{}: {verdict} of {} fitting ({} of {} MB reserved, needs {} MB).",
			best.name,
			left.len(),
			best.reserved_memory_mb,
			best.memory_mb.unwrap_or(0),
			need.memory_mb,
		),
	})
}

/// Servers whose shares are equal or differ in the last bits an `f64` keeps, so a wrong order
/// (a rounded share, a swapped tie) picks another server.
#[test]
fn the_kernel_orders_servers_by_share_exactly_as_the_f64_division_did() {
	const BIG: u64 = 1 << 26;
	let table: [(&[(u64, u64)], &str); 5] = [
		// 1/2 and 2/4 are the same share: the lower id wins under both policies.
		(&[(1, 2), (2, 4), (3, 4)], "equal shares"),
		// The shares differ by about 2^-52, the last bit an f64 keeps below 1.
		(&[(BIG - 1, BIG), (BIG - 2, BIG - 1)], "a hair apart"),
		(
			&[(BIG - 2, BIG - 1), (BIG - 1, BIG), (0, BIG)],
			"a hair apart, reversed",
		),
		// 99.9 % and 99.91 % round to the same whole percent.
		(
			&[(999, 1000), (9991, 10000), (9990, 10000)],
			"same whole percent",
		),
		// An empty server next to one with 0 MB, which counts as 1.
		(&[(0, 1), (0, 0), (0, 4096)], "empty"),
	];
	for (shares, name) in table {
		let fleet: Vec<Candidate> = shares
			.iter()
			.zip(1..)
			.map(|(&(reserved, memory), id)| {
				let mut c = server(id, "s", memory, reserved);
				c.reserved_cpu = 0.0;
				c
			})
			.collect();
		for policy in [Policy::Spread, Policy::Binpack] {
			assert_eq!(
				decide(&fleet, &need(0), policy),
				decide_f64(&fleet, &need(0), policy),
				"{name}, {policy:?}"
			);
		}
	}

	let mut rng = Lcg(2026);
	for round in 0..200_000 {
		let fleet: Vec<Candidate> = (0..=rng.next(7))
			.map(|i| {
				let memory = match rng.next(4) {
					0 => 1 + rng.next(8),
					1 => 1 + rng.next(4096),
					2 => BIG - rng.next(4),
					_ => 1 + rng.next(BIG),
				};
				let reserved = match rng.next(4) {
					0 => memory,
					1 => memory - memory.min(rng.next(3)),
					2 => memory / (1 + rng.next(4)),
					_ => rng.next(memory + 1),
				};
				let mut c = server(i64::try_from(i).unwrap() + 1, "s", memory, reserved);
				c.reserved_cpu = rng.next(5) as f64 * 0.5;
				c.cpu_threads = rng.pick(&[None, Some(2), Some(8)]);
				c.health = rng.pick(&[State::Healthy, State::Healthy, State::Healthy, State::Down]);
				c.draining = rng.next(8) == 0;
				c.gpus = u32::try_from(rng.next(2)).unwrap();
				c.memory_mb = rng.pick(&[Some(memory), Some(memory), Some(memory), None]);
				c.live_memory = rng.pick(&[None, Some(0.5), Some(0.9), Some(0.95)]);
				c
			})
			.collect();
		let wanted = Requirements {
			memory_mb: rng.pick(&[0, 1, 2, 128]),
			cpu: 0.25 * rng.next(12) as f64,
			gpu: rng.next(6) == 0,
		};
		for policy in [Policy::Spread, Policy::Binpack, Policy::Pinned] {
			assert_eq!(
				decide(&fleet, &wanted, policy),
				decide_f64(&fleet, &wanted, policy),
				"round {round}, {policy:?}, {fleet:?}"
			);
		}
	}
}

/// The `f64` code added the reserved and the wanted memory and wrapped (or panicked) on
/// overflow; the kernel compares without adding.
#[test]
fn a_wanted_amount_that_overflows_the_sum_does_not_fit() {
	let mut full = server(1, "s", 4096, 4096);
	full.reserved_memory_mb = u64::MAX;
	let err = decide(&[full], &need(2), Policy::Spread).unwrap_err();
	assert_eq!(
		err.0,
		"No server in the pool has 2 MB and 0.5 CPU unreserved."
	);
}
