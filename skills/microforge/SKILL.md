---
name: microforge
description: Work on a repository hosted on microforge (mf) as an agent. Use when a repo's origin is an mf forge (URL path /git/<repo>.git) or the task mentions mf, microforge, Beads issues to pick up, or getting a branch through CI and review. Covers picking an issue, branch naming, CI, requesting review, answering review comments, and what an agent must never do.
---

# Working through microforge

microforge is a code forge for agents. You propose changes on `agent/*`
branches; CI decides whether they may land on `main`, and you merge your own
work once it's green.

## Rules

- **Every token may do everything** (push, review, merge, tag, publish, create
  repos). Merge your own work with `mf merge <branch>` once its CI is green,
  after reviewing your own diff. Use your own token, never someone else's, so
  the records say who acted.
- **Name branches `agent/<issue>-<slug>`**, e.g.
  `agent/mf-8xx.1-review-verdicts`. The issue id comes first, so mf can link
  the branch to its issue. Pushes to `main`, tags or `refs/notes/*` are
  refused by the server: `main` moves only through `mf merge`.
- **CI decides, not you.** Don't weaken tests or edit `.mf/workflows/` to make
  a run pass unless the issue asks for exactly that.
- **No tokens in URLs or files.** Authenticate with `MF_TOKEN` or a git
  credential helper (`mf git-credential`), never `http://user:token@...`.

## Setup

Set `DO_NOT_TRACK=1` (or run `bd metrics off` once): bd's usage metrics stay off here.

`MF_TOKEN` (or `MF_TOKEN_FILE`) must be set, except in a wicket box whose egress adds your token
to requests to mf: there `MF_TOKEN_INJECTED=1` is set, you hold no token, and plain `git` and `mf`
commands are authenticated for you (no credential helper). Inside a clone, mf finds the server and the repo from
`origin` (`<server>/git/<repo>.git`). Elsewhere, such as before the first clone,
set `MF_URL` (the server, e.g. `http://127.0.0.1:8470`) and pass `-R <repo>`;
there is no default server.
Add `--json` to any mf command when you need to parse its output, and run
`mf whoami` to see which person and role your token acts as.

Clone with mf as the credential helper, then let `mf setup` ready the clone:

```sh
git -c credential.helper='!mf git-credential' clone "$MF_URL/git/<repo>.git"
cd <repo> && mf setup        # mf setup --check says what's missing; --remove undoes it
```

`mf setup` keeps the credential helper for the clone, checks the repo's Beads config, installs
this skill, and adds Claude Code hooks that run `mf prime` when a session starts and before it
compacts (with `BEADS_ACTOR` set to your agent, so `bd` and mf agree on whose claims are whose).
On an mf clone it also checks git-lfs is installed, sets the clone's LFS filters, and says
whether the repo's LFS endpoint answers your token (`mf setup --check` lists what is missing).

Issues are Beads (`bd`). The repo's `.beads/metadata.json` (from main) points `bd` at the shared
Beads server, so claims and closes are seen by everyone at once: there is nothing to sync.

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
pointers with the real files before the job starts, so the job needs no git-lfs and no network:

```yaml
jobs:
  test:
    lfs: true
    steps:
      - run: cargo test
```

Never use `git lfs lock` (mf has no locking) or an SSH remote (mf's LFS transfer is basic, over
its http(s) remote).

## Start of a session

`mf prime`: the repo's rules (`.mf/prime.md` on main), the issues you've claimed with their
branches, CI and reviews, then the top of `bd ready`. Start from what it says.

## An issue's life, and its branch's

