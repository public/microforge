# Merge queue reference

How the queue decides is in [The merge queue](../explanation/merge-queue.md).

## Commands

```sh
mf merge --queue agent/a agent/b          # queue branches (or an issue or epic id)
mf merge --queue --when-green agent/a     # queue it once its own CI passes on this head
mf merge --queue --first agent/urgent     # lead the next batch
mf merge --queue --force agent/a          # queue it although its own CI hasn't passed
mf queue                                  # the queue and your own branches (--all: every repository)
mf queue --by-state                       # grouped by what each branch waits on
mf own agent/a -m "the test failure is mine"
mf unqueue agent/a -m "not ready to land"  # take one branch out, or end its --when-green request
mf queue pause -m "maintenance"           # owners only
mf queue resume                           # owners only
mf queue release -m "why"                 # owners only: end a hold (main fails, or its run alone did)
mf queue release --rerun -m "why"         # run main alone once more instead
```

- A branch joins the queue only once its own CI passed on its head, so a batch fails only on a clash.
  With `--when-green`, mf tells you, and the request ends, if that CI fails or the head moves.
- `--first` puts a branch at the front, behind only a candidate already under test.
- A queued branch whose head one ahead of it already holds (the other is stacked on it) gets no
  candidate of its own: it says `lands with <branch>`, and is merged when that one is, its branch
  moved to the commit that landed. If that one is dropped or taken out, it gets its own turn.
  With the stacked branch queued ahead of its base, both land as one commit titled for the stacked
  one; the base's commit messages are in its text only.
- In a repository that names `reviewers`, `mf review approve` also records a `--when-green` request
  for the approved head (and queues it at once when its CI already passed). `--no-queue` opts out.
  It doesn't end an earlier request, and a request waits for CI, not for an approval: when the
  branch is queued or asked for already, the answer names who asked and when, and `mf unqueue` ends it.
- `mf own` is for the branch's queuer, its author or an owner. On an entry still waiting its turn it
  records `taken out of the queue by <who>: <why>`, and tells nobody of a failure.
- `mf unqueue` is for whoever may queue the branch, and needs a reason. It judges nothing: approval
  and CI results stay, it doesn't count as a drop, and `mf merge --queue` puts the branch back. The
  branches behind it are rebuilt without it. mf sends no "ready to merge" notice for that head.
  After the merge has happened it refuses. In the API it is `POST /api/repos/{repo}/merge-queue/unqueue`
  with `ref` and `why`.
- `mf queue pause` stops new candidates, runs, drops and merges until `mf queue resume`. A run already
  going finishes and is acted on after the resume, and `mf merge --queue` still takes branches. Both
  are audited. `mf queue` and the queue page say `paused by <who>: <why>`.
- `mf queue release` is recorded in the audit and on the held branches, with who and why. With no
  hold, `--rerun` runs the candidates waiting after an infrastructure error at once.

## Settings

In `.mf/config.toml`, read from `main`:

```toml
batch_linger_s = 0      # seconds a new batch's first run waits for more branches (default 0)
claim_wait_s = 0        # seconds the search for a failure waits for an author's mf own (default 0)
infra_retry_s = 900     # how often an erroring candidate runs again after its first three tries

[merge_queue]           # batch size; these are the defaults
pass_chance = 0.5
remember = 30
min_batch = 1
max_batch = 32
```

A bad value in `[merge_queue]` uses its default, is told to `main_watchers` once, and fails CI's
config check. `reviewers`, `main_watchers`, `ignore_branches`, `commit_author` and `squash_title`
are in [the manual](../manual.md). A branch `ignore_branches` matches is left out of the queue, as
is one whose every change is already on `main`.

## What `mf queue` shows

- A dropped branch says why, with its run, until it is pushed to or queued again. A refused merge is
  said in words, and a review asked for or changes requested since are said beside it.
- A row says `queues when green` or `needs a passkey` while that is why the branch waits. A branch
  whose passkey approval is given reads `green: ready to merge`.
- A branch behind `main` with nothing conflicting is classed by its CI and review, as if it could
  fast-forward. Only a real conflict says "rebase onto main". While its entry is open, the row waits
  on the queue, with its place (`waiting_on` is `queue`).
- A review request no verdict has answered puts a branch in `waiting_on` `review` ("Needs your
  review" by state), whatever its CI and whatever commit the request or the verdict was on. The group
  lists the oldest first (`requested_at`).
- Such an entry carries what the reviewer needs: the request's `note` (by state shows its first line),
  `pushed_since_request` when the head moved since, and `last_verdict` (`sha`, `kind`, `at`) with
  `since` (`commits`, and `merges` of `main`). The verdict is the one on this branch, or on the
  predecessor a request named with `--replaces`, so the reviewer can diff from the last reviewed sha.
  `stacked_on` names the nearest open branch whose head this one holds.
- While a batch waits for a due `--when-green` branch, it says `waiting up to N min for <branch>,
  whose CI is due`. Rows of a batch under test say "run of N branches".
- `mf queue --json` carries `n`, `p`, `seen`, `bad` and the settings in force on each row.
- Where `main`'s policy holds merges on unresolved threads, a branch on its way to `main` says how
  many are open and is not called ready to merge.

Without `--all`, `mf queue` shows the queue's open branches plus the branches your token owns, and
checks merge state only for those. `--all` answers from a copy of the whole board that is rebuilt in
the background (`/api/queue?known=1` gives that copy's cached form). The queue page reads only the
queue's own view.

## The queue page

The page answers one thing: what is being merged and what is next.

- **Testing now**: the current run, linking to its run's page for the jobs and boxes, with "about ...
  left" from the jobs' usual times, "longer than usual" past that, or no estimate when a usual time
  is unknown. The batch line lists the runs in flight with the places each tests and, below the top,
  that its pass merges them if it comes first.
- **Next in line**, in queue order.
- **Stopped**, only when the queue itself is stuck: one sentence saying why, since when and who can
  fix it.

Branches outside the queue are not on it; an empty queue says "Nothing in the queue." A waiting
branch's own sentence is on the branches page and under its row in `mf queue`. On the branches page,
branches untouched for over 3 days are folded at the end under "Not touched for days, N". A touch is
a push, review request, verdict, thread message, queue entry or a person's CI run, never mf's own
acts; queued branches, live passkey asks and unknown times stay current.

`mf queue` prints the same sentences under its rows, and they are in the API (`waits` on a row of
`/api/queue`, the queue's own as `queue_waits`, and `waits` and `branches` in a repository's merge
queue view): `kind`, `text`, `since`, `until`, `run`, `job`, and `commit` (the run's, when it isn't
the branch's own). The page turns clock times into durations and puts the full time, in the reader's
zone, in the title.

A branch waiting for its own agent, and a job running as usual, say so in their own rows only. A
running job says its machine, its usual time (the median of its last 20 passes in mf's own boxes,
from the third on) and when its time limit ends it, and "much slower than usual" past twice that and
five minutes over. The sentences are made while the board is built in the background, so a just
started mf shows the queue's own only. They name no other repository, though its boxes and the drain
are shared.

**What an owner writes in `mf ci drain --why`, and the names of machines, are read by everyone who
can read any repository**: put nothing there that they may not see. mf can't say why a machine is
slow, when a person will act or when room frees; a job can say what it waits for itself with the
`waiting` mark (Marked lines, in [the manual](../manual.md)).
