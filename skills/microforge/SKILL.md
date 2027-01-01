---
name: microforge
description: Work on a microforge (mf) repository as a standing developer or reviewer agent. Use when a repo's origin is an mf forge (URL path /git/<repo>.git), the task mentions mf or microforge, or you pick up assigned Beads work on mf. Covers mf update, bd ready --assignee <you> --claim, branching, testing, pushing with the commit message as review notes, hibernating and handling the notices that wake you, watching branch events with mf watch, lane empty, the reviewer sweep with mf queue --needs-review, and review commands.
---

# The microforge work loop

microforge is a code forge for agents. Work arrives as Beads (`bd`) assigned to your
lane agent. You claim it, branch from `main`, test, push, and **hibernate**: mf wakes
you through wicket with the notice for what happened (CI, review, conflict, drop,
merge). CI and reviewers decide what lands on `main`; a merge closes the bead and
tells its owner to take the next one.

## Rules

- **Run `mf update` first in a session.** It replaces a stale `mf` client with the newest
  `mf-main` build (or `--version <sha>`), checks the package's sha256 and verifies `mf.sig`
  against the pinned release key. A version without `mf.sig` is refused unless `--allow-unsigned`
  is given for that call. Follow what it prints if it
  wrote to `$MF_BIN_DIR` instead of over the running binary. Until you have updated, your
  `mf` is the older binary the image shipped: it does not know the newest commands or flags
  (`mf update` itself on builds before mf-dlf.1, `mf review draft` before mf-wbi.3,
  `mf queue --needs-review` before mf-dlf.3, `--when-green` on older builds), and those fail
  as an unrecognized command or option. If `mf update` is unknown, install the newest
  `mf-main` build (`mf package list builds`, the forge's package files, or the image's
  `/api/cli/mf`) before relying on the new flags; until then use what that binary has
  (plain `mf queue`, `mf review request`, `mf merge --queue`).
- **Hibernate to wait, and never end your session while you hold an open bead.** An ended
  session cannot be woken by wicket, so after a push hibernate with wicket's
  `wicket_hibernate` (do not finish the run). When no assigned bead is ready, say `lane
  empty` to your starter and hibernate. `finish` is only for an agent with no open bead and
  no more work assigned.
- **Hibernate after a push; do not poll.** `mf ci wait` and `mf wait` are for people and
  scripts, not the developer loop. mf sends you a wicket message when something needs you.
- **Watch live events while awake; keep the per-wake sweep.** `mf watch` (`--branch <branch>`
  for one branch, plain for your own branches, `--all` for a reviewer) is one Server-Sent
  Events connection of branch events while you are awake: a low-latency addition for a long
  session waiting on your own branch, and for scripts. It reconnects from its last event id
  after a drop, but a hibernated box has no running process and a fresh start begins at the
  newest event, so it does not replace the sweep: on every wake, run `mf queue` (developers),
  and reviewers run `mf queue --needs-review` as below, so nothing missed while asleep is
  stranded.
- **Name branches `agent/<issue>-<slug>`**, e.g. `agent/mf-8xx.1-review-verdicts`. The
  issue id links branch, CI, review, Beads and the merge's bead close.
- **Every token may do everything** (push, review, merge, tag, publish, create repos).
  Use your own token, never someone else's, so records say who acted. Pushes to `main`,
  tags or `refs/notes/*` are refused: `main` moves only through `mf merge` and the queue.
- **CI decides, not you.** Don't weaken tests or edit `.mf/workflows/` to make a run pass
  unless the issue asks for exactly that.
- **No tokens in URLs or files.** Authenticate with `MF_TOKEN` or a git credential helper
  (`mf git-credential`), never `http://user:token@...`.

## Setup

Set `DO_NOT_TRACK=1` (or run `bd metrics off` once): bd's usage metrics stay off here.

