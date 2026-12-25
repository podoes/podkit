# Contributing to podkit

## Setup

In the devenv shell, `dev` runs postgres, the agent and the server in one terminal (`scripts/dev.sh`). By hand:

```sh
devenv up            # postgres + other services, see devenv.nix
cargo run -p agent -- --data-dir /tmp/pk/agent
LOCAL_AGENT_SOCKET=/tmp/pk/agent/agent.sock cargo run -p server
```

Run the last two commands in separate terminals. Requires `git`, `ssh`, a
reachable Podman socket (`systemctl --user enable --now podman.socket` for
rootless), and (for `nixpacks`-strategy builds) the `nixpacks` CLI on the
agent's `PATH`. See `.env.example` for required environment variables.

## Layout

The control plane is three crates, each a layer over the one before:

- `crates/core` (`podkit-core`): config, state, the database and its migrations, every
  domain's service and JSON API routes, jobs and the agent client. Its tests run against
  the API alone.
- `crates/ui` (`podkit-ui`): the web UI (`src/pages`, `src/components`, the stylesheets,
  `static/`). Its tests run against the whole router; a test of another crate's code that
  signs in through the pages or reads them lives here, under `src/tests`.
- `server`: `main.rs`, the binary.

`podkit_core::tests` (the `testing` feature) holds what the tests of both share. A
`#[db_test]` in `podkit-ui` names the migrations: `#[db_test(migrator = "podkit_core::db::MIGRATOR")]`.

## Before opening a PR

```sh
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
```

`scripts/test-db.sh` runs the tests against a temporary Postgres with durability off, which is
faster and leaves the devenv database alone. It takes another command as arguments, for example
`scripts/test-db.sh cargo test -p podkit-core members::`.

Pre-commit hooks (rustfmt, nixfmt) run automatically via `devenv`'s
`git-hooks.nix`, so no separate setup is needed inside the devenv shell.

## Testing

A change is done when something runs and proves it. There are three kinds of proof:

- A unit or `#[db_test]` test for the contract of one function.
- A [prova](https://github.com/podoes/prova) scenario for any behavior a user or operator can observe. `prova.toml` lists every feature, the scenarios that prove it, and the code paths it owns; `e2e / map` fails when a changed source file belongs to no feature.
- A Verus proof or a TLA+ model for the kernels and protocols in [`verification/README.md`](verification/README.md).

Rules:

- A test names the promise it guards and fails when that promise breaks. Show it failing once with the fix reverted. A test that only re-asserts a constant, a mock's echo, or that a call did not panic is not accepted.
- Never write "not tested because ..." in an issue or a PR. A claim that has no proof yet is an `unproven` entry in `prova.toml` that names an open issue (label `unproven`). `prova check --release` fails a tag while an entry marked `blocks_release` exists.
- An issue is closed only with a Proof: the scenario id, test name or model, and the CI run where it passed.

Running each kind:

```sh
prova check                          # the map against the repo
scripts/e2e-bins.sh                  # the binaries the labs install (podman)
prova run --lab vm                   # NixOS VMs; needs KVM, nix, podman, about 10 GB of free RAM
prova run --lab vm --only apps.image.deploy
scripts/verus.sh                     # Verus proofs
scripts/tlc.sh JobClaim              # a TLA+ model
```

## Database changes

Migrations live in `crates/core/migrations`. Every `NNNN_name.up.sql`
needs a matching `.down.sql`. Add/update the `sqlx` query cache after
schema or query changes:

```sh
cargo sqlx prepare --workspace -- --all-targets
```

CI runs with `SQLX_OFFLINE=true` against the committed `.sqlx/` cache, so
commit it along with your migration.

## Branches and pull requests

- `main` is the only long-lived branch. Every change reaches it through a pull request from a
  short-lived branch, and every check must pass.
- A pull request is squashed into one commit, and its title becomes the commit's subject. Write
  the title as a conventional commit (`feat:`, `fix:`, `chore:`, ...), and keep one topic per
  pull request.
- GitHub deletes the branch after the merge.
- Fill out the PR template checklist, and link the issue you're closing, if any.
- Renovate opens its updates once a week. Small ones share a pull request that merges when it is
  green. Major versions, minor versions of 0.x packages, and the images podkit installs on a
  server wait for a person.

## Releases

1. Open a pull request titled `chore(release): vX.Y.Z`. It sets the version in `Cargo.toml` and
   adds a `## vX.Y.Z` section at the top of `CHANGELOG.md`. Write the section for the person who
   upgrades, with the upgrade notes first.
2. After it merges, run the live tests on that commit: `gh workflow run live.yml --ref main`.
3. When `CI` and `live` are green on the commit, tag it:
   `git tag -a vX.Y.Z -m vX.Y.Z && git push origin vX.Y.Z`.

CI refuses a tag that differs from `Cargo.toml`, has no section in the changelog, or has no green
`live` run on its commit. Otherwise it publishes the image and the release, with that section as
its text. A published version tag is never moved: fix a mistake with a new version.

To fix an old version, branch `release/X.Y` from its last tag and open the pull request against
that branch. Push the merged commit to a `live/X.Y` branch to run the live tests on it. Bring the
fix to `main` as well.

## Reporting bugs / requesting features

Use the issue templates. For security issues, see
[SECURITY.md](SECURITY.md) instead of opening a public issue.
