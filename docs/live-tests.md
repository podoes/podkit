# Live tests

Some tests are marked `#[ignore]` because they need a real Podman: containers, images, local
ports. The workflow `.github/workflows/live.yml` runs all of them against a rootless Podman API
socket, every night and on a push to a `live/**` branch:

```sh
scripts/live-tests.sh
```

It runs the ignored tests of `agent`, `podkit-firewall`, `podkit-core` and `podkit-ui`, each test binary on a Podman with no containers left from the one before, because
rootless netavark loses its DNS when a test removes the last container of the namespace (see the
header of the script).

## Known failing

The workflow skips this one until its issue is fixed:

| Test | Issue |
|---|---|
| `networks_live_environments_are_isolated_and_user_networks_connect` | [#461](https://github.com/podoes/podkit/issues/461): one request fails while the migrate job moves a container off `podkit` |

## What the workflow sets up

Some tests need more than a Podman. The workflow installs it, and the script skips such a test by
name when the thing is missing (a run on your machine without it):

| Test | Needs | Where it comes from |
|---|---|---|
| `nixpacks_output_builds_and_runs_via_podman` | the `nixpacks` CLI on `PATH` | release v1.41.0, checked against its SHA-256 |
| `every_fully_supported_template_translates` | a checkout of Dokploy/templates in `PODKIT_COMPOSE_CORPUS` | a sparse checkout of `blueprints/` at commit `6313a2e` |
| `unconfirmed_rules_are_reverted_and_confirmed_ones_stay` | `nft` from `/nix/store` (`PODKIT_TEST_NFT`) and a static helper (`PODKIT_LIVE_STATIC_FIREWALL`), because it runs the helper in alpine with the host's store mounted | Nix from `cachix/install-nix-action`, nftables from the pinned nixpkgs, and a musl build of `podkit-firewall` |
| `live_llama_cpu_serves_v1_models_on_the_podkit_network` | the 2.5 GB `Qwen3-4B-Q4_K_M.gguf` in `PODKIT_LIVE_GGUF` | downloaded at a pinned Hugging Face revision, SHA-256 checked, cached by `actions/cache` keyed on its URL. Only the nightly schedule and a manual run (`workflow_dispatch`) do this, a push to `live/**` does not |

After the run, a step fails the job when one of the tests the workflow promises (all of the above
but the model, and the templates test of #450 and the download test of #476) did not pass, so a
skip by a missing variable cannot pass silently.

## Run by the e2e VM lab instead

`mcp_live_stdio_lists_projects` is gone. Its promise, that the server's `/mcp` endpoint answers what
`podkit mcp` relays (initialize, tools/list, a `list_projects` call), is the prova scenario
`mcp.stdio` (`e2e/src/scenarios/mcp.rs`), which runs the relay against the lab's server on every
pull request (`e2e / vm`). The relay against a stand-in server stays a normal test in
`cli/tests/mcp.rs`.

## Not run anywhere: hardware and accounts

| Test | Needs | Issue |
|---|---|---|
| `deploy_route_passes_the_gpu_through` | an NVIDIA GPU and a CDI spec | [#484](https://github.com/podoes/podkit/issues/484) |
| `which_host_config_exposes_the_gpu` | an NVIDIA GPU and a CDI spec | [#485](https://github.com/podoes/podkit/issues/485) |
| `tailscale_live_key_is_well_formed` | a tailnet auth key (`TS_LIVE_AUTHKEY`); only a key's format is checked, a real tailnet is the point | [#418](https://github.com/podoes/podkit/issues/418) |

No GitHub-hosted runner has a GPU, and no CI secret holds a tailnet key. They stay `#[ignore]`d with
that reason in the attribute, the script skips them by name, and `prova.toml` lists each as
`unproven` (`models` for the GPU, `tailscale`) so `prova check` keeps the gap visible.

For a run of a few tests, set `LIVE_PACKAGES` (default `-p agent -p podkit-firewall -p podkit-core -p podkit-ui`),
`LIVE_FILTER` (test name substrings) and `LIVE_REPEAT` (times each binary runs).

The health gate tests run the agent inside the application's image, which has no libc: set
`PODKIT_LIVE_STATIC_AGENT` to a `podkit-agent` built for `x86_64-unknown-linux-musl`. Without it they
use the agent next to the test binary, which runs only where it finds its libraries (a Nix store).

Run one of them by hand with `cargo test -p <crate> --all-features -- --ignored <name>` where its
doc comment says what to set.

A test of `podkit-core` that needs `PODKIT_LIVE_PODMAN_SOCKET` and does not find it says `skipping <name>` and passes. The script lists those at the end, so a pass that did nothing is not counted as one.
