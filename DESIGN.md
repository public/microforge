# Microforge — the minimal design

1. **Git is the database.** Code, CI results and reviews live in refs of each
   bare repo (`main`, branches, `refs/notes/ci`, `refs/mf/reviews/<n>`). The server's
   own bookkeeping (tokens, the CI spool, the merge queue, pins) is in `mf.db`.

   Merged branches are archived, not kept live or deleted: when a branch lands and still
   points at the commit that landed, mf moves it to `refs/mf/merged/<name>/<sha12>` in the
   same compare-and-swap step after the merge (an unmerged branch, or one pushed to since,
   is never touched), and records the archived ref in the merge's outcome. Nothing reads
   `refs/mf/merged/` for CI, the queue or the page. Restore one with plain git:
   `git push origin refs/mf/merged/<name>/<sha12>:refs/heads/<name>`. `mf archive` (and the
   maintenance pass) makes the same move for branches mf's audit already records as landed,
   at the head that landed.

2. **One binary.** `mf` (Rust) serves git over HTTP and a JSON API, and the CLI
   calls the same core. Every command has `--json`, so agents never need a browser.

3. **The gate.** `main` moves only through `mf merge` (or the merge queue), and only
   as a fast-forward to a SHA whose CI note says `pass`: CI from that commit's own
   `.mf/workflows/`. Nothing else holds it (mf-8n4): reviews (approve, changes,
   request) are notes for whoever reads them, and every token but a read-only one may
   push any branch and merge. Tokens have no roles (`reader` is read-only, the rest are
   labels). A token may also carry a read scope (`--read-repos`, `*` for every repo; mf-hz1.1): beside the
   `--repos` it may use, repos it may only read. A request there is served as a read-only token's
   (fetch, GET, the read API; never a push, review, queue, CI run, publish or mint), and a minted
   token reads no repo its minter couldn't, in either scope. The server-side hook refuses every push to `main`, tags, `refs/notes/*` and
   `refs/mf/*`.

   So a CI release signature (mf-22u) attests that mf's worker built the file from a
   commit on `main`, in the run its claims name, by the publishing job as `main` had it
   before that commit was merged (mf-spl.6): a branch can't change what is built and
   signed by merging, only what a later merge builds. It does not attest that anyone
   reviewed the commit or the workflow change: that rests on such changes being human-only paths
   (`.mf/workflows/**`, `deploy/wicket/program/release.toml`, `deploy/wicket/deploy.sh`,
   `deploy/wicket/mf.yaml`, `deploy/wicket/build.sh`, `deploy/verify-release.sh` and
   `deploy/release-signing.pub`), merged only with a person's passkey approval (mf-spl.6's second part,
   with passkeys and policy).

4. **CI can't grade itself.** Jobs come from the repo's `.mf/workflows/` and
   run in a sandbox. Only the worker outside it writes the CI note. The worker
   talks to the forge through `ci_worker.rs` (mf-chb.4): claim a job (and finish
   its claim), append to its log, post its result, publish its files. Only the
   in-process implementation ships; an HTTP one would authenticate a worker
   token, stream logs and uploads, and post idempotent results, with the worker
   process having no access to the data root.

5. **Issues live in git too.** Beads (`bd`) tracks the work; `bd ready` says
   what to do next. The issue ID in a branch name (`agent/mf-a1b2-fix-login`)
   links branch, CI and review without a database.

6. **Agents are woken, not polling.** The loop runs without a coordinator in the middle:

   ```
   Alex ⇄ coordinator: agree work ──► beads (done-when, lane, priority, assignee = a lane's agent)
                                           │
                   ┌───────────────────────┘ bd ready --assignee <me> --claim
                   ▼
        ┌─► developer (standing, one per lane, own identity) ── push ──► CI on the head
        │        ▲  ▲  ▲  ▲                                               │        │
        │        │  │  │  └──── ci failed (wbi.3) ──────────────────────────┘        │ green, no verdict
        │        │  │  └─────── changes requested / conflicts with main (wbi.2) ◄───┐ ▼
        │        │  └────────── dropped from the queue (wbi.1) ◄──────────┐        reviewer (standing)
        │        └───────────── merged: bead closed, take the next ◄───┐  │        wakes on a notice,
        │                                                              │  │        and sweeps the queue
        │                                                    merge queue ◄─ approve = queue when green (wbi.4)
        │                                                              │
        └── lane empty ──► coordinator ──► Alex          needs a passkey (wbi.4) ──► Alex
   ```

   (The two `wbi.4` arrows are that bead's step once it lands; until then a green approval is
   queued with `mf merge --queue --when-green <branch>`.) A developer is a standing agent per lane with one generic brief (this skill): at start it runs
   `mf update` to get the newest `mf-main` client (before updating, the older image binary lacks
   the newest commands/flags and they fail as unrecognized), takes work with
   `bd ready --assignee <its name> --claim`, branches `agent/<id>-<slug>` from `main`, tests, and
   pushes a head whose commit message is the review notes (what changed and why, what was tested
   and not run, evidence it fails without the fix), then hibernates. `mf watch` streams branch
   events while the agent is awake, a low-latency addition; a hibernated box has no running
   watcher and a fresh start only hears what happens next, so it doesn't replace the per-wake
   sweep. It never ends its session
   while it holds an open bead, because an ended session can't be woken; hibernate is how it
   waits, and `finish` is only for a lane with no open bead and no more work. With no assigned
   bead ready it says `lane empty` to its starter and hibernates.

   mf tells the branch's owner through wicket what to act on: `ci_finished` with the failing jobs,
   first failure lines and log command (mf-wbi.3); `review` with a changes-requested verdict, or
   `behind_main` when an approved branch conflicts with `main` after a merge (mf-wbi.2), or a
   queued or review-waiting one newly does, naming the merge (mf-agda); and
   `queue_dropped`/`queue_requeued` on a merge-queue drop or retest (mf-wbi.1), and
   `queue_failed_nearby` when a queue failure attributed to another branch touches its files
   (mf-gey1). A merge closes the
   bead the branch or its commits name and sends `merged: <branch> at <sha>; take your next bead`
   (mf-dlf.2); the branch is archived under `refs/mf/merged/<name>/<sha12>` and remains restorable
   with plain git once mf-dlf.6 is deployed (before it lands the branch stays in `refs/heads/`).
   The owner then takes its next assigned bead, or says `lane empty`.

   In a repo with `reviewers` (`.mf/config.toml`), a head whose CI passes and has no verdict
   counts as review requested by itself: mf records it once per head, with the head commit's
   message as notes (mf-wbi.3). No standing reviewer is woken (mf-dlf.8): the developer spawns the
   branch's reviewer, and mf tells later requests to the session that gave the first verdict. On every wake the reviewer runs
   `mf queue --needs-review` once mf-dlf.3 is deployed (before it lands, the same rows are
   filtered from `mf queue --json`), the sweep of green heads with no verdict and unanswered
   requests, oldest first, drafts and merged branches left out, and reviews each. `mf watch --all`
   is a low-latency addition while awake, not a replacement: a hibernated box has no running
   watcher and a fresh start begins at the newest event. When the
   server has mf-wbi.4, an approval queues a green branch when its CI is green; without it the
   reviewer queues with `mf merge --queue --when-green <branch>`. Changes wake the developer.
   `mf review draft <branch>` marks work in progress so a green head asks nobody until requested
   or pushed again; `mf review request -m` adds notes. `mf ci wait` remains for people and
   scripts, not an agent's normal path.

