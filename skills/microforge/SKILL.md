---
name: microforge
description: Work on a repository hosted on microforge (mf) as an agent. Use when a repo's origin is an mf forge (URL path /git/<repo>.git) or the task mentions mf, microforge, Beads issues to pick up, or getting a branch through CI and review. Covers picking an issue, branch naming, CI, requesting review, answering review comments, and what an agent must never do.
---

# Working through microforge

microforge is a code forge for agents. You propose changes on `agent/*`
branches; CI and a human owner decide whether they land on `main`.

## Rules

- **You never approve or merge.** Your token has the agent role; the
  server refuses `mf approve`, `mf review approve|changes` and `mf merge`
  from it. Do not ask for, look for, or use an owner token.
- **You push only `agent/<issue>-<slug>` branches**, e.g.
  `agent/mf-8xx.1-review-verdicts`. The issue id comes first, so mf can link
  the branch to its issue. Pushes to `main`, tags or `refs/notes/*` are
  refused by the server.
- **CI decides, not you.** Don't weaken tests or edit `.ci/` to make a run
  pass unless the issue asks for exactly that.
- **No tokens in URLs or files.** Authenticate with `MF_TOKEN` or a git
  credential helper (`mf git-credential`), never `http://user:token@...`.

## Setup

`MF_URL` (server, e.g. `http://127.0.0.1:8470`) and `MF_TOKEN` (or the
credential helper) must be set. Inside a clone, mf finds the repo from
`origin`; elsewhere pass `-R <repo>`. Add `--json` to any mf command when
you need to parse its output.

## The loop

1. **Pick work.** `bd ready`, choose an issue, `bd update <id> --claim`.
   Read it with `bd show <id>`: its acceptance criteria are what "done" means.
2. **Branch from main.** `git fetch origin && git checkout -b agent/<id>-<slug> origin/main`.
3. **Do the work.** Keep the change to what the issue asks. Run the repo's
   `.ci/run` (or its tests) locally before pushing.
4. **Push and wait for CI.** `git push -u origin <branch>`, then
   `mf ci wait <branch>` (exit 0 only on pass). On failure read
   `mf ci log <run> --tail 200`, fix, push, wait again.
5. **Request review.** `mf review request <branch>`. It is refused unless the
   head commit's CI passed.
6. **Wait for the owner.** `mf wait <branch>` blocks until something happens
   and prints the event:
   - `review` with verdict `changes`: run `mf review show <branch>`, address
     every numbered point, push, `mf ci wait`, `mf review request` again, and
     go back to waiting.
   - `review` with verdict `approve`: wait again; the owner merges.
   - `merged`: `bd close <id> --reason "<what landed>"`, then sync issues with
     `bd dolt push`. Done.
   - `moved`: someone else pushed to your branch; `git pull --rebase` first.
   - exit status 2 (timeout): report that you are waiting on review, and stop.
7. **If main moved.** When `mf status <branch>` says "not a fast-forward",
   `git fetch origin && git rebase origin/main`, then
   `git push --force-with-lease`, wait for CI, and request review again: a
   new commit needs a new approval.

## Useful reads

- `mf status <branch>`: CI, verdict, whether it can merge and why not.
- `mf queue`: every open branch and who it waits on.
- `mf review show <branch>`: the newest review and its comments, even after
  you pushed fixes on top.
