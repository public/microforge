# Microforge — the minimal design

1. **Git is the database.** Code, CI results and approvals live in refs of each
   bare repo (`main`, `agent/*` branches, `refs/notes/ci`, `refs/notes/review`).
   Nothing else stores state.

2. **One binary.** `mf` (Rust) serves git over HTTP and a JSON API, and the CLI
   calls the same core. Every command has `--json`, so agents never need a browser.

3. **The gate.** `main` moves only through `mf merge`, and only when that exact
   SHA has a passing CI note and a human approval. Tokens carry a role. The
   server-side hook refuses agent pushes outside `agent/*` and any token push to
   `main` or `refs/notes/*`.

4. **CI can't grade itself.** Jobs come from the repo's `.mf/workflows/` and
   run in a sandbox. Only the worker outside it writes the CI note.

5. **Issues live in git too.** Beads (`bd`) tracks the work; `bd ready` says
   what to do next. The issue ID in a branch name (`agent/mf-a1b2-fix-login`)
   links branch, CI and review without a database.

## Micro version (the first build)

One `mf` binary, one data root (`MF_ROOT`), no web UI:

- `mf serve` — git smart-HTTP via `git http-backend`, token auth, a small JSON API.
- `mf.db` — the server's bookkeeping in SQLite (mf-chb.1): tokens (stored hashed) → person, agent, repos, expiry, read-only. A `users.toml` is imported once on first open, then ignored (left for a rollback).
- `update` hook — agents may push only `agent/*`; no token push may touch
  `main`, tags or `refs/notes/*`.
- CI — `post-receive` queues the pushed SHA; a worker outside the jobs runs
  each job of `.mf/workflows/*.yml` in a throwaway checkout (bubblewrap, no
  network) and writes `refs/notes/ci`.
- `mf approve` (owner) writes `refs/notes/review` for one SHA.
- `mf merge` (owner) fast-forwards `main` only when that SHA has a `pass` CI
  note and an owner approval.
- Client commands (`mf repo`, `mf status`, `mf ci status|wait|log`,
  `mf approve`, `mf merge`) over HTTP with `MF_URL` + `MF_TOKEN`, all with `--json`.

Not in the micro version: web UI, passkeys, policy files, merge queue,
notifications, Beads integration inside `mf`, a strong CI sandbox.
