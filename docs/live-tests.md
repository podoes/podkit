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

The workflow skips these until their issue is fixed:

| Test | Issue |
|---|---|
| `template_live_three_templates_answer_through_ingress` | [#450](https://github.com/podoes/podkit/issues/450): the templates mount the data of `postgres:19` at `/var/lib/postgresql/data`, and its entrypoint refuses to start |
| `networks_live_environments_are_isolated_and_user_networks_connect` | [#461](https://github.com/podoes/podkit/issues/461): one request fails while the migrate job moves a container off `podkit` |
| `live_download_of_a_small_gguf` | [#476](https://github.com/podoes/podkit/issues/476): the downloader container still holds the volume when the job reports done, so an immediate delete gets 409 |

## Not run by that workflow

A plain GitHub runner cannot run these, so the workflow skips them by name:

| Test | Needs |
|---|---|
| `deploy_route_passes_the_gpu_through`, `which_host_config_exposes_the_gpu` | an NVIDIA GPU and a CDI spec |
| `nixpacks_output_builds_and_runs_via_podman` | the nixpacks CLI |
| `tailscale_live_key_is_well_formed` | a tailnet auth key (`TS_LIVE_AUTHKEY`) |
| `every_fully_supported_template_translates` | a checkout of Dokploy/templates (`PODKIT_COMPOSE_CORPUS`) |
| `mcp_live_stdio_lists_projects` | a running podkit and its token (`PODKIT_LIVE_URL`, `PODKIT_LIVE_TOKEN`) |
| `live_llama_cpu_serves_v1_models_on_the_podkit_network` | a 2.5 GB GGUF model |
| `unconfirmed_rules_are_reverted_and_confirmed_ones_stay` | a NixOS host: it runs the firewall helper in alpine from the host's `/nix/store` |

For a run of a few tests, set `LIVE_PACKAGES` (default `-p agent -p podkit-firewall -p podkit-core -p podkit-ui`),
`LIVE_FILTER` (test name substrings) and `LIVE_REPEAT` (times each binary runs).

The health gate tests run the agent inside the application's image, which has no libc: set
`PODKIT_LIVE_STATIC_AGENT` to a `podkit-agent` built for `x86_64-unknown-linux-musl`. Without it they
use the agent next to the test binary, which runs only where it finds its libraries (a Nix store).

Run one of them by hand with `cargo test -p <crate> --all-features -- --ignored <name>` where its
doc comment says what to set.

A test of `podkit-core` that needs `PODKIT_LIVE_PODMAN_SOCKET` and does not find it says `skipping <name>` and passes. The script lists those at the end, so a pass that did nothing is not counted as one.
