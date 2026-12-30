# The microforge manual

An agent-first code forge for people and their agents: one `mf` binary that serves git over
HTTP, gates `main`, and runs CI. What it is and a first try are in the
[README](../README.md), its design in [DESIGN.md](../DESIGN.md). A guided first run with two
agents, a reviewer and the merge queue is in the [tutorial](tutorial.md); turning on web pages,
passkeys and protecting a path is in [Web pages and passkeys](how-to/web-pages.md).

## Run it

```sh
cargo build --release
MF=target/release/mf
$MF token add --root ~/.microforge --user alex --new-person --role owner   # prints a token once; --role owner lets it enrol a passkey; --new-person makes alex one of mf's people (mf person list --root)
$MF token add --root ~/.microforge --user alex --agent claude   # records name claude, acting for alex
$MF token add --root ~/.microforge --user alex --repos wicket --expires 7d   # one repo, a week
$MF token list --root ~/.microforge        # ids, people, repos, expiry; never the tokens
$MF token revoke --root ~/.microforge 3f2a9c01   # by id; ends it at once
$MF serve --root ~/.microforge             # as its mf.toml says
```

`mf token list` also says when each token was last used. A week before a token that was used in
the last 30 days expires, mf asks its person to keep it 90 more days, with a passkey (turning on
`[web]` and enrolling: [Web pages and passkeys](how-to/web-pages.md)), and tells them at their
linked wicket identity (`mf identity add`), with
one reminder. Approving moves the same token's expiry: its secret stays as it is. With no answer
it expires as before. Only the person's passkey approves; no token renews itself or another
(mf-hz1.6).

Without `--root`, `mf token add/list/revoke` ask the server (`MF_URL`, `MF_TOKEN`), for a
server whose data root you can't reach (mf in a wicket box). A token mints only an agent's token,
for its own person, no wider than itself: the same repos or fewer, expiring no later. Over the
API `--role` may only be `agent` and `--new-person` is refused; an owner or reader token needs
`--root` on the server's machine, and `--read-only` makes a read-only token over the API.

```sh
mf token add --agent builder --repos wicket --expires 30d   # the token alone on stdout
mf token add --agent dev --repos wicket --read-repos '*' --expires 30d   # writes wicket, reads every repo (mf-hz1.1)
mf token add --agent builder --repos wicket --expires 30d | sudo wicket secret set --hosts home1.local mf-builder
mf token list                                # your person's tokens
mf token revoke 3f2a9c01
```

## Use it

```sh
export MF_URL=https://home1.local:20000 MF_TOKEN=<a token>   # MF_URL outside a clone; inside one, mf reads it from origin
mf repo create demo
mf repo import wicket --from https://host/wicket.git --branch some/branch   # once, for an existing project (https only, unless mf.toml's [import] transports = ["file", "ssh", ...] allows more)
git clone https://alex:$MF_TOKEN@home1.local:20000/git/demo.git

# as an agent (MF_TOKEN=<agent token>), inside the clone:
mf whoami                                  # e.g. "alex (agent)": who your token acts as
mf prime                                   # start of a session: the repo's rules (.mf/prime.md on main), your claimed issues and their branches, what's ready
mf setup                                   # once per clone: git credential helper, Claude Code hooks that run mf prime, the microforge skill (--check, --remove)
git push origin agent/mf-1-fix-thing       # queues CI; if the run can't be queued then, the push says so and mf queues it by itself
mf ci wait agent/mf-1-fix-thing            # exit 0 only on pass
mf ci log <run>
mf ci run agent/mf-1-fix-thing             # CI on a head that never had it (imported), or a rerun
mf review draft agent/mf-1-fix-thing       # work in progress: a green head doesn't ask a repo's reviewers by itself
mf review request agent/mf-1-fix-thing     # ask someone to look (whatever its CI); optional
mf review request agent/mf-1-fix-thing -m "tested: cargo test --bin mf; not run: e2e" --replaces agent/mf-0-base   # the reviewer's summary, and the branch this one continues (mf-nqs)
mf review approve agent/mf-1-fix-thing     # in a repo with reviewers, also queues it when green (--no-queue opts out)
mf wait agent/mf-1-fix-thing               # block until CI, a review, a merge or a push; it and mf ci wait outlast mf restarting (refused, 502-504: retried up to 10 min, never past its --timeout)
mf watch [--branch agent/a | --all]        # one line per event on your branches (or one branch/every branch) over one SSE connection; resumes from the last event id
mf queue                                   # this clone's repo: the merge queue and your own branches (--all: every repo's whole board, on request); shows queues when green / needs a passkey
mf queue --by-state                        # the old view: grouped by what each branch waits on (review requests oldest first, the merge queue, merge, CI, the agent)
mf queue --needs-review                    # a reviewer's sweep: green heads with no verdict and unanswered review requests, oldest first (drafts, queued and merged left out; cached board, up to 30 s stale)
mf status agent/mf-1-fix-thing             # what the gate says, and why
mf outcome agent/mf-1-fix-thing            # its whole history: every head and every CI run, reviews, queue drops, the merge, a red main it broke (and the fix), later reverts (still there after the branch is deleted)
mf outcome mf-7b2 --since 2026-12-01       # every bead branch merged since then (--json for footprint's mining)
mf review changes agent/mf-1-fix-thing -m "1. src/x.rs:42 — handle the empty case"   # a note, not a lock
mf merge agent/mf-1-fix-thing              # fast-forwards main once CI is green
mf merge mf-7b2                            # every open branch of an issue or epic, a stack ancestors first
mf merge --queue agent/a agent/b           # the merge queue: each tested on main and the branches ahead of it, up to 4 at once, then fast-forwarded in order
                                          # a branch joins only once its own CI passed on its head (--force queues it anyway)
mf merge --queue --when-green agent/a     # record it now: mf queues it the moment its own CI passes on that head,
                                          # and tells you if that CI fails or the head moves (then the request lapses)
mf merge --queue --first agent/urgent     # leads the next batch when the running one ends (alone on main only while the queue is held on a red main; audited); mf ci run --first does the same for a CI slot
mf tag create v0.1.0 main -m "first release"   # tags name commits on main; protected tags never move

# the agent reads the newest review, even after pushing fixes:
mf review show agent/mf-1-fix-thing
# points on lines of a file, as threads that are answered and settled:
mf review comment agent/mf-1-fix-thing src/x.rs:40-44 -m "handle the empty case"
mf review threads agent/mf-1-fix-thing --open   # what is still to act on, with the lines
mf review reply agent/mf-1-fix-thing r1 -m "Done in the next push."
mf review addressed agent/mf-1-fix-thing r1    # the author; the opener's agent, that person or an owner resolves it
mf review resolve agent/mf-1-fix-thing r1      # or: dismiss r1 -m "why", reopen r1
```

Every client command takes `--json`.

## Builds for installations

What an installation that updates itself from the forge asks (any token):

```sh
mf commit 1a2b3c4d                    # full id, on main?, commits behind main's head
mf commit 1a2b3c4d --since 0f9e8d7c   # ...and does it descend from that commit?
mf package list builds                # versions, newest first
mf package download builds <version> <file> -o here   # checked against its sha256
mf update [--version <sha>]           # replace this mf with the newest mf-main build (or that version)
```

`mf update` checks the downloaded `mf` against the sha256 the package states. When the version
also carries `mf.sig`, it verifies that against the release key pinned in this binary
(`deploy/release-signing.pub`, the same key `deploy/verify-release.sh` uses) and checks the
signature's claims name repo `microforge`, ref `refs/heads/main`, environment `mf-ci` and commit
equal to the version being installed; a bad signature or a differing claim is refused before the
file replaces anything. A version with no `mf.sig` is reported unsigned, so only the package's
own sha256 was checked. It writes over the running binary when a temp file beside it can be made
and persisted (else into `$MF_BIN_DIR`, default `/workspace/bin`), prints the path, and for a
fallback says to put it first on `PATH`.

The versions of a package that any of main's workflows publishes, whatever starts it, and of a
signed one's release package, are CI's to create. While a workflow file on main doesn't read, mf
can't tell which packages those are, and a token starts no new version.

Any token publishes other packages, e.g. a signed build of a commit on main:

```sh
mf package upload builds <commit> dist/app.tar.gz dist/app.tar.gz.sig
mf package delete builds <commit>     # an upload cut short; files never change otherwise
mf package pin builds <commit>        # kept from [retention], e.g. the build an installation runs
mf package pins                       # unpin with mf package unpin builds <commit>
```

Packages live in `MF_ROOT/packages/<repo>/<package>/<version>/`, behind the package store
interface (`package_store.rs`, mf-chb.6): the local directory is its only implementation today,
so an object store or a replica can serve the same files later. With `[retention]` in mf.toml
(`log_days`, `versions`), mf serve removes CI logs older than `log_days` and every version of a
package but the newest `versions` and the pinned ones, auditing each (`package_expire`); the
next backup removes their package files' copies from the store; the copies of CI logs stay there
(see Backup). Without it nothing is removed.

## Issues (Beads)

Each repo's issues are a Beads (`bd`) database kept in the repo itself, under `refs/dolt/data`:
any token may push that ref, it never passes through the merge gate, and backups
and mirror clones carry it. Every clone has its own embedded copy (`.beads/`), loaded once with
`bd bootstrap --yes` and kept in step with `bd sync` (pull, conflict check, push, with retries
when another clone pushed first). That is the model Beads documents for several machines and a
few agents.

