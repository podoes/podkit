## What & why

<!-- What changes, and why. Link the issue if any (Closes #123). -->

## Checklist

- [ ] `cargo fmt --all` / `cargo clippy --workspace --all-targets --all-features`
- [ ] `cargo test --workspace` passes
- [ ] Migrations added under `crates/core/migrations` with matching `.down.sql` (if schema touched)

## Proof

<!-- For each behavior this PR changes: the scenario id (prova), test name, Verus function or TLA+ model that proves it, and the CI job where it ran green.
     Something you could not prove goes in prova.toml as an `unproven` entry with an open issue, not here as prose. -->
- [ ] Every changed user-facing path is in a feature of `prova.toml` (`e2e / map` passes)
- [ ] I saw each new test or scenario fail with the fix reverted