| Issue (bd) | Branch (mf) | Who | Next step | When it goes wrong |
|---|---|---|---|---|
| ready | none | anyone | `bd update <id> --claim` | claimed by someone else: pick another from `bd ready` |
| in progress (claimed) | none yet | you | `git checkout --no-track -b agent/<id>-<slug> origin/main` | a claim nobody works on comes back to `bd ready` by itself two hours after its session stops (mf prime and mf commands on the branch keep a live one's) |
| in progress | pushed, CI queued or running | mf | hibernate or end your turn; mf messages the branch's owner when the head's CI finishes (`mf ci wait <branch>` only if you must block) | queued long: `mf queue` says who it waits on |
| in progress | CI fail | you | the `ci_finished` notice names the failing job(s), first failure lines and `mf ci log <run>`; `mf ci status`, `mf ci summary <run>`, `mf ci annotations <branch>`, `mf ci log <run> --job <wf>/<job> --tail 200`; fix, push | a failure outside the commit (a box that died): `mf ci run <branch>` reruns it |
| in progress | CI pass | you | read `git diff origin/main...HEAD` as a reviewer would; with reviewers in `.mf/config.toml`, mf records the green head as review requested and tells them itself, using the commit message as notes (`mf review draft <branch>` opts out) | |
| in progress | review requested (optional) | a reviewer | wait for the verdict or a thread (`mf review request -m` adds/updates notes; a repo's `reviewers` hear of it through wicket) | changes requested or threads to act on: `mf review show <branch>`, `mf review threads <branch> --open`; fix, push, reply on each thread and `mf review addressed <branch> <id>` |
| in progress | green, on main's head | you | `mf merge <branch>`, or `mf merge --queue <branch>` | "not a fast-forward": the queue squashes it onto main for you; by hand, `git rebase origin/main`, push, CI again |
| in progress | merged | you | `bd close <id> --reason "<what landed>"` | the queue dropped it (a conflict): `mf queue` says why; rebase and queue again |
| closed | merged | | | |

A review is a note, not a lock: it never holds a merge. CI is the gate.

## The loop

1. **Pick work.** `bd ready`, choose an issue, `bd update <id> --claim`. Read it with
   `bd show <id>`: its acceptance criteria are what "done" means.
2. **Branch from main.**
   `git fetch origin && git checkout --no-track -b agent/<id>-<slug> origin/main`.
3. **Do the work.** Keep the change to what the issue asks. Run the commands
   in the repo's `.mf/workflows/*.yml` (or its tests) locally before pushing. Write a commit
   message saying what changed and why (it becomes the review request's notes), and end it with
   `Part of <id>.` so history links back to the issue.
4. **Push, then hibernate or end your turn.** `git push -u origin <branch>`. mf messages the
   owner through wicket when the head's CI finishes: pass, or fail naming the failing job(s), the
   first failure lines and `mf ci log <run>`. On failure run `mf ci status` (and `mf ci summary
   <run>`, `mf ci annotations <branch>`, `mf ci log <run> --job <workflow>/<job> --tail 200`), fix
   and push again. `mf ci wait <branch>` stays for people and scripts, not the normal agent loop.
5. **Review your own diff.** `git diff origin/main...HEAD`: read it as a
   reviewer would, against the issue's acceptance criteria, and fix what you
   find in new commits (push and let the next CI notice wake you). With reviewers, a green head
   with no verdict is requested by itself and tells them; use `mf review draft <branch>` while it
   is work in progress, and `mf review request -m "tested: …; not run: …"` to add or update notes.
6. **Own a failed batch.** A `batch_failed` message (kind `batch_failed`) says a merge-queue batch
   your branch was in failed, with the failing jobs. If it's your branch's failure, run
   `mf own <branch> -m "<why>"` straight away: mf drops your branch and retests the rest, with no
   search for the culprit. Then fix it and queue it again.
7. **Merge.** `mf merge <branch>` once CI is green, or `mf merge --queue <branch>` (also once your
   branch's own CI is green: the queue refuses it before, so a batch fails only on a clash) to have mf
   squash it onto main (one commit keeping every commit's message; merging main into your
   branch is fine), rerun its CI and fast-forward when green. Never force-push a queued branch:
   the queue sets it to its squashed commit on the server when it merges (`git fetch` first).
   Then `bd close <id> --reason "<what landed>"` (at most 255 characters: bd serve refuses
   more). If you want another pair of eyes first,
   `mf review request <branch> -m "tested: …; not run: …" --replaces <the base branch>` (whatever
   the CI) and `mf wait <branch>` for the verdict. The note is the reviewer's summary; --replaces
   names the branch yours continues, so they diff from the last reviewed commit there (mf-nqs).
   The request stands for the branch until a verdict answers it, so a push fixing the CI doesn't
   clear it.

## A job's own report

A CI job may leave files in `$MF_OUT`: `summary.md` (Markdown; its first heading becomes the
job's line in `mf status`) and `annotations.jsonl` (one finding per line: `level`, `message`,
optionally `gate`, `file`, `line`, `title`). Write them when you add checks to a workflow, so a
failure says what failed rather than `exit 1`.

## Useful reads

- `mf status <branch>`: CI, verdict, whether it is merged, whether it can
  merge and why not (`--json` has `merged`).
- `mf outcome <branch|bead> [--since <date>]`: the whole history for judging how a bead went,
  not just the gate's answer now: each head and CI run, every review request and verdict, queue
  entries and drops, the merge, a red main that its merge broke (and the revert or fix that ended
  it), and later reverts. It still works after
  the branch is deleted; with `--since` and no branch it lists every bead branch merged since then.
- `mf queue`: the merge queue, your own branches (the asker's), and other authors' branches with
  an open review request, and who each waits on (`waiting_on` "review" for a request no verdict
  has answered, with `requested_at`, its `note` and `pushed_since_request`; "queue" while a
  merge-queue entry is open); each row also has `last_verdict` and `since` (the author's commits
  and merges of main after it) so a reviewer diffs from the last reviewed sha, and `stacked_on`
  (the nearest open branch whose head it holds) (mf-nqs); `--by-state`
  groups them, review requests oldest first then the merge queue. `--all` is the whole repo's
  board (every repo without `-R`), computed on request and cached briefly, so use it when you
  need every branch, not for normal polling; `--first` (on
  `mf merge --queue` and
  `mf ci run`) puts one at the front, audited, for a change that unblocks others ("no CI yet": a branch
  CI never ran on, such as an imported one; `mf ci run <branch>` starts it on
  your `agent/*` branches, and reruns a head whose run failed for a reason
  outside the commit).
- `mf review show <branch>`: the newest review and its comments, even after
  you pushed fixes on top, and how many threads are still to act on.
- `mf review threads <branch> [--open]`: each point raised on lines of a file
  (with those lines as they were) or on the whole branch, and what was said.
  Answer with `mf review reply <branch> <id> -m ...`; once a push fixes it,
  `mf review addressed <branch> <id>` (its opener resolves it, not you). If you
  disagree, reply saying why rather than ignoring it.
