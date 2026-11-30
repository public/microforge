# Microforge — the minimal design

1. **Git is the database.** Code, CI results and reviews live in refs of each
   bare repo (`main`, branches, `refs/notes/ci`, `refs/notes/review`). The server's
   own bookkeeping (tokens, the CI spool, the merge queue, pins) is in `mf.db`.

2. **One binary.** `mf` (Rust) serves git over HTTP and a JSON API, and the CLI
   calls the same core. Every command has `--json`, so agents never need a browser.

3. **The gate.** `main` moves only through `mf merge` (or the merge queue), and only
   as a fast-forward to a SHA whose CI note says `pass`: CI from that commit's own
   `.mf/workflows/`. Nothing else holds it (mf-8n4): reviews (approve, changes,
   request) are notes for whoever reads them, and every token but a read-only one may
   push any branch and merge. Tokens have no roles (`reader` is read-only, the rest are
   labels). The server-side hook refuses every push to `main`, tags, `refs/notes/*` and
   `refs/mf/*`.

   So a CI release signature (mf-22u) attests that mf's worker built the file from a
   commit on `main`, in the run its claims name, by the publishing job as `main` had it
   before that commit was merged (mf-spl.6): a branch can't change what is built and
   signed by merging, only what a later merge builds. It does not attest that anyone
   reviewed the commit or the workflow change: a branch that changes `.mf/workflows/`
   still merges on its own green CI, until such changes are human-only paths
   (mf-spl.6's second part, with passkeys and policy).

4. **CI can't grade itself.** Jobs come from the repo's `.mf/workflows/` and
   run in a sandbox. Only the worker outside it writes the CI note.

5. **Issues live in git too.** Beads (`bd`) tracks the work; `bd ready` says
   what to do next. The issue ID in a branch name (`agent/mf-a1b2-fix-login`)
   links branch, CI and review without a database.

## Micro version (the first build)

One `mf` binary, one data root (`MF_ROOT`), no web UI:

- `mf serve` — git smart-HTTP via `git http-backend`, token auth, a small JSON API.
- `mf.db` — the server's bookkeeping in SQLite (mf-chb.1): tokens (stored hashed) → person, agent, repos, expiry, read-only. A `users.toml` is imported once on first open, then ignored (left for a rollback).
- `update` hook — any token but a read-only one pushes branches; none may push
  `main`, tags, `refs/notes/*` or `refs/mf/*`.
- CI — `post-receive` queues the pushed SHA; a worker outside the jobs runs
  each job of `.mf/workflows/*.yml` in a throwaway checkout (bubblewrap, no
  network) and writes `refs/notes/ci`.
- `mf approve` / `mf review` writes `refs/notes/review` for one SHA: a note, not a gate.
- `mf merge` fast-forwards `main` only when that SHA has a `pass` CI note;
  `mf merge --queue` lines branches up and rebases each onto `main` in turn.
- Client commands (`mf repo`, `mf status`, `mf ci status|wait|log`,
  `mf approve`, `mf merge`) over HTTP with `MF_URL` + `MF_TOKEN`, all with `--json`.

Not in the micro version: web UI, passkeys, policy files, Beads integration
inside `mf` beyond `mf prime`.