## Micro version (the first build)

One `mf` binary, one data root (`MF_ROOT`), no web UI:

- `mf serve` — git smart-HTTP via `git http-backend`, token auth, a small JSON API.
- `mf.db` — the server's bookkeeping in SQLite (mf-chb.1): tokens (stored hashed) → person, agent, repos, expiry, read-only. A `users.toml` is imported once on first open, then ignored (left for a rollback).
- `update` hook — any token but a read-only one pushes branches; none may push
  `main`, tags, `refs/notes/*` or `refs/mf/*`.
- CI — `post-receive` queues the pushed SHA; a worker outside the jobs runs
  each job of `.mf/workflows/*.yml` in a throwaway checkout (bubblewrap, no
  network) and writes `refs/notes/ci`.
- `mf approve` / `mf review` records on the branch's review, `refs/mf/reviews/<n>` (mf-t50): one
  commit per event (verdicts, requests, threads on file lines and what was said and done on them),
  its tree the review as it stands. A note, not a gate. Verdicts are also still written to
  `refs/notes/review` while that is phased out.
- `mf merge` fast-forwards `main` only when that SHA has a `pass` CI note;
  `mf merge --queue` lines branches up and squashes each onto `main` in turn.
- Client commands (`mf repo`, `mf status`, `mf ci status|wait|log`,
  `mf approve`, `mf merge`) over HTTP with `MF_URL` + `MF_TOKEN`, all with `--json`.

Not in the micro version: web UI, passkeys, policy files, Beads integration
inside `mf` beyond `mf prime`.

## Merge-ready work reaches someone (mf-wbi.4)

In a repo with `reviewers`, comparing evidence is one step: `mf review approve` also records a
`--when-green` queue request for that head (`--no-queue` opts out), so the queue joins the branch
when its own CI passes instead of waiting for another command. A branch whose merge changes
human-only paths waits for its passkey approval before it enters the queue (mf-sxdi.1): mf asks
once per version of the protected files, the request stays, and the queue sweep queues the branch
when the approval exists. The merge-time check stays as the last guard. The action a person signs
carries a digest of the protected change (mf-sxdi.2): each protected path with its blob in main and
in the head, computed by mf from the repo. The approval page recomputes it, shows the protected
diff first and in full, and offers the passkey only when the digest still matches the action, so
the signature covers what was shown. The diff is never taken from the page or from the asker. The queue read's reconcile tick
catches an approved green branch that stayed unqueued and not waiting on `--when-green` for 15
minutes: once per head it wakes the branch's own reviewer session (none if it never gave a verdict), or, when the merge changes human-only paths
and needs a passkey, the repo's `main_watchers` and mf's `[wake] owners` with a branch link. The
queue row and page say `queues when green` and `needs a passkey` for those waits.

## A restart adopts running CI boxes (mf-vgm)

With `sandbox = "spawn"` a deploy used to lose every CI job in a child box: the old mf's job feed
and its in-memory state went, and the new mf queued the run again. A job's box now spawns with
wicket's `survive_parent` (an hour's grace), and mf records it in `mf.db` (`spawn_boxes`) when
spawn answers: wicket's run id, the feed slot's secret, repo, ref, run, job, log, timeout, start,
box directory and the upload paths. A proved job exit and its node stay on that exact spawn
record until mf writes the job verdict to the CI note (mf-hg1.4). The feed's exit takes precedence
over a matched wicket report. Output collection and immediate publishing can be replayed from the
original uploads, which stay until the verdict is written. Publishing checks the same run,
commit, job and version: a complete matching version is left as it is, and a partial one resumes
with the files the package store does not already have. This is one publication, not a limit on
upload attempts.