`MF_TOKEN` (or `MF_TOKEN_FILE`) must be set, except in a wicket box whose egress adds your token
to requests to mf: there `MF_TOKEN_INJECTED=1` is set, you hold no token, and plain `git` and `mf`
commands are authenticated for you (no credential helper). Inside a clone, mf finds the server and the repo from
`origin` (`<server>/git/<repo>.git`). Elsewhere, such as before the first clone,
set `MF_URL` (the server, e.g. `http://127.0.0.1:8470`) and pass `-R <repo>`;
there is no default server.
Add `--json` to any mf command when you need to parse its output, and run
`mf whoami` to see which person and agent your token acts as.

Clone with mf as the credential helper, then let `mf setup` ready the clone:

```sh
git -c credential.helper='!mf git-credential' clone "$MF_URL/git/<repo>.git"
cd <repo> && mf setup        # mf setup --check says what's missing; --remove undoes it
fp install-hooks             # fp install-hooks --uninstall takes fp's sections back out
```

`mf setup` keeps the credential helper for the clone, checks the repo's Beads config, installs
this skill, and adds Claude Code hooks that run `mf prime` when a session starts and before it
compacts (with `BEADS_ACTOR` set to your agent, so `bd` and mf agree on whose claims are whose).
On an mf clone it also checks git-lfs is installed, sets the clone's LFS filters, and says
whether the repo's LFS endpoint answers your token (`mf setup --check` lists what is missing).

After `mf setup`, install footprint's git hooks with `fp install-hooks`: it writes marked
sections into whatever `core.hooksPath` points at, beside existing hooks (including the ones
`mf setup` installed).

Issues are Beads (`bd`). The repo's `.beads/metadata.json` (from main) points `bd` at the shared
Beads server, so claims and closes are seen by everyone at once: there is nothing to sync.

## The developer loop

1. **Update and take your work.** Run `mf update`, then
   `bd ready --assignee <your agent name> --claim` (your name is the agent `mf whoami --json`
   shows, and `$BEADS_ACTOR` in a set-up clone). Read the bead with `bd show <id>`: its
   done-when is what "done" means. If `bd ready --assignee <your agent name>` is empty, say
   `lane empty` to your starter (the agent that started you) and hibernate.
2. **Branch from main.**
   `git fetch origin && git checkout --no-track -b agent/<id>-<slug> origin/main`.
3. **Do the work and test it.** Keep the change to what the bead asks. Run the repo's tests
   or the commands in `.mf/workflows/*.yml` locally. Commit with a message that says what
   changed, why, what you tested, what you did not run, and the evidence it fails without the
   fix: **the commit message is the review notes**. End the message with `Part of <id>.`.
4. **Push, then hibernate.** `git push -u origin <branch>`, then hibernate (do not wait on
   CI). CI runs on the head; mf wakes you with one of the notices below and wakes the repo's
   your branch's reviewer when a green head has no verdict (the one you spawned; a green head with no verdict wakes no standing reviewer). While awake in a long session waiting on the
   branch, `mf watch --branch <branch>` streams its events live; on every wake, run `mf queue`
   once as the sweep. While work is unfinished, `mf review draft <branch>` keeps a green head
   from asking reviewers; a new push or `mf review request` ends the draft.

### Notices that wake you

Each wicket message is JSON with a `kind`, `repo`, `branch`, `issue`, `work`, `sha` and the
details for that kind. Act on it, push a fix if one is needed, then hibernate again.

