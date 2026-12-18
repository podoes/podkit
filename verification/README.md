# Verification

Checks that prove a property of a piece of code for every input, where tests only try some. Each row names what is proven, the harm if it is false, the command, and the code it covers. When a covered file changes, rerun the command; move the synced commit forward only after confirming the proof still describes the code.

| Check | Property | Harm if broken | Command | Covered code | Bounds and assumptions | Synced at |
|---|---|---|---|---|---|---|
| Verus `cidr` | `Range::contains(a, b)` is true exactly when every address of `b` is in `a` (P1). `Range::minus(self, cut, out)` pushes ranges that together hold exactly the addresses of `self` not in `cut`, well formed and pairwise disjoint (P2). `Range::first` makes a well-formed range, and `halves` splits one in two disjoint halves that hold its addresses. | A denied address stays in Traefik's allow list, or an allowed one drops out (`effective_allow`). | `scripts/verus.sh` | `crates/verified/src/cidr.rs`: `mask`, `host_mask`, `Range::{bits, first, contains, halves, minus}`. `crates/proto/src/cidr.rs` calls them. Not covered: the `retain` and `dedup` steps of `effective_allow`, `Cidr::parse` (string handling), `Display`. | Ranges the caller builds are well formed (`wf`): `proto` makes them only through `Range::first` and `contains_ip`. IPv4 and IPv6 as 32 and 128 bit addresses in a `u128`. The `requires` clauses are checked by Verus for callers inside `crates/verified` only. Verus 0.2026.12.13 with Rust 1.100.1; `vstd` 0.0.0-2026-12-13-1030. | pending first merge |

Rerun after a change of `crates/verified/src/cidr.rs` or of how `crates/proto/src/cidr.rs` builds a `Range`. A normal `cargo build` erases the proofs (`vstd` is a plain dependency) and compiles the same functions.
