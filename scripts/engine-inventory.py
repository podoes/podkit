#!/usr/bin/env python3
"""Lists every place podkit talks to a container engine, grouped by capability.

    python3 scripts/engine-inventory.py > docs/design/runtime-inventory.md

Reads the Rust sources of agent/, crates/, server/ and cli/, without test code. It fails on an
engine call it cannot classify, so a new call has to be added to a table below before the
inventory can be regenerated.
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TREES = ("agent/src", "crates/*/src", "server/src", "cli/src")

CAPABILITIES = (
    "containers",
    "images",
    "networks",
    "volumes",
    "events",
    "logs",
    "exec",
    "stats",
    "build",
    "system",
)

# Methods of `bollard::Docker`.
BOLLARD = {
    "containers": (
        "create_container inspect_container list_containers remove_container restart_container "
        "start_container stop_container wait_container upload_to_container download_from_container"
    ),
    "images": "create_image export_image import_image_stream inspect_image list_images remove_image",
    "networks": (
        "connect_network create_network disconnect_network inspect_network list_networks "
        "remove_network"
    ),
    "volumes": "create_volume inspect_volume list_volumes remove_volume",
    "events": "events",
    "logs": "logs",
    "exec": "create_exec start_exec inspect_exec resize_exec",
    "stats": "stats",
    "build": "build_image",
    "system": "info version",
}
BOLLARD_CAPABILITY = {m: c for c, names in BOLLARD.items() for m in names.split()}

# Everything that reaches an engine, netfilter or systemd other than through bollard:
# (label, pattern, {file: (capability, what it is used for)}).
# A file that matches a pattern and is not listed fails the run; so does a listed file that no
# longer matches.
OTHER = (
    (
        "libpod HTTP API",
        r"/libpod/|/v\d+(\.\d+)*/libpod",
        {
            "agent/src/runtimes.rs": (
                "containers",
                "`POST /libpod/containers/create` with `oci_runtime`, which the compatible API "
                "ignores",
            ),
        },
    ),
    (
        "`podman` CLI",
        r'"podman"|tools\.podman|Command::new\(\s*runtime\s*\)|unwrap_or_else\(\|\| "podman"',
        {
            "agent/src/egress.rs": (
                "networks",
                "`podman network ls` for subnets, `podman unshare --rootless-netns` to run nft, "
                "`podman --version` as a probe",
            ),
            "agent/src/networks.rs": ("networks", "reserved network name, not an invocation"),
            "agent/src/stats.rs": ("stats", "interface name prefix to skip, not an invocation"),
            "crates/core/src/control_plane_backup/restore.rs": (
                "exec",
                "`podman exec -i <container> psql` in `restore-control-plane` "
                "(`--runtime` picks another binary)",
            ),
            "crates/core/src/networks/mod.rs": (
                "networks",
                "reserved network name, not an invocation",
            ),
            "crates/ui/src/pages/settings/egress.rs": (
                "networks",
                "help text naming the binary, not an invocation",
            ),
        },
    ),
    (
        "`nft`",
        r'"nft"|tools\.nft|Command::new\(&self\.nft\)',
        {
            "agent/src/egress.rs": (
                "networks",
                "loads and lists `table inet podkit_egress` (in Podman's rootless netns, or the host's)",
            ),
            "crates/firewall/src/host.rs": (
                "networks",
                "root helper: host firewall table, no engine involved",
            ),
            "crates/firewall/src/main.rs": ("networks", "default path of `nft` for the root helper"),
            "crates/ui/src/pages/settings/egress.rs": (
                "networks",
                "help text naming the binary, not an invocation",
            ),
        },
    ),
    (
        "systemd and Podman socket units",
        r"systemctl ",
        {
            "crates/core/src/servers/bootstrap.rs": (
                "system",
                "installs the agent and firewall units, enables `podman.socket`",
            ),
            "crates/proto/src/quadlet.rs": ("system", "instructions in the eject README"),
            "crates/ui/src/pages/quadlet.rs": ("system", "instructions on the eject page"),
        },
    ),
    (
        "Engine socket handed to a container",
        r"/var/run/docker\.sock",
        {
            "agent/src/ingress/command.rs": (
                "containers",
                "Traefik's docker provider reads the Podman socket (Docker-compatible API)",
            ),
            "agent/src/ingress/setup.rs": (
                "containers",
                "Traefik's docker provider reads the Podman socket (Docker-compatible API)",
            ),
            "agent/src/podgate.rs": (
                "containers",
                "podgate reads the Podman socket (Docker-compatible API)",
            ),
        },
    ),
)

# Every process the agent starts, so that an engine CLI cannot slip in under a new name.
AGENT_PROCESSES = {
    "agent/src/egress.rs": "`nft` and `podman`, argv built from `Tools`",
    "agent/src/hardware.rs": "hardware probes (`lspci`, `nvidia-smi`, ...)",
    "agent/src/mcp_bridge.rs": "the MCP server command, inside the bridge container",
    "agent/src/nixpacks.rs": "`nixpacks` build plan",
    "agent/src/source.rs": "`git`",
}

QUADLET = r"\bproto::quadlet\b|\bquadlet::|\bproto::\{[^}]*\bquadlet\b"

errors = []


def strip_tests_and_comments(text):
    """Drops `#[cfg(test)]` modules and `//` comments."""
    text = re.sub(
        r"^([ \t]*)#\[cfg\(test\)\]\n(?:[ \t]*#\[[^\n]*\n)*[ \t]*(?:pub(?:\([a-z]+\))? )?mod \w+ \{\n"
        # A `}` alone on a line inside a string literal does not end the module.
        r".*?^\1\}\n(?=\n*(?:\Z|[ \t]*(?:#\[|//|pub|mod |fn |use |impl |const |static |struct |enum )))",
        "",
        text,
        flags=re.M | re.S,
    )
    return re.sub(r'^\s*//.*$|(?<=[;{}(,])\s+//.*$', "", text, flags=re.M)


def sources():
    out = {}
    for tree in TREES:
        for path in sorted(ROOT.glob(tree + "/**/*.rs")):
            rel = path.relative_to(ROOT).as_posix()
            parts = rel.split("/")
            if "tests" in parts or re.search(r"(^|_)tests?\.rs$|(^|_)live(_tests)?\.rs$", parts[-1]):
                continue
            out[rel] = strip_tests_and_comments(path.read_text())
    return out


def enclosing_fn(text, pos):
    found = re.findall(r"\bfn (\w+)", text[:pos])
    return found[-1] if found else "-"


def check_bindings(rel, text):
    """A client must be named so that the call patterns see it."""
    typed = re.findall(r"\b(\w+)\s*:\s*&?(?:bollard::)?(Docker|Podman)\b", text)
    bound = re.findall(r"\blet (?:mut )?(\w+) = (long_docker)\(", text)
    bound += re.findall(r"\blet (?:mut )?(\w+) = [\w.]*\b(docker)(?:\(\))?(?:\.clone\(\))?;", text)
    for name, kind in typed + bound:
        want = "podman" if kind == "Podman" else "docker"
        if not name.endswith(want):
            errors.append(f"{rel}: a {kind} client is bound to `{name}`; name it `*{want}`")


def wrapper_methods(files):
    """`Podman` method name -> capabilities of the bollard calls it makes, directly or not."""
    bodies = {}
    for text in files.values():
        for impl in re.finditer(r"^impl Podman \{\n(.*?)^\}", text, flags=re.M | re.S):
            parts = re.split(r"^\t(?:pub(?:\([a-z]+\))? )?(?:async )?fn (\w+)", impl[1], flags=re.M)
            for name, body in zip(parts[1::2], parts[2::2]):
                bodies[name] = body
    caps = {
        n: {
            BOLLARD_CAPABILITY[m]
            for m in re.findall(r"\bdocker(?:\(\))?\s*\.\s*(\w+)", body)
            if m in BOLLARD_CAPABILITY
        }
        for n, body in bodies.items()
    }
    grew = True
    while grew:
        grew = False
        for name, body in bodies.items():
            for callee in re.findall(r"\b(?:self\s*\.\s*|Self::)(\w+)", body):
                new = caps.get(callee, set()) - caps[name]
                if new:
                    caps[name] |= new
                    grew = True
    return caps


def main():
    files = sources()
    wrappers = wrapper_methods(files)
    direct = {c: set() for c in CAPABILITIES}
    users = {c: {} for c in CAPABILITIES}
    other = {label: set() for label, _, _ in OTHER}
    processes = set()
    quadlet = []

    for rel, text in files.items():
        check_bindings(rel, text)
        for m in re.finditer(r"\bdocker(?:\(\))?\s*\.\s*([a-z_0-9]+)\s*(?:::<[^>]*>)?\(", text):
            method = m[1]
            # `Ctx.docker` is cloned into a new wrapper; "docker.io" and labels have no `(`.
            if method in ("clone", "docker"):
                continue
            if method not in BOLLARD_CAPABILITY:
                errors.append(f"{rel}: unclassified engine call `docker.{method}`")
                continue
            direct[BOLLARD_CAPABILITY[method]].add((method, rel, enclosing_fn(text, m.start())))
        for m in re.finditer(r"(?:(?<!tools\.)\bpodman(?:\(\))?\s*\.\s*|\bPodman::)([a-z_0-9]+)\s*\(", text):
            method = m[1]
            if method in ("clone", "docker", "new", "connect"):
                continue
            if method not in wrappers:
                errors.append(f"{rel}: `podman.{method}` is not a method of `Podman`")
                continue
            for cap in wrappers[method]:
                users[cap].setdefault(rel, set()).add(method)
        for label, pattern, known in OTHER:
            if re.search(pattern, text):
                if rel in known:
                    other[label].add(rel)
                else:
                    errors.append(f"{rel}: unclassified use of {label}")
        if rel.startswith("agent/") and re.search(r"\bCommand::new\(", text):
            if rel in AGENT_PROCESSES:
                processes.add(rel)
            else:
                errors.append(f"{rel}: starts a process that is not in AGENT_PROCESSES")
        if re.search(QUADLET, text) or "/quadlet" in rel:
            quadlet.append(rel)

    for label, _, known in OTHER:
        errors.extend(f"{rel}: listed for {label} but does not use it" for rel in set(known) - other[label])
    errors.extend(
        f"{rel}: listed in AGENT_PROCESSES but starts none" for rel in set(AGENT_PROCESSES) - processes
    )
    if errors:
        sys.exit("\n".join(sorted(set(errors))))

    print("# Engine call inventory\n")
    print("Generated by `scripts/engine-inventory.py`; do not edit. Test code is left out.\n")
    print("## Summary\n")
    print("| Capability | Engine API methods | Call sites | Files using the `Podman` wrapper for it |")
    print("|---|---|---|---|")
    for cap in CAPABILITIES:
        methods = sorted({m for m, _, _ in direct[cap]})
        print(
            f"| {cap} | {', '.join(f'`{m}`' for m in methods) or '-'} "
            f"| {len(direct[cap])} | {len(users[cap])} |"
        )
    for cap in CAPABILITIES:
        print(f"\n## {cap}\n")
        print("Engine API calls (bollard):\n")
        for method, rel, fn in sorted(direct[cap]):
            print(f"- `{method}`: `{rel}` (`{fn}`)")
        if not direct[cap]:
            print("- none")
        if users[cap]:
            print("\nThrough the `Podman` wrapper:\n")
            for rel in sorted(users[cap]):
                print(f"- `{rel}`: {', '.join(f'`{m}`' for m in sorted(users[cap][rel]))}")
    print("\n## Outside the engine API")
    for label, _, known in OTHER:
        print(f"\n### {label}\n")
        for rel in sorted(known):
            cap, what = known[rel]
            print(f"- `{rel}` ({cap}): {what}")
        if not known:
            print("- none")
    print("\n### Processes the agent starts\n")
    for rel in sorted(AGENT_PROCESSES):
        print(f"- `{rel}`: {AGENT_PROCESSES[rel]}")
    print("\n### Quadlet\n")
    for rel in sorted(quadlet):
        print(f"- `{rel}`")


if __name__ == "__main__":
    main()
