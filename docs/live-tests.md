# Live tests

Some tests are marked `#[ignore]` because they need a real Podman: containers, images, local
ports. The workflow `.github/workflows/live.yml` runs all of them against a rootless Podman API
socket, every night and on a push to a `live/**` branch:

```sh
cargo test --workspace --all-features -- --ignored --test-threads=1
```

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

Run one of them by hand with `cargo test -p <crate> --all-features -- --ignored <name>` where its
doc comment says what to set.
