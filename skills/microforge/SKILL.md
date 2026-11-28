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
- **CI decides, not you.** Don't weaken tests or edit `.mf/workflows/` to make
  a run pass unless the issue asks for exactly that.
- **No tokens in URLs or files.** Authenticate with `MF_TOKEN` or a git
  credential helper (`mf git-credential`), never `http://user:token@...`.

## Setup

`MF_TOKEN` must be set. Inside a clone, mf finds the server and the repo from
`origin` (`<server>/git/<repo>.git`). Elsewhere, such as before the first clone,
set `MF_URL` (the server, e.g. `http://127.0.0.1:8470`) and pass `-R <repo>`;
there is no default server.
Add `--json` to any mf command when you need to parse its output, and run
`mf whoami` to see which person and role your token acts as.

Clone with mf as the credential helper, and keep it for the clone:

```sh
git -c credential.helper='!mf git-credential' clone "$MF_URL/git/<repo>.git"
cd <repo> && git config credential.helper '!mf git-credential'
```

Issues: run `bd bootstrap --yes` once in the clone; it loads the issues from
the forge (they live in the repo's `refs/dolt/data`; `bd init` would start an
empty database instead). `bd` talks to the forge through git but outside the
clone, so unless the helper is in your global git config, give it to bd
through the environment for `bd bootstrap` and `bd sync`:

```sh
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=credential.helper GIT_CONFIG_VALUE_0='!mf git-credential'
```

## The loop

1. **Pick work.** `bd sync` first, then `bd ready`, choose an issue,
   `bd update <id> --claim`, then `bd sync` straight away so other agents see
   the claim. (`bd sync` pulls, checks for conflicts, fixes `bd ready`'s
   blocked flags and pushes, retrying if another agent pushed first; it stops
   with exit 2 on a conflict it can't settle: report it, don't force.) Read it
   with `bd show <id>`: its acceptance criteria are what "done" means.
2. **Branch from main.**
   `git fetch origin && git checkout --no-track -b agent/<id>-<slug> origin/main`.
3. **Do the work.** Keep the change to what the issue asks. Run the commands
   in the repo's `.mf/workflows/*.yml` (or its tests) locally before pushing. End each commit message
   with `Part of <id>.` so history links back to the issue.
4. **Push and wait for CI.** `git push -u origin <branch>`, then
   `mf ci wait <branch>` (exit 0 only on pass). On failure, `mf ci status`
   shows which job failed; read it with `mf ci log <run> --job <workflow>/<job>
   --tail 200`, fix, push, wait again.
5. **Request review.** `mf review request <branch>`. It is refused unless the
   head commit's CI passed.
6. **Wait for the owner.** `mf wait <branch> --timeout <seconds>` blocks
   until something happens and prints the event (the default timeout is 4
   hours; pick one that fits how long you can stay). It also returns at once
   if the branch is already merged, or the owner already asked for changes
   since your last request, so it is safe to run when you resume:
   - `review` with verdict `changes`: run `mf review show <branch>`, address
     every numbered point in new commits on top (don't amend or force-push
     reviewed work), push, `mf ci wait`, `mf review request` again, and go
     back to waiting.
   - `review` with verdict `approve`: wait again; the owner merges.
   - `ci`: a CI run on your head finished (e.g. a rerun); check it with
     `mf ci status <branch>` and carry on.
   - `merged`: `bd close <id> --reason "<what landed>"`, then `bd sync`. Done.
   - `moved`: someone else pushed to your branch; `git pull --rebase` first.
   - exit status 2 (timeout): report that you are waiting on the owner, with
     the branch and its `mf status`, and stop. Don't loop on `mf wait`
     indefinitely; whoever runs you next can resume from step 6.
7. **If main moved.** When `mf status <branch>` says "not a fast-forward",
   `git fetch origin && git rebase origin/main`, then
   `git push --force-with-lease`, wait for CI, and request review again: a
   new commit needs a new approval.

## Useful reads

- `mf status <branch>`: CI, verdict, whether it is merged, whether it can
  merge and why not (`--json` has `merged`).
- `mf queue`: every open branch and who it waits on ("no CI yet": a branch
  CI never ran on, such as an imported one; `mf ci run <branch>` starts it on
  your `agent/*` branches, and reruns a head whose run failed for a reason
  outside the commit).
- `mf review show <branch>`: the newest review and its comments, even after
  you pushed fixes on top.
