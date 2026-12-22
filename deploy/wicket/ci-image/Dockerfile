# microforge's CI image (mf-7b2.13): what a job's box needs to run microforge's and wicket's CI
# offline, for sandbox = "spawn" (and "wicket"). Alex, 2026-12-03 ("Why is mf 3gb?!"): built FROM
# the pinned Rust slim image itself (Debian bookworm, the same glibc as the agent image mf's box runs
# on, so mf's release build still runs there; its toolchain is the base layer, not a copy), plus:
#
# - clippy and rustfmt (wicket's rust-toolchain.toml); gcc comes with the image;
# - Node 26.13.1 and npm, from the pinned Node image wicket's agent image starts from (wicket's web
#   tests); git, git-lfs (mf's own LFS e2e test drives the real client), curl, jq, python3,
#   iproute2 and procps; wicket's box helpers (wicket-entry, wicket-fwd) from the agent image, and
#   nothing else of it (not Claude Code, which no job runs);
# - cargo-deny 0.22.2 and cargo-nextest 0.9.152, built --locked;
# - dolt 2.7.7, the Beads server's, for the Beads dump/restore round trip (tests/deploy_scripts.rs
#   runs deploy/wicket/beads/test-restore.sh), from its release at a pinned sha256 (mf-bl5f: it
#   was a 126 MB file in the repo, copied into every job's checkout);
# - a crate cache filled from each staged repo's Cargo.lock files (cargo fetch --locked), the RustSec
#   advisory database (cargo deny fetch, pinned to advisory-db-date), and an npm cache from
#   web/session's lockfile.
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
COPY advisory-db-date pin-advisory-db.sh /tmp/
# Every crate each repo's lockfiles name (its own workspaces too, e.g. wicket's fuzz/ and ci/*, whose
# lockfile preflight checks; not experiments/), and the advisory database cargo-deny reads offline.
RUN set -eu; find /src -name Cargo.lock -not -path '*/experiments/*' -not -path '*/target/*' | \
      while read -r l; do cargo fetch --locked --manifest-path "$(dirname "$l")/Cargo.toml"; done; \
    cd /src/wicket && cargo deny fetch db; \
    sh /tmp/pin-advisory-db.sh /usr/local/cargo/advisory-dbs "$(cat /tmp/advisory-db-date)"; \
    cargo deny check advisories --disable-fetch; \
    rm -rf /usr/local/cargo/registry/src /tmp/advisory-db-date /tmp/pin-advisory-db.sh; \
    chmod -R a+rwX /usr/local/cargo/registry /usr/local/cargo/advisory-dbs

# dolt's release tarball; the sha256 is of the binary it holds (the dolt the repo carried, which
# CI ran until mf-bl5f), checked before it goes in the image.
FROM rust AS dolt
ARG DOLT_VERSION=2.7.7
ARG DOLT_SHA256=1a2860c712b6f82ec631a3fa3a6d4f50d630e99ee4399b5862d8ba466acb2a36
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends curl ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && curl -fsSL "https://github.com/dolthub/dolt/releases/download/v${DOLT_VERSION}/dolt-linux-amd64.tar.gz" | tar -xz -C /tmp \
 && install -m 0755 /tmp/dolt-linux-amd64/bin/dolt /usr/local/bin/dolt \
 && echo "${DOLT_SHA256}  /usr/local/bin/dolt" | sha256sum -c - \
 && rm -rf /tmp/dolt-linux-amd64

FROM node:26.13.1-bookworm-slim@sha256:5df79989ed685e09f0a98019db4cebfb22fb9df1a53c0161664a011f7ff6b0f1 AS node

FROM node AS npm
COPY src/wicket/web/session/package.json src/wicket/web/session/package-lock.json /n/
RUN cd /n && npm ci --ignore-scripts --no-audit --no-fund --cache /opt/npm-cache && rm -rf /n \
 && chmod -R a+rwX /opt/npm-cache

# Only wicket's box helpers come from the agent image.
FROM ${BASE} AS agent

FROM rust
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates git git-lfs curl jq python3 iproute2 procps make pkg-config \
 && rm -rf /var/lib/apt/lists/* \
 && git config --system core.hooksPath /dev/null && git config --system advice.detachedHead false \
 # Debian's git-lfs registers its filter for every repo on install: undone, so git checks out
 # pointers as plain files, as before git-lfs was here, and a test that wants LFS sets it up in
 # its own repo (git lfs install --local, with its own hooks).
 && git lfs uninstall --system && ! git config --system --get-regexp '^filter\.lfs\.'
# Node and npm (wicket's web tests), as the Node image has them.
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/npm
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx
COPY --from=agent /usr/local/bin/wicket-entry /usr/local/bin/wicket-fwd /usr/local/bin/
COPY --from=dolt /usr/local/bin/dolt /usr/local/bin/dolt
# The crate cache, advisory database and tools, already writable (a job's box is thrown away after
# the job, so nothing leaks between jobs); modes made in their stages, so no second copy here.
COPY --from=caches /usr/local/cargo/registry /usr/local/cargo/registry
COPY --from=caches /usr/local/cargo/advisory-dbs /usr/local/cargo/advisory-dbs
COPY --from=tools /opt/tools/bin/ /usr/local/cargo/bin/
COPY --from=npm /opt/npm-cache /opt/npm-cache
# dolt reaches out from no box of ours (mf-bl5f): no check for its latest release on GitHub, no usage
# events flushed. metrics.disabled is in the global config of each HOME a job runs dolt with (test-restore.sh).
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    DOLT_DISABLE_VERSION_CHECKS=1 DOLT_DISABLE_EVENT_FLUSH=1 \
    CARGO_NET_OFFLINE=true npm_config_cache=/opt/npm-cache npm_config_offline=true npm_config_update_notifier=false
WORKDIR /workspace
ENTRYPOINT []
RUN rustc --version && cargo clippy --version && cargo deny --version && cargo nextest --version && node --version && npm --version \
 && git --version && git lfs version && jq --version && python3 --version && test -x /usr/local/bin/wicket-entry && test -x /usr/local/bin/wicket-fwd && test -x /usr/local/bin/dolt