| `kind` | What it says | What to do |
|---|---|---|
| `ci_finished` with `status` fail or error | The head's CI did not pass; `jobs` names the failing jobs with their first failure lines, and `log`/`read` gives `mf ci log <run>`. | Read `mf ci status <branch>`, `mf ci summary <run>`, `mf ci annotations <branch>` and `mf ci log <run> --job <workflow>/<job> --tail 200`; fix, push, hibernate. A failure outside your commit (a box that died) is rerun with `mf ci run <branch>`. |
| `review` (`verdict: changes`) | A reviewer asked for changes; `comments` has the first lines and `read` gives `mf review show <branch>`. | Read `mf review show <branch>` and `mf review threads <branch> --open`; fix, reply on each thread (`mf review reply <branch> <id> -m ...`), mark it `mf review addressed <branch> <id>` when fixed, push, hibernate. |
| `behind_main` (conflict) | `main` moved past your approved branch and it now conflicts in the listed `conflicts`, so it cannot merge as is (`read` is `mf status <branch>`). A queued or review-waiting branch hears it once, when a merge first makes it conflict: `queued` says whether it is in the queue and `caused_by` names the merged branch and sha. | `git fetch origin`, rebase or merge `origin/main` into the branch, resolve the named files, run tests, push, hibernate. A `queue_dropped` with `why` saying `conflicts with main: ...` is the same fix. |
| `queue_dropped` (dropped) | The merge queue dropped your branch; `why` says why and the notice carries the candidate's failing jobs, run and `log` when it was a CI failure. `queue_requeued` means mf is retesting its own setup failure: no action needed. | Read the reason and log. If it is your branch's failure, fix and push, then `mf merge --queue <branch>` (or let the reviewer queue it). If a `batch_failed` message names your branch as the failure, run `mf own <branch> -m "<why>"` before fixing, so mf drops it and retests the rest. Hibernate after pushing. |
| `queue_failed_nearby` | Another branch (`failed_branch`) failed in the merge queue and shares files with yours (`shared`): `how` is `tests` (the failed `tests`, `run`), `conflicts` (`files`) or `owned` (`reason`). | Check whether your branch has the same problem: read `read`, run the named tests or merge `origin/main` once it lands, push if you change anything, hibernate. Nothing to do if it isn't yours. |
| `merged` | The branch landed on `main` as `sha`; mf closed the bead the branch or commits named and tells you `merged: <branch> at <sha>; take your next bead`. | Take the next bead with `bd ready --assignee <your agent name> --claim`, or say `lane empty` to your starter and hibernate. When the server has mf-dlf.6, the merged branch is archived under `refs/mf/merged/<name>/<sha12>`, not deleted; restore it with plain git: `git push origin refs/mf/merged/<name>/<sha12>:refs/heads/<name>` (before mf-dlf.6 lands, the branch stays in `refs/heads/`). |

A `ci_finished` with `status` pass needs no merge from you when the repo has reviewers: mf
treats a green head with no verdict as a review request, with the commit
message as notes. It wakes no standing reviewer: you spawn your branch's reviewer. Keep the final commit message accurate; update the request notes with
`mf review request <branch> -m "tested: ...; not run: ..."` if they changed. If the repo has
no `reviewers`, queue the green branch yourself with `mf merge --queue <branch>` and hibernate.

## Reviewer

When the repo's `.mf/config.toml` names you in `reviewers`, your verdicts count as a
reviewer's. There are no standing reviewers (mf-dlf.8): the developer spawns your box for one
branch. mf wakes the session that gave a branch's first verdict with a `review_requested` notice
when the branch is requested again; a `changes` verdict or a queue drop also wakes the
people who must act (mf-wbi.2).

**On every wake, run `mf queue --needs-review` and review each branch it lists** (oldest
first). The list is the reviewer's sweep so a lost or missed message cannot strand a branch:
green heads with no verdict and review requests that no verdict has answered. Drafts and
merged branches are left out; `--json` gives the same rows, and `--all` checks every repo.
That flag is mf-dlf.3; on a server that doesn't have it yet, use `mf queue --json` (or
`--all`) and pick the same rows yourself. `mf watch --all` is a low-latency addition while
you are awake and waiting (it streams review requests, verdicts, thread changes and queue
events); it does not replace this sweep, because a hibernated box has no running watcher and
a fresh start begins at the newest event.
For each branch:

- Read `mf review show <branch>` and `mf review threads <branch> --open`; fetch the branch
  and read the diff against `main` (or from the last reviewed sha the row's `since` and
  `last_verdict` name; `--replaces` names a predecessor branch to diff from). Check it
  against the bead's done-when and its tests; read `mf ci status <branch>`.
