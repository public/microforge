# microforge's CI image

What a CI job's box runs on once mf itself runs in wicket (`sandbox = "spawn"`, mf-7b2.13): the
agent image plus Rust 1.99.1 (clippy, rustfmt), cargo-deny, cargo-nextest, and caches of every crate
both repos' lockfiles name, the RustSec advisory database and web/session's npm packages. A job's
box has no network, so everything it needs is in the image.

```sh
# As root (building an image needs it), from a microforge clone:
deploy/wicket/ci-image/build.sh /path/to/wicket-clone      # prints microforge/ci:… and its digest
```

Then put the digest (`microforge/ci:…@sha256:…`) in `../mf-spawn.toml` (copied over
`program/mf.toml` once spawning works) and in `mf.yaml`'s `zone.images`, and give mf's program `max_children` (one
job at a time: `1` is enough; the installed wicket must know `program.max_children`, wk-ti49a).

**Rebuild** when a lockfile gains a crate (a job fails with cargo's "attempting to make an HTTP
request, but --offline was specified"), when the advisory database should be refreshed (cargo
deny warns of its age), or when the toolchain moves.

**Limits.** spawn only narrows: a child's memory and cpus must fit within mf's own zone's. The
`wicket` profile asks 8g and 4 cpus, so mf's zone needs at least that while it runs alone.
