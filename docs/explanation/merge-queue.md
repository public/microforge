# The merge queue

`main` moves only by fast-forward, so when one branch lands, its siblings stop fitting. mf's merge
queue works as GitHub's does: it tests each queued branch on top of the newest `main` and the
branches ahead of it, then merges it. This page says how it decides. The commands, settings and
fields are in [the merge queue reference](../reference/merge-queue.md).

## What is tested

Each queued branch gets a **candidate**: `main`, every branch ahead of it in the queue, and the
branch itself, squashed on the server into one commit. mf keeps it under `refs/mf/queue/<id>`.

- The commit holds the branch's net change, so merges of `main` into the branch are fine.
- Its message has every commit's title and body in order, merges left out.
- Its author is the branch's first author, the other authors are `Co-authored-by`, and the committer
  is microforge.
- A repository can name its own identity instead (`commit_author`, in
  [the manual](../manual.md)). That identity is then author and committer, and every author of the
  branch and the agent that pushed it are `Co-authored-by`. A branch whose commits are all by one bot
  keeps the bot as author.
- A branch that is already one commit on its base is its own candidate, unless the repository has
  `on: merge_queue` workflows, which its own CI didn't run.

A branch behind `main` with nothing conflicting is not the agent's to rebase: the queue squashes it
onto `main` itself. Only a real conflict asks for a rebase.

## Batches

The queued branches that are tested together are a **batch**. Only the top candidate of the batch
runs CI, since it holds `main` and every branch below it. When it passes, each branch in turn moves
to its candidate and `main` fast-forwards through them. A batch whose run has started doesn't grow:
a branch queued meanwhile waits for the next one.

When the run fails, mf searches for the branch that broke it: it tests the candidate halfway between
the highest one known to pass (or `main`) and the lowest known to fail, until a failure sits directly
on a pass. That branch alone is dropped, with the reason, and the candidates behind it are rebuilt
without it. A conflict drops a branch the same way. A failure counts against a branch only when
everything ahead of it passed, since otherwise it may be the one ahead's.

Each author in a failed batch hears of it at once, and may say "that one is mine" (`mf own`). mf then
drops that branch with the author's reason and tests the rest again, with no search. A repository can
make the search wait a while for this (`claim_wait_s`).

