# 2026-12-23: mf serve died with SIGBUS when the host read mf.db

**Status:** cause known (mf-axpi); the host poll that did it was stopped. The rule below stands:
**nothing on the host may open `mf.db` while mf runs.**

## What happened

mf serve died twice on 23 Dec with signal 7 (SIGBUS), the signal of the
[9 Dec crash loop](2026-12-09-mf-crash-loop.md) but not its cause: `/tmp` had room. Both times a
poll on the host was reading mf's data root with `sqlite3 -readonly mf.db ...`, on the kept volume
that mf's box mounts.

## Cause

mf.db is in WAL mode: every connection maps `mf.db-shm`, the WAL index, into memory, and SQLite
uses file locks on it to agree who may reset it. mf serve runs under gVisor, whose file locks live
in the box's own kernel (the Sentry) and are never taken on the host. So a host process sees mf.db
unlocked, believes it is the only connection, and does what the only connection does: it
rebuilds (truncates and rewrites) `mf.db-shm`. mf's mapping of that file then points past its end
or at pages that changed under it, and mf's next touch of the WAL index is a SIGBUS.
`-readonly` doesn't help: a read-only connection still opens, locks and may reset the -shm, and
SQLite's `immutable` mode reads a database that is changing as if it weren't.

This is the same reason serve.lock is a heartbeat file rather than flock (src/serve_lock.rs):
a lock taken in one gVisor box isn't seen outside it.

## The rule

- **Never open mf.db, mf.db-wal or mf.db-shm from the host (or from another box) while mf runs**:
  no `sqlite3`, not `-readonly`, no DB browser, no `mf db snapshot` or other mf command pointed at
  the data root from outside mf's box, no backup tool that opens it as a database. Copying the
  files with cp/rsync doesn't crash mf, but the copy may be torn: don't rely on it either.
- To read mf.db, ask mf: its API and commands (`mf status`, `mf outcome`, `mf ci status`,
  `mf backup status`, ...), or a consistent copy made inside mf's box: `mf db snapshot OUT`, as
  `deploy/backup.sh` does, or the copy in the latest backup tarball. Open the copy, never the
  original.
- With mf stopped (its wicket program stopped and its box gone, serve.lock's stamp older than
  20 s), the host may open mf.db; start mf again only after that reader has closed it.

`mf db snapshot` checks this itself (mf-axpi): it refuses when serve.lock names a live mf serve
that isn't of the box it runs in (serve.lock names another hostname, or a live process here that
isn't `mf serve`), reading only serve.lock, never mf.db. A heartbeat older than 20 s, or a holder
of this box that has exited, is a stopped mf and lets it run.
