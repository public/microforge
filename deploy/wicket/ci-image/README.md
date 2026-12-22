# microforge's CI image

What a CI job's box runs on once mf itself runs in wicket (`sandbox = "spawn"`, mf-7b2.13): the
agent image plus Rust 1.99.1 (clippy, rustfmt), cargo-deny, cargo-nextest, dolt 2.7.7 (the Beads
dump/restore round trip, at a pinned sha256), and caches of every crate
both repos' lockfiles name, the RustSec advisory database and web/session's npm packages. A job's
box has no network, so everything it needs is in the image.

```sh
# As root (building an image needs it), from a microforge clone:
deploy/wicket/ci-image/build.sh /path/to/wicket-clone      # prints microforge/ci:… and its digest
```

Then put the digest (`microforge/ci:…@sha256:…`) in `../program/mf.toml`'s `[ci]` and in `mf.yaml`'s `zone.images`, and give mf's program `max_children` (one
job at a time: `1` is enough; the installed wicket must know `program.max_children`, wk-ti49a).

**Rebuild** when a lockfile gains a crate (a job fails with cargo's "attempting to make an HTTP
request, but --offline was specified") or when the toolchain moves. The RustSec advisory database
is pinned to the last commit on or before the date in `advisory-db-date` (currently 2026-12-10),
not to the image's build date: a rebuilt image keeps the same database, so cargo deny doesn't start
failing repos on a new image of the day. To refresh it, bump `advisory-db-date` in its own commit
with the other repos' CI prepared for the new advisories (and run their main CI, deny included,
before pinning the new image). The image build itself runs `cargo deny check advisories
--disable-fetch` in wicket against the pinned database before it prints a digest, so a date that
fails deny doesn't produce an image to pin.

**Limits.** spawn only narrows: a child's memory and cpus must fit within mf's own zone's. The
`wicket` profile asks 8g and 4 cpus, so mf's zone needs at least that while it runs alone.
