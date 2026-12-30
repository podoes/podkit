# syntax=docker/dockerfile:1

ARG RUST_VERSION=1.101.0-alpine3.24

FROM rust:${RUST_VERSION} AS build
WORKDIR /app

# openssl-*: webauthn-rs (passkeys) links OpenSSL; built statically for the musl image.
# bash, python3: scripts/build-ordered.sh. lld: the linker that takes its symbol order.
RUN apk add --no-cache bash clang lld musl-dev git pkgconf python3 openssl-dev openssl-libs-static
ENV OPENSSL_STATIC=1 RUSTFLAGS="-C link-arg=-fuse-ld=lld"

# 0 skips the second link that lays out the start-up code (docs/footprint.md): the same program,
# for builds where only its behaviour is under test.
ARG ORDERED=1
# Pull requests pass these to link the lab binaries faster. Left unset, Cargo.toml's release
# profile applies.
ARG CARGO_PROFILE_RELEASE_LTO
ARG CARGO_PROFILE_RELEASE_CODEGEN_UNITS

RUN --mount=type=bind,source=crates,target=crates \
    --mount=type=bind,source=agent,target=agent \
    --mount=type=bind,source=cli,target=cli \
    --mount=type=bind,source=e2e,target=e2e \
    --mount=type=bind,source=server,target=server \
    --mount=type=bind,source=scripts,target=scripts \
    --mount=type=bind,source=.sqlx,target=.sqlx \
    --mount=type=bind,source=Cargo.toml,target=Cargo.toml \
    --mount=type=bind,source=Cargo.lock,target=Cargo.lock \
    --mount=type=cache,target=/app/target/ \
    --mount=type=cache,target=/usr/local/cargo/git/db \
    --mount=type=cache,target=/usr/local/cargo/registry/ \
SQLX_OFFLINE=true $([ "$ORDERED" = 1 ] && echo scripts/build-ordered.sh || echo cargo build) --locked --release --bin server --bin podkit-agent --bin podkit-firewall && \
cp ./target/release/server /bin/podkit && \
cp ./target/release/podkit-agent /bin/podkit-agent-$(uname -m) && \
cp ./target/release/podkit-firewall /bin/podkit-firewall-$(uname -m)

FROM build AS e2e-runner
RUN --mount=type=bind,source=crates,target=crates \
    --mount=type=bind,source=agent,target=agent \
    --mount=type=bind,source=cli,target=cli \
    --mount=type=bind,source=e2e,target=e2e \
    --mount=type=bind,source=deploy,target=deploy \
    --mount=type=bind,source=server,target=server \
    --mount=type=bind,source=scripts,target=scripts \
    --mount=type=bind,source=.sqlx,target=.sqlx \
    --mount=type=bind,source=Cargo.toml,target=Cargo.toml \
    --mount=type=bind,source=Cargo.lock,target=Cargo.lock \
    --mount=type=cache,target=/app/target/ \
    --mount=type=cache,target=/usr/local/cargo/git/db \
    --mount=type=cache,target=/usr/local/cargo/registry/ \
SQLX_OFFLINE=true cargo build --locked --profile e2e -p podkit-e2e && \
cargo build --locked --profile e2e -p podkit-fleet --example game-panel --features ssh,install,containers,volumes,logs,stats,terminal && \
cp ./target/e2e/podkit-e2e ./target/e2e/examples/game-panel /bin/

# The binaries the end-to-end labs install: `scripts/e2e-bins.sh` writes them to target/e2e-bin.
FROM scratch AS e2e-bins
COPY --from=build /bin/podkit /bin/podkit-agent-* /bin/podkit-firewall-* /
COPY --from=e2e-runner /bin/podkit-e2e /bin/game-panel /

FROM alpine:3.25 AS final

ARG UID=10001
RUN adduser \
    --disabled-password \
    --gecos "" \
    --home "/nonexistent" \
    --shell "/sbin/nologin" \
    --no-create-home \
    --uid "${UID}" \
    appuser
RUN apk add --no-cache openssh-client ca-certificates curl && \
    mkdir -p /var/lib/podkit && chown appuser /var/lib/podkit
USER appuser

COPY --from=build /bin/podkit /bin/
COPY --from=build /bin/podkit-agent-* /usr/lib/podkit/agents/
COPY --from=build /bin/podkit-firewall-* /usr/lib/podkit/agents/
ENV AGENT_BINARIES_DIR=/usr/lib/podkit/agents DATA_DIR=/var/lib/podkit
EXPOSE 8080
CMD ["/bin/podkit"]
