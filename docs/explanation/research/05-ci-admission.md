# CI admission: one ordered list of jobs instead of five queues

Status: agreed with Alex on 2026-12-18 (decisions at the end). Parts 1, 2 and 4 are built (mf-8o9.1, mf-8o9.2: ci_line.rs, a run is queued until its first box starts; mf-8o9.4, deploy/wicket/deploy.sh: a deploy with no room drains CI and waits); part 3 is not. It is
mf-8o9 under mf-h19. Nothing here is built unless it says so. The first step toward it, one ordered
line for job slots, is merged (c45200ce, 2026-12-16).

## The question

CI answers one question many times an hour: which job's box starts next. Today five mechanisms
answer it, each added after an incident, and they disagree:

1. **The spool** (store.rs `spool_claim`, `SPOOL_ORDER`) orders *commits*: moved-first, then main and
   merge-queue candidates, then branches, oldest first.
2. **Runs at once**: `start_workers` starts `jobs × WORKERS_PER_PERMIT` = 16 worker threads. A
   worker claims a commit, writes its note as running, plans it, and holds it until every job ends.
3. **Job slots** (ci_spawn.rs `Permits`): `[ci] jobs = 8` permits, served main, then queue, then
   branch, oldest first, with a branch job ranking as a queue job after 10 min (`BRANCH_AGE`).
4. **Room tickets** (ci_spawn.rs `ROOM_QUEUE`, `RoomTicket`): once wicket refuses a box for room,
   jobs of the same size queue behind the oldest of that size. Only the oldest asks, every 30 s.
5. **The priority hold** (mf-126, `PRIORITY_HOLD`): while a main or queue job waits for room, no
   branch job asks at all, for up to 10 min.

Under them sits a sixth limit, wicket's `max_children: 8` for mf (deploy/wicket/mf.yaml). Waiting
jobs give their slot back while they sleep (`wait_for_room`, `without_permit`, mf-d9x), so a
"slot" no longer means a box.

What goes wrong, from this month:

- A run is "running" from the moment a worker claims it, even if none of its jobs has a box. On
  2026-12-17 runs read as running for hours while no node had more than 2 vCPU free and each job
  box needed 4.
- Each rule can wait on another. On 2026-12-11 every permit was held by a job waiting on a shared
  fetch box, and the fetch box waited for a permit: CI stopped for hours, twice. On 2026-12-12 a
  queue job and an older branch job of the same size each waited for the other for 50 min.
- Sizes are ordered apart. A big main job can still lose freed room to small branch jobs of other
  sizes whenever the hold has run out.
- The wait is invisible. Nothing shows the order that jobs will start in, only each job's own log
  line "waiting for room since …".

## The design

One list of jobs that are ready to start. Every job whose `needs` have passed is on it; a job
leaves it when its box starts, or when its run is stopped or superseded. Nothing else decides who
goes next.

### Order

Each job's place is (class, age):

- **Class**: main's jobs first, then merge-queue candidates', then branches'. A run moved with
  `--first` counts as main's. A branch job that has waited 10 min counts as a queue job (today's
  `BRANCH_AGE`), so a busy queue can't hold branches back for ever.
- **Age**: when the job's *commit* entered the spool, not when the job became ready. A run's later
  jobs keep their run's place, so a run that has started finishes before a newer one gets going.

### Offering

Whenever a box ends, and every 30 s as a fallback, mf walks the list from the front and asks wicket
to start each job's box (today's `spawn` with `placement: any`) until it stops:

- **Started**: the job leaves the list; go on to the next.
- **The cap** ("may start at most N boxes"): stop. Nothing behind it could start either.
- **No room** for this job:
  - A main or queue job (including an aged branch job) **blocks** the jobs behind it. Room that
    frees goes to it, never to a smaller job behind it. It blocks for at most 10 min from its
    first refusal at the front (today's `PRIORITY_HOLD`). After that, the jobs behind it may be
    offered too, but it is still asked first every time. This is the case where no node can take
    it at all, such as wicket's 7 GB test box with n2 down on 2026-12-13.
  - A branch job doesn't block: go on to the next. Branch jobs overtake each other, which is
    Kueue's BestEffortFIFO. Aging keeps a big branch job from starving: after 10 min it becomes a
    queue job and blocks.
- **Transient refusals** (the ledger is busy, the control host is unreachable, the room is held for
  waking agents): stop and try again at the next offer.

A job that waits on a shared fetch box (mf-3i7) is not ready until its fetch is done. The fetch box
itself goes on the list with its first job's place.

### Nothing is held while waiting

A job on the list has no slot, no permit and no room ticket. In the end state it also has no
thread: a run is a record of its jobs' states, and a box ending moves the run forward. Permits,
`without_permit`, `wait_for_room` and the worker pool all go.

### A run starts when its first job does

Claiming a commit from the spool only plans it: workflows, the determinator, which jobs and their
needs. Its note says **queued**, with its first job's position in the list ("3rd in line: needs
4 vCPU, 2 GiB; no node has room"). It turns **running** when its first box starts. "Running" then
means a box is running.

### One cap

The cap on mf's boxes is wicket's `max_children`, one number in mf.yaml. `[ci] jobs` stays only for
the non-wicket sandboxes (`none` and `bwrap`, used in tests and in RESTORE.md's recovery server),
where mf starts the processes itself. Runner jobs (mf-chb.9) run elsewhere and are never on the
list.

### Restarts

The list lives in memory and is rebuilt at start from the spool and the notes: each queued note's
ready jobs, in (class, age) order. A job that was waiting never started, so a restart costs it
nothing: it isn't "cut off" and doesn't count toward `REQUEUE_MAX` (today's rule since
2026-12-13, which becomes automatic). Adopted boxes (mf-vgm) are running, not on the list.

### Drains and deploys

While draining, mf offers nothing: workers take no new spool row and the offering loop walks no
job waiting for a box; running boxes finish, and room frees as they end. A deploy that found no
room for mf's new box (deploy.sh's room probe) turns the drain on with a lease (`mf ci drain --for`,
renewed before each probe), waits (bound 30 minutes) for the probe to pass instead of deferring,
deploys, and turns the drain off however it ends. A lease that isn't renewed lapses by itself (mf
clears it and logs that CI goes on), so a deploy killed with SIGKILL, OOM or a reboot can't hold CI
back. Jobs of the deploy's own run wait too: the deploy job is a runner job outside the line, and
its run's build/test already passed before the signed publish. The drain rule for interrupting
long runs (deploy-drain-rule) doesn't change.

### What it shows

`mf ci queue` and the queue page show the list in order: each job, its class, how long it has
waited, and the last refusal's own text. This replaces the per-job "waiting for room" lines as the
place to look.

## Later: wicket holds the queue

wk-lhndq (P2, open) gives wicket a pending queue: a spawn carries a priority and a deadline, a box
that doesn't fit is held, not refused, and wicket places held boxes in priority-then-age order
when room changes. Kubernetes' scheduler does the same with Pending pods. Once it exists, mf submits
every ready job at once with its class as the priority. The offering loop goes, and so do the
30 s retries, and the list becomes only what mf shows. Everything above is the same order, so
nothing about classes, aging or blocking has to be re-agreed.

## How it is built, in parts

Each part is one reviewable branch, merged and deployed before the next:

1. **The list replaces permits, room tickets and the hold.** Job threads stay for now, but each
   waits for its turn on the list, not for a permit. The offering loop in ci_spawn.rs starts boxes
   in order. `Permits`, `RoomTicket`, `ROOM_QUEUE`, `PRIORITY_HOLD` and `without_permit` are
   deleted. `[ci] jobs` stops counting spawn boxes.
2. **Runs start at their first box.** The note stays queued until a job starts. The spool claim no
   longer marks a run running, and restart recovery stops requeueing runs whose jobs never
   started.
3. **No thread per waiting run.** Runs move forward on box-ended events, not in a thread per run.
   The worker pool and `WORKERS_PER_PERMIT` go. This is the largest part (run_commit in ci.rs).
4. **Drain on deploy (built, mf-8o9.4).** The deploy turns the drain on and waits for room
   instead of deferring.
5. **Later, with wk-lhndq:** submit with priorities and delete the offering loop.

Parts 1 and 2 delete more code than they add. Part 1 removes the five mechanisms' interplay, which
is where every incident above came from.

## Tests

- **A property test** over a fake wicket: nodes of random sizes, jobs of random sizes, classes and
  arrival times, boxes ending at random. It checks that:
  - a main or queue job is never overtaken within its 10 min, except by jobs of a higher class;
  - no node has room that a waiting job fits while the cap isn't reached (nothing idles, beyond
    one offer interval);
  - every job eventually starts once room exists (aging bounds every wait);
  - a restart at any moment leaves the same list.
- **One test per incident**, each failing on today's main:
  - the fetch-box deadlock of 2026-12-11;
  - the 50 min mutual wait of 2026-12-12;
  - the 7 GB box of 2026-12-13;
  - run 4650's "held for waiting wake" refusal.
- The queue page and `mf ci queue` show the order, with an assertion on the text.

## Decided (Alex, 2026-12-18)

1. mf builds its own list now (parts 1 and 2 first), not waiting for wk-lhndq.
2. A main or queue job that doesn't fit holds the jobs behind it for 10 min, then others may start
   while it keeps first place.
3. All four parts are built in order, part 3 included.
