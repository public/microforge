# 2026-12-11 to 2026-12-12: mf's CI stopped three times (a job-permit deadlock)

**Status:** fix queued (mf-d9x, `agent/mf-d9x-permit-deadlock`, `42629af3`), second in mf's merge
queue. Until it's merged and deployed (Alex's passkey), CI can stop again, and a restart of mf
frees it. No data was lost; only CI time and merge time, for every repo on mf.

## What happened

mf's CI stopped starting jobs three times: no box was asked for, and every repo's queue waited.
Each time one restart of mf freed it, until it stopped again.

**The cause is mf-3i7's shared fetch (merged 2026-12-10).** Jobs of a run that need the same
crates share one fetch box. The first job runs it, and the others wait for it to finish. They
waited **holding their job permit** (mf runs at most `[ci] jobs = 8` jobs at once, one permit
each).

A job whose box finds no room gives its permit back while it waits for room (mf-c4s), and takes one
back before it asks again. So once the 8 permits were all held by jobs waiting on a shared fetch,
two kinds of job could never take a permit back:
- the job running that fetch box;
- the job at the head of the queue for room, behind which every job of its size waits (mf-c4s's
  room queue).

The waiters waited for the fetch, the fetch waited for a permit, and nothing moved.

It needed a busy moment to happen: many runs at once and no room for boxes, so jobs piled up behind
fetches. That evening had both. Wicket's merge queue was busy, home1 was full, and from 21:19 ovh's
node stopped answering.

## Timeline (UTC)

| When | What |
|---|---|
| 12-10 10:51 | mf-3i7 merges (shared fetch boxes). It ran a day without the deadlock. |
| 12-11 ~16:58 | ovh's wicket node is updated, and its `node attach` processes begin to pile up (separate fault, wicket's). |
| 12-11 19:26–19:30 | Jobs wait for room. The last box is placed at 19:30. Run 3464's three head jobs ask for room for the last time at 19:30:59. **Stop 1.** |
| 12-11 ~21:05 | Wicket reports: no CI box asked for since 19:30, its queue (4 approved branches) not moving. |
| 12-11 21:17 | I read the job logs (heads never asking again) and restart mf with Alex's OK. Runs are requeued. |
| 12-11 21:19 | ovh's node stops answering, and new fetch boxes placed there fail. |
| 12-11 21:21:25 | Run 3495's head job asks for the last time. **Stop 2.** I blame ovh, wrongly, and file mf-d9x without a cause. |
| 12-11 ~22:10 | ovh's node restarted (Alex's OK), then mf restarted. CI moves. |
| 12-11 22:37 | Run 3506's head job asks for the last time. **Stop 3**, with ovh healthy. |
| 12-12 00:10 | Alex asks what's in progress. I find stop 3 and restart mf with his OK. |
| 12-12 ~00:20 | Cause found in the code: the shared-fetch wait holds its permit. |
| 12-12 00:31 | Fix and a test that deadlocks without it, queued `--first` as P0. |

## Impact

- Every repo on mf (wicket, microforge, ma, footprint, pen): no CI from 19:30 to 21:17, 21:21 to
  ~22:10, and 22:37 to 00:10, about 5 hours in all. Nothing merged in that time. Wicket's 4 approved
  branches and mf's SHA-256 fix (mf-5bq) waited.
- The sessions' time: Wicket's report and its developers waiting, and three restarts.

## Cause

- **The shared-fetch wait kept its permit.** mf-c4s made waiting for *room* give the permit back,
  but mf-3i7 added a second kind of wait (on another job) that didn't. No test ran more waiters than
  permits. mf-3i7's tests use a pool of one permit and one waiter that started first.
- **Detection took 1.5 hours.** Nothing in mf noticed that no job had started for an hour while jobs
  waited. Wicket noticed by reading its queue.
- **I misread stops 1 and 2.** ovh's node broke at nearly the same time, so I took it for the cause
  and restarted mf without finding one. Stop 3, with ovh healthy, ruled that out.

## Fixes

- **Done (queued):** `without_permit` runs a wait without the thread's permit and takes one back
  after, however the wait ends. The shared-fetch wait and `wait_for_room` both use it. The test
  `a_job_waiting_on_another_gives_its_permit_back` holds the only permit in a waiter, and deadlocks
  (fails after 10 s) without the fix.
- **To do:** a watchdog. If jobs have waited for room or a permit for 15 minutes and no box was
  asked for in that time, mf says so on the queue page and alerts, so a stop is seen in minutes, not
  hours.
- **To do:** a test with more waiters than permits, for every kind of wait a job thread can do
  holding a permit.

## Also that night

- While adding ducat to the shared Beads server, I restarted it, and its public names waited for a
  rebind, so `bd` was down for everyone from about 21:37 to 21:53. A Beads zone change needs a
  passkey rebind of its standing names: change it only with Alex at hand, and expect the outage.