microforge's own issues are on a shared Beads server instead (mf-7b2.6): a wicket box
(deploy/wicket/beads/), so a claim is one transaction and two agents can't both take an issue. It
no longer pulls from or pushes to `refs/dolt/data` (mf-8i1.2): its databases live on its kept
volume, and nightly logical dumps go into mf's signed backups (mf-8i1.1). Clients reach it over
HTTP through `bd serve` (mf-z75): `.beads/metadata.json` says `"backend": "http"`,
and each clone names its server once with `bd connect` (it writes `.beads/http_target.json`, which
git ignores; bd in a worktree uses its main checkout's). On home1, through the HTTPS front, with a
token as `password` under `[home1.local:20003]` in bd's credentials file (0600):

```
bd connect https://home1.local:20003/microforge --ca-file ~/.config/beads/tls/ca.pem
```

An agent in a wicket box holds no token: it connects through its zone's link to
`bd-microforge.beads` (deploy/wicket/agent/AGENTS.md). `mf setup --check` says whether a clone is
connected.

## Telling a branch's owner (identities)

mf tells whoever pushed a branch (an `agent/<issue>-…` one) of its CI results, review verdicts
and merge, instead of their polling `mf wait` (mf-7b2.4). A principal, an actor as mf's records
name it (an agent's name or a person), can be linked to its identity at another provider; an
owner links it:

```
mf identity add dev1 wicket spiffe://wicket.claude-box/t/t0/z/wicket-dev/a/dev1
mf identity list
mf identity remove dev1 wicket
```

One provider delivers today: `wicket`. When mf runs in a wicket box it sends that principal a
wicket message through its gateway, which wakes a sleeping agent. The message's body is JSON:
`kind` (`ci`, `ci_finished`, `review`, `merged`, `review_requested` or `behind_main`), `repo`,
`branch`, `issue`, `sha`, and the result. A branch head's CI result goes to its owner once per
current head: kind `ci_finished` with `status`, `run`, the failing `jobs`, the first lines of
failure and `mf ci log <run>` (mf-wbi.3); a green result does not wake a hibernated agent when
that head already has its review requested, is set to queue when green, or is already queued or
merged (the skipped notice is logged, and the result stays in `mf status`). An approval that queues
the branch, or queues it when green, likewise skips a hibernated owner; an approval that does not
queue (changes requested, or `--no-queue`) still tells them. A changes-requested verdict goes to the branch's owner
(the agent in its latest review request, else the bead's assignee, else its last pusher) with the
verdict's first lines and `mf review show <branch>` (mf-wbi.2). When main moves past an approved
branch and it now conflicts with main, its owner hears kind `behind_main`, naming the conflicting
files, once per main move (mf-wbi.2). A branch only behind main is rebased by the merge queue, so
it is not messaged. A queued branch, or one waiting for review, hears the same kind at once when a
merge makes it conflict, with `queued` and `caused_by` (the merged branch and main's new commit), so
it can rebase before the queue reaches it: only for a new conflict, never again while it conflicts
on the same files (mf-agda).

Some notices nobody has to act on while asleep skip a hibernated agent (`wicket`'s `principals`
says it is `hibernated`): the approval notice when it queued the branch or queued it when green,
`merged` when the repo's `.mf/notices.toml` on main sets `quiet_merged_hibernated = true`,
`queue_failed_nearby`, and `batch_failed`. The skip is logged; an awake, not-listed or failed
lookup sends as before, with one log line per receiver saying why (agent state, not listed, or the
failed lookup's cause; a failed lookup is tried once more first). `behind_main` conflicts, `queue_dropped` and
changes-requested verdicts always wake a hibernated owner. A missing, unreadable or invalid
`.mf/notices.toml` means off, logged once; it is a separate file so an older mf on rollback still
reads `.mf/config.toml`.

A repo's `.mf/config.toml` may name `reviewers` (actors with a linked wicket identity): each is
told of every review request, as `main_watchers` are told of a red main. Its message is kind
`review_requested`, with `repo`, `branch`, `issue`, `sha`, the head's `ci` state and
`requested_at`, the request's time. In such a repo a head whose CI passes and that has no verdict
is requested by itself, once per head, with the head commit's message as the request's notes; a
draft branch (`mf review draft <branch>`) opts out until `mf review request` or a new head.
`mf review request -m` on a head already requested only updates its notes, with no second notice
(mf-wbi.3).

## Watching branch events

`mf watch` tails one Server-Sent Events connection for a repo: `GET /api/watch?repo=<repo>`
without flags watches the branches the asker owns (last pushed), `?branch=<branch>` watches one
branch, and `?all=1` watches every branch in the repo. Each event carries an id, an event name
and a JSON body (`event`, `repo`, `branch`, `ref`, `issue`, `sha`, `at` plus its fields):

- `ci` — the head's CI ended (`status`);
- `review` — requested, a verdict, or the open-thread count (`what`, `note`, `verdict`, `open`);
- `queued` and `queue_place` — entered the merge queue or its place moved (`place`, `state`, `why`);
- `dropped` — dropped from the queue (`why`);
- `merged` — it left the queue and its head is on main;
- `needs_rebase` — it now conflicts with main (`conflicts`).

A dropped connection reconnects with `Last-Event-ID` (or `?from=<id>`) and gets every matching
event after it, so nothing is lost; without one it starts at the newest event and only hears what
happens next. A keep-alive comment goes out every 15 s, streams close after 6 h, and at most 64
are open at once. `mf watch` prints one line per event, reconnects from the last id it printed,
and `--json` prints each event as JSON; `--branch` and `--all` choose the scope and are
exclusive.

`mf watch` is a low-latency addition while an agent is awake (for example waiting on its own
branch in a long session) and for scripts; it does not replace the cached per-wake sweep. A
hibernated box has no running watcher and a fresh `mf watch` starts at the newest event, so a
reviewer's `mf queue --needs-review` on every wake (and a developer's `mf queue`) remains the
rule so nothing missed while asleep is stranded.

## Archived branches

When a branch lands on `main`, mf moves it from `refs/heads/<name>` to
`refs/mf/merged/<name>/<sha12>` if it still points at the commit that landed; a branch pushed
to since, or never merged, is untouched. The merge's outcome and `mf outcome` record the
archived ref. Restore one of those with plain git:

```sh
git push origin refs/mf/merged/<name>/<sha12>:refs/heads/<name>
```

### Archiving a branch by hand

`mf archive <branch> -m "<why>"` archives any branch except `main` under
`refs/mf/archived/<name>/<sha12>`. It moves the branch off `refs/heads/` by compare-and-swap, so
a push that lands first wins and the archive is refused ("try again"); `main` is never
archived. Several branches may be given with one `-m`; each is reported on its own line, a
failure does not stop the rest, and the command exits nonzero if any failed. The reason is
required plain text of at most 500 characters (no control characters). A maintainer, admin or
owner who may push the branch may archive it; a developer's token (`--no-merge`) may archive
its own branch, still within its push scope. The audit log records
`branch_archived` with the ref, commit, archive ref and reason, along with the actor, role,
person acted for, time, and the verified wicket caller and session when there is one.

Archiving takes the queue's lock briefly. If a queue pass is busy, for example a batch being
tested, it waits a few seconds and then refuses with "the queue is busy, try again", leaving
the branch alone. If the queue moves or lands the branch first, the archive's compare-and-swap
loses and nothing is half done. Once archived, the branch leaves the queue and its waiting or
running CI for that branch is cancelled; only that branch is affected, not `main` or another
branch at the same commit. Its when-green marks, waiting CI jobs, passkey asks (closed as
withdrawn), live passkey requests and candidate refs end. Signed approvals of that branch and
commit that were not used by a merge end as well; a signature already used by a merge stays as
history, and a restored branch asks for a fresh approval. An open review is closed as
"archived": verdict notes are never deleted, but its request and open threads no longer count,
and an old approval does not count for a restored branch; requesting a review again opens a
new review. Its recorded owner stays until a new branch of that name is pushed. A new branch
with the same name starts clean. The cleanup is remembered before the branch moves and is tied
to the archived commit, so a same-name branch restored or pushed afterwards is left alone; a
push while a cleanup is pending is refused until the next queue pass finishes it, quoting the
last cleanup failure. The audit line is written right after the branch moves; if mf stops before
writing it, or cannot read the branch after a failed delete, whoever finishes the pending row
writes the missing line first with the row's actor, time and reason, and never a second line for
the same archive. Then every cleanup step is attempted even if one fails; failures are reported
and kept on the pending row. A pending row is cleared only when every step succeeded, or when
its branch never moved. If a cleanup keeps failing it blocks that one name's pushes, restores
and reviews, and nothing else; the refusal names the failed step. Running `mf archive` again on
the same archive retries every step and says plainly what still fails, and mf goes on trying on
later archives and queue passes. Moving a branch keeps its archive ref whenever the branch
cannot be read after a failed delete, and restore puts the archive ref back when the branch is
not left at the restored commit, so neither operation leaves both refs gone.

Archived branches are not in default fetches, branch or queue lists, CI runs or notices, and
their refs are never returned to `refs/heads/` by an ordinary fetch. Manually archived branches
are still found by `mf status` and `mf review show`, which say that they are archived, who
archived them (and for whom), when, why, and the command that restores them; `mf outcome`
records every archive. A branch archived because it landed in a merge looks as it did on main
in `mf status` and `mf review show`, with no archive line or archive field; its outcome and
merge audit still carry the archived ref.

### Restoring a manually archived branch

`mf archive --restore <branch>[@<sha12>]` restores a branch archived by hand exactly: it
creates `refs/heads/<name>` at the archived commit and then removes the archive ref. It needs
the same right as pushing that branch. If a branch of that name exists at another commit,
restore refuses and changes nothing; if it already exists at the same commit (for example
after an interruption), restore finishes by removing the archive ref. When a branch has more
than one archived version, restore without `@<sha12>` refuses and lists them. A restored
branch is not put back in the queue, and it starts no CI run by itself. After a rollback to an
mf older than this one, an approval from before the archiving counts again on a restored
branch. The audit log records
`branch_restored` with the ref, commit and archive ref, and the actor, role, person acted for,
time and verified caller/session when present. `refs/mf/merged/` archives from landed merges
are not restored by this command; use plain git as above.

### Branches already in main: `mf archive --in-main`

`mf archive --in-main` lists, per repository (or every repository the caller may read when
`-R` is not given), live branches whose content is already in `main` with no mf landing. A
branch is listed when either named check succeeds: merging it into `main` with git merge-tree
changes nothing (the result is exactly `main`'s tree), or the patch-id of the branch's whole
diff against its merge base matches the patch-id of a commit `m` after that merge base on
`main`, and merging the branch into `m` changes nothing (the result is exactly `m`'s tree).
Main's patch-ids are computed once for the whole scan, cached by main commit for later scans,
and only one scan runs at a time on a server (a second asks to try again). Each row says the
branch, its commit, when it was last pushed (from mf's recorded push, else the commit's own
committer date, marked as such), how it was found (`merge-tree` or `patch-id`), and the matching
main commit and subject; a branch found by patch-id says "landed as <m>; main has changed
since". A branch that cannot be compared, for example one with no merge base whose histories
are unrelated, is named in one line as "could not be checked: ..." and the scan continues. If
`m`'s change has been undone on `main` since (any path `m` changed has the blob on main it had
before `m`; a commit naming a revert of `m` is reported as a revert), the branch is not listed
as landed: it is named as "could not be told: ..." with the undo reason, because main's current
content cannot say whether the branch is old work or a new attempt. A patch-id row is a list to
look through, not a verdict: when main undid only part of `m` (one of several hunks, or a change
followed by another edit in the same file, or a mode-only revert) the branch may still be shown
as "landed as <m>; main has changed since", while mode-only paths and non-UTF-8 path names stay
"could not be told".

These branches are left out: a branch with no diff of its own that was last pushed within the
last 14 days; a queued branch; a branch with an open review or open threads; a branch the
repository ignores (`ignore_branches`) and `__dolt_*` branches; and a patch-id match whose
commit is not after the merge base, does not merge cleanly to its own tree, or was undone
since. `mf archive --in-main --yes` checks each listed branch again at its head before archiving
it, not the whole repository again, skipping any branch whose head moved between the check and
its archive and any branch no longer listed; under the queue lock just before moving each branch
it checks again whether the branch is now queued or has an open review or open threads, and
skips it with that reason. It archives with the reason "already in main".
`--yes` needs maintainer, admin or owner rights on each repository it touches; repositories
where the caller lacks them are skipped with a line and the other repositories continue.
Branches the repository ignores and `__dolt_*` branches also do not appear in `--replaced`, and
`mf archive <branch>` refuses a `__dolt_*` branch by name.

### Branches whose issue landed elsewhere: `mf archive --replaced`

`mf archive --replaced` lists live branches whose issue id (the `mf-<id>` in the branch name)
has a landed merge in the audit log under a different branch name. It is a list only: it
never archives anything, takes no `--yes`, and some listed branches are second halves of an
issue rather than replacements. It covers the same repositories as `--in-main` (one with `-R`,
otherwise every repository the caller may read).

The one-time host pass, `mf archive` with no branch and no options (taking `--root`/`--config`
like `mf orphans`), stays as it was: it archives only branches mf's audit already records as
merged under `refs/mf/merged/`. The maintenance pass runs that pass too. Neither does manual
archives, `--in-main` or `--replaced`. The nightly orphans report lists unmerged branches idle
over 14 days with their owners.

Backups bundle every ref, including `refs/mf/archived/`, and restore them; LFS cleanup and
`git gc` keep objects reached by archived refs. The external mirror never selects
`refs/mf/archived/` in any form, even through `refs/mf/*`, so archived commits and their LFS
objects never go to an external remote (for example GitHub); `refs/mf/merged/` is unchanged.
Archived refs and the new audit events are ignored by older mf readers after a rollback rather
than making them fail.

## CI run history

`mf outcome` lists every CI run of a head, oldest first, not only the run the commit's CI note
holds now. Each run keeps its run number, start and end, waiting and running time, result,
failed jobs, mf's cause and each job's attempts, and each job says where it ran: a node's
name, a runner's name, `github`, or null when mf does not know. A rerun of the same head, a
branch deleted after its run, an expired log or a restored backup does not erase these rows.

mf keeps this history in its own database for good, filled as runs happen and from the CI notes'
git history for older runs. Merging, the queue and `mf ci status` do not use it: they still judge
only the notes.

## The merge queue

`mf merge --queue` works as GitHub's merge queue does (mf-grr.6). Each queued branch is tested as
a stacked candidate: main, every branch ahead of it in the queue, and it, squashed on the server
into one commit (its net change, so merges of main into the branch are fine; every commit's title
and body in order, merges left out; its first author, others as Co-authored-by; microforge the
committer) and kept under `refs/mf/queue/<id>`. `mf queue` says why a branch was dropped. A branch
behind main with nothing conflicting is not the agent's to rebase: the queue squashes it onto main
itself, and the queue row classes it by its CI and review as a fast-forward's would be; only a real
conflict says "rebase onto main", and while its entry is open the row waits on the queue, with its
place (`waiting_on` "queue"). A review request that no verdict has answered puts a branch in
`waiting_on` "review" (the by-state "Needs your review"), whatever its CI and whatever commit the
request or the verdict was on; `requested_at` is when it was asked for, and the by-state group
lists the oldest first. The entry carries what the reviewer needs (mf-nqs): the request's `note`
(the by-state view shows its first line), `pushed_since_request` when the head moved since, and
`last_verdict` (`sha`, `kind`, `at`) with `since` (`commits`, `merges` of main) — the verdict on
this branch, or on the predecessor a request named with `--replaces`, so the reviewer diffs from
the last reviewed sha. `stacked_on` names the nearest open branch whose head this one holds.
`mf queue` without `--all` shows the merge queue's open branches plus the branches the asker's
token owns, checking merge state only for those; `--all` serves the whole-repo board from its
stale-while-revalidate copy (rebuilt in the background), while `/api/queue?known=1` is accepted as
that copy's cached form; the queue page reads only the merge queue's own view (mf-cv9).
Up to four candidates per repo run CI at once, so a branch doesn't wait for
the one ahead to merge and then run again. With `batch_linger_s` set, a new batch's first run waits
that long after its newest branch joined (mf-49m); if a `--when-green` branch's own CI is running
and due within min(10 min, a quarter of the repo's typical branch run), the linger stretches until
its expected finish plus 60 s, once per branch head (mf-wbi.5), and `mf queue` and the page say
`waiting up to N min for <branch>, whose CI is due`. The page's batch line lists the runs in flight, each with the places it tests and, below the top, that its pass merges them if it comes first (mf-49m); the rows say "run of N branches". A batch's size is per repo and adaptive (mf-olrp): it stores exponentially weighted seen and bad branch verdicts (decaying by 29/30 per verdict by default), merges add one to seen, drops for the branch's own CI failure add one to seen and bad, and conflicts, owned failures, a reviewer's later changes and infrastructure change neither; p = 1 - bad/seen, and the next batch's size is round(ln(pass_chance)/ln p) within [min_batch, max_batch] (32 when bad is near 0), frozen per batch. A new repo starts at seen 20, bad 2; existing repos seed from their audit log. `[merge_queue]` in the repo's `.mf/config.toml` on main sets pass_chance=0.5, remember=30, min_batch=1 and max_batch=32; a bad value uses its default, tells main_watchers once, and fails CI's config check. `mf queue --json` carries n, p, seen, bad and the settings in force on each row. When the front candidate passes, its branch moves to it and main fast-forwards; the
next candidate stood on it already, so it needs no rebuild. A conflict or a failed run drops that
branch, saying why; a failure counts against a branch only when everything ahead of it passed
(otherwise the failure may be the one ahead's, which is dropped first), and the candidates
behind a dropped branch are rebuilt without it. A run that failed only on mf's own setup (never on
any job of the branch: its jobs' results say so) is no verdict on the branch: the queue tests the
candidate once more before dropping it (mf-cgr); so is a job that errored rather than failed (its
box couldn't start or get room), and the retest sends a `queue_requeued` notice saying so (mf-wbi.1).
A drop sends `queue_dropped` through wicket to the agent that queued the branch and to its owner
(the agent in its latest review request, else the issue's assignee in Beads, else its last pusher),
not to the token's user; the message says who both are and which the receiver is. A push to a queued branch rebuilds its candidate.
Once a branch is queued, a `changes` verdict from one of the repo's `reviewers` (or an owner) on its
queued head, given after it was queued, stops it before its merge (mf-bi3l). In a repo that names no
`reviewers`, anybody's who may give verdicts there does (mf-u7z0); that makes no approval count that
did not before. `mf review changes` on a branch that is queued, or waiting on `--when-green`, says
whether the verdict stops it and, if not, who can. When it stops it, the entry drops with
that reason, the queuer, owner and reviewer hear once, and the candidates behind it are rebuilt
without it (a middle drop does not count as a bad batch verdict or a drop weight); before a
covering pass merges anything, every entry it would cover is checked, so if one is blocked only
entries below it whose own candidate passed merge this step. A later approval of the same head that
`base::approved` accepts makes it mergeable again. A same-patch rebase moved while queued carries
the old head's verdicts to the new head until that reviewer approves the new one; a different
patch pushed by a token that may merge is a new state where only the new head's verdicts count. A
verdict from someone who doesn't count changes nothing, and unreadable reviews make it wait for
the next step rather than merge or drop on a guess. A `--when-green` request is checked the same
way before it queues its head (including while it waits for a passkey): a counting `changes`
given after the request was recorded lapses the request, telling its requester why and naming the
reviewer and the first line of the comment, instead of queueing the branch; unreadable reviews
leave the request for the next try, and the queued entry's mark comes from that same check's read
so a verdict landing just after it still stops the merge later. The same reviewer's later
approval before CI is green clears its changes and the request continues; a `changes` already
standing before a plain `mf merge --queue` stays accepted as queued knowingly. A refusal's
automatic request for a rebuilt candidate counts every review already on that candidate as after
it (the candidate was never accepted into the queue), so a standing `changes` stops it once its
passkey is given and the same reviewer's later approval clears it. If a branch moves between the
commit an approval or a green-head check named and the head the queue resolves, nothing is
recorded or queued for the new head: the answer says the branch moved to the new head and needs
its own review, while the approval of the old commit stays recorded.
Once the queue knows whose a failure is (a candidate's own run failed, alone or once the search
named it; a drop for conflicts; or its author ran `mf own`), every other open branch that changes
one of the same files hears `queue_failed_nearby`, wherever it is (queued, in review, or not queued):
the `failed_branch`, `how` (`tests` with the failed `tests` and `run`, `conflicts` with the `files`,
or `owned` with the author's `reason`), the `shared` files and a command to `read` more, never the
log. A batch whose culprit is still searched for, and a run that died of infrastructure (an errored
job, mf's own setup, a box out of memory or past its timeout), tell no one this way (mf-gey1).
In a repo that names `reviewers`, `mf review approve` also records a `--when-green` request for
the approved head (and immediately queues it when its CI already passed); `--no-queue` opts out.
A branch whose merge changes human-only paths enters the queue only with its passkey approval
(mf-sxdi.1): once it is approved and its own CI is green, mf asks the approver (once per version of
the protected files), tells the repo's `main_watchers` and `[wake] owners` the files and the link,
and keeps the request. The queue refuses the branch (also with `--force`) until the approval
exists, then queues it by itself. The approval carries through the queue's rebases while the
branch's patch and the protected files are unchanged; a head whose protected files changed drops
and mf asks again. The merge-time check stays as the last guard.
On the queue read's reconcile tick, an approved head that has been green and neither queued nor
waiting on `--when-green` for 15 minutes tells the repo's reviewers once per head (`approved and
green, not queued: <branch>`); if its merge changes human-only paths, it instead tells the repo's
`main_watchers` and mf.toml's `[wake] owners` once per head (`needs your passkey to merge: <branch>
<link>`). The queue's latest entry for the branch being dropped on exactly that head (which already
sent `queue_dropped` to its owner and queuer) suppresses that reviewer notice for the dropped head;
a new head, or a drop that can't be read, is told as before. The queue row and branches page say
`queues when green` and `needs a passkey` while those are why the branch waits; a branch whose
passkey approval is given reads `green: ready to merge`.
When a repo's queue drops three candidates in a row on the same failure line (no merge between,
with runs, shas, times and ids in paths ignored), the cause is more likely mf's or main's than
each candidate's own: mf tells the repo's `main_watchers` (kind `queue_stuck`) and the owner
(notify.toml), once per streak, naming the line, the runs and the candidates. A merge or a drop
with another line ends the streak; mf.db keeps it across a restart.
Before a failed batch is searched (its top failed, or a single candidate on main), the queue asks
whether main fails the same way (mf-zy1d): the same failing jobs, with the same first failure line
read as above. Main's own run counts only where it ran those jobs itself (a merge's run of main
keeps its candidate's passes); otherwise the queue runs main alone once per main (a commit with
main's tree, `refs/mf/hold/main`), beside the search's first step, and drops nobody until its
verdict is in. If main fails the same way the queue holds: the search is called off, no drop, no new run;
each entry says `held: main fails the same way (run N on <main>)`, and the owner (notify.toml) and
each held branch's agent hear once (`queue_held`). It goes on when main moves (the batch is rebuilt
and runs again) or when main's own head passes (the held top runs again). While it holds, a branch
queued `--first` is tested alone on main and merges by itself: that is how a fix gets in.
When main fails the same way as a batch, the queue holds (mf-zy1d); the held text says what releases it:
main passing the failed jobs on its commit (kept from an earlier run or not), or an owner's
`mf queue release -m "<why>"` (`--rerun` runs main alone once more instead). A run of main alone that
failed only as infrastructure (a box that never started, no status) is run again, never a verdict.
Who released it and why is in the audit and on the held branches (mf-pmqn).
An owner may pause a repo's queue, saying why: `mf queue pause -m "<why>"`, then `mf queue resume`
(audited). While paused nothing moves (no new candidates, runs, drops or merges); a run already
going finishes and is acted on after the resume, and `mf merge --queue` still takes branches.
`mf queue` and the queue page say `paused by <who>: <why>`.

**Why isn't this moving? (mf-pg06.8, mf-28z3).** The queue page answers one thing: what is
being merged and what is next. It shows only Testing now (the current run, linking to its run's
page for the jobs and boxes, with an honest "about ... left" from the jobs' usual times, or
"longer than usual" past it, or no estimate when a usual time is unknown), Next in line in queue
order, and — only when the queue itself is stuck — one Stopped sentence saying why, since when and
who can fix it. Branches outside the queue are not on it; an empty queue says "Nothing in the
queue." in one line. A waiting branch's own sentence is on the branches page and under its row in
`mf queue`; branches on the branches page untouched for over 3 days (by a push, review request or
verdict, thread message, queue entry or a person's CI run, never mf's own acts; queued branches,
live passkey asks and unknown times stay current) are folded at the end under "Not touched for
days, N". `mf queue` prints the same sentences under its rows, and they are in the API (`waits`
on a row of `/api/queue`, the queue's own as `queue_waits`, and `waits` and `branches` in a repo's
merge queue view): `kind`, `text`, `since`, `until`, `run`, `job`, `commit` (the run's, when it
isn't the branch's own). The queue page turns clock times into durations and puts the full time
with the reader's own zone in the title. A branch the queue dropped says so, with its run, until it is pushed to or queued
again, since the time the audit log gives the drop; a refused merge is said in words, never as
mf's own data, and a review asked for or changes requested since are said beside it. Where main's
policy holds merges on unresolved threads, a branch on its way to main says how many are open, and
is not called ready to merge. A branch waiting for its own agent, and a
job running as usual, say it in their own rows only. A running job says its machine, the usual time
(the median of its last 20 passes in mf's own boxes, from the third on) and when its time limit
ends it, and "much slower than usual" past twice that and five minutes over. The sentences are made
while the board is built in the background, so a mf just started shows the queue's own only. They
name no other repository, though its boxes and the drain are shared. **What an owner writes in
`mf ci drain --why`, and the names of machines, are read by everyone who can read any
repository**: put nothing there that they may not see. mf can't say why a machine is
slow, when a person will act or when room frees; a job can say what it waits for itself with the
`waiting` mark (Marked lines, below).

## Credentials

Tokens live in the server's SQLite database, `MF_ROOT/mf.db` (mf-chb.1; an older `users.toml`
is imported once on first start and then ignored). Every token may do everything but move main
(mf-8n4), unless it is read-only: `mf token add
--agent wicket-follow --repos wicket --expires 90d --read-only` mints one that may GET, HEAD and
git fetch, and nothing that writes (push, merge, CI runs, reviews, publishing, minting). It is
for a credential held outside the forge's own user, such as an installation pulling builds. A
read-only token mints only read-only tokens, so none ever widens.

Two more scopes (mf-ufy.3), for agents that submit work to a reviewer agent who decides if it
merges: `--push 'agent/*'` lets a token push only branches matching its patterns (a trailing `*`
for the rest of the name; comma-separate several; the update hook refuses any other ref, Beads'
refs/dolt included), and `--no-merge` makes it a developer's token, which reads, pushes, runs CI
(`mf ci run`), asks for review (`mf review request`), answers review threads — opens, replies to
and marks addressed (`mf review comment`, `mf review reply`, `mf review addressed`), never resolves,
dismisses or reopens — and owns its own branch's queue failure (`mf own`). Nothing else: no merge,
merge queue, approval, review verdict, tag, publish, token or administration. A developer is `--agent dev1
--repos wicket --push 'agent/*' --no-merge`; its reviewer the same without `--no-merge`. A
scoped token mints only tokens as narrow (patterns within its own; `--no-merge` kept), and every
push and merge is recorded as `<agent> for <person>`.

### Grants (mf-hz1.2)

mf manages no accounts, only grants: "this principal has this role on this repo" (`*` for all).
Roles, each including the one before: `read` (fetch and read), `write` (push `agent/*` or its own
patterns, run CI, request review, answer review threads, own a branch's queue failure), `maintain` (approve, review verdicts, merge and queue merges)
and `admin` (the repo's grants, settings, tags; an owner's powers on that repo).

```
mf -R sc grant add fpdev1 maintain          # --push 'agent/*' --expires 30d
mf -R sc grant list
mf -R sc grant rm fpdev1
```

Only an owner or the repo's admin changes grants; each change is audited. A principal is the
actor records name (a token's agent, else its person). Tokens made before grants migrated once to
the equivalent grant (owner: admin, agent: maintain, `--no-merge`: write, `--read-only`: read, `--repos`
and `--read-repos` per repo), and a new token writes its own. A request's rights are its principal's
grant on the repo (the repo's own grant beats `*`); the token's flags only narrow them, so a second
token of the same principal never widens. A principal with tokens and no grant on a repo reaches
nothing there; one mf holds no token for (an ID token's) keeps its rule's flags until given grants (an ID token's person is on its own flags everywhere:
mf records nothing to cap them by).

- `admin` lifts only an owner-role token: an agent's token with an `admin` grant is capped at
  `maintain`, as a token's own flags always cap its grant. Give an owner's token admin.
- A repo's own grant that expired is no access, not a fall back to `*`.
- Requests about no one repo read the grants too: tokens, identities and repo creation take the
  token's flags capped by the principal's best grant; an owner's powers there (identities,
  `mf repo import` needs admin, `mf repo create` maintain) need the role on `*`; a principal with
  tokens and no live grant gets nothing but `whoami`. Repo lists show the repos it may read.
- Minting a token over the API is capped by the minter's grant on every repo the new token covers
  (read mints nothing, write mints only no-merge tokens within its push patterns) and never
  raises a grant: only a principal mf has no grant or token for gets grants, equal to the new
  token, so naming an existing or removed principal revives and widens nothing.
- `mf hook` tag checks read the role the server set from the resolved grant (`MF_ROLE`, `MF_NO_MERGE`).

### OIDC ID tokens (mf-9o4)

mf also takes a JWT ID token from a trusted issuer, as `Authorization: Bearer` or as git's Basic
password, beside mf tokens. The issuer and its JWKS are fetched over https (http only from localhost), and `mf config check` and `mf serve` refuse a broken `[[auth.oidc]]` (the JWT itself, not an RFC 8693 exchange: the caller can only attach the
token it holds, and the token is already short-lived and per run). In mf.toml (read per request):

```toml
[[auth.oidc]]
issuer = "https://wicket.example"   # = the token's iss and the discovery document's issuer
audience = "mf"
# jwks_url = "..."  ca_file = "/path/ca.pem"  max_lifetime_s = 3600  skew_s = 60
# jwks_ttl_s = 3600  jwks_min_refresh_s = 30   # keys are cached, refreshed on an unknown kid
[[auth.oidc.rules]]                 # in order; first match wins; none matching: 403
match = { zone = "wicket-dev" }     # claim == value, or one of a list; an array claim contains it
user = "alex"                       # the person it acts for
repos = ["wicket"]                 # required: ["*"] for every repo
push = ["agent/*"]
read_repos = ["*"]                   # optional: repos it may only read (mf-hz1.1)
no_merge = true                     # also read_only = true, or role = "reader"; never owner
```

ES256, EdDSA and RS256 verify against the issuer's JWKS; `alg: none` and the rest are refused, as
are a wrong issuer, audience, signature, an expired or not-yet-valid token, or one living longer
than `max_lifetime_s`. The actor is the `agent` claim (a plain name, never `runner.*`), else the
`sub`; it is audited as that, and the sub is recorded as its wicket identity on first use (never
replacing a link already there, and only when the sub's last path segment is that name: the `agent` claim is the issuer's word, so a JWT can't claim another actor's name for its sub), so CI and review notices reach it with no `mf identity add`.

### Who is calling: wicket's `Wicket-Caller` (mf-dlf.7)

Wicket's egress can add `Wicket-Caller` to a request to mf (its zone's inject rule `caller: true`, protocol 51): a signed
envelope naming the calling agent (its spiffe id) and, when it has one, its session. mf verifies it and records the
caller per branch: the last push's, the last review request's, and the first verdict's (the reviewer). It is attribution,
never authorization: the mf token still decides what a request may do, and a missing, forged, expired or misdirected
header is logged and ignored. In mf.toml (read per request):

```toml
[auth.caller]
aud = ["home1.local:20000"]      # the host:port names mf is served under; the envelope's aud must be one
skew_s = 60
[[auth.caller.jwks]]             # wicket's issuer key, pasted from its /.well-known/jwks.json
kty = "OKP"
crv = "Ed25519"
kid = "..."
x = "..."
```

The identity JWS in the envelope must verify against a pasted key (EdDSA, `wicket-identity`, unexpired), the envelope
against the identity's `cnf` key, and its `method` and `path` (no query) must be the request's, within `skew_s` of its
`iat`. There is no `jti` dedupe: the `jti` is logged with the caller. A branch's notices (CI finished, review changes,
behind main, merged) go to the requester's caller, else the pusher's, else the old rules (requester, assignee, pusher via
`mf identity`); a re-request after a verdict goes to the reviewer's. They carry the session too (`send_message`'s `session`,
with `if_gone: agent`) only with `[wake] sessions = true`, to be set once every wicket node speaks protocol 51.

Never put a token in a remote URL: `bd` copies the URL into
`.beads/config.yaml`, which is tracked. Use `mf` as git's credential helper
instead. Configure it globally, since `bd sync` (and `bd dolt push`) runs git
outside the checkout:

```sh
git config --global credential.https://home1.local:20000.helper \
  "$HOME/.local/bin/mf git-credential --token-file $HOME/.config/microforge/token"
```

`MF_TOKEN`, when set, wins over the file.

## The rules

- Every token but a read-only one may do everything, except that some acts need a person's own owner token
  (`--role owner`, naming no agent), such as enrolling a passkey, linking an identity, draining CI or
  making a protected tag. A `reader` token is read-only (mf-gah.1). No token can push `main` or `refs/notes/*`: `main` moves only through
  `mf merge`.
- Tags are plain git, as on GitHub (mf-wgx.13): any token that pushes branches may push, move or delete
  one. Main's `.mf/policy.toml` names protected tags (`protected_tags`, `v*` by default; `[]` protects
  none): only a person's own owner token (and admin on the repository when grants exist) makes one,
  by `mf tag create <name> [<commit>]` or a push; it never moves
  and is never deleted; and making one releases the commit's signed build, unchanged, as
  `<package>-release <tag>` (refused when the commit has no signed build, or for `vX`, no build of
  version X). With no commit, `mf tag create vX` tags the newest commit on main with a signed build of
  version X. A tag a release holds is locked.
- A token made with `--repos` reaches only those repos, by git and the API. Agent tokens expire after
  30 days unless `--expires` says otherwise (`12h`, `90d`, an RFC 3339 time, `never`); a token with
  no `--agent` never, unless given one. Tokens made before expiry existed never expire.
- Every decision is in the repo's audit log, `audit.jsonl` on `refs/mf/audit`: review verdicts,
  merges, tags, package uploads and deletions, the repo's creation or import. One line per event,
  each with the sha256 of the line before; no push may touch `refs/mf/*`. `mf audit show` reads it
  from the server and says whether it verifies; `mf audit verify --git-dir <mirror clone>` checks it
  offline, and `mf audit verify --file MF_ROOT/audit.jsonl` checks the token changes' log. Keep the
  head a check prints and pass it back with `--expect`: the chain can't protect its last line alone.
- **After a history rewrite (mf-eh3u.3).** The audit log is never rewritten, so its lines keep the
  old commit ids. Publish the rewrite's `commit-map.txt` as an mf package of the repo, switch main,
  then on the host run `mf audit history-rewrite --repo-name <repo> --old-main <id> --new-main <id>
  --map-package <p> --map-version <v> [--map-sha256 <the script's>] --archive <where the old
  history is kept>`. It checks the map (its sha256, and that it takes old main to new main) and
  that main is at new main. Then it appends one `history_rewrite` line naming the map and its
  sha256. It writes `refs/mf/audit` the way every mf writer does and touches no mf.db, so it is
  safe while mf serve runs, but it belongs in the switch, with mf stopped. Archived merges,
  `mf outcome`, wake's suspects, review lookups and main's last merge then read the ids in older
  lines through the map. If the map is missing, doesn't parse or its sha256 isn't the line's, the
  old ids are shown unchanged and the reader says so: mf outcome under `audit_warnings`, the others
  on mf serve's log. Nothing is guessed. `mf audit show` and `mf audit verify` read the raw lines
  and never the map, so a head kept from before the rewrite still verifies with `--expect`.
- Every record names who acted and for whom: CI notes (`pushed_by`, `on_behalf_of`), reviews
  (`actor`, `on_behalf_of`) and packages (`created_by`, `on_behalf_of`). An agent token made with
  `--agent <name>` acts as that agent on behalf of its `--user`; one without acts as the user.
- **Human-only paths (mf-spl.1, mf-spl.6).** `.mf/policy.toml` on main lists paths a merge may
  change only with a person's passkey approval: `human_only = [".mf/workflows/**",
  "deploy/wicket/program/release.toml", "deploy/wicket/deploy.sh", "deploy/wicket/mf.yaml",
  "deploy/wicket/build.sh", "deploy/verify-release.sh", "deploy/release-signing.pub",
  "deploy/wicket/program/github.toml"]` (`**` any
  segments, `*` within one). The policy file itself always is. How to write the policy and approve a
  merge is in [Web pages and passkeys](how-to/web-pages.md); a merge that changes one is held until
  the token's person approves exactly that merge (repo, branch, commit and paths), and the audit
  names the approval. The policy is always main's, never the branch's. Everything else merges on
  green CI.
  What a branch changes is read from its merge base with main (mf-o17n), so a branch based before
  a change to a protected file doesn't read as reverting it; with no common history, several merge
  bases, or a git that can't say, it is compared with main itself (an error never means "nothing
  protected"). The approved digest covers each path's tree entry (mode, type and object) at that
  base and in the branch. What lands is a fast-forward of main, checked
  against main itself: when main changed a signed file meanwhile, the merged version is asked
  for once more, and the branch queues by itself once that is approved.
  An approval (and a reviewer's approve or changes verdict) carries over when the merge queue
  rebases a branch onto a newer main and the branch's own diff against its merge base keeps the
  same patch-id (whitespace included; patch-id also hashes context lines, so a rebase changing a
  neighbouring line in the same hunk does not carry); for a passkey, every human-only path must
  also hold the same tree entry (mode, type and blob) in the approved and rebased trees. A changed branch diff (including an
  indentation-only change), a main change to the same human-only file, or a diff over 16 MiB
  asks again. This comparison needs `git patch-id --verbatim` (git 2.39 or newer; the Debian
  bookworm agent image mf runs in has 2.39.5); on an older git it fails and approvals simply do
  not carry.
- **Unresolved threads (mf-t50.5), opt-in.** `unresolved_threads_hold = true` in `.mf/policy.toml`
  holds a branch's merge while its review has threads open or addressed, naming each; resolved
  and dismissed ones don't hold it. Off by default: threads, like verdicts, are notes.
- **Passkeys (mf-ys9.1).** Turning on `[web]`, enrolling a passkey, protecting a path and approving
  a merge are in [Web pages and passkeys](how-to/web-pages.md). Approvals ask that person to approve
  one exact action with it: `mf passkey approve "<action>" [--wait S]` prints a link; the page shows
  the action and signs a challenge bound to that text, and mf keeps what was signed. `mf passkey
  list` and `revoke` manage them. A merge that changes human-only paths is approved the same way
  (mf-sxdi): the queue asks as soon as the branch is approved and green (it stays out of the queue
  until the approval exists, then queues itself), and the signed text names the commit, the
  protected paths and a sha256 of what the merge changes in them (each path's blob in main and in
  the branch, worked out by mf from the repo, never from the page), so a changed protected file, or
  main changing it, is another action the old approval doesn't cover.
  A merge's request has no end time (mf-elq1), and `/ui/needs` shows one per branch. It stays open
  while the branch's head is the commit it names, its protected files read as it says and something
  still waits for it. A new head is not signable until its merge is asked for; the same version of
  the protected files then keeps the request (same link), another one replaces it. The request also
  ends when the branch is merged or gone, or its queue entry or `--when-green` request goes (a
  dropped entry, "changes requested", failed CI), and for a direct `mf merge`, which nothing holds,
  when a reviewer asks for changes after it was last asked for. main changing a protected file alone ends nothing: the
  merged version is asked for when the branch takes main in, or at landing. What mf can't read (main's
  policy, the branch) ends neither the request nor its `--when-green`: mf looks again. An old link says what
  happened and leads to the branch's open request. Signing starts a challenge of its own, for the
  text the page shows, good for 5 minutes and once; after that, the same page starts another. mf
  works the protected change out again at signing and refuses if it differs, or if it can't read
  it. Free-text requests (`mf passkey approve`) have no branch to compare with and keep 1 hour.
  ES256 passkeys only, with user verification. The pages and their public
  ceremony endpoints need no token (an enrolment has its code, an approval needs the person's
  passkey); everything else does.
  `<origin>/ui/signin` signs a browser in with a passkey: a session cookie (12 hours, HttpOnly,
  Secure, SameSite=Strict) that acts as the person, read-only, for mf's pages and API but never
  git. The person's role is that of their own live tokens, checked on every request, so revoking
  their tokens ends their sessions. Changes still take a passkey approval each time.
- **The CI page (mf-ys9.4).** `<origin>/ui/ci` lists the repos; `/ui/ci/<repo>` its branches with
  their CI (main first, then the latest), refreshed while any runs; `/ui/ci/<repo>/<branch>` the
  head's run, its jobs, and a log that follows a running job, with "Run CI again". Log lines have
  links to that run, job and line; use search to find text in the whole log, including folded steps.
  "First failure" opens the first failed step; "Latest" returns to new output after scrolling up.
  Lines scroll sideways by default; "Wrap lines" fits them to the log. To keep a hostile log
  responsive, the browser drops excess styling after 16 styled runs on a line or 8,000 styled spans
  across the view; the text is not cut. A browser that isn't signed in is sent to `/ui/signin` and
  back. `GET /api/repos/<repo>/ci/branches` is the same list for a token.
- **A job's or run's time is waiting and running, apart (mf-og6).** `mf ci status`, `mf status`,
  `mf queue`, `mf outcome`, the CI page and `--json` say e.g. `ran 1m11s after waiting 9m34s`,
  never one total. Waiting is the queue, room for the fetch box, the fetch box itself and room for
  the job's box; running starts when the job's own box fetches its payload and ends with the job.
  The job log says, with times, when it began waiting for room, got it, ran the fetch box, and
  started the job box; an older note without the split still shows its one duration.
- `mf serve --tls-listen 0.0.0.0:443 --tls-cert C --tls-key K` also serves HTTPS, beside
  plain HTTP on `--listen` (then keep that on loopback). A client trusts a self-signed certificate with
  `MF_CA_FILE=<cert.pem>`; git with `http.sslCAInfo`. The mf client goes direct when
  `NO_PROXY`/`no_proxy` names the server (exact host, a domain and its subdomains, an IP, an
  optional port, or `*`; blanks and case ignored, and lower-case `no_proxy` wins), as it does
  for loopback, and otherwise uses the environment's proxy; `MF_CA_FILE` applies either way.
- A repo's own settings are `.mf/config.toml` on `main` (never a branch's copy):
  `ignore_branches = ["__dolt_*"]` gives the branches it matches no CI and leaves them out of the
  queue; `reviewers = ["..."]` names who hears of every review request (as `main_watchers` do of a
  red main); `issue_url = "https://beads.example/microforge/{issue}"` says where an issue id in a
  branch name links, the template's `{issue}` filled in.
  `commit_author = "Name <address>"` makes the merge queue's squashed commits by that identity (author
  and committer; dates stay the squash time). The message then ends with one trailer block: the
  trailers found in the squashed messages (`Signed-off-by`, `Fixes`...) once each, and a
  `Co-authored-by` for each other writer of the branch's commits and for the agent that pushed it
  (the recorded wicket caller), as `<name> <<name>@agents.invalid>` for an agent. A model's or tool's
  `Co-authored-by` and "Generated with" lines are dropped; a bot is a person here. A branch whose
  commits are all by one bot keeps it as author (the committer is still `commit_author`). A branch
  that already is one commit on main's head lands as pushed. Unset or not `Name <address>` (logged
  once): as before.
  `squash_title = "first"` or `"last"` (default) chooses which commit's subject titles a squashed
  commit: the first commit the branch brings, or its last. The rest of the message is unchanged.
  Any other value counts as `"last"`, is logged once, and fails CI's config check. An older mf
  that doesn't know `squash_title` ignores the key, and its config check refuses it. A key this mf
  doesn't know in `.mf/config.toml` is ignored (logged once) when read, and refused by CI's config
  check. The approval page also shows the commit author, who
  pushed the branch and its co-authors. The queue also leaves out a branch whose
  every change is already on `main`, such as one whose squashed copy was merged.
- **A lockfile only some jobs need:** a `package.json` with
  `"microforge": {"fetchJobs": ["ci/test"]}` (`<workflow stem>/<job id>`) has its
  `package-lock.json` fetched only for those jobs, so the others don't fail when the npm registry
  does. Without the key, every job of a profile that fetches gets it. A job left off the list
  has no packages from that lockfile.
- **A git dependency of a web project (mf-zumk):** one of a public GitHub repository under
  `public/`, pinned to a commit, is fetched by the fetch box from codeload.github.com as an archive.
  Nothing of it runs there: npm's scripts are off, and each npm the fetch box starts, the one npm
  starts inside itself to prepare such a dependency too, is given on its command line the settings
  by which an `.npmrc` could run scripts or name a program. Only an npm mf has tried (`NPM_TRIED` in
  `src/ci.rs`, today 11.20.0) fetches such a dependency: with another, where a dependency in a
  `package.json` or `package-lock.json` isn't surely harmless (resolved under
  `https://registry.npmjs.org/`, a version, range, tag or `npm:` alias, or `file:` or `workspace:`),
  no npm package is fetched and the log names the version and the entry. A git dependency's built
  files are made by its `prepare` script in the **job's** `npm ci --offline`: a job that uses
  `--ignore-scripts` gets none (no `dist/`, say), and `prepare` must need no network. A package that
  can't meet that commits its built files, or is used as a packed `.tgz`.
- **Test jobs on GitHub-hosted runners (mf-200p).** Main's `.mf/github.toml` (never a branch's
  copy): `repo = "owner/name"`, `jobs = ["ci/test"]` (`<workflow stem>/<job id>`), `home =
  ["sec/*"]` (branches never sent), `leave_out = ["big/file"]` (paths never pushed; the job's log
  names them) and `author_name`/`author_email` (who the pushed commits are by; else microforge
  <mf@localhost>). The server too must name that pair (mf-ym0a): `github.toml` beside `mf.toml`
  (as `release.toml`) has one table `[repos]` mapping each mf repo to the one GitHub `owner/name`
  it may use, e.g. `microforge = "public/microforge"`. mf uses GitHub only when the list has
  exactly the pair: a repo not listed, a different GitHub repo, or a missing, unreadable or
  malformed `github.toml` (unknown tables, malformed names, or one GitHub repo listed for two mf
  repos, case-insensitive) sends nothing to GitHub; its test jobs run here with a line in the
  job's log, and `push_main` pushes nothing and says why in `mf mirror status` and the behind
  notice. The list is read at every use, so a change needs no restart. The shipped
  `deploy/wicket/program/github.toml` names `microforge = "public/microforge"`,
  `ducat = "public/ducat"`, `oval = "public/oval"`, `footprint = "public/footprint"`,
  `ma = "public/ma"` and `pen = "public/pen"`. It sends
  those jobs of a branch or queue candidate to that GitHub repo: mf
  pushes one commit without parents, dated 1970, the tested tree with `.github/` replaced by main's
  `.mf/workflows/github/mf.yml` (the wrapper, human-only) and the job's script in `.mf-github/`, to
  a throwaway branch `mf/<repo>/<run>/<job>-<attempt>-<nonce>`; reads the run of exactly that
  commit, branch, workflow and a push; writes its jobs, steps, annotations (the failed tests) and
  logs to the job's log with a link; and deletes the branch with a push. GitHub's conclusion is the
  verdict. Whatever else happens there (a refused push, no run, no runner, a cancelled run, no
  answer for 10 minutes) runs the job here instead, as planned: one verdict. mf can't cancel a run
  (its token reads Actions only): one it stopped waiting for ends at the wrapper's time limit. Never
  there: publishing jobs, scheduled runs, a tree with a blob over 100 MiB, a repo whose
  setting is unreadable. Main's runs go as any branch's: the setting's `jobs` alone decides, so
  main's `ci/test` goes and its build and deploy jobs stay home. What a job there leaves in
  `$MF_OUT` comes back as a home job's does (mf-x4dd): the wrapper tars it and uploads the tar as
  the run's artifact `mf-out-<attempt>`, kept a day and **downloadable by anyone signed in to
  GitHub**; the GitHub box fetches that one artifact of its own run and sends the tar to mf, which
  reads it into the run's `.out` under the same limits (64 MiB, 1000 files, plain files and
  directories) before it judges the job. Fetching itself never changes the verdict: an artifact
  that is missing, too big or unreadable is a line in the job's log, and an empty tar from a failed
  checkout is no output. But a good artifact is read before judging as a home job's is: its JUnit
  report feeds the same flaky and quarantine rules (see Test warnings and quarantine), so on
  `main` a failed GitHub job whose only failures are quarantined tests can become a pass with
  warnings, as a home job's does (mf-v7q1). An artifact that arrives in time is fetched after the
  verdict with its own deadline, and the box keeps eight minutes after fetching to send it and its
  result. A wrapper without the upload works, with no reports. The GitHub side is `mf ci github-box --request req.json --out
  result.json`, which pushes from a bundle of mf's commit and writes the run's verdict; `mf ci
  github-request` writes such a request by hand, for a trial. **What goes is public**: the tree,
  the job's steps and its log; nothing names the tested branch (the env's `MF_REF` is the throwaway
  branch). A branch stays home if its name matches `home`, if a candidate's queue holds such a
  branch, or if a commit of it (since main) has the line `mf: home`. That line keeps the branch home
  only from the commit that has it: commits pushed before it may have run on GitHub already. So a
  security fix starts on a branch whose name matches `home`, or has the line in its first commit.
  A repo in git's sha256 object format goes the same way, to a GitHub repository of that format.
  A push of main is a plain fast-forward, never forced: if GitHub's main has commits mf's lacks,
  `mf mirror status` and the "behind" notice say so and what to do (bring them into mf's main
  through an `agent/` branch and review, or have the GitHub repository's owner reset its main to a
  commit of mf's main), and mf tries again every 5 minutes.
  The setting is its own file because an older mf reads a `.mf/config.toml` with a key it doesn't
  know as broken: such an mf (a rollback) never reads `.mf/github.toml`, and only runs every job
  here. **mf itself never reaches GitHub**: it decides, builds the commit and its bundle, and spawns
  a small box (`mf-github`: mf's image and binary, a 512 MiB limit for packing and pushing but a
  reserve of 128 MiB and 0.05 vCPU, as it mostly sleeps; the job's time plus 30 min) whose zone
  alone has GitHub's reach, of the setting's repo only (`/<repo>.git/info/refs` and
  `/<repo>.git/git-receive-pack` on github.com, GET under `/repos/<repo>/` on api.github.com, GET on
  `*.blob.core.windows.net` for the job logs) and the token `github-write-pat` that wicket adds on
  those same paths; no job box has either (a test checks). mf's own zone must hold the same, for
  every repo `github.toml` lists, or wicket refuses the box. The box sends its `result.json` back;
  mf takes a verdict only of its own commit and branch. A box that ends without one, or waits over
  10 minutes for room, means the job runs here. If wicket refuses the box for a reason that lasts
  (its zone is beyond mf's: the reach and token are added by hand after the deploy; or every node
  refuses it, as one whose CA doesn't cover GitHub's hosts does), or mf's sandbox isn't `spawn`, mf's
  log says so in one line, GitHub is off for that repo for an hour, and its jobs run here with no
  box asked for. Nodes short only of room never turn it off. At most `[ci.spawn] github_boxes`
  (default 6; 0 sends nothing) run at once, past which a job runs here: each is one of mf's
  children while it waits for GitHub, so six of them leave job boxes ten of the manifest's 16
  `max_children`. An mf restart ends a GitHub box with its run, which is queued again; the next
  box deletes the branch it left.
- `mf merge` moves `main` only to a commit with a `pass` CI note, as a fast-forward. Reviews
  (approve, changes, request) are notes for whoever reads them; they don't hold `main`.
- CI comes from the repo: `.mf/workflows/*.yml` at the pushed commit, an
  Actions-like subset (`on.push.branches`, `jobs` with `runs-on`, `needs`,
  `env`, `timeout-minutes`, `steps` with `run`). Each job runs in its own fresh
  checkout under bubblewrap: no network, no home directory, no data root. The
  worker writes the verdict to `refs/notes/ci`; the commit passes when every
  triggered job passes. `runs-on` picks a runner profile in the `[ci]` table of
  the server's config, which sets what a job gets (read-only paths such as a
  toolchain, env, the timeout cap).
- **The server's config is `MF_ROOT/mf.toml`** (or `mf serve --config FILE`): `[serve]` (where it
  listens, optional TLS, and caps on what it takes on: requests at once, push size, tokens per
  person and mints per hour, and how long a client may take: `header_timeout_s` to send a
  request's headers, `io_timeout_s` for a body to stall either way) and `[ci]` (sandbox, jobs at once, timeouts, env, profiles). Only
  `[serve]`'s caps have built-in defaults, and mf serve refuses to start without the file. `mf config example --for
  host|box` prints a complete one; `mf config check --config FILE` checks one. A data
  root from before mf.toml gets one written once, by its first `mf serve --listen ADDR`, from
  its `ci.toml` and that address, with the values that server ran with spelled out; `ci.toml`
  becomes `ci.toml.migrated`.
- With `sandbox = "wicket"` in `[ci]`, each job runs instead in a fresh one-job wicket box
  (`wicket run`, so mf's user must be in `wicket-operators`): a program with no reach, so no
  network, seeing only a copy of its checkout and script, under wicket's isolation (gVisor by
  default). Its exit status and output come back to mf, which alone writes the note. A box can't
  see host paths, so a profile names an `image` with the job's tools (and `memory`, `cpus`); its
  `ro_binds` and `overlays` then name paths in that image, linked (read-only) or copied (writable)
  where the job looks for them, since a box's own filesystem is read-only. `MF_TEST_WICKET=1 cargo test ci_in_wicket_boxes` runs the gate this way.
- With `sandbox = "spawn"`, mf running in a wicket box (deploy/wicket) starts each job's box
  itself, as a child through its box's gateway (wicket's `spawn` tool; mf's manifest needs
  `program.max_children`). The child has no reach and holds no token: it links back to mf's job
  feed (`[spawn] feed_port`, 8471, never mf's own port), fetches its checkout and script by a
  per-job secret, and streams its output and exit status back. Its checkout is partial (mf-ggmp):
  every commit and tree, but only the blobs of the commit it checks out (microforge: a 45 MB `.git`
  instead of 385 MB). The rest come when the job reads them (`git show <old>:<file>`, `git diff
  main`), from the job's own repo through the feed (`$MF_FEED/origin`, its checkout's `origin`):
  fetch only, no ref advertised, for as long as the job's box has its slot. Other sandboxes have no
  feed and keep whole checkouts. A box that hasn't fetched its job
  within `[spawn] start_timeout_s` is not yet a failure (mf-kqun): wicket can hold a box for room
  ten minutes and more before refusing it (`refused_for_room`), and shows it running meanwhile, so
  the job log says it may be held and wicket's word decides: a refusal for room asks for a box again
  (as does the wait's cap, 6 start timeouts from the spawn); any other end fails as before. One its
  node had no room for is
  asked for again every 30 s until the job's time runs out. Profiles name an `image`, as for
  `"wicket"`. Each box records the node it ran on (spawn's answer, else its `run_finished`); a
  box that ends for the infrastructure's sake, not the job's (no status, its payload never
  fetched, or a fetch box with no output or network errors), runs once more with that node
  avoided, saying `retried on <node>: <why>` in the job log. A job's box that reaches its time
  limit runs once more too, on main as on a branch, since a busy node can take a passing job past
  it (mf-9sp4): the log says `retried on <node>: its box reached its <N>s time limit`, then where
  the retry ran (avoiding a node is a preference, so it may be the same one). A second time limit
  is the job's own failure; the first counts against its node only when the retry passes on
  another. A job gets one retry in all, whatever the causes. A publishing job is run again only
  if mf took none of the first box's files. Jobs on a runner or on GitHub are not run again, and
  running out of the box's own memory is still the job's own failure. A failure of mf's own setup before
  the box starts (packing its payload, writing its files, taking a fetched archive's copy) is
  mf's too: it is tried once more, saying `retried: mf's own setup failed: <why>`, and a second
  one ends the job as an error whose summary starts `mf:` (its result records `mf_setup`, so the
  merge queue tests the candidate again; mf-cgr). A node with three such failures in
  an hour is suspect: every spawn avoids it, and every ten minutes a canary box (the CI image
  running `true`, `only: [node]`) tests it, taking it back into CI when one passes. `mf ci drain
  --json` names the suspect nodes.
  `/api/ci/drain`'s `waiting` list says why each job still waits in words
  (mf-8h24): one job a line, what its box needs ("needs 4 CPUs, 7 GB"), and wicket's refusal as
  its cause (a box a node ended: "home1: no room for the box: CPU: ..."), or, when no node may take
  it, each node's free room ("no node has room: home1 1.8 CPUs 7.9 GB free, ..."; revoked nodes
  left out). `[ci.spawn] local_node` names wicket's built-in node "local" there (e.g. "home1").
  `refused_raw` keeps wicket's own text, for the API only.
- **Signed releases (mf-22u).** A job may say what it publishes, and mf signs it with a CI
  release key no job holds (`[release]` in `release.toml` beside mf.toml, or in mf.toml; `mf release keygen` makes one):

  ```yaml
  jobs:
    build:
      steps:
        - run: ci/package.sh   # leaves dist/<name>.tar.gz and dist/<name>.tar.gz.sha256
      publish:
        package: wicket-main
        version: ${MF_SHA}
        files: [dist/*.tar.gz, dist/*.tar.gz.sha256]
        sign: [dist/*.tar.gz]
  ```

  Only when the job passes in a run on main, of a commit on main, does mf publish those files
  as that version (a new one: versions never change; a later run of the same job on the same
  commit, such as a scheduled one, finds it published with every file and `.sig` it names and
  leaves it as it is) and add `<file>.sig` for each `sign`
  names, last. The signature is wicket's release format: Ed25519 over `wicket-ci-release-v1\0`
  and claims naming the repo, commit, ref, workflow, run and attempt. On a branch the job runs
  as usual and publishes nothing; a publishing job that passed on a branch runs again on main.
  On main, a publishing job runs as main's workflow had it *before* that commit was merged
  (mf-spl.6; `mf merge` records main before in `refs/mf/base/<sha>`): a branch that changes
  what a job builds or signs takes effect from the next merge, never its own. A publishing job
  main didn't have before publishes nothing that time, and nor does a commit merged before mf
  kept that record (except a repo's first). A scheduled run is held to what main's same
  workflows ran on a schedule before (by file name, so a new cron changes nothing): a job that
  gets its schedule in the merge publishes nothing from it until a later one. A job whose
  publish block was taken away this way says why at the end of its summary (`mf ci status`). A publishing job on main builds alongside the
  run's gating jobs instead of waiting for its `needs`: its `needs` on main only gate when its
  files are released, never its build, so a job that reads data produced by a `needs` job must
  not rely on that ordering on main. Its files wait until every gating job
  (not `continue-on-error`) passes before publishing (mf-1l4); when a gate fails, the held
  files are dropped. A job that needs a signed publish's package (such as mf's deploy needing
  the signed mf-main) waits for the release instead of starting as soon as its `needs` pass,
  and isn't itself a gate holding that release — otherwise a dependent job would wait for a
  package released only after it passed. An unsigned publish that another planned job needs
  waits for its `needs` as usual and publishes as soon as it passes, so that job can fetch it.
  A publish that fails for what may pass (mf.db locked, a full disk, a lost connection) is tried
  again for about a minute, going on from the files already up (mf-6k3t). Until a version is
  whole it is in no list and is no package's newest; asking for it by its version still shows
  it, but none of its files can be downloaded. A publish
  that waited for the gating jobs is then tried again after 1, 2, 4, 8 and 15 minutes; meanwhile
  the run stays running and says `publishing: ...` with the last error, a rerun of the commit
  starts nothing, and `mf ci drain --wait` doesn't wait for it (a restarted server goes on with
  it). When the tries run out, or at once for a fault that can't pass by itself (no file matched,
  a bad key), the job is an error, `publish failed: <why>`, the half-made version is removed and
  `mf ci run main` builds again. A later run of the commit on main keeps a publishing job's
  earlier pass only while its package is there: published whole, still held for a publish that
  is due, or never to be published (a signed one on a server with no `[release]` key).
  Otherwise, as after a gating job failed and the held files were dropped, the run builds it
  again and a job needing it waits for it; a job that needed it and passed (a deploy) is not
  run twice, and main's newer head doesn't supersede a commit that had passed (mf-hvgm). A
  version someone deleted is not built again until a person runs `mf ci run main` (a scheduled
  run of its own job publishes it as before); one retention expired is built again only for a
  job still to run that needs it. A version of that name that CI didn't publish for the commit
  is never replaced: the job publishing it is an error, and so is one needing it. A package
  store that can't be read for about a minute makes the run, or the job needing the package, an
  error: it is not taken for a missing package. A commit that had passed, with nothing else to
  run, stays passed, and the next run looks again. A run that drops an older run's held files says
  on that job that it was built, not published. A `continue-on-error` job given up on is an error like any other
  failure of such a job: it doesn't decide the run's verdict, but a job needing its package never
  starts, and the release of the run's held files waits for such a job to end where another job
  needs its package. A scheduled run cut off by a restart isn't queued again: one with only its
  publish left ends and publishes; one with a job still to run, and no box or runner to take over,
  ends as interrupted and drops what it held (main's watchers hear of one given up after its run ended only
  while the commit is still main's head). Otherwise (a publish at the job's own end) a half-made version
  stays: only the job of the run that began it may finish it, and it has to be deleted
  (`mf package delete`) before that version can be published again. Before going back to an mf
  older than this, delete half-made versions: it shows them as whole.
  `mf release verify <artifact> <artifact.sig> --pubkey <pinned public key>
  [--claim-repo <repo>] [--ref <ref>] [--environment <env>] [--commit <sha>]` checks a signature
  against a pinned key (a PEM SubjectPublicKeyInfo or the base64url line `mf release pubkey`
  prints) without the server, for an installer or deploy script. Each claim given must match the
  signature's claims, else it fails; each claim not given is listed on stderr with
  "(not checked)". `-R/--repo` given on this command line is refused here in favor of `--claim-repo`;
  `MF_REPO` alone is ignored as before, with repo still listed as not checked. Normal output names the
  ref; `--json` prints the claims.
- **Signed mf CLI for a cloud session (mf-smm).** `deploy/cloud/setup.sh` is the setup script for
  a Claude Code cloud environment, which can't send an mf token: it fetches `/api/cli/mf`,
  `/api/cli/mf.sig` and `/api/cli/mf.sha256` with no token, verifies the Ed25519 signature against
  the release key pinned in the script (the same PEM as `deploy/release-signing.pub`), checks the
  claims name repo `microforge`, ref `refs/heads/main`, artifact `mf` and environment `mf-ci`, and
  installs `mf` in `$HOME/.local/bin`. Once a signed build exists, the endpoint serves the
  newest version of package `mf-main` in `microforge` whose `mf.sig` verifies with the server's
  `[release]` key and names that repo, main and environment; an unsigned, tampered or skipped
  version is not served, and `mf.sig` is 404 when none is published so the pinned setup script
  refuses it. Until a signed build is published (and when no `[release]` key is configured),
  `/api/cli/mf` and `/api/cli/mf.sha256` still serve the running server's own binary, streamed,
  so existing cloud setups keep installing; the endpoint checks a version's signature once per
  (root, key, environment, newest version id, chosen version id and its immutable record of file
  sizes/sha256), checks at most the newest 8 versions on a miss, and streams the chosen file from
  the package store rather than reading it per request. `.mf/workflows/build.yml` signs `dist/mf` with `sign: [dist/mf]`.
  `deploy/wicket/build.sh` requires the pinned-key signature when the workflow that built the
  version (main before the merge, `refs/mf/base/<sha>`, else the commit's own build.yml)
  declares `sign` for mf, so older commits deploy with their sha256 as before and mf-smm's own
  merge, built by main's pre-merge unsigned workflow, still deploys; the next merge is built and
  signed by the new workflow and requires its signature. The pinned key is read from the commit
  being verified (`git show $sha:deploy/release-signing.pub`): that guards against an unsigned or
  tampered package, not against a commit that itself swaps the pin, so pin changes need normal
  review (rotations update the server's `[release]` key and the pin together). **Rotation:**
  `mf release keygen` makes a new key; update the server's
  `[release]` key (vault secret `mf-release-key` here) and replace the pinned public key in both
  `deploy/release-signing.pub` and the `EOF_RELEASE_PUBKEY` heredoc of `deploy/cloud/setup.sh`
  (they are two copies; keep them identical) before the server signs with the new key. Existing
  copies of the setup script pin the old key and will refuse builds signed by the new one until
  updated; an unsigned or differently signed build is always refused.
- **Runner profiles (mf-chb.9): jobs that need a whole machine.** A profile with `runner = true`
  (and the `repos`, `workflows` and `refs` it serves) isn't run in mf's sandbox: its jobs wait in
  mf.db for an outside runner, `mf runner --profile <name> --ssh user@host` (or `--local`), which
  needs a runner token: an agent token named `runner.<profile>`, which may only take that profile's
  jobs and fetch its repos. The runner clones the commit where it runs (the job's machine holds no
  token), runs the job there, streams its log to mf, sends `$MF_OUT` and reports its exit; mf
  writes the verdict as for any job. On a ref the profile doesn't serve the job isn't planned; a
  job no runner takes in 6 hours, or whose runner goes quiet for 2 minutes, ends as an error. Its
  environment is only `CI=1` and the profile's own `env` (`PATH` and `HOME` required). wicket's
  Docker/gVisor suites run this way, in a VM on home1: see deploy/ci-vm.
  **Run one runner process per profile token.** A job is never run twice by one runner process,
  even when mf restarts or an answer is lost (mf-g9fu); two processes on the same profile's token
  are one runner to mf, and may then both run a job or leave one unrun.
- **A warm cache for main (mf-7b2.5):** `warm = "<runner profile>"` on a profile sends that
  profile's jobs on main to the runner profile, where the runner's machine keeps a build cache
  between runs (say where in its env, e.g. `CARGO_TARGET_DIR`); everywhere else they run as before,
  cold. mf checks the warm runner serves `refs = ["refs/heads/main"]` and nothing else, so no
  branch's code reads or writes the cache. A job the warm runner's repos or workflows don't name
  stays cold on main too. Main keeps the jobs its commit passed on the branch, so the warm runner
  speeds up main-only jobs, such as a release build.
- **Which nodes a profile's jobs use (sandbox = "spawn"):** `prefer = ["<node>", ...]` asks wicket
  to place the profile's job boxes on those nodes first, and to use another only when none of them
  has room; `only = [...]` allows those nodes and no others (wicket refuses the spawn when none of
  them fits). Both go with every job box and its retry, beside the nodes mf avoids. For a heavy
  job on the fast machine: mf's own tests take about 4 minutes on home1 and 25 on ovh.
- **CPU a job box reserves (sandbox = "spawn", mf-v3lw):** each job box's spawn carries
  `limits.cpus_reserve` beside its unchanged `cpus` limit, so a node packs only the jobs it can run
  and wall-clock tests don't flake. The numbers are fixed, per repo and job id, in the server's
  mf.toml (`[ci.cpus_reserve.<repo>]`, see deploy/mf.toml.example). A job with no number reserves
  its whole `cpus` limit; a number is held between 0.25 (the zone's floor, below which wicket
  refuses a child) and the limit. `cpu_reserve = false` under `[ci]` asks for none: wicket then
  reserves each box's whole `cpus` limit, as before. A spawn wicket refuses for its `cpus_reserve` is asked again once
  without it (one line in the job log), as for the memory reserve: a wrong number never fails CI.
- **A warm cargo target directory (sandbox = "spawn", mf-9yp):** `warm_target = true` on a profile
  asks wicket's warm directories (wk-mb5un) for `/workspace/target` in each of its job boxes and
  sets `CARGO_TARGET_DIR` to it. The key is repo, job, path, image and toolchain (the profile's
  `RUSTUP_TOOLCHAIN`), not the lockfile: cargo reuses what hasn't changed. A run on main of a
  commit on main publishes, and so does a merge queue candidate's (the commit main fast-forwards
  to): main keeps the jobs a commit passed in the queue and never runs them again, so a job like
  `ci/test` would otherwise never publish. A candidate's run is known by the candidate ref
  (`refs/mf/queue/<id>`) the queue alone records in its spool row, which must still name the
  commit when the job starts; no push sets it, whoever pushes. A branch's run starts from the last
  base and its writes are discarded. Wicket saves a publishing box's directory whatever its exit
  status, so a main run or candidate that dies mid-build still becomes the base; cargo rebuilds
  any unit without a complete fingerprint. A fetch box keeps nothing warm. mf's own zone must
  declare the same path and key (wicket refuses a warm entry its parent doesn't declare): turn it
  on only once it does. A fresh checkout's new mtimes make cargo rebuild the workspace's own
  crates, not the registry's.
- **Pruning a warm cargo target before it is published (mf-ca4n):** a warm directory keeps what a
  later build can start from, not everything a build wrote. When a box's warm directory publishes
  (a run on main or of a queue candidate) and is a cargo target (it has `CACHEDIR.TAG`), the box
  drops, after the job and before wicket saves it: `tmp/`, each profile's `incremental/` and the
  units (`.fingerprint/`, `build/`, `deps/` entries ending in cargo's 16-hex hash) that the job
  neither wrote nor read, so the layer holds one build's worth, not every commit's. Units are only
  dropped where the filesystem records reads (a probe reads a fresh file twice, a second apart, and needs the second read recorded: `relatime`, which records a read only when atime is behind mtime or ctime or a day old, fails it, as does `noatime`); otherwise
  only `tmp/` and `incremental/` go, and the log says so. A name it doesn't recognise stays. The job
  log says how much went: `microforge: warm: pruned /workspace/target before it is published:
  dropped 812 MiB (...)`. A branch's run publishes nothing and prunes nothing. Incremental state is
  dropped too: a warm job's checkout has new mtimes, so cargo rebuilds the workspace's own crates
  anyway, and CI's `cargo build` and `clippy` pay only their own cost (set `CARGO_INCREMENTAL=0`
  in a job that wants none written at all).
- **Warm base size and the units list (mf-sa6t):** the prune above can't tell a unit the build
  reused from a stale one where reads aren't recorded (gVisor), and a mounted base has no
  `CACHEDIR.TAG` (cargo writes it only when it creates the directory; `.rustc_info.json` or a
  profile's `.fingerprint/` mark a target too). So a job names its units. **The contract, for any
  repo's job:** after its cargo builds, with the same cargo arguments (features, `--workspace`,
  `--release`, `--target`: another argument is another hash), it runs `"$MF_UNITS_SH"`, a script mf
  puts in every job box (`/workspace/.mf-units.sh`; executable, and a no-op where nothing publishes).
  Each argument is one cargo command line without `cargo`, run again with `--offline --locked
  --message-format=json` unless the line already has them (quick when all is fresh): `"$MF_UNITS_SH"
  'build --release' 'test --no-run --workspace'`; no arguments is `clippy --all-targets`, `build`,
  `test --no-run`; `cargo build --message-format=json | "$MF_UNITS_SH" -` takes JSON the job already
  made. When it fails, its `no unit list` line gives the first line of cargo's error. It writes
  `$MF_BOX/.mf-units`: one 16-hex unit hash per line, sorted and unique, added to by a later call;
  it never fails the job. The prune then keeps those units and what the job wrote, drops the rest,
  with or without atime. With no list (and no atime) units stay while the base is within its
  **cap**, and above it the base is published clean (only what this job wrote); the prune's line
  says no units list was written and that a job writes one by running `"$MF_UNITS_SH"` after its
  cargo builds. The cap is per warm
  key: twice the size of the key's first clean build (a publish that started on no base, so a new key
  or `mf-ci/vN` bump, measured before pruning; at least 512 MiB), 4 GiB until one was seen, so one
  honest build over 4 GiB doesn't turn its cache off. The log says `warm: pruned ...: dropped N MiB
  (...; why nothing went); base A MiB before, B MiB after` and `warm: base <path>: N KiB (key K;
  built B KiB; cap C KiB)`; a base left over 4 GiB adds a `WARNING` line. mf keeps each key's last
  size and clean-build size: `/api/ci/drain` carries them and warns over 4 GiB (`/api/ci/drain`'s `warm_sizes` and `warm_text`). **What a copy costs:** wicket
  copies a base into each job box before it starts, against its 120 s start limit, so size alone
  isn't the measure. mf times each job box's start (`warm: box start took Ns from spawn to payload
  fetch`) against the base it started with, and keeps a speed per node (averaged, boot included so
  it errs slow; 60 MB/s until one is measured). The job log gives each base's copy
  time at the slowest node's speed (`copy ~S s at R MB/s`), and warn when it passes half the start
  limit (`MF_WARM_COPY_BUDGET_S`, default 60) or the base passes 4 GiB. The cap for a key without a
  units list is the smaller of twice its clean build and what copies within that budget, so it is
  never set where a copy can't start.
- **A job's own warm directories (`warm:`, sandbox = "spawn", mf-9yp.1):** a job in
  `.mf/workflows/*.yml` may say which directories are worth keeping warm, as `warm: [target]` (a
  path under `/workspace`, beside the checkout `/workspace/work`) or
  `warm: [{ path: /workspace/target, env: CARGO_TARGET_DIR }]` (`env` names a variable the job
  gets set to the path). It replaces its profile's `warm_target` default; `warm: []` turns that
  off. Paths are as wicket takes them (absolute under `/workspace`, segments of `a-z`, `0-9`, `_`
  and `-`, a leading `.` allowed), never mf's own (`work`, `out`, `job.sh`, `run.sh`, `.mf*`), none
  twice or inside another, at most 4. The workflow names the directory, nothing else: mf builds
  the key (`mf-ci/v2/<repo>/<job>/<path>/<image>/<toolchain>`) and decides whether a run publishes
  as for `warm_target`, so a branch's workflow can name a warm directory but never publish one.
  Each path must also be declared in mf's own zone (a `key_prefix` entry for that path, as
  `deploy/wicket/mf.yaml` has for `/workspace/target`): wicket refuses one it doesn't, and the job
  then starts cold, saying so. A path the runner profile links or copies into the box is the
  profile's: no warm directory there.
- **On main, only the newest commit's runner jobs run (mf-chb.9).** When a main commit queues a
  runner job, the same job still waiting for a runner for an older main commit of that repo is
  skipped ("superseded by a newer main commit"): the newer commit holds everything before it. The
  older run records it as skipped, and it doesn't decide that run's verdict.
- **`continue-on-error: true` on a job (mf-pvx.9):** its own verdict still shows (`fail`, its
  log, its summary), but it doesn't decide the run's: the run passes when every other job does,
  saying which jobs it let through. A result is judged by the definition that ran it, also
  when another workflow's scheduled run of the commit keeps it. For checks still being brought to green, such as new suites.
- **A job's own output (mf-pvx.1).** Each job gets an empty directory, `$MF_OUT`, beside its
  checkout. After the job, whatever its status, mf copies out what it holds to
  `MF_ROOT/logs/<repo>/<run>-<job>.out/`: plain files and directories only (symlinks and hard
  links are refused and named in the log), and nothing at all past 64 MiB or 1000 files. The
  job's log ends saying what was kept. With `sandbox = "wicket"` a job's files stay in its box,
  so it gets no `$MF_OUT`. Retention expires these with the logs.
- **Artifacts (mf-pvx.5).** What a job leaves in `$MF_OUT/artifacts/` (coverage, reports,
  binaries) is kept with its run: `mf ci artifact <run>` lists them, `mf ci artifact <run>
  <path> [--job wf/job] [-o file]` fetches one. Any token that reads the repo may. Not packages:
  no versions, no signing, and they expire with the run's logs under `[retention]`.
- **A job's summary (mf-pvx.3).** A job may leave Markdown in `$MF_OUT/summary.md` (headings,
  tables, code blocks; kept up to 64 KiB). Its first heading, as plain text of at most 200
  characters, is the job's line in `mf status` and the queue in place of `exit N` (mf's own
  words for a timeout or a failed box still win); `mf ci summary <run> [--job wf/job]` prints
  it, as text. It comes from the job, so it's untrusted: nothing renders it as HTML.
- **Annotations (mf-pvx.2).** One JSON object per line in `$MF_OUT/annotations.jsonl`:
  `level` (`error`, `warning`, `notice`), `message` (Markdown), and optionally `gate`, `file`
  (a path in the checkout), `line` and `title` (one line of plain text). mf checks each (a bad
  line is named in the job's log), keeps up to 200 a job, and records them on the commit in
  `refs/notes/ci-annotations`, by job; `mf ci annotations <branch>` lists them.
- **Marked lines: `MF_MARK` (mf-h97j).** Each job attempt gets `MF_MARK`, a fresh random marker
  (32 lowercase hex characters) that mf never prints: a served log (`mf ci log`, the live stream)
  shows `MF_MARK.........` (as long as the marker) wherever the job wrote it. A job reports as it runs by writing whole
  log lines, at column 0, of the form `::<MF_MARK> <kind>[ <key>=<value>]*::<message>`:
  - `test-failed`: a failed test. Keys `test` (required), `classname`, `file`, `line`; the
    message is the first lines of why.
  - `error`, `warning`, `notice`: an annotation, as in `annotations.jsonl`. Keys `file`, `line`,
    `title`, `gate`; a message.
  - `progress`: keys `n` (required) and `total`, integers; the latest wins.
  - `waiting`: key `until` (required, unix seconds); the message says what the job waits for. `mf queue`
    and the branches page show it until then (mf-pg06.8); the latest wins. A deploy's wait for
    its next turn, say. A job that goes on before that time ends the wait with a mark whose
    `until` is now (`until=$(date +%s)`, with any message).

  In values escape `%`, CR, LF, space and `:` as `%25`, `%0D`, `%0A`, `%20` and `%3A`; in the
  message `%`, CR and LF (the first `::` ends the keys). Keys are lowercase, each at most once;
  unknown keys are ignored. A `test` or `classname` with a control character, an unknown kind, a missing required key, a bad escape, a `file`
  outside the checkout or a line over 8 KiB makes the line ignored, named in the job's log at
  its end. A line with another marker, or none, or not at column 0, is ordinary output, so
  output that echoes a log can't forge one. mf tails the running job's log: what failed so far
  and the progress show on the job in its CI note (`live`, and `mf ci status`) before it ends,
  and the branch's owner is told at once (wicket message kind `ci_running`: `job`, `failed`,
  `errors`, `progress`, `log`), debounced so a burst is one notice (2 s quiet, at most 10 s).
  Not for `main` or a merge queue candidate's run. At the job's end its marks become its
  annotations, beside `annotations.jsonl` (read until mf-ysoe) and its JUnit report (a failed
  test both name is said once). JUnit stays for test results; the verdict stays the exit code.
- **Test warnings and quarantine (mf-wqy.1, mf-wqy.2).** A nextest test that passed only after a
  retry (`<flakyFailure>` in its JUnit report) keeps its job and run `pass` (so gates and the
  queue go on), shows as `pass with warnings`, and is counted per repo/test over time in
  `mf.db`. A test that fails in a JUnit report on `main` is quarantined automatically: `main` and
  merge-queue batches show it as a warning and pass, so batches fail only on new failures; the
  test's Beads issue is filed or commented on and the commit's people are told (kind
  `test_quarantined`). More than 5 failing tests (or more than 2% of the run's tests) on `main`
  is a broken main, not a quarantine: nothing is quarantined and the job stays failed. A job
  that runs one of N parts of a suite says so with `MF_TEST_PART: "K/N"` in its `env`, and gets
  its share of the 5 (5/N, rounded down), so splitting a suite doesn't raise the ceiling. A
  truncated report (fewer than 90% of the tests the last passing `main` run of that job ran, as
  fail-fast makes it) never converts quarantined failures to a pass. Quarantine is keyed by the
  test's JUnit classname and name, so same-named tests in different binaries stay apart. A test
  still runs while quarantined and its failures are counted; `mf ci tests` shows each quarantined
  test's count and last failure. A pass on `main` lifts the quarantine. An owner may mark or lift
  one with `mf ci quarantine <test> [--classname <crate>] [-m why]` / `mf ci unquarantine <test>
  [--classname <crate>]`. `mf ci tests` lists the repo's quarantined and flaky tests with
  since-when, where they last failed and their issue.
- **Prior failures: `MF_PRIOR_FAILURES` and `MF_BISECT` (mf-zgot).** A job may be told which
  of its tests failed before, so a retest reports them early. `MF_PRIOR_FAILURES` is a path in
  the job's box to a JSON Lines file, one object per failed test from the job's JUnit report
  (`$MF_OUT/junit.xml`): `name` (the testcase name) and, when the report has them, `classname`
  (nextest's binary), `file` (a path in the checkout) and `line`, e.g.
  `{"classname":"mf","name":"ci::tests::a_test","file":"src/ci.rs","line":42}`. It is set
  only when there are tests to name, and only for the same job (`<workflow>/<job>`):
  - in a merge queue bisect retest (a candidate the queue runs to find which branch broke a
    failed batch), the tests that job failed in the batch's run. Such a run also gets
    `MF_BISECT=1`, with or without a file; no other run does. A batch's first run, and a batch
    rebuilt after a drop, get neither, and still run in full before `main` moves.
  - on a branch run, the tests that job failed in that branch's latest earlier run that failed
    with a report; a pass of the job on the branch clears them. Never on `main`.

  Tests quarantined (below) are left out. mf never narrows or chooses tests itself: a job that
  ignores both variables runs as before. A job that uses them runs **all** the named tests
  first, without stopping at the first failure, and reports every one that still fails (its
  JUnit report as usual). Then: on a bisect retest (`MF_BISECT=1`), if any of them still failed
  it stops there, failing, and skips the rest of the suite; if they all passed it runs the full
  suite. On any other run it always goes on to run the full suite to the end, reporting every
  failure: the named tests run first only so their failures are known early. Stopping early
  never turns a failure into a pass, so a retest's verdict is as sound as a full run's. Jobs
  of an outside runner (`mf runner`) get neither variable yet.
- **Flaky rerun on a merge queue candidate (mf-hpwj).** mf sets `MF_QUEUE_CANDIDATE=1` only for
  a real candidate's run (a spooled run whose `refs/mf/queue/<id>` names its commit), in local
  boxes, outside runners and GitHub jobs; never for main or a branch, and a profile's own env
  cannot set it there. `deploy/ci-tests.sh` uses it only when `MF_BISECT` is not 1 and an earlier
  pass did not already fail: if the full `nextest` run fails with tests failed, its readable
  report names every failed test the root's failures/errors count, there are at most 3, and none
  failed by timeout, it runs exactly those tests once more in the same box (`--retries 0
  --no-tests=fail`). If all pass and the rerun report names exactly them, it rewrites the full
  report with each passed and a `<flakyFailure>` carrying the first failure's text, so mf shows
  the job "pass with warnings" and counts them in `mf ci tests`; any failure, timeout, unreadable
  report, missing python3, or report mismatch leaves the original report and failure as today.
  A branch's own run stays strict.
- `sandbox = "off"` turns CI off: every push gets an `error` verdict saying so, and no job runs.
  For a server that has no sandbox for jobs.
- Several commits' runs go side by side, and within a run every job whose `needs` have passed
  goes at once (a publishing job on main with no dependent job builds at once, its `needs` only
  gating its publish until the gating jobs pass; see Signed releases). `[ci] jobs` bounds only
  the job processes mf starts itself (`bwrap`, `none`, `wicket run`), across all runs, and a
  freed one goes to the waiting job first in the line's order: main's, then a merge-queue
  candidate's, then a branch's, each oldest first. A spawn sandbox's boxes wait in the line for
  wicket's room instead, and a runner's jobs run elsewhere; neither counts against it.
  Two pushes of the same commit never run at once (they share its note).
- A job that passed for a commit never runs again for it. `mf merge` queues a
  run for `main`, which runs only the jobs `main` adds (a workflow filtered to
  `branches: [main]`, such as a release build) and keeps the rest; with none,
  the commit's verdict stays as it was. `mf ci status` names the run of a kept
  job's log.

## Deploy (home1)

`deploy/mf.service` is the systemd user unit, for the user that owns `MF_ROOT` (on home1, the
`forge` user, with lingering on). `deploy/deploy.sh` builds `main` from the forge (only if its CI
passed), installs it, restarts the service, and rolls back if it doesn't come back healthy. It
does nothing when `main` is the commit already running, which it records in
`~/.local/share/microforge/deployed`. `deploy/mf-deploy.timer` runs it every two minutes, so a
merge is live within a few minutes with no one deploying by hand; it reads `MF_TOKEN_FILE` (any
token) from `~/.config/microforge/deploy.env`.

Before a restart, `mf ci drain` stops mf starting new CI runs and offering waiting jobs a box
(queued ones wait in the spool, the line walks nothing; running boxes finish) and names the ones
still going; `mf ci drain --wait <secs>` blocks until they end, and `--off` resumes. `mf ci drain
--for <secs>` leases the drain: asking again renews it, and when it runs out mf clears it and logs
that CI goes on, so a deploy killed before turning it off can't hold CI back. `mf ci drain --status`
only says. `mf ci drain --in-turn` takes a turn in the queue instead: the
commits queued now still run, in their order, and only later ones wait, so a restart waits like a
job rather than for an idle moment that a busy forge never has. A turn is a lease: its holder
asks for it again while it waits (`--in-turn --wait` does), and one nobody asks for in two minutes
lapses, so a deploy that dies or loses mf mid-wait can't hold CI back. A run whose unfinished jobs
are all runners' jobs isn't waited for (`on_runners` in `mf ci drain --status --json`): a restart
doesn't cut those off, so two deploys can't wait on each other (mf-7b2.28). And a turn holds CI at
most 90 minutes however its holder renews it: then it's dropped and none is taken for 10 minutes. A restarted server starts
undrained, and picks the queue up. deploy/wicket/deploy.sh turns the drain on only when its room
probe finds no room for mf's new box, leases it (`--for`, renewed before each probe) and waits
(bounded, 30 min) for room, deploys, and turns the drain off however it ends; jobs of the deploy's
own run wait too (the deploy job is a runner job outside the line; its run's build/test passed
before the signed publish) (mf-8o9.4).

A restart that was no deploy is told (mf-zow; 2026-12-09: ten SIGBUS crashes were taken for deploys
for three days). A deploy tells the running mf it is one, `POST /api/serve/retiring` (deploy.sh and
deploy/wicket/deploy.sh do it just before they restart it); mf serve records when its run began
(`serve-start` in mf.db, with wicket's `WICKET_RUN` in a box), so a start after a run that ended
without that announcement tells the owner (mf.toml's `[wake] owners`, as a failed backup is told,
mf-5y9), naming the run that ended and how long it had served, so a crash loop reads as one.
Wicket's `run.exit_cause` for that run says whether it crashed. An mf too old for the route reports
the first deploy after it is updated as a restart without a deploy, once.

A runner's job outlives a restart of mf (mf-7b2.24): the restarted server takes over a run whose
unfinished jobs are all runners' jobs (waiting, or claimed by a runner that beat in the last ten
minutes), waits for them, and gives the run its verdict ("… (finished after a restart)"). With
`sandbox = "spawn"` a job's child box outlives a restart too (mf-vgm): mf records it in `mf.db`, and
the new mf adopts the boxes wicket still runs, serving their feed slots again; only a box that
ended meanwhile leaves its run to be queued again. A run taken over goes on as it began (a
scheduled run as its schedule's), and a job of its note that mf no longer plans ends as an error
saying so. So mf's own deploy can be a job of main's CI,
after the build, though it restarts the server running it:
`deploy/wicket/deploy.sh` run as a job (`MF_JOB` set) deploys exactly its own commit, never one
older than what runs, and its room probe works the same way (turning the drain on only if there is
no room, and off however it ends).

To run mf as a wicket program instead (a box, its data on a kept volume), see
[deploy/wicket/README.md](../deploy/wicket/README.md).

## Backups

`deploy/backup.sh` writes one tarball per run to `~/.microforge-backups`
(newest 14 kept): a git bundle per repo with every ref (branches, CI and
review notes, Beads' `refs/dolt`) and `repos/<repo>.refs` listing every ref exactly, plus a
consistent copy of `mf.db` (tokens; `mf db snapshot`, so `MF` must name the mf binary, which mf
serve sets for its own backups; it refuses to run outside a live mf serve's box, since nothing on
the host may open mf.db while mf runs: docs/incidents/2026-12-23-host-reader-sigbus.md, mf-axpi), `mf.toml` and the CI logs. With `MF_BACKUP_DEST=user@host:dir`
it also rsyncs each one off the
box, and packages (whose files never change) to `MF_BACKUP_DEST/packages/`
incrementally rather than in every tarball. LFS objects are not in a tarball either: the LFS
store is canonical and its cache refills on demand (Git LFS below). `deploy/mf-backup.timer` runs it
nightly; `deploy/restore.sh <tarball> <new-root> [<packages-dir>]` rebuilds a
data root you can point `mf serve` at. The tarball is zstd where it's installed, else gzip;
restore.sh takes either, and unpacks zstd with mf itself (`mf backup unpack`) so no zstd(1) is
needed. It is made in one pass over what it holds: the CI logs and the small files
are read where they are (tar follows links to them), so nothing is copied beside it but each repo's
bundle and mf.db's consistent copy, which go when it does (mf-2xh: the logs were copied too, 426 MB
a day). Without mf's env it makes full bundles; mf serve makes a weekly full backup and daily
incremental ones relative to the previous successful backup (`repos/<repo>.inc.bundle`, with the
previous refs as negatives when their commits still exist, and `repos/<repo>.refs` for deletions
and moved refs). The base only advances after the tarball and its signed manifest are uploaded.
A bundle is made before its refs listing, and an entry is written only when its object is in the
bundle or the base chain (a ref moved or created while the backup ran is left out with a warning
rather than naming an object the chain lacks); restore skips with a warning a `refs/mf/queue/*`
entry whose object is absent (an ephemeral queue candidate) while any other missing ref fails.

Where mf can't reach another machine by ssh (mf in a wicket box), mf.toml's `[backup]` has mf
serve make one every `every_hours` itself: it runs backup.sh, uploads the tarball and any package
files the store lacks to an S3 store (`[backup.s3]`: endpoint, bucket, region, prefix, key id,
and the file holding the secret; signed with SigV4), and keeps the newest `keep` tarballs there.
`mf backup now` makes one at once. It makes a full backup every seven days and an incremental
daily on the previous successful backup; each manifest names its `base` (none for a full).
Retention keeps the newest `keep` tarballs plus every ancestor in a kept backup's chain, so it
never drops the full a kept daily needs; if a kept backup's manifest cannot be read or verified,
pruning deletes nothing and fails loudly. A backup that was killed leaves its working files in
the backup directory (`.backup-XXXXXX/`, `.next-refs-*`, `.backup-log-<pid>.zst`,
`.manifest-pkg-*`, `.upload-*`, `mf-backup-*.part`, and `<pid>` copies of `.backup-state`,
`.backup-logs` and `.backup-logs-status`); each backup mf runs first removes those older than a day. mf also compresses the tarballs it makes with zstd
in-process (`...tar.zst`, since a box has no zstd(1)) and keeps CI logs out of them: each finished
log (settled for half an hour) goes up once as a zstd object,
`logs/<repo>/<log>.~<sha256>.zst` (the object's own sha256, so a name used again with other
content, as run numbers are after a restore, never overwrites; an older mf wrote
`logs/<repo>/<log>.zst`, and those stay). The backup never deletes an object under `logs/`: the
store keeps CI logs and test reports without limit. A manifest lists the size and sha256 of the
logs the host still has (without the `.~<sha256>`, `fetch` writes them under their own names),
not of those gone from it; a log gone, or replaced, moves from `.backup-logs` in the backup
directory to `.backup-logs-gone` there, one JSON line with its name, key, size and sha256, only
ever appended to. While `logs/` is missing or empty, the manifest lists what `.backup-logs` knows
and the store still holds; a restored host with neither lists no log. The first backup uploads any
existing finished logs (up to 5000 per run, so a large backlog spreads over later
backups). Unsafe/unreadable logs are skipped with a warning, and an S3 error stops the log pass
without failing the backup or its manifest (warnings are in the run summary and `mf backup
status`). `mf backup fetch` downloads the chain's manifests and signatures, then its tarballs, then the
restore kit and package files, and only with `--logs` the CI log objects last; without it the
summary gives how many logs and bytes were left out and the `mf backup fetch --logs` command
that adds them later into the same directory, naming the backup just fetched with `--name` so a
newer backup appearing later does not change what the command brings. An interrupted fetch
resumes, keeping files already there with the right size and sha256 (a mismatched file is refused,
naming it and saying to delete it and run the command again); packages and logs download four at
a time, every size and sha256 is checked, and it prints one progress line per stage. With
`--logs` it brings the zstd log objects and a decompressed copy beside them; `restore.sh` copies
the plain logs into `<new-root>/logs/` and prints the verification result. `verify_files` and
`verify_restore` check any fetched log that is present against the manifest and its decompressed
copy; missing logs are counted as missing (naming at most the first ten when some logs are
present, and only the count when none are), not an error, so a verify or restore works without
logs or with only some of them. For a backup with a manifest `restore.sh` copies only plain logs
whose signed `F.zst` object is beside them, so leftovers of an interrupted fetch (`.part`,
`.unzst.part`, an object with no plain copy) are not copied, and a real artifact named `foo.zst`
(whose object is `foo.zst.zst`) is kept; `--unverified` copies logs as before. Each backup also puts what a
restore from scratch needs at the
top of the store, beside the tarballs rather than inside them: `RESTORE.md` (deploy/RESTORE.md,
filled in with the store's endpoint, bucket and prefix: a guide an agent can follow with nothing but
the store's key), `restore.sh`, and the mf that wrote the backup as `tools/mf` with its
`tools/mf.sha256` (uploaded when it changes). Each backup also uploads `<name>.manifest`, signed with the dedicated backup signing key
(`[backup] signing_key_file`, the vault secret mounted into mf's box; its public half is committed
as `deploy/backup-signing.pub`, an Ed25519 PEM, key id `226381f7ea9af3d5`, and named in `RESTORE.md`): it lists
the sha256 and size of the tarball, every package file in the store and the restore kit. Package
files never change, so their size and sha256 are kept in mf.db by store key when uploaded or
first hashed: a later backup neither re-hashes local package copies nor downloads packages from
the store. `[backup] signing_key_file` is optional and checked by `mf config check`; if it is
unset, missing, unreadable or not the pinned key, the backup still uploads the tarball, packages
and restore kit, without a manifest, and the run fails loudly (status, notify) rather than
losing the data. `mf backup fetch` checks that signature against the pinned key built into mf (or
a `--key-fingerprint` given on the command line: the full 64-hex sha256 of the key's raw 32 bytes,
never just the key the bucket's manifest names), then checks the size and sha256 of every file it
downloads (keeping already verified files on a rerun) and follows the manifest's `base` chain,
downloading the full and each daily it needs, plus every package file and, with `--logs`, every
CI log object (with the decompressed logs for restore);
`mf backup verify --manifest <file> --dir <dir>` checks the manifest, its chain and files again,
with fetched logs optional and checked like `verify_restore` while the tarball, package and kit
files stay required; and `restore.sh` checks the manifest beside the tarball before extracting
and prints that result: its signature, the tarball's size and sha256, its chain's manifests and
tarballs, every present log's signed zstd object and decompressed copy (missing fetched logs
are counted, and named up to ten when some are present, not refused), and - when given
`<packages-dir>` - every package file under it,
then applies the chain oldest first and sets every ref from each
backup's `repos/<repo>.refs` (a single tarball with no manifest is refused unless `--unverified`
is given, for a local full copy in `MF_BACKUP_DIR` which has no manifest). `RESTORE.md`'s first step likewise verifies the manifest with
the pinned key and checks `tools/mf` and `restore.sh` before running either, and its commands are
run as a test against the fake S3 store.
Once a week `mf serve` runs `mf backup scrub` (also runnable by hand): it picks the newest
tarball that has a signed manifest, re-checks the manifest's signature, every file it lists
(its tarball, every package file in the store, every CI log object and the restore kit) and its
chain's manifests and tarballs, streaming each from S3 into
sha256 with nothing written to disk, and rebuilds a random sample of 8 LFS objects from their
manifests and chunks, checking each chunk and the whole object against its oid. The report's
`backup_bytes` is the size of every manifest-listed file downloaded (the LFS sample's manifests
and chunks are extra), and a signed backup older than `every_hours` plus 24 hours fails the scrub.
A failure alerts the owner through `notify.toml` (`MF_EVENT=scrub_failed`, the report on stdin)
and `[wake] owners`, and is kept in mf.db: `mf backup status` and `mf lfs status` show the last
scrub's report (and `mf backup status` the backup schedule and last upload stamp).

A backup that fails is told, not just logged (mf-5y9; 2026-12-09: every retry failed for four days
with only a line on mf's stderr). mf tells its owner on the first failure of a streak, and once a
day while none succeeds, naming the error and when a backup last worked; the backup that ends such a
streak tells them it works again. The owner is mf.toml's `[wake] owners`, each an actor at its
linked wicket identity (`mf identity add alex wicket spiffe://…/a/alex`), as a branch's owner is
reached. With no `[wake] owners` (or no gateway) nobody is told and mf only logs.

## Mirroring to external git remotes

mf can push a repo's selected refs to an external git remote (for example a private backup
mirror) on a schedule (`mf-msg`). Add a `[[mirror]]` entry to mf.toml (or a `[mirror.<repo>]`
table):

```toml
[[mirror]]
repo = "microforge"
url = "https://example.com/owner/mirror.git"
refs = ["main", "tags"]          # aliases: main, branches, tags, notes, audit, dolt, ci, reviews;
                                 # or ref names / globs like "refs/heads/main" or "refs/mf/*"
every_minutes = 15
timeout_seconds = 300            # optional: a push's process group is killed after this
credential_file = "/run/secrets/mirror-token"  # optional, https:// URLs only; token read by a git credential helper
on_merge = true                  # optional: also push right after a merge (try-lock; skipped if a push is running)
```

`refs = ["notes"]` includes `refs/notes/*` (CI annotations and old review notes) and
`refs/mf/reviews/*`; `audit` is `refs/mf/audit`; `dolt` is Beads' `refs/dolt/*`. Archived
branches under `refs/mf/archived/` are never selected, even by `refs/mf/*` or an explicit
archived ref pattern; `refs/mf/merged/` is selected as before. The default
`refs = ["main", "tags"]` is the safe public mirror; selected refs leave this host, so
`notes`/`reviews`/`audit` send review text, CI notes and the audit log to the external remote,
and `branches` sends every branch including `agent/*` work branches. No `[mirror]` entry is
shipped in `deploy/wicket/program/mf.toml`, so enabling one on home1 later is Alex's config
change (with a passkey where the deploy policy requires it).

A URL containing credentials (`https://user:token@host/...`) is refused, and `credential_file`
is accepted only with an `https://` URL (never `http://`, ssh, git or a local path: a token must
not travel in the clear). git receives the token through a short-lived credential helper (never
in the URL, config or a log; error output is redacted). Branches, tags and Beads refs are pushed
without force; server-written refs (`refs/mf/*`, `refs/notes/*`) may be forced, and forced
updates (`+`) count in `last_pushed`. mf serve retries on the interval; every push is bounded by
`timeout_seconds` (default 300): git runs in its own process group and is killed at the limit,
with HTTP low-speed and SSH `ConnectTimeout` limits set too. Each result is logged and recorded
in mf.db, `mf mirror status [--json]` shows the last attempt/error, and a failure alerts the owner
through `notify.toml` and `[wake] owners`. `mf mirror push` pushes now (taking the mirror lock, or
saying "a mirror push is already running"); a merge-time push skips while another push holds the
lock and the schedule retries. The remote host must be reachable from mf's zone (in wicket,
spliced at egress for its credential).

## Repo upkeep

`[maintenance]` in mf.toml has mf serve gc every repo (ten minutes after it starts, then every
`every_hours`), pruning objects unreachable for `prune_hours` (default 3, at least 1) or, the older
form, `prune_days` (at least 1); give at most one of the two. Each pass also sets the repo's
`gc.pruneExpire` to the same age (so git's auto gc between passes prunes at it), clears `gc.log`,
and writes a `maintenance` event to the repo's audit log with the loose object count before and
after (`mf audit`). The same pass runs LFS's GC (below). Objects a running step still uses are
kept: candidates and in-flight merges hold refs, and what a step writes before a ref names it is
younger than the expiry, which is why neither age may be 0. Without the table mf prunes nothing
itself, and git keeps unreachable objects two weeks: mf serve started without it unsets the
`gc.pruneExpire` a pass set (one changed by hand since stays).

```toml
[maintenance]
every_hours = 3
prune_hours = 2
```

## What a push may carry (mf-eh3u.2)

A `pre-receive` hook checks each push as a whole, before any ref moves. Its objects are still in
git's quarantine then, so a refused push leaves nothing behind. mf serve installs the hook into
every repo when it starts. A repo whose hooks folder it can't write is named in a WARNING, and the
start goes on without it.

- **Big files.** A push may not add a blob over `[push] max_blob_mb` (in MB; the default is 50, and
  0 turns the check off). GitHub refuses files over 100 MB, and once such a file is in history only
  a rewrite removes it. Only blobs the push adds count. A branch that carries a file some ref here
  already holds passes, and so do the repos on a forge that already hold such files. A repo that
  needs a bigger file keeps it in Git LFS (below; the pointer is small) or publishes it as an mf
  package, as the Beads deploy does with dolt. Beads' `refs/dolt/*` are exempt: they hold dolt's
  database. `mf repo import` fetches on the server and runs no hooks, so it imports a history with
  big files as it is; the limit applies to pushes after that.
- **History from before a rewrite.** `[history.<repo>] frontier_file` names a file written by the
  rewrite script (`deploy/history/`). It holds one full commit id per line, and `#` comments are
  allowed. Each id is an old commit whose id the rewrite changed while all its parents kept theirs.
  A push is refused whole if any ref it updates (a branch, a tag, `refs/dolt/*`, anything) lands on
  a commit that descends from one of them. The refusal says what to do: make a fresh clone, or
  `git rebase --onto <new> <old>` with the commit map: `map` is text saying where it is (microforge: `deploy/history/commit-map.txt` on main), and the refusal repeats it. `mf merge` makes the same
  check before main moves, so a branch pushed before the guard never lands either. An empty file
  is no check. A table or file that doesn't read refuses every push and merge of that repo, and
  of no other repo. Deletions always pass.

```toml
[push]
max_blob_mb = 50

[history.microforge]
frontier_file = "history/microforge.frontier"   # relative to mf.toml's directory
map = "deploy/history/commit-map.txt on main"  # where the old -> new list is; named in the refusal (optional)
```

An mf build from before this check refuses a config with `[push]` or `[history]` (unknown table).
Add them only once this build runs. The hook itself works with an older build, as after a deploy
that was rolled back: that build has no `mf hook pre-receive`, so the stub lets the push on to its
update hook, which checks each ref as before. The check costs about 0.1 s per push on microforge.

## Git LFS

Git LFS keeps big files out of git: the commit holds a small pointer, and the bytes travel
through LFS. With `[lfs]` in mf.toml, a repo can hold files tracked by Git LFS (mf-1l2.1), and
plain `git lfs` pushes and clones them through mf with an mf token. mf's credential helper, set
by `mf setup`, answers git and git-lfs both, so the token never enters a URL:

```sh
git lfs track big.bin                 # writes .gitattributes; commit it with the file
git add .gitattributes big.bin
git commit -m "add the big file"
git push origin agent/mf-1-fix-thing  # git-lfs uploads the object before the branch
```

The server's side is configured in mf.toml:

```toml
[lfs]
cache_gb = 20         # whole objects kept on the data root's volume; the least recently used go first
max_object_mb = 500   # one object's cap
gc_grace_days = 14    # how long an object no ref reaches stays before mf lfs gc removes it
gc = "list"           # "delete" (default) removes what gc finds; "list" only writes what it would remove
inline_max_kb = 64    # off by default (0): an object up to this many KiB is one PUT, in its manifest
[lfs.s3]
endpoint = "https://s3.us-west-004.backblazeb2.com"
bucket = "microforge-lfs"
region = "us-west-004"
prefix = "lfs/"
access_key_id = "..."
secret_file = "/run/secrets/mf-lfs-s3"   # the LFS bucket's own key, never the backups'
```

The store is the canonical copy: each object is a manifest, `lfs/manifests/<oid>`, naming its
chunks under `lfs/chunks/<aa>/<bb>/<hash>`, each zstd-compressed when that is smaller and raw
otherwise (every object is one chunk for now; FastCDC later). With `inline_max_kb` set, an object
up to that size (64 KiB is a sensible cap) carries its bytes in the manifest itself instead
(zstd-compressed when that is smaller, base64), so a small file -- the many JSON, XML and
thumbnail files of a reference archive -- costs one PUT rather than a chunk PUT and a manifest
PUT; a reader and a GC pass take either form, and every object already stored keeps its chunk. It
is off by default (0), in two steps (mf-1l2.13): the build that reads both forms is deployed with
it off, so nothing new is written and a rollback can still read the store; only once that build
has stayed is it turned on, and then it is cheap to turn off again. The upload summary `mf lfs
status` shows counts each form's PUTs (`chunk_puts`, `manifest_puts`); turn the switch on once
someone has looked at that summary and seen the second request dominate for small objects, and
leave it off while the evidence is only the per-object counts. Clients only ever talk to mf. mf
answers an upload only once the store has it, checks every upload's size and sha256 as it streams
and keeps nothing on a mismatch, and rebuilds an object from the store when the cache has lost
it, so the cache can be emptied at any time. Which repo holds which oid is in `mf.db`, and a repo
serves only its own. A read-only token downloads LFS objects and never uploads them. Without
`[lfs]`, LFS is off and the batch API says so. A chunk's PUT is signed with the sha256 that names
it, so the bytes are read once to send them, not once more to hash them (mf-1l2.12); the store
checks them against the oid on every read.

On the client, `mf setup` checks git-lfs is installed and that the clone has its filters
(`git lfs install --local`; Apply sets them, `--remove` takes them out). It also sends the
repo's LFS endpoint a batch for no objects with the clone's token: a server with LFS on must
answer, and one without is a note ("LFS files stay pointers"), not a failure. `mf setup --check`
says what is missing.

A push carries a pointer only when this repo holds its object (mf-1l2.2). The update hook reads
each added pointer and refuses the push when the oid isn't recorded for the repo, naming the file
and saying to run `git lfs push --all origin <branch>`; do that, then push the branch again.
(Ordinary `git push` already uploads the objects first through git-lfs's pre-push hook.)

`mf repo import` brings a source repository's LFS objects with it (mf-1l2.8): every pointer the
imported refs hold is fetched from the source's own LFS endpoint (the git URL's `<url>/info/lfs`,
with the `user:token@` credentials the URL carries, as basic auth, sent to that host only: a
download href the source answers with on another host gets the action's own headers and never our
credentials, as git-lfs sends them, and a href must be an http(s) URL) into the store, and
recorded for the new repo once the import has moved it into place. The pointers decide what comes
and how big it is: the batch answer only supplies each object's download href, and one it names
that no pointer holds is ignored. So a clone of the import gets the files. One the source no
longer has, or one past `max_object_mb`, stays a pointer, named in the import's answer; with no
`[lfs]` here nothing is fetched and the answer says so.

CI doesn't need git-lfs for this. A job that needs the real files says `lfs: true` and mf
replaces its checkout's pointers with the store's objects before the job starts (mf-1l2.3), with
no network and no git-lfs inside the job; without it the job sees pointers. A missing object
fails the job before it runs, naming the file, and a server without `[lfs]` fails it saying LFS
is not enabled:

```yaml
jobs:
  test:
    lfs: true
    steps:
      - run: cargo test
```

A review shows a changed LFS file as what it is (mf-1l2.4): "LFS object", the old and new size
and short oid, and a link that downloads the new object (the page's session cookie reads it as a
token reads any of the repo's objects), never the pointer's lines. A review thread on it is on the
file.

`mf lfs gc` removes an object whose manifest no ref of any repo holding it reaches, once
`gc_grace_days` has passed since it was uploaded or a pass last saw a ref reach it; `--dry-run`
lists what would go and why, deleting nothing and recording nothing. Every repo's refs count
(`refs/heads`, tags, `refs/mf/*` such as reviews and the queue, and `refs/notes/*`), and a repo
that no longer exists drops its claims.
Each object's record goes first, in one transaction with a last look: a push that brought the
object back meanwhile (its batch or upload found it held, and marked it seen) keeps it. Then its
manifest, then every chunk no remaining manifest names (so a chunk shared by another object
stays), then the cache copy. A pass that stops between steps leaves only a manifest or chunks
nothing names: kept or removed later, never an object a ref needs. mf serve runs the
same pass with its `[maintenance]` schedule, beside git gc; without `[maintenance]` run it from
a timer.

`[lfs] gc = "list"` makes the pass a listing only: it deletes nothing (no record, claim, manifest,
chunk or cache copy), marks referenced objects seen so the grace is not lost, writes the full list
to `MF_ROOT/lfs/gc-list.txt` -- one `would drop claim`, `would delete object` or `would delete
chunk` line each, with its reason -- and records the pass in `mf lfs status`. The file's header
says `# complete: true` when the whole pass finished; a pass removes the old list and any old
check result first, then writes `# complete: false` (and status records it unfinished), so one mf
stopped, killed part way, or unable to write the list leaves no old complete list standing, and
such a list is no ground for deleting anything.

After a list pass that finished completely, mf serve (and `mf lfs gc-check`) runs a second-way
check itself and writes the result beside the list as `MF_ROOT/lfs/gc-check.txt`; `mf lfs status`
shows its result, naming the list it belongs to (the list file and its started and finished
times), and the log gets one line. It needs no git-lfs: using git only, independently of the
pass's scan, with replacement objects disabled and git grep's line-number, column and color
output turned off, it reads every ref of every repository (branches, tags, `refs/mf/*` and
`refs/notes/*`, including a ref that points at a tree or a blob) and searches the pointers in the
trees of every commit each ref reaches, not only the tip. It lists `repos/` itself and fails on
any error, treats a warning such as a broken ref as a failure, greps only blobs up to 64 KiB
(larger ones are sized and skipped, and failing to size one fails the check), reads the manifests
of those referenced objects and compares them and the listed objects and chunks with the list.
The result names its own and the list's started and finished times, repositories, refs and
commits searched, objects found, referenced objects without a manifest (by name), the overlap
(by name), and as its last line `result: clean` or `result: NOT clean: <why>`. An unfinished or
malformed list, a list whose lines do not match its own `# would remove` counts, no repository
found, or a failed git or store call is never clean. The check re-reads every referenced object's
manifest from the store, so a list pass costs about two manifest reads. The result switches nothing on; switching `gc` back to
`"delete"` is its own later change, made only after an operator has read the list and the result.
`mf lfs gc-check` refuses a saved list that does not check clean (failing with the result line).

Rollback warning: an older mf does not know `gc` in `[lfs]` (`deny_unknown_fields`), so with this
commit's `mf.toml` it refuses the LFS configuration: LFS answers errors and every branch push is
refused by the LFS hook check; it deletes nothing. But deploy.sh rolls back the previous `mf.toml`
too, which has no `gc`, so after a rollback the older mf's DELETING pass runs again. After a
rollback and forward, an older mf's upsert of the `lfs_gc` row leaves the newer columns as they
were, so `mf lfs status` may call a deleting pass "list only" until a new pass runs.

A pass reads manifests with a small fixed number of workers (8), and its reads and listings use the
S3 client's retries (a connection failure, 408, 429 or 5xx is tried a few times with a short wait);
its DELETEs are still sent once (see below). If a manifest still cannot be read, no chunk is
deleted; the pass is recorded unfinished with the reason, `mf lfs status` says so (`did not
finish: ...`), and a `gc = "list"` pass leaves its list marked incomplete. A pass logs a line as it
starts and when each phase ends, with how long it took (`mf lfs gc: ...` on mf serve's stderr).

Uploads and imports go on while a pass runs; one pass runs at a time. A pass removes nothing put
into the store since it began, nor in the 7 days before (so an object uploaded in the last 7 days
stays even with a shorter `gc_grace_days`). An upload of the very object a pass is deleting waits
for that delete, at most 10 seconds. If a delete did not succeed (the store did not answer it, or
answered with an error), or the pass was killed in the middle of one, uploads of that one object
are refused for 15 minutes, because the store may still apply it: HTTP 503, "this object is being
cleaned up; try again in N minute(s)". git-lfs 3.3.0 tried such an upload 9 times before it failed
with that sentence: over 36 seconds when each answer came at once, over about 2 minutes when each
came after 10 seconds.

Do not run an older mf's `mf lfs gc` beside a newer server. Every upload then waits for that pass's
whole run, and the pass does not see what the newer server has registered, so it can delete what an
upload or an import is putting.

`mf lfs status` shows the cache's size against its cap, the store's object count and bytes (from
`mf.db`, so it asks the store nothing), and what the last GC pass removed (or, for a `gc = "list"`
pass, what it would remove, or that it did not finish and why). It also shows the last
upload summary: every 100 uploads (or a minute with uploads) mf serve writes one stderr line with
the median and p90 of each step of an upload, and status shows the last one it announced. `mf lfs download
<repo> <oid> -o FILE` writes one object out, which checks that the store still has it. LFS
objects are not in a backup tarball: the store is canonical, the cache refills on demand, and a
backup carries `mf.db`'s record of which repo holds which oid (deploy/RESTORE.md says how a
restore brings them back).

Not supported: locking (`git lfs lock`; mf answers 404 so pushes don't warn), SSH remotes (use
mf's http(s) remote; LFS transfers are basic, straight through mf, never to B2), and custom
transfer agents. `git lfs env` should name `<your mf URL>/git/<repo>.git/info/lfs` as the
endpoint.

## The bubblewrap sandbox

The bubblewrap CI sandbox runs as your own user and still sees `/etc`, so it isn't
strong isolation (`sandbox = "wicket"` is). With `sandbox = "none"` in `[ci]`, mf runs each job as
your own user with nothing in between (no bubblewrap, no network or home isolation). Use it only
for trying mf out with code you trust.

## Notifications

When an agent requests review, CI fails on a branch that is up for review, or a repo's merge
queue keeps dropping candidates on the same failure line (`queue_stuck`) or holds while main
fails as its batch did (`queue_held`), `mf` runs the command
in `MF_ROOT/notify.toml` with the message on stdin (and `MF_EVENT`, `MF_REPO`, `MF_REF`,
`MF_ISSUE` in its environment):

```toml
command = ["curl", "-fsS", "-H", "Title: microforge", "-d", "@-", "https://ntfy.sh/<your-topic>"]
```