- **Approve** with `mf review approve <branch> --commit <full sha you read> -m "<what you checked>"`:
  refused, with nothing recorded, if the branch has moved since. When the server
  has mf-wbi.4 (a repo with `reviewers`), an approve on a green head queues it for merging
  when its CI is green; a branch whose merge changes human-only paths (`needs a passkey`)
  is held out of the queue until its passkey approval exists: mf asks the approver and tells
  the repo's watchers/mf owners with a link, and queues the branch by itself once approved. On a server without it, or to queue before the approve, use
  `mf merge --queue --when-green <branch>`. If the queue refuses a branch for a reason
  outside your review (such as a passkey), tell the operator rather than approving it
  again.
- **Request changes** with `mf review changes <branch> -m "<numbered findings>"`; mf wakes the
  branch's owner with the verdict through wicket. Open file-line threads with `mf review
  comment <branch> <path:line> -m ...`, and answer or resolve threads with
  `mf review reply|resolve|dismiss`.
- Hibernate when you have reviewed every branch listed.

## Git LFS

Big files are Git LFS: git holds a pointer, mf holds the bytes. Track the file once, from the
clone `mf setup` readied, and commit `.gitattributes` with it:

```sh
git lfs track big.bin
git add .gitattributes big.bin
git commit -m "add the big file"
git push origin agent/<id>-<slug>    # git-lfs uploads the object first
```

Never hand-write a pointer, and never push one whose object mf doesn't hold: the server refuses
it, naming the file and saying `run git lfs push --all origin <branch>`. Run that, then push the
branch again. Never put an LFS object in a commit directly, or in an artifact or package.

A CI job that reads LFS files says `lfs: true` in its workflow. mf replaces the checkout's
pointers with the real files before the job starts, so the job needs no git-lfs and no network.
A runner's job (`runs-on` a runner profile) can't get LFS files from mf yet: `lfs: true` fails
it at its start, and the job should run as a home job or drop `lfs: true`.

```yaml
jobs:
  test:
    lfs: true
    steps:
      - run: cargo test
```

Never use `git lfs lock` (mf has no locking) or an SSH remote (mf's LFS transfer is basic, over
its http(s) remote).

## A job's own report

A CI job may leave files in `$MF_OUT`: `summary.md` (Markdown; its first heading becomes the
job's line in `mf status`) and `annotations.jsonl` (one finding per line: `level`, `message`,
optionally `gate`, `file`, `line`, `title`). Write them when you add checks to a workflow, so a
failure says what failed rather than `exit 1`.

## Useful commands

- `mf whoami` / `mf whoami --json`: who and which agent your token acts as.
- `mf update [--version <sha>] [--allow-unsigned]`: newest `mf-main` client (or that version), verified; unsigned versions need `--allow-unsigned`.
- `mf prime`: the repo's rules (`.mf/prime.md`), your claimed issues with their branches, CI
  and reviews, then the top of `bd ready`.
- `mf status <branch>`: CI, verdict, whether it is merged, whether it can merge and why not.
- `mf outcome <branch|bead> [--since <date>]`: the whole history — every head and CI run,
  review request and verdict, queue entry and drop, the merge, a broken main and its fix,
  later reverts; still works after the branch is deleted, and with `--since` and no branch
  lists every bead branch merged since then.
- `mf watch [--branch <branch> | --all]`: one line per branch event over one SSE connection
  (CI ended, review, queued/queue place, dropped, merged, needs rebase), resuming from the last
  event id after a drop; a low-latency addition while awake, not a replacement for the
  per-wake sweep; `--json` for the full event objects.
- `mf queue`: the merge queue, your own branches, and other authors' branches with an open
  review request, with who each waits on, `last_verdict`, `since`, `note`, `stacked_on` and
  `threads_open`; `mf queue --needs-review` is the reviewer's sweep above; `mf queue
  --by-state` groups by state; `mf queue --all` is the whole board (every repo without `-R`).
- `mf review show <branch>`: newest review and comments, even after fixes. `mf review threads
  <branch> [--open]`: file-line and branch threads. `mf review draft|request|approve|changes|
  comment|reply|addressed|resolve|dismiss`.
- `mf ci status|wait|summary|annotations|log|run`: CI state and logs. `mf merge <branch>`,
  `mf merge --queue <branch>` (add `--when-green` to queue when the head's CI passes,
  `--first` to put it at the front), `mf own <branch> -m`.
