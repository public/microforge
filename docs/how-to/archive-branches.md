# Archive and restore branches

An archived branch leaves `refs/heads/` but its commits are kept. This page shows how to archive
a branch, find it again, restore it and clean up old ones. Run the commands in a clone of the
repository, or name it with `-R <repo>`. The two lists, `--in-main` and `--replaced`, are the
exception: without `-R` they cover every repository you may read, also from inside a clone.

## Branches that landed on main

When a branch lands on `main`, mf moves it from `refs/heads/<name>` to
`refs/mf/merged/<name>/<sha12>` if it still points at the commit that landed. A branch pushed to
since, or never merged, is untouched. The merge's outcome and `mf outcome` record the archived
ref. Restore one of these with plain git. An ordinary clone does not have these refs, so fetch it
first:

```sh
git fetch origin refs/mf/merged/<name>/<sha12>
git push origin FETCH_HEAD:refs/heads/<name>
```

`mf archive --restore` does not restore these.

A branch restored this way and left unchanged can be archived again: it still points at the commit
that landed, so the [server's pass](#the-pass-for-landed-branches-on-the-server) takes it. No
commit is lost, since the `refs/mf/merged/` ref stays. To keep working on the branch, push a new
commit to it; the pass then leaves it alone.

## Archive a branch by hand

```sh
mf archive <branch> -m "<why>"
```

The branch moves to `refs/mf/archived/<name>/<sha12>`. Any branch except `main` can be archived.
A `__dolt_*` branch is refused by name.

- The reason is required: plain text of at most 500 characters, with no control characters.
- A maintainer, admin or owner who may push the branch may archive it. A developer's token
  (`--no-merge`) may archive its own branch, still within its push scope.
- You may give several branches with one `-m`. Each is reported on its own line. A failure does
  not stop the rest, and the command exits nonzero if any failed.
- The move is a compare-and-swap: a push that lands first wins, and the archive is refused ("try
  again").
- Archiving takes the queue's lock briefly. If a queue pass is busy, for example testing a batch,
  mf waits a few seconds and then refuses with "the queue is busy, try again". The branch is left
  alone. If the queue moves or lands the branch first, the archive loses and nothing is half done.
- The audit log records `branch_archived` with the ref, commit, archive ref and reason, the actor,
  role, person acted for, time, and the verified wicket caller and session when there is one.

### What archiving ends

Once archived, the branch leaves the queue and its waiting or running CI is cancelled. Only that
branch is affected, not `main` or another branch at the same commit. These end too:

- its when-green marks and waiting CI jobs;
- its passkey asks (closed as withdrawn), live passkey requests and candidate refs;
- signed approvals of that branch and commit that no merge has used. A signature a merge has used
  stays as history. A restored branch asks for a fresh approval;
- an open review, which is closed as "archived". Verdict notes are never deleted, but the request
  and open threads no longer count, and an old approval does not count for a restored branch.
  Requesting a review again opens a new review.

The branch's recorded owner stays until a new branch of that name is pushed. A new branch with the
same name starts clean.

### If a cleanup step fails

mf remembers the cleanup before the branch moves and ties it to the archived commit, so a branch
of the same name restored or pushed afterwards is left alone. While a cleanup is pending, a push
to that name is refused until the next queue pass finishes it; the refusal quotes the last
cleanup failure.

Every cleanup step is attempted even if one fails. Failures are reported and kept, and the pending
cleanup is cleared only when every step succeeded, or when the branch never moved. A cleanup that
keeps failing blocks that one name's pushes, restores and reviews, and nothing else; the refusal
names the failed step. Run `mf archive` again on the same branch to retry every step and see what
still fails. mf also goes on trying on later archives and queue passes.

The audit line is written right after the branch moves. If mf stops before writing it, or cannot
read the branch after a failed delete, whoever finishes the pending cleanup writes the missing
line first, with the original actor, time and reason, and never a second line for the same
archive. If mf cannot read the branch after a failed delete, it keeps the archive ref. A restore
puts the archive ref back when the branch is not left at the restored commit. Neither operation
leaves both refs gone.

## Find an archived branch

Archived branches are not in default fetches, branch or queue lists, CI runs or notices, and an
ordinary fetch never returns them to `refs/heads/`.

For a branch archived by hand, `mf status <branch>` and `mf review show <branch>` still find it.
They say that it is archived, who archived it (and for whom), when, why, and the command that
restores it. `mf outcome <branch>` records every archive.

A branch archived because it landed looks in `mf status` and `mf review show` as it did on main,
with no archive line or archive field. Its outcome and merge audit still carry the archived ref.

## Restore a branch archived by hand

```sh
mf archive --restore <branch>
```

This creates `refs/heads/<name>` at the archived commit and then removes the archive ref. It needs
the same right as pushing that branch.

- When a branch has more than one archived version, the command refuses and lists them. Choose one
  with `<branch>@<sha12>`.
- If a branch of that name exists at another commit, restore refuses and changes nothing.
- If it already exists at the same commit (for example after an interruption), restore finishes by
  removing the archive ref.
- A restored branch is not put back in the queue, and it starts no CI run by itself.
- If you roll back to an mf that predates this, an approval from before the archiving counts again
  on a restored branch.

The audit log records `branch_restored` with the ref, commit and archive ref, the actor, role,
person acted for, time, and the verified caller and session when present.

## Clean up branches already in main

This finds live branches whose content is already in `main` although mf did not land them:

```sh
mf archive --in-main          # lists them
mf archive --in-main --yes    # archives them, with the reason "already in main"
```

A branch is listed when either check
succeeds:

- **merge-tree**: merging it into `main` changes nothing (the result is exactly `main`'s tree).
- **patch-id**: the patch-id of the branch's whole diff against its merge base matches that of a
  commit `m` on `main` after the merge base, and merging the branch into `m` changes nothing.

Each row gives the branch, its commit, when it was last pushed (from mf's recorded push, else the
commit's own committer date, marked as such), how it was found, and the matching main commit and
subject. A patch-id row says "landed as `<m>`; main has changed since". Main's patch-ids are
computed once per scan and cached for later scans. Only one scan runs at a time on a server; a
second is asked to try again.

A branch that cannot be compared, for example one with no merge base, is named in a line "could
not be checked: ..." and the scan goes on. If `m`'s change has been undone on `main` since (any
path `m` changed has the blob on main it had before `m`; a commit naming a revert of `m` is
reported as a revert), the branch is not listed as landed. It is named as "could not be told: ..."
with the reason, because main's content cannot say whether the branch is old work or a new
attempt.

A patch-id row is a list to look through, not a verdict. When main undid only part of `m` (one of
several hunks, a change followed by another edit in the same file, or a mode-only revert), the
branch may still be shown as landed. Mode-only paths and non-UTF-8 path names stay "could not be
told".

These are left out:

- a branch with no diff of its own that was last pushed within the last 14 days;
- a queued branch, and a branch with an open review or open threads;
- a branch the repository ignores (`ignore_branches`), and `__dolt_*` branches;
- a patch-id match whose commit is not after the merge base, does not merge cleanly to its own
  tree, or was undone since.

With `--yes`, mf checks each listed branch again at its head before archiving it (not the whole
repository again). It skips a branch whose head moved or that is no longer listed. Just before
moving each branch, under the queue lock, it checks again for a queue entry, an open review or
open threads, and skips the branch with that reason. `--yes` needs maintainer, admin or owner
rights on each repository it touches; repositories where you lack them are skipped with a line.
So without `-R`, `--yes` archives in every repository you may read and have that right on; add
`-R <repo>` to keep it to one.

## List branches whose issue landed elsewhere

```sh
mf archive --replaced
```

This lists live branches whose issue id (the one in the branch name) has a landed merge in the
audit log under a different branch name. It only lists: it takes no `--yes`, and some listed
branches are second halves of an issue, not replacements. It covers the same repositories as
`--in-main`, and leaves out ignored and `__dolt_*` branches.

## The pass for landed branches on the server

On the server's machine, `mf archive --root <data root>` with no branch (or `mf archive` with
`MF_ROOT` set) archives only branches that mf's audit already records as merged, under `refs/mf/merged/`. The
maintenance pass runs it too. If the server's `mf.toml` is not in the data root, name it with
`--config <file>` as well; `--config` does not replace the root. Neither archives by hand or runs `--in-main` or `--replaced`. The
nightly orphans report lists unmerged branches idle over 14 days with their owners.

## What keeps archived commits

- Backups bundle every ref, including `refs/mf/archived/`, and restore them.
- LFS cleanup and `git gc` keep objects that archived refs reach.
- The external mirror never selects `refs/mf/archived/` in any form, even through `refs/mf/*`, so
  archived commits and their LFS objects never go to an external remote. `refs/mf/merged/` is
  different: the mirror may select it.
- After a rollback, an older mf ignores archived refs and the new audit events; they don't make it
  fail.