At start, before `interrupted` marks runs and before a stopped worker's claims are dropped, the
new mf listens on the same `[ci.spawn] feed_port` and asks wicket (`children`) which recorded runs
still run. A run is never queued again while one of its boxes runs (mf-8o9.3.3): a run with at
least one open job whose job box still runs is taken over. Its note names this worker, its spool
row stays claimed, and the same run continues from the old note (`resume_run`). Each running box
gets a feed slot again with the secret it already knows, and its gateway's ticker watches it as
it watches a box this process started (`Adopted`, beside mf-8o9.3.5's `Running`): no job thread
waits for it, and its end goes to `Run::adopted_end`, which reads its results and writes the job's
verdict as it would have. A box that ended while mf was down is resumed too when wicket reports
its exit with a proved job exit and all its uploaded files (`$MF_OUT`, a publish result) are on
disk. A proved exit is the exact status `succeeded` (exit 0) or `failed (exit status: N)` with
nothing after N and no cause, for a job exit other than 96/97 (mf's own upload/bootstrap) and
137/143 (the box killed or stopped, a lost mf rather than the job); killed, out of memory,
timeout, stopped, room and unreadable or incomplete answers prove none. Wicket's `children` asked
by a new run lists only boxes still running when it adopts them; a box that ended before is not in
the list, and the restart reads the held `run_finished` messages at start instead (bounded to 20 s
and 64 messages; an error or the bound goes on with what is known). Both a children record and a
message are judged by the same status rule (`children` `state` or message `body.status`; only
`body.cause` and `state`/`body.status` are read, never output words). Only a message whose
top-level `kind` is exactly `run_finished` counts (a peer's `message` or a `report` does not,
whatever its body says); its run id comes only from `from.run` or the top level, its sender name
only from `from.agent`, and a message's status and cause only from `body`. A message is taken by
reading; every `run_finished` read is filed under its run id, or logged if it has no run id, and
one for a box whose run id the record never learned is matched by its sender name; one for a run
known to nobody stays filed. The gap: if the old mf took the message without confirming it as
read before stopping, the new one never gets it (wicket's wk-pbo1d fixes that later); in neither
place the box is unknown and its job is queued again, unless mf already recorded the exit. A
restart uses a kept exit even if wicket no longer reports the box. The exit is judged through
the same `adopted_end` path as one that ends while mf is up; its log says where the verdict came
from. Before a failed or incomplete `children` answer lets a fetched box whose run is
still unknown look running, a held end already filed under its name settles it: with a proved exit
and all its files kept that is its verdict, and without a verdict or with files missing the box
has ended and its job starts again, never adopted as running. A `Watch` with no run id but a name
takes a filed end by its sender name and learns the run from it. An `await_message` answer that is
neither a message nor wicket's ordinary `no message after ...` empty answer is logged once, cut to
300 characters. A box that ended without a proved verdict is not given one; its job starts again
in the resumed run as before. The run's other open jobs (their box was never recorded, or ended
without a verdict) are queued again inside the resumed run and start new boxes through the line;
their old boxes are stopped (the feed answers their `alive` with 410) and their records go. Jobs
that already have a verdict on the note never start again (`Machine::resumed`).
A run nobody wants any more while mf is down (its branch moved on, its queue candidate changed, or
its note was already cancelled) is not brought back: its boxes are stopped and it ends superseded
without starting a new one; branch and queue use the live sweep's own decision, with the queue's
30-second candidate grace. A run on main is adopted as today, not decided at restart: the live
sweep decides it, so a publishing or deploying job already running finishes. The sweep keeps an
adopted box's working directory. A run with no running or proved-ended job box left is queued
again as any restart's was, in the spool row its gone worker had claimed, so it keeps its place.
Fetch boxes don't outlive mf (no job would come back for its result), so they are stopped. Runner
jobs keep their own takeover (mf-7b2.27).

When there are boxes without a kept exit, `children` is asked up to three times, a few seconds
apart. If it fails and there is no kept exit or fetched box to look up by name, the runs are
queued again, and never silently: each run's audit log gets a `ci_unadopted` event and each job
box's log a line saying why.

## Job boxes reserve CPU (mf-v3lw)

A job box's spawn carries `limits.cpus_reserve` next to its `cpus` limit (`ci_spawn::child_limits`),
as `memory_reserve` does for memory (mf-a0a), so a node packs only what it can run. The values are
fixed numbers per (repo, job id) in the server's mf.toml (`CpuReserve::for_job`), never derived from
history (if ever, they start at these and never go lower without Alex). A job with no number reserves
its whole `cpus` limit; every value is held within [0.25, limit] (0.25 is the zone's floor, below
which wicket's subset rule refuses a child). `[ci] cpu_reserve = false` asks for none, and wicket then reserves the box's whole `cpus` limit, as before. A spawn refused
for its `cpus_reserve` is asked again once without it and the job log says so: a wrong reserve never
fails CI.

## A box that ended before it started is known in a minute (mf-pxkb)

wicket can end a job box before it fetches its payload: its own 120 s start limit (a warm copy on a
busy disk), or a refusal at start (the CPU it was promised gone when it came). Its run_finished
doesn't always reach mf, which then waited its whole start wait (up to 1800 s). So while a box
hasn't fetched its payload, 60 s after its spawn and every 60 s after that (mf-hg1.2: wicket lost
124 end notices in a day, wk-pbo1d), mf asks wicket's
`children` for the state of its runs (`ci_spawn::probe_state`, from the gateway's ticker and
reader threads, and synchronously on the job thread in `watch_here` for a box that thread watches,
such as a fetch box). A run whose record names its end (`ended_at`, `exit_status`, or an ended state)
is read as its run_finished would be; "starting" or "waiting" (a box held for room, mf-kqun) and a
run wicket doesn't name are left to wait. For a box whose spawn answer named no run and whose run
wicket's children listed, its step waits for the probe due at its no-run deadline before deciding
it lost, so a refusal for room in wicket's state keeps its place in line; a failed probe counts as
asked. A known run's deadline waits for that probe's answer at most `DEADLINE_PROBE_GRACE` (90 s)
past the deadline, so a stuck probe cannot hold the job to the 1800 s start cap. Otherwise, if
wicket doesn't answer, nothing changes: the box ends by its message, its status or the start wait,
as before.

An end that came before the box fetched its payload is the infrastructure's and never started,
whatever wicket's status says. It gets the one retry on another node that every infrastructure
end gets (mf-30k); a second gives the job `infra = not-started` (mf-gdya), which the merge queue
runs again and never drops. A refusal for room still keeps the job's place in line, and spends no retry: wicket's message
or its state marks it `refused_for_room` (run 10458's box, refused for CPU the second it was started). Each start of
a job's box is a row of mf.db's `start_attempts`: what it came to, how mf learned it (wicket's
message, its state when asked, the box's status, a deadline or the start wait), whether the box
had fetched its payload, and wicket's status, cause and node (shown by mf-pg06.17).

## Why a job hasn't started (mf-pg06.17)

Each start of a job's box is a row of `start_attempts` (mf-pxkb): a refusal for room at its spawn
(`no-room`: the job keeps its place in line), a spawn that failed or timed out reading wicket's
answer (`not-started`), a box wicket ended before it fetched its payload, mf's own start wait
(`capped`), or a box that ran. Each keeps when, the node, how mf learned it, wicket's status and
cause, and its fields as JSON, with `room` for a refusal for room: the resource, what was asked,
what was free and of how much (`ci_line::words::room_detail`). `ci_attempts` gives them to the
API: each job of a run's CI (`/api/repos/{r}/ci`, so `mf ci status` and the run page, with
`--json`) has its `attempts` with `said`, in words, and `/api/repos/{r}/ci/attempts/{run}?job=`
heads `mf ci log --job`. Both are a repo read: a coordinator asks for its own repo. A job with
no box while CI drains has `paused` ("paused by X until T", mf-zo62), and the queue page says
so instead of "queued for room".

## A drain lets its own deploy and the runs going through (mf-ivaz)

On 23 Dec (16:34Z) a deploy's drain held back the very build it was deploying, and the jobs of runs
already going. A drain now names the runs it lets through (`mf ci drain --for S --except
<repo>@<commit>`, `except` in `POST /api/ci/drain`; in a CI job it defaults to the job's own run,
and deploy.sh passes its own). While it drains, a worker takes only those from the spool
(`store::spool_claim_of`), and the line offers, and a job box starts, only the jobs of those runs and
of the runs going as it came on (`DrainState::started`, a snapshot of the flights). Every other job
waits, saying "paused by X until T, except run N: CI is draining"; the run number shows once the
let-through run has one. A drain coming on, going off, or naming other runs is audited (`ci_drain`)
in every repo; a lease's renewal is not. A head waiting unnumbered in the spool says its place in
line and why (mf-4xpc), not "no CI result yet".

## Why a run didn't pass (mf-pg06.7)

Every CI run that didn't pass (a branch's, main's, a merge queue candidate's) gets one cause,
decided once where the run ends (`ci_causes::decide_and_keep`, before its last note is written)
and kept with its record: on the CI note (`cause`) and in mf.db's `run_causes`, one row per run,
since a rerun of the commit overwrites the note. The API, `mf ci` and the page read the same
cause. The merge queue reads each job's `infra` (mf-gdya review), set from the same typed kinds:
`not-started` (`setup`, `never-started`, `start-timeout`, `no-room`: no code of the branch's
ran) is run again for as long as it errors; `died-twice` (`box-died`: a box had started the job,
which may have killed it) only three times, then it is a failure. So the page says `infra` only
where the queue runs it again.

| cause | when |
|---|---|
| `fail` | a job of its own failed: its tests, its own timeout, its box ending of its own doing; an error mf has no type for (`error`, a missing LFS object say), which the branch may have caused; also any real failure beside an infrastructure error |
| `flaky` | it failed, and a later run of the same commit passed the jobs that failed (that run's end marks it) |
| `infra` | every job that didn't pass ended for the infrastructure's sake, exactly what `JobResult::infra` marks; `kind` says how (`setup`, `box-died`, `never-started`, `start-timeout`, `no-room`) and `resource` where (its node, else its runner profile) |
| `interrupted` | the server stopped under it (a restart), neither the branch's failure nor the infrastructure's: it is run again. The merge queue reads such a candidate's run as a failure (no `infra` on its jobs), as before |
| `conflict` | a queue candidate's run stopped after the queue dropped its branch for conflicting with main |
| `superseded` | a newer push, or main moved first |
| `unknown` | a past run whose record doesn't say which: counted, never guessed |

Each job's end carries its kind as a field (`JobResult::cause`), set from what ended it, never
from its summary's words (mf-g2eq). A job's own timeout is its own failure. Past runs are filled
in once per repo from every version of the CI notes git still has. For notes written before
the field, the summary is read, and words that don't settle the cause give `unknown` (a box that
"ended without a status" before mf-gdya).

The counts, the first piece of mf-pg06.4's metrics API (its shape adopts this one):

```
GET /api/repos/{r}/ci/causes?since=YYYY-MM-DD&until=YYYY-MM-DD   one repo (RepoRead)
GET /api/ci/causes?since=&until=                                 every repo the caller may read
-> [{"day": "2026-12-20", "repo": "r", "cause": "infra", "count": 1,
     "runs": [{"run": 41, "sha": "...", "ref": "refs/heads/agent/x", "class": "branch|queue|main",
               "cause": "infra", "kind": "never-started", "resource": "rust",
               "url": "/ui/ci/r/agent/x?sha=...", "log": "mf ci log 41"}]}]
```

Days are UTC, by when the run ended, oldest first, both bounds inclusive and optional. Every count
lists its runs. There is no count per person or agent.

## What one process may still assume (mf-chb.7)

mf runs as one `mf serve` per data root: `serve.lock` (a heartbeat file) refuses a second, and
the holder is the *leader*. The state that can be shared lives in git (refs, notes by
compare-and-swap) and `mf.db` (SQLite: tokens, the spool, counters, the merge queue, pins). What
is still process-local, and why it's safe while there is one process:

| Where | What | Why it holds with one process | The seam if there are more |
|---|---|---|---|
| `serve_lock.rs` `LEADER` | whether this process leads the root | only the lock's holder sets it | a lease row in the database (mf-chb.5's `is_leader()`) |
| `serve_lock.rs` `HOLDER` | this process's serve.lock identity, which its CI workers record | one holder at a time | the same lease row |
| `clock.rs` `LAST` | (mf-lal1) the last confirmed time of each data root, from which a push's auto gc gets its expiry date | it only ever gives a past date or "never"; no pass decides by it | each process confirms its own; until then "never", which prunes nothing |
| `merge_queue.rs` `FILE` | serialises queue steps and adds | only the leader steps; adds are one transaction each | the queue's rows, claimed by transaction |
| `merge_queue.rs` `MERGE_READY_TRIED` | (mf-wbi.4) when each merge-ready notice was last attempted, so an unsent one waits minutes instead of repeating git work on every queue read | one process serves the root; only a throttle on retries, not a decision | each process may retry once per its own interval |
| `merge_asks.rs` `SAID` | (mf-elq1) which passkey and `--when-green` requests were already logged as uncheckable, so the 3 s sweeps say each once | a log throttle, never a decision | each process may log each once |
| `ci_spawn.rs` `SLOTS` | this process's job slots (`[ci] jobs`) for the sandboxes where mf starts the processes itself, given in the line's order (class, commit age; mf-8o9.3.4, since no worker pool holds runs back); a spawn sandbox has none (mf-8o9.1) | a per-process cap | per-worker caps, with a worker id (mf-chb.3) |
| `testfx.rs` `WATCHED` | (tests only, mf-200p) the test folders whose git processes the watchdog looks after | test builds only; one watchdog per test process | none: never in mf serve |
| `testfx.rs` `STARTED` | (tests only, mf-200p) that the git watchdog thread has started | test builds only | none: never in mf serve |
| `testfx.rs` `BACKGROUND` | (tests only, mf-o31x) the data roots and work that threads started by a recovery pass still do, so a fixture waits before its directory goes | test builds only; one list per test process | none: never in mf serve |
| `ci_evidence.rs` `WRITER_BUSY` | (tests only, mf-o31x) what the CI evidence writer thread is handling, so a test fixture's bounded flush can name it | test builds only | none: never in mf serve |
| `testfx.rs` `USED` | (tests only, mf-o31x) lets only the first SIGBUS handler use the static buffer it reads the memory map into | test builds only; the process is dying | none: never in mf serve |
| `ci_spawn.rs` `CHECKOUTS` | (mf-my1p) the places for a job's checkout, CHECKOUTS_MAX at once in the line's order, since each clone reads the repo's whole pack into the box's memory (a restart's 16 at once passed 2 GiB) | one process checks out its jobs | a per-worker cap, each worker's box its own memory |
| `ci_spawn.rs` `CHECKOUTS_SEEN` | (tests only) per repo, the checkouts execute has under way and the most at once | tests | tests |
| `ci_github.rs` `OFF` | (mf-200p) per GitHub repo, why GitHub is off and since when: wicket refused its box for a reason that lasts, so its jobs run here for an hour without asking | one process asks wicket for its boxes | per worker, each worker's own boxes |
| `ci_github.rs` `DENIED` | (mf-ym0a) the last server-list denial logged per data root and repo, so mf's own log says why GitHub is not used once per repo and reason, not on every tick or job | one process logs its own; only suppresses duplicate log lines, no decision | each process logs its own |
| `ci_github.rs` `LIVE` | (mf-200p) the throwaway branches of the GitHub boxes this process runs: never another box's leftovers, and their count is `[ci.spawn] github_boxes`'s | one process's boxes | per worker, with the cap shared |
| `ci_github.rs` `FAKE` | (tests only) the fake GitHub `mf ci github-box` uses in a test | tests | tests |
| `ci_github.rs` `BOX_COMMAND` | (tests only) the GitHub box's command in a test, in place of `mf ci github-box` | tests | tests |
| `ci_line.rs` `LINES` | the line of jobs waiting for a box, one per wicket gateway, ordered (class, commit age) with one offering loop walking it (mf-8o9.1, replacing mf-c4s's per-size queues, mf-126's hold and the permits); a prepared job box waits in it parked, with no thread, and its turn starts one (mf-8o9.3.2) | one process asks for every box | a shared queue in mf.db, if two processes ever spawn boxes (or wicket's own pending queue, wk-lhndq) |
| `ci_line.rs` `SEQ` | the order of `mf ci run --first` moves of runs already waiting for boxes (mf-9fz6): a later move goes nearer the front, the same number in every line; each run's mark is dropped when it ends | one process holds every line, so one counter orders its moves | the moves' order kept with the shared queue in mf.db, beside `LINES`' replacement |
| `ci_line.rs` `PENDING` | (mf-hg1.3) jobs whose box spawn wicket answered without a run id, each with what that answer was in words and when (seconds): they have left the line, so the run's summary says this instead of its last refusal; its watch takes the entry off when it learns more or ends | one process runs the job's watch and writes its run's note | the start attempt in mf.db (said in words); the run's note is what the queue page shows |
| `ci_line.rs` `ELSEWHERE` | (mf-91te) jobs now on GitHub: the box that waits for one there is in the line, but the run says no place in it for the job; an entry lasts as long as that box | one process runs the job's box and writes its run's note | the job's `github_jobs` row, which already says it is there |
| `ci_spawn.rs` `RUN_STOP` | the stop flag of the merge-queue run a job thread belongs to (mf-b5a; a parked job box carries it to the thread its turn starts, mf-8o9.3.2): set at its first failed job, so its other jobs ask for no box and their boxes are told to stop | a run's jobs are threads of one process | the flag in the run's note, if a run's jobs ever span processes |
| `ci_drain.rs` `LIVE` | the runs in progress, each with its stop flag and why it was cancelled (mf-b5a), so a sweep stops a branch run whose branch moved and a queue run whose candidate was replaced | a run's jobs are threads of one process | the flag in the run's note, if a run's jobs ever span processes |
| `ci_spawn.rs` `BOX_STARTED` | when each running job's box started (after waiting for room), for the queue page | one process runs every job | the same claims naming their worker |
| `ci_drain.rs` `IN_FLIGHT` | what this process has taken from the spool and how far it got (planning, the run it writes, or nothing to run), for "running" vs "queued" | one process runs every job | claims naming their worker (mf-chb.3) |
| `ci_drain.rs` `PUBLISH_OWED` | the runs waiting between the tries of a publish, which a drain doesn't wait for (mf-6k3t) | the waiting thread is this process's; the tries are kept in publish.json | a column beside the run's claim |
| `ci.rs` `BOX_FACTS` | the node and warm reading mf recorded of each ended job box, from its box's end until its job's verdict takes them, keyed by data root, repo, run and job (mf-bjog, mf-0on6: a data root counts runs from 1) | the process that ran the box also judges its job, in one call chain | the facts ride in the box's end record to wherever the job is judged |
| `ci.rs` `FETCHING` | the fetch boxes this process runs, by data root and fetch key, and the jobs waiting for each (mf-3i7) | one process runs every job, so jobs of one key meet here instead of starting a second box; a kept archive is the shared thing on disk | the archive under the data root with a lock on its key, if two processes ever spawn boxes |
| `ci_evidence.rs` `SENDER` | the bounded queue to the one thread that writes CI run, job attempt and kept file history into mf.db from live notes, and the startup/hourly backfill and resync from `refs/notes/ci`'s history (mf-ediz) | one writer per process never blocks or fails a CI note; a full queue or failed write is logged (first, then hourly through WARNINGS) and is a hole the history backfill fills; the gate, queue and `mf ci status` still read only notes, while `mf outcome` reads notes and then adds the table's older runs and missing fields | each process has its own bounded queue; rows are keyed by repo, source and source id, live rows win over backfill except guessed interrupted rows can be corrected by history, and a later backfill reconciles them |
| `ci_evidence.rs` `WARNINGS` | the gate on the evidence writer's or resync's failure lines: the first failure is logged at once, then at most one line an hour with the count suppressed since the last, and one recovery line for an announced outage (keeping the hourly limit across recoveries) | each process has its own gate; it holds no decision | each process logs its own; a restart logs its first failure at once |
| `ci_evidence.rs` `SERVER_STARTED` | when this server started its evidence backfill/resync, so a note naming no worker is judged older than this server only against it | one server to a data root (serve.lock), set at startup before the periodic resync | each process's own start time; a restarted server starts a new one, as recovery does |
| `ci_evidence.rs` `BEFORE_BATCH_TX` | (tests only) the hook run before a history backfill batch's transaction, so a test can lock the database or fail a batch | tests | tests |
| `store.rs` `SET_UP` | the database files whose schema this process has set up, so later opens skip the schema statements | a schema change ships with a new process | a schema version read on each open |
| `ci_drain.rs` `DRAIN_STATE` | whether this server drains, and a leased drain's end (mf-8o9.4): workers take no new runs and the line offers no boxes while on; an unrenewed lease clears itself | one server to drain | a drain row and lease in the database |
| `forge.rs` `AGAINST` | the queue's answers for a branch head against a main commit (already on main, merge state, ahead), worked out once | none: each process works them out again | none needed |
| `git.rs` `CACHE` | (mf-wbi.6 review) the patch-id of a repo's `base..head`, so queue reads, statuses, review pages and main-move sweeps don't shell out three git processes per branch per call; bounded, memoising an immutable commit pair (and remembering an over-cap diff as no patch-id) | each process caches immutable ref pairs; a cache of git output, not a decision | each process recomputes its own: a cache, not a decision |
| `forge.rs` `QUEUE_CACHE` | each repo's merge queue view for the page, built by the warmer and replaced whole (mf-g5o, mf-cv9) | one server builds and serves it, as it runs the warmer; a write path marks the repo dirty through a file the push hook can reach too | each process builds its own: it is a cache, not a decision |
| `forge.rs` `BOARD_CACHE` | each repo's whole-repo board for `mf queue --all` and the branches page: served stale-while-revalidate, built once across concurrent readers and warmed at low priority after a write (mf-cv9) | one server builds it at a time via `QUEUE_BUILDING`, and a write marks a file dirty the push hook can reach; warm copies serve `queue_known` for the watch hub (mf-83s) | each process keeps its own cache: a cache, not a decision |
| `forge.rs` `QUEUE_BASE` | each repo's read-only queue inputs (branches, notes, reviews, stacked, config) for every actor's default view, keyed by the git refs (mf-cv9 review) | rebuilt when any ref moves; DB state and per-actor merge checks stay per call | each process keeps its own cache: a cache, not a decision |
| `lfs.rs` `CACHE_BYTES` | each LFS cache directory's size, measured once and kept up to date by puts, so a put doesn't walk the cache (2026-12-12: walks under the lock held requests up to 140 s) | one server puts into its cache under the cache's file lock | another process's puts go uncounted until the next walk: at worst the cache runs over its cap until then |
| `forge.rs` `QUEUE_BUILDING` | each repo's merge queue view and whole-board build in progress (separate keys), so one runs at a time and a dirty-read burst claims one slot before spawning a thread (mf-jvr, mf-cv9) | one server builds, as it serves the reads and runs two warmer threads (merge queue and board apart) | each process has its own: at worst two processes build at once |
| `wake.rs` `BEFORE_CLAIM` | (tests only, mf-msr9) a hook between a main-move call's check and its claim of the told mark, so a test holds two overlapping calls there | tests | tests |
| `lfs/tests.rs` `BEFORE_RECORD` | (tests only, mf-ut29) a hook between an upload's put of its object and its taking of the GC lock, where a test runs what a pass would delete | tests | tests |
| `wake.rs` `CLAIMED` | (tests only, mf-msr9) the (main, ref) of each told mark a call claimed, so a test counts them | tests | tests |
| `forge.rs` `QUEUE_BUILDS` | (tests only) how many queue builds each repo has had | tests | tests |
| `forge.rs` `BOARD_BUILD_TEST` | (tests only) per-repo board builds in flight/peak/count | tests | tests |
| `forge.rs` `BOARD_TEST_HOLDS` | (tests only) per-repo board build hold points: the build signals it reached the hold and waits until the test releases it, so ordering assertions need no wall-clock delays | tests | tests |
| `issues.rs` `LINKS` | each repo's bd serve URL once linked, its one link attempt at a time, and its backoff until the next (mf-tj0.7, mf-vz3g) | none: each process links on its own (one link per box) | none needed |
| `issues.rs` `OUTBOX_WAKE` | wakes the one Beads outbox worker, counting wakes so a merge between a drain and its wait is not missed (mf-vz3g) | one worker per mf serve, leader only | the durable rows in mf.db's issue_outbox; each process's worker drains them |
| `issues.rs` `TEST_CLOCK` | (tests only) the injected clock for link backoff and retry waits | tests | tests |
| `issues.rs` `TEST_LINK` | (tests only) the injected link result for Beads link and outbox tests | tests | tests |
| `lfs.rs` `UPLOADS` | each upload's step times for the rolling summary (mf-1l2.10), by data root | one mf serve serves one root, and a summary only measures; `mf lfs status` reads the last announced one from mf.db | each process measures its own |
| `logstream.rs` `OPEN` | how many log streams this process has open (mf-huo), to cap them | per process by design: each caps its own | none needed |
| `watch.rs` `OPEN` | how many watch streams this process has open (mf-83s) | per process by design: each caps its own open streams | none needed |
| `changes.rs` `COUNTS`, `CHANGED`, `BOOT` | (mf-i3lj) this process's name in a generation (`BOOT`), and each repo's change counter and the condition variable its waiters sleep on (`ci?wait=`, `changes`, and the watch hub's events under `WATCH_EVENTS`, replacing watch.rs's `EVENTS_GEN`/`EVENTS_CV`), bumped by every write mf makes and by a push, so a waiter starts no git until something changed | per process by design: a generation names its process, so a waiter that reaches another (a restart) looks again | each process wakes only its own waiters; one in another process sees the change at its next look (at most one wait later) |
| `git_reads.rs` `IDLE` | (mf-mobl) each repo's open `git cat-file --batch-command` readers, at most POOL idle, so a read is a line to an open process instead of a git process each; closed and reopened once the repo's packs change (a gc or repack by anyone), so deleted packs' disk is freed | per process by design: each opens its own readers on the repos it reads | none needed: a reader is a cache of git's own view, which a process opens again whenever it needs one |
| `git_reads.rs` `LISTINGS` | (mf-mobl) each repo's `for-each-ref` answers per argument list, kept while the refs' stamp (packed-refs and the refs/ directories' times) holds, when that stamp had settled before the listing was made, and whether one changed with no change mark (logged by the leader); at most MAX_LISTINGS | per process: each stats the refs itself, so a write by any process (a push's git) is seen by all | none needed: a cache of git's own view, checked against the files on every read |
| `git.rs` `KNOWN` | (mf-mobl) `rev_list` between two commit ids, which never changes; bounded | per process: an immutable answer | none needed: a cache, not a decision |
| `git.rs` `GOOD` | (mf-mobl) ref names `git check-ref-format` accepted, so each is asked once; bounded | per process: an immutable answer | none needed: a cache, not a decision |
| `waiting.rs` `LIVE` | (mf-pg06.8) each running job's machine, when its time limit ends it and whether GitHub runs it, for the queue's sentences; dropped when the job ends | one process runs every job | the same facts kept with the job's claim |
| `marks.rs` `WATCHES`, `WATCHER` | (mf-h97j) the running jobs whose logs one thread tails for marked lines, each with its offset, what its marks said so far, when it last told the branch's owner and whether a report (on a short thread of its own, one at a time per job) is under way; and whether that thread has started | one process runs every job and writes its log | the job's log streamed to whichever process holds its run; the marker is in mf.db already |
| `ci_drain.rs` `TURN` | where a drain in turn (a deploy) waits in the spool: workers take commits only up to it | one server to drain | a turn row in the database |
| `ci_drain.rs` `TURN_SEEN` | when the turn's holder last asked for it; a turn nobody asks for lapses (TURN_LEASE) | one server to drain | the turn row's lease |
| `ci_drain.rs` `TURN_SINCE`, `TURN_COOLDOWN_UNTIL` | when the turn was taken, and until when none may be (mf-7b2.28): a turn holds CI at most TURN_MAX, then none for TURN_COOLDOWN | one server to drain | the turn row's times |
| `caller.rs` `CONFIGS` `LOGGED` | mf.toml's `[auth.caller]` by file mtime, and when each caller or refusal line was last logged (mf-dlf.7), so a request carrying `Wicket-Caller` neither parses mf.toml nor logs a line each | each process reads and logs for itself; a cache and a log throttle, not a decision | none needed |
| `ci_spawn.rs` `JOB_THREADS` `JOB_THREADS_SAID` | how many job threads run across every run (a sanity bound, 256) and whether the bound was said in the log (mf-8o9.3) | one process runs every job | per-worker bounds |
| `ci/run.rs` `QUEUED` | the runs whose queued note says their place in line, refreshed by the line's walk (mf-8o9.3.2) | one process runs every run | the place read from a shared line |
| `ci/run.rs` `DEFERRED` | runs with a job that found no thread (the 256 bound), asked again by one ticker | one process runs every job | per-worker bounds |
| `ci_spawn.rs` `TEST_ROOM_WAIT` | (tests only) a gateway's room wait, where a test needs it longer | tests | tests |
| `ci_spawn.rs` `TEST_PROBE` | (tests only) a gateway's state-lookup times for boxes that haven't fetched their payload, where a test drives them (mf-pxkb) | tests | tests |
| `ci_spawn.rs` `PAYLOAD_CLAIMED_HOOK` | (tests only) a point after a payload request claimed its slot, before it is answered, so a test can try to revoke it in the closed gap (mf-hg1.3 review) | tests | tests |
| `ci_spawn.rs` `TEST_CHILDREN_TIMEOUT` | (tests only) how long a gateway's `children` call may take before it counts as unanswered, where a test drives a late lookup (mf-hg1.3) | tests | tests |
| `ci_spawn.rs` `TEST_GRACE` | (tests only) a gateway's grace past a job's timeout, where a test drives a box's deadline (mf-8o9.3.5) | tests | tests |
| `ci_spawn.rs` `REFUSE_LOG` | (tests only) the feeds whose next log stream is answered 404, as one with no slot for the job (mf-p6n) | tests | tests |
| `ci_spawn.rs` `REFUSE_SPAWN` | (tests only) the threads `try_spawn` refuses, by what they are for, as the OS refuses one at its limit (mf-w82b) | tests | tests |
| `ci_spawn.rs` `BOX_FLAG` | per job thread, the flag its box raises when it has started, which the run's follower reads (mf-8o9.2) | a thread-local of the job's own thread | none needed |
| `ci_spawn.rs` `ME` | this process's id for spool claims | per process by design | already per process |
| `ci_spawn.rs` `FEED` | this process's job feed (one port) | per process by design | per worker |
| `ci_spawn.rs` `SERVE_GATE` | (mf-odon) `mf serve`'s clone gate, which the job feed takes when it starts, so one bound holds over the git mf serves both ways; no feed elsewhere has one of its own | one process serves both | a bound per process, or places counted in mf.db |
| `ci_spawn.rs` `ENDED` | ends of child boxes this process started | per process by design | per worker |
| `ci_spawn.rs` `SAID` | (mf-hg1.1 review round 5) `await_message` answers already logged as neither a message nor wicket's ordinary empty answer; bounded to 64 entries, so an unchanged odd answer is said once and not once per poll forever; losing it at a restart only repeats a log line | one process watches all its job boxes | at worst one repeat per worker after a restart |
| `ci_spawn.rs` `TICKERS` | one ticker per wicket gateway: the running job boxes this process started, watched by one ticking thread and one reading wicket's messages, with no thread per box (mf-8o9.3.5) | one process starts and watches every job box | a box's end read from wicket by whichever process holds its record, if two processes ever spawn boxes |
| `http.rs` `RT` | the HTTP runtime | per process by design | none needed |
| `client.rs` `PROXIED`, `DIRECT` | the CLI's HTTP agents | the client, not the server | none needed |
| `token_renewal.rs` `spawn` (the hourly renewal pass) | each `mf serve` runs its own pass (mf-hz1.6), not a static but a once-per-process thread | a pass claims a token's ask row in mf.db before asking (`claim:`, taken over after 10 minutes if its pass died), sets `reminded` with a compare, and renews with `WHERE expires = old`, so two passes ask, remind and renew once | none needed: mf.db decides |
| `token_renewal.rs` `LAST_WRITTEN` | when this process last wrote each token's last use (mf-hz1.6), so a busy token writes mf.db at most once an hour, not on every request | each process throttles its own writes; the row keeps the newest time (`MAX`), so two processes only write it more often | none needed |
| `oidc.rs` `CACHE` | each trusted OIDC issuer's JWKS (and its jwks_uri), with when it was fetched and last tried, so a request's JWT is checked without a fetch and a refresh is at most one per `jwks_min_refresh_s` (mf-9o4) | each process fetches its own; keys are a cache of the issuer's published ones, not a decision | none needed |
| `audit_map.rs` `CACHE` | (mf-eh3u.3) each parsed commit map (old id to new id) a history-rewrite audit line names, keyed by file path and the sha256 the line records, with the file's length and mtime it was read at, so reading the audit chain doesn't re-read and re-hash the map for every line that names it | each process loads its own; a map is an immutable, hash-checked package file, so a cached copy is only a faster read of it, not a decision (a file whose length or mtime changed is read and checked again) | none needed: each process loads and checks its own |
| `server.rs` `CLI_CACHE` | the verified signed mf-main CLI choice (root, release key, environment, newest version id, chosen version id/file sizes/sha256 from its immutable package record) and the fallback server binary's sha256, so no-token `/api/cli/mf*` requests neither read/verify the binary each time nor walk all older versions (mf-smm) | one server verifies its own package store and its own binary; a cache of verified files, not a decision | none needed: each process verifies its own |
| `repoconf.rs` `LOGGED` | the last broken `.mf/config.toml` error logged per repo, so a bad config is reported once per change and its queue polls do not repeat it | one server logs its own; only suppresses duplicate log lines, no decision | each process logs its own |
| `repoconf.rs` `NOTICES_LOGGED` | the last `.mf/notices.toml` absence or error logged per repo, so a missing or bad notices file is reported once per change | one server logs its own; only suppresses duplicate log lines, no decision | each process logs its own |
| `s3.rs` `CLIENTS` | this process's S3 client per distinct `[lfs.s3]` / `[backup.s3]` config, so its connection pool and its idle connections are reused across requests (mf-1l2.11) | each process builds its own; a client is a cache of connections, not a decision, so two processes' clients are interchangeable | none needed: each process keeps its own |
| `forge.rs` `Forge::write` | read-check-write sequences on refs | one server writes; main moves by compare-and-swap | compare-and-swap everywhere (notes already are, mf-chb.2) |

Also local to the data root's disk: CI logs and `$MF_OUT` (`logs/`), packages (`packages/`,
behind `PackageStore` in `package_store.rs`, whose only implementation is this local directory,
mf-chb.6), fetched crates (`fetch/`, the newest few, mf-3i7), the backup stamp, and LFS whole
objects (`lfs/cache/`, a cache of the store's canonical copies that can be emptied at any time,
mf-1l2.1). A second process would need them on shared storage (object storage, mf-chb.8's store
interface for the rest).

Warm directories (mf-9yp, mf-ca4n) are wicket's, not mf's: mf names them and says whether a box's
publishes. What a published base holds is decided in the box, by `ci_prune.rs`'s script, which the
bootstrap runs after the job and only where the directory publishes: a base is one build's worth
(no `tmp/` or `incremental/`, no unit the job neither wrote nor read), because wicket's nodes keep
every key's layer on their disks and a layer that grows with each commit filled one (ovh, 89%).
The script works from cargo's own layout (`CACHEDIR.TAG`, unit hashes) and leaves what it doesn't
recognise; another build system's warm directory is published whole until it has its own rules.

A test (`serve_lock::tests::every_process_wide_static_is_listed_in_design`) fails on any new
process-wide `static` holding a `Mutex`, `OnceLock`, `RwLock`, `Condvar` or atomic in mf's own
code that this table doesn't name: add it here, with why it's safe, or keep the state elsewhere.

## Which refusals of wicket's mf reads by field (mf-fw1r)

`ci_spawn::no_room` asks wicket's own field first: `refused_for_room: true`, which wicket puts
on a child's `run_finished` (and its record) when its node refused the box for room, and which
wins over any wording. Wicket's other refusals that free up (a spawn's `no room on this node`,
`the ledger is busy`, `the control host is unreachable`, a placement with no node that may take
the box now, the room held for waiting wakes, `may start at most N boxes`) come as error text
with no field, so mf keeps their phrases as the fallback (`no_room_phrase`), and `refusal_kind`
still tells mf's own cap and the transient ones apart by phrase.