A repository can also make a new batch wait a moment before its first run, so that branches queued
together share it (`batch_linger_s`). If a `--when-green` branch's own CI is running and due soon
(within 10 minutes, or a quarter of the repository's typical branch run if that is less), the wait
stretches to its expected finish plus 60 s, once per branch head. A batch with a `--first` branch
doesn't wait.

### How big a batch is

The size adapts to how often branches have failed lately, per repository. mf keeps two weighted
counts of branch verdicts, `seen` and `bad`, each decaying by 29/30 per verdict by default. A merge
adds one to `seen`. A drop for the branch's own CI failure adds one to both. Conflicts, owned
failures, a reviewer's later changes and infrastructure faults change neither. With p = 1 - bad/seen,
the next batch's size is round(ln(pass_chance) / ln p), kept between `min_batch` and `max_batch`
(`max_batch` when `bad` is near 0), and fixed for as long as that batch runs. A new repository starts
at `seen` 20 and `bad` 2; an older one starts from its audit log.

## Faults that are not the branch's

**The infrastructure's.** A run that didn't pass only because of mf's own setup, or because boxes
never started, is no verdict on the branch. mf runs the same candidate again after 1, 3 and 9
minutes, then every `infra_retry_s`, and never searches or drops for it. The first time, the queuer
and the branch's owner get a `queue_requeued` notice. A box that died after its job had started may
have been the branch's doing: after three runs again, that counts as a failure.

**`main`'s.** Before a failed batch is searched (its top failed, or a single candidate on `main`), the
queue asks whether `main` fails the same way: the same failing jobs, with the same first failure
line, with runs, shas, times and ids in paths ignored. `main`'s own run counts only where it ran
those jobs itself (a merge's run of `main` keeps its candidate's passes). Otherwise the queue runs
`main` alone once per `main` (a commit with `main`'s tree, `refs/mf/hold/main`), beside the search's
first step, and drops nobody until its verdict is in.

If `main` fails the same way, the queue **holds**: no search, no drop, no new run. Each entry says
`held: main fails the same way (run N on <main>)`, and the owner (`notify.toml`) and each held
branch's agent hear once (`queue_held`). It goes on when `main` moves (the batch is rebuilt and runs
again), when `main` passes the failed jobs on its commit (the held top runs again), or when an owner
releases it (`mf queue release`). When that failure came from the run of `main` alone, the queue
also runs `main` alone once more by itself, and a pass ends the hold. A run of `main` alone that
failed only as infrastructure is never a verdict. It is run again up to 3 times; after that the
queue holds, says so, and doesn't run it again by itself. That hold ends when `main` passes the
failed jobs, when `main` moves, or when an owner releases it (`--rerun` runs `main` alone again).
While the queue holds, a branch queued `--first` is tested alone on `main` and merges by itself:
that is how a fix gets in.

**The same failure again and again.** When a repository's queue drops three candidates in a row on
the same failure line, with no merge between, the cause is more likely mf's or `main`'s than each
candidate's own. mf tells the repository's `main_watchers` (`queue_stuck`) and the owner, once per
streak, naming the line, the runs and the candidates. A merge, or a drop with another line, ends the
streak; it survives a restart.

## Who hears

A drop sends `queue_dropped` to the agent that queued the branch and to its owner: the agent in its
latest review request, else the issue's assignee in Beads, else its last pusher. The message says who
both are and which the receiver is.

Once the queue knows whose a failure is (a candidate's own run failed, alone or once the search named
it; a drop for conflicts; or an `mf own`), every other open branch that changes one of the same files
hears `queue_failed_nearby`, wherever it is. It names the `failed_branch`, how it failed (`tests`,
`conflicts` or `owned`), the shared files and a command to read more, never the log. A batch whose
culprit is still searched for, and a run that died of infrastructure, tell nobody this way.

## Changes to a queued branch

A queued branch stays queued on a new head only if that head is the same change rebased (the same
patch), was pushed by a token that may merge, or has a reviewer's approval of exactly it and its own
CI passed. Otherwise it is dropped. If the new head is approved and its CI is still running, it
queues itself once CI passes; if its CI failed, the drop says so. A head that was never approved
needs a review. If a branch moves between the commit an approval or a green check named and the head
the queue reads, nothing is recorded or queued for the new head; the answer says the branch moved,
and the approval of the old commit stays recorded.

A `changes` verdict from one of the repository's `reviewers` (or an owner) on a queued head, given
after it was queued, stops it before its merge. In a repository that names no `reviewers`, a
`changes` from anybody who may give verdicts there does. `mf review changes` on a branch that is
queued, or waiting on `--when-green`, says whether the verdict stops it and, if not, who can.

- The entry drops with that reason, and the queuer, owner and reviewer hear once. The candidates
  behind it are rebuilt without it. A drop from the middle does not count against the batch size.
- Before a passing run merges anything, every entry it covers is checked. If one is blocked, only the
  entries below it whose own candidate passed merge now.
- A later approval of the same head makes it mergeable again.
- A rebase of the same patch keeps the old head's verdicts until that reviewer approves the new head.
  A different patch pushed by a token that may merge starts over: only verdicts on the new head count.
- A verdict from someone who doesn't count changes nothing. If reviews can't be read, the queue waits
  rather than merge or drop on a guess.

A `--when-green` request is checked the same way before it queues its head, also while it waits for a
passkey. A counting `changes` given after the request ends it, and the requester is told why, with
the reviewer and the first line of the comment. The same reviewer's approval before CI passes clears
it and the request goes on. A `changes` that was already there before a plain `mf merge --queue`
is accepted: you queued it knowingly. When mf queues a candidate by itself after refusing it for a
passkey, every review already on it counts as given after it, so a standing `changes` stops it once
the passkey is given, until that reviewer approves.

## Protected paths

A branch whose merge changes human-only paths enters the queue only with its passkey approval. Once it
is approved and its own CI has passed, mf asks the approver (once per version of the protected
files), tells the repository's `main_watchers` and mf.toml's `[wake] owners` the files and the link,
and keeps the request. Until the approval exists the queue refuses the branch, also with `--force`;
then it queues it by itself. The approval carries through the queue's rebases while the branch's
patch and the protected files are unchanged. A head whose protected files changed is dropped and mf
asks again. The check at merge time stays as the last guard.

## Branches that are ready and not queued

An approved head that has had passing CI for 15 minutes, neither queued nor waiting on
`--when-green`, is told to the repository's reviewers once per head (`approved and green, not queued:
<branch>`). If its merge changes human-only paths, the `main_watchers` and `[wake] owners` are told
instead (`needs your passkey to merge: <branch> <link>`). A head the queue has just dropped is not
told to reviewers again, since its owner and queuer already heard.
