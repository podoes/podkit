# Storage buckets: the engine

A bucket is one container per node with its data on a volume. The engine is
[Garage](https://garagehq.deuxfleurs.fr/) 2.6.0, pinned by the digest of its multi-arch index
(`crates/core/src/buckets/mod.rs`).

## Spike

Measured on 2026-12-24, x86-64, rootless Podman 6.2.1. Each engine ran as one container with an
empty data folder, then took a 30 MB multipart upload and a few small objects from the AWS CLI
2.36. Memory is the container's cgroup `memory.current`, with the anonymous part (not
reclaimable) in brackets.

| | Garage 2.6.0 | SeaweedFS 4.59 | RustFS 1.1.0 |
|---|---|---|---|
| Licence | AGPL-3.0 | Apache-2.0 | Apache-2.0 |
| Memory, fresh | 59 MiB (5) | 232 MiB (71) | 395 MiB (37) |
| Memory, after the upload | 94 MiB (7) | 427 MiB (236) | 499 MiB (107) |
| Memory, 60 s later | 89 MiB (7) | 426 MiB (236) | 301 MiB (47) |
| Image on disk | 69 MB | 826 MB | 812 MB |
| Single node | `--single-node` | `server -s3` | one data folder |
| Multipart, presigned URLs, path style | yes | yes | yes |
| Anonymous read, default | refused | refused | refused |
| Size limit per bucket, enforced | yes | not tested | not tested |
| A key per bucket | yes | yes | not tested (root key only) |
| Image for arm64 | yes | yes | yes |

The Garage figures were taken with 2.5.0 on the storage side; 2.6.0 then started on the same
data folder with the bucket, its id and its aliases intact, which is the upgrade path within 2.x.
A major version has a migration Garage documents, and podkit changes the pinned digest only with
it.

**MinIO** is out. Its community repository is archived and says it is
[no longer maintained](https://github.com/minio/minio), and its public images were withdrawn in
2026.

## Why Garage

- It idles at about a tenth of the others, which matters on a small host that holds several
  buckets ([footprint](../footprint.md)).
- It enforces a byte quota per bucket. An upload that would pass it is refused with `403`, at the
  moment it completes.
- It has per-key permissions per bucket and a per-key alias, so an application keeps using the
  bucket's name while anonymous reads resolve only a random one.
- The VM lab already runs it as the backup storage.
- Its AGPL-3.0 licence asks nothing more of podkit, which is AGPL-3.0 itself and only pulls the
  image: nothing of Garage is linked or redistributed.

## How it is run

- The container joins its environment's network and nothing else. No port is published.
- The RPC port listens on loopback and there is no admin API, so nothing on a network administers
  the engine. The agent does it with `garage json-api` through `podman exec`, payload on standard
  input, so no key is in a process's arguments.
- The RPC secret is in a mounted configuration file. No secret is in the container's environment
  or in `podman inspect`.
- The control plane never connects to a bucket. The console presigns one request and the agent
  makes it from a short-lived helper container on the bucket's network, as a health probe is made.
- Public access goes through the proxy. "The whole API" routes a host to the S3 port. "Anonymous
  read" routes one path prefix of a host to Garage's website port and replaces the `Host` header
  with the bucket's random alias. Garage's website mode cannot be limited to a prefix, so the
  prefix is the proxy's rule; it does not list objects. Public answers carry
  `Content-Security-Policy: sandbox` and `X-Content-Type-Options: nosniff`.
- A backup target on a bucket uses the bucket's public domain, so podkit's rule for the addresses
  it may connect to stays as it is.
