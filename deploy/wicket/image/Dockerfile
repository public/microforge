# microforge's workload image (mf-7b2.7): the installation's own agent image plus mf, built from
# the source build.sh staged beside this file (src/, one commit's tree). The agent image is Debian
# bookworm, so mf is built on the same pinned Rust image wicket's agent image uses for its forwarder,
# and its glibc matches. Nothing secret is baked in: tokens and config live in the volume.
#
# Build it with deploy/wicket/build.sh, which runs `wicket image --dir` (BASE: the installation's
# agent image, wicket-entry, git, curl and the CA roots).
ARG BASE=wicket/claude-code:poc
FROM rust:1.99.1-slim-bookworm@sha256:f2c004e3d2d8b547e8cf7ffbc29205385f4e71d23e53e4e383065db5e9f822cd AS build
WORKDIR /src
COPY src/ /src/
RUN cargo build --release --locked && install -m 0755 target/release/mf /mf

FROM ${BASE}
COPY --from=build /mf /usr/local/bin/mf
# Asks for its public name, then runs mf serve on its volume.
COPY mf-start /usr/local/bin/mf-start
RUN chmod 0755 /usr/local/bin/mf-start && mf --version
WORKDIR /workspace
ENTRYPOINT []
CMD ["mf-start"]
