# microforge's CI image (mf-7b2.13): what a job's box needs to run microforge's and wicket's CI
# offline, for sandbox = "spawn" (and "wicket"). Built FROM the installation's agent image (Debian
# bookworm with Node 26.13.1, git, curl, jq, python3), plus:
#
# - Rust 1.99.1 with clippy and rustfmt (wicket's rust-toolchain.toml), copied from the same pinned
#   Rust image wicket's agent image builds its forwarder on, and gcc to link;
# - cargo-deny 0.22.2 and cargo-nextest 0.9.152, built --locked;
# - a crate cache filled from each staged repo's Cargo.lock files (cargo fetch --locked), the RustSec
#   advisory database (cargo deny fetch), and an npm cache from web/session's lockfile.
#
# Jobs run offline (CARGO_NET_OFFLINE, npm_config_offline), so a lockfile that gains a crate needs
# this image rebuilt. Nothing secret is baked in. Build it with build.sh beside this file, which
# stages main of each repo under src/ (git archive) and runs `wicket image --dir`.
ARG BASE=wicket/claude-code:poc

FROM rust:1.99.1-slim-bookworm@sha256:f2c004e3d2d8b547e8cf7ffbc29205385f4e71d23e53e4e383065db5e9f822cd AS rust
RUN rustup component add clippy rustfmt && rustc --version && cargo clippy --version && cargo fmt --version

FROM rust AS tools
RUN cargo install --locked --root /opt/tools cargo-deny@0.22.2 cargo-nextest@0.9.152

FROM rust AS caches
# cargo-deny clones the advisory database with the git CLI, which the slim image lacks.
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends git ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=tools /opt/tools/bin/ /usr/local/cargo/bin/
COPY src/ /src/
# Every crate each repo's lockfiles name (its own workspaces too, e.g. wicket's fuzz/ and ci/*, whose
# lockfile preflight checks; not experiments/), and the advisory database cargo-deny reads offline.
RUN set -eu; find /src -name Cargo.lock -not -path '*/experiments/*' -not -path '*/target/*' | \
      while read -r l; do cargo fetch --locked --manifest-path "$(dirname "$l")/Cargo.toml"; done; \
    cd /src/wicket && cargo deny fetch db; \
    rm -rf /usr/local/cargo/registry/src

FROM ${BASE} AS npm
COPY src/wicket/web/session/package.json src/wicket/web/session/package-lock.json /n/
RUN cd /n && npm ci --ignore-scripts --no-audit --no-fund --cache /opt/npm-cache && rm -rf /n

FROM ${BASE}
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends gcc libc6-dev make pkg-config \
 && rm -rf /var/lib/apt/lists/*
COPY --from=caches /usr/local/rustup /usr/local/rustup
COPY --from=caches /usr/local/cargo /usr/local/cargo
COPY --from=npm /opt/npm-cache /opt/npm-cache
# A job's box is thrown away after the job, so these are writable without leaking between jobs.
RUN chmod -R a+rwX /usr/local/cargo /opt/npm-cache
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    CARGO_NET_OFFLINE=true npm_config_cache=/opt/npm-cache npm_config_offline=true npm_config_update_notifier=false
RUN rustc --version && cargo deny --version && cargo nextest --version && node --version
