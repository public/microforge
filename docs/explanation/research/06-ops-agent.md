# An ops agent: read mf's records each night and suggest fixes

Status: research (mf-qmqf), 2026-12-27. Nothing here is built. It is for the owner to decide.

Marks: a statement about mf was **read** in the code at the place named, unless it says **tried**
(run against a live server on 27 Dec, read-only) or **guess**. The cases are from this project's own
issues and commits.

## The question

What should ship with mf to read its records on a schedule and suggest fixes? It never repairs,
approves, changes or widens anything. A suggestion is a finding with evidence, cost and a proposed
fix, sent once.

## In short

- **Most of the value needs no model.** Fixed rules over a daily table of figures would have noticed
  10 of the 14 cases below, once the figures are computed. Four (2, 9, 12, 14) left nothing a rule
  could read. For only 2 (3 and 7) would the figure alone have named the right fix.
- **The biggest gaps:** mf keeps no count of its own errors; its run history sits unindexed in git,
  without peak memory; and it does not check that what it promised happened (a run for a head, a
  package for a publish).
- **Build order:** figures, then rules and remembered findings, then the missing records, and the
  agent last and small.

## 1. Signals

### What mf records today

| Record | Where | History kept |
|---|---|---|
| CI result per commit: jobs, steps, waited, ran, node, warm hit, summary | git notes (ci_results.rs) | the tip has a commit's latest run; the notes ref's git history keeps earlier ones |
| Cause of each run that did **not** pass: fail, flaky, infra, interrupted, conflict, superseded | `run_causes` (ci_causes.rs), `GET /api/ci/causes` | one row a run, none for a pass, so no rates or medians (tried) |
| Failed tests, as annotations | git notes `ci-annotations`, `mf ci annotations` | earlier versions in git history too |
| Each try to start a job's box, with wicket's refusal | `start_attempts` (store.rs, ci_attempts.rs), `mf ci status` | per run (tried) |
| Job logs, with peak and mean memory and the cache prune's lines | log files (ci_spawn.rs, ci_prune.rs), `mf ci log` | until retention removes them |
| Mean memory and wait/run times | `job_memory` (20 a job), `run_times` (50) (store.rs) | a rolling window, no dates to speak of |
| Tests that passed on a retry, quarantined tests | `flaky_tests`, `quarantined_tests` (store.rs), `GET /api/repos/<r>/tests` | counts and first/last time |
| Verdicts, merges, queue drops, packages, git gc passes | audit log (audit.rs), `mf audit show` | all of it (tried) |
| Runs going, waiting, held; suspect nodes; large warm caches | `GET /api/ci/drain` (server.rs `drain_view`) | now only |
| Alive | `GET /healthz` (server.rs `handle`): requests are served and the store reads | now only |
| Last LFS clean-up, upload step times (finished uploads only), last backup and scrub | `mf lfs status`, `mf backup status` (lfs.rs `note_upload`, scrub.rs `status`) | the last one; no API route (routes.rs) |
| Everything else: errors, retries, maintenance lines, upload summaries | stderr (`eprintln!`, about 500 places) | whatever the operator's log keeps |

Usual job times (`job_times`) and the sentences for why something waits (waiting.rs) are on the
branch of mf-pg06.8, not on main. A planned insights page (mf-pg06) shows causes per run, per day
and per repo.

**Run history can be recovered, but nothing indexes it.** The history of `refs/notes/ci` holds each
run's result, waits, times, node and warm hit, passes included (`note_versions` in ci_causes.rs
reads it). For mf's own repo it starts on 25 Dec 01:09, in a clone and in the live causes (tried);
another repository's causes reach 27 Nov (mf's repository was set up anew on the 25th). The annotations history here has 3 versions, the first on
26 Dec. Peak memory is only in job logs. Nothing promises to keep any of it.

**Only the operator can read mf's log**, so how often its lines come is unknown here. Usual job times
and why something waits are still on the branch of mf-pg06.8; an insights page is planned (mf-pg06).

### Cases

From 21 to 27 December 2026. "Recorded" means on the day. Readers: *repo* = any token that may read
the repo, *box* = who can run commands where mf runs, *operator* = who reads the server's log.

| # | Case and date | Signal | Recorded on the day? Reader | Right conclusion from it alone? | Suggestion, and its harm if wrong |
|---|---|---|---|---|---|
| 1 | mf-yxfb, 25 Dec, twice: an LFS clean-up held the database lock for minutes; pushes and publishes failed | count of "database is locked"; longest lock hold | text in the log only (266 lines in one run). Operator | With a count and the pass's time: that something holds the lock. Which part: no | "Look at what runs 10 min after each start". Harm: a wasted issue |
| 2 | mf-7ljf, 26 Dec: six uploads sent in full got no answer for over 6 min | how long an upload in flight has made no progress (not its age: a large one takes long) | **No.** Only finished uploads are timed | **No.** That the clean-up's lock caused it is likely, not proved | none |
| 3 | mf-6k3t, 25 Dec: a publish failed, the run stayed green, the package was missing (another repository) | main passed, publishes, and no version for that commit | one line in the job log. The versions and the run were on record. Repo | Yes: "not published". Why: only from the log line | "Rerun; check the publish". Harm: low |
| 4 | mf-k72x, noticed 24 Dec: a nightly publish job passed every night, its package had no version | a publishing job passes, its package gets no version | yes, both halves. Repo | Odd: yes. Cause: **no** (since the fix the summary says why) | "This job has never published". Harm: low; a job that publishes only on change would be a false alarm |
| 5 | mf-zz6b, 25 Dec, twice: a push whose CI could not be queued got no run | a head with no run and not queued after 10 min | a line in the push's output. Refs, notes and queue show the gap. Repo | Odd: yes. Cause: no | "Run CI for this head". Harm: low |
| 6 | mf-hvgm, found by reading 26 Dec, never seen live: a rerun never published | as case 3 | as case 3 | as case 3 | as case 3 |
| 7 | mf-bo6c, 25 Dec: a test job that **passed** peaked at 2938 of 3072 MiB | peak memory over 90% of the limit | yes, a line in the job log; `job_memory` keeps only the mean. Repo | **Yes** | "Give the job more memory". Harm: less room for others |
| 8 | mf-g9fu, 24 Dec: the answer to a job claim was lost; a deploy waited | a claimed job that never starts | the job ended as "its runner stopped answering". Repo | Odd: yes. Cause: no (only the runner's own log had it) | "Check the runner". Harm: blames a healthy machine |
| 9 | mf-hg1.1, 24 Dec: mf restarts cut off two runs, about 45 min of box time each | runs ended "interrupted", box minutes lost | **Not surely.** A run queued again gets no `run_causes` row (ci_workers.rs `interrupted_one`); only one that ends as an error does. A started run's requeue is written to its CI note, so is in that history, which no rule reads and which here begins after this case | **Yes**, if recorded: restarts cost runs | "Drain before restart, or adopt the boxes". Harm: slower deploys |
| 10 | mf-axpi, 23 Dec, twice: another process opened the live database and mf crashed | a restart no deploy announced | yes: the owners are told (restart.rs). No count over days. Owners | Crash: yes. Cause: **no**, mf cannot see the host | "Find what else opens the database". Harm: low |
| 11 | 27 Dec, another project: a job had a warm cache, still compiled for 31 of 60 min and timed out; the queue dropped a branch with no fault found in it | far over the usual time although `warm: hit` | times, warm hit and the prune's log line. Repo | Odd: yes. Cause: **no**. Likely (not proved) the cache was cut down (mf-7q9n), and the node was slow | "Look at the cache". Harm: longer limits that hide it |
| 12 | mf-cpww (open), first seen 26 Dec: a few tests fail now and then | the same test fails, then passes, on one commit | **No.** `flaky_tests` counts retries within a run: nextest's (mf's repo sets none) and, on merge queue candidates only, the one rerun of up to 3 failed tests (deploy/ci-tests.sh). Branch and main failures aren't counted, and the list was empty (tried). Names may be in the annotations history, not compared by anything | **No** | none. How often it happens on branches and main is not counted |
| 13 | 27 Dec: a deploy waited 68 s for room (26 Dec: 160 s). A superseded, conflicting branch stays in `mf queue` | waiting time per day; branches nobody moved for N days | yes: `waited_s`, `mf queue` (tried). Repo | A branch is stale: yes. Abandoned or waiting on somebody: no. Waiting for room is normal | "Close this branch"; "more capacity". Harm: lost work; money |
| 14 | mf-c1nm, 26 Dec: some connections to the object store went silent (18 of 476 in 5 min, measured by hand) | store retries and give-ups; age of the last good backup, and of the last upload only while something waits to be sent | **No.** Each request just waited up to 600 s; only finished uploads were timed. Today: a retry line in the log (s3.rs), and `mf backup status` shows the last backup (box) | **No** then. Now, with a count: yes, "the network to the store" | "Check the path to the store". Harm: low |

Cases 1, 3 and 5 are **one cause with three symptoms**. Rules give three findings; seeing that they
are one is where a model helps.

### The six rules proposed for wicket, tried on these cases

| Rule | Fits mf | Where it doesn't |
|---|---|---|
| A: something that should succeed regularly hasn't | 14 (backups), a mirror that stopped | Case 4: the job *did* succeed. A must watch the result (a version), not the job |
| B: the same refusal ten times a day | 1 | Ten is too many for a crash or a lost run (cases 5, 9, 10 happened twice) |
| C: something short has lasted over an hour | stuck publishes | Too long for some: an unqueued head 10 min, a claim 2 min. An upload is limited by time without progress. Each thing needs its own limit |
| D: half as much again, or over a limit | 7, 11, 13 | Waiting times jump from nothing to minutes: needs a floor |
| E: grew for three days, nothing removed | loose objects, package store, warm caches | none of these cases |
| F: much work for little result | 9, 11 | |

mf's cases need two more:

- **G, a promise not kept:** every pushed head gets a run, every main commit that publishes gets
  its version, every claimed job starts. Cases 3, 4, 5, 6, 8. This is the most useful rule here.
- **H, a thing that should never happen, even once:** an unannounced restart, a locked database,
  a failed backup check. Cases 1, 10.

Each rule must leave out what mf knows is waiting (a job for room, a branch for its agent or a
passkey, a run held by a drain), and every finding is worded as a question. Quiet isn't a fault: the
age of the last upload or mirror push counts only while something waits to be sent.

### The smallest useful step: a daily digest

Once a day mf closes a table per component: **component, figure, unit, today, yesterday, a week
ago**. No metrics system, no new service. About 100 figures, kept 400 days. A finding adds **rule,
key (rule + component + subject), first seen** and a state: open, linked to an issue, solved, or
"not a problem" with a reason and a date to look again. Both products use this shape.

| Component | Figures |
|---|---|
| ci | runs by result; runs not passed, by cause; median and worst wait and run time per job; box minutes lost; jobs over 90% of memory |
| queue | merges, drops, hours to merge; branches unmoved for 7 days |
| publish | versions published; publishes owed or missing |
| store | retries and give-ups; age of last good backup and scrub; of last upload and mirror push while something waits |
| server | unannounced restarts; "database is locked"; 503s; heads queued late |
| disk | loose objects, package and LFS bytes, warm cache sizes |

The counts in `store` and `server` cannot be computed from records today.

## 2. One read-only way in

The digest is the one way in: `mf digest [--json]`, `GET /api/ops/digest`, a console page and a
file. No root, SQL, shell or log access.

It needs a **token that reads the digest and nothing else**. Today a token that may read a repo
reads its code, logs and reviews (routes.rs `Need`). A digest is cut to the repos its reader may
read, every field; figures of the whole server go to who may read every repo.

**Never in it:** secrets, tokens, passkeys; prompts, messages, review text, commit messages;
commands; log lines; host names, paths or addresses from requests; the text of errors. An error is
one of mf's own fixed words, or "other". (`mf backup status` prints the store's address today: the
digest takes the age only.)

The digest must be made inside `mf serve`. Nothing else may open mf.db while mf runs
(docs/incidents/2026-12-23-host-reader-sigbus.md).

## 3. The agent

- **In mf, no model:** the figures, rules, findings and states. This works with no agent and no
  wicket; where mf has a wicket gateway, owners are also told (wake.rs).
- **A skill** (`skills/ops/SKILL.md`): read the digest, group findings that share a cause, check them
  against the known patterns, write one message.
- **A list of known patterns**, a file in the repo: symptom in figures, what else to compare, the
  usual fix, its cost and its harm. Cases 1 and 14 above are its first two entries.
- **A manifest** for wicket, and a cron line for everybody else. A **new small run each night**, not
  one that sleeps: its ceiling holds per night, and nothing that misled it stays. **Not started when
  there is no new finding.**

Ceiling per night: 20 model calls, 30,000 tokens written (wicket can enforce both today:
deploy/wicket/health/mf-oncall.yaml sets `llm` limits).

Expected cost, **all guesses**: about 19,000 tokens read per call (the agent's instructions 12,000,
skill and patterns 3,000, digest and findings 3,500), so 80,000 read and 6,000 written a night. A
night with nothing new costs nothing.

## 4. Safety

- **Everything it reads is untrusted.** Job, test and branch names are written by the code under
  test. The digest has no free text; names are cut and limited in characters, and treated as data.
- **Reach:** the digest file, its model, one message to one receiver. No mf token, no repo.
- **It changes nothing:** no marking, issues, reruns, drains or merges. Its message is a suggestion;
  its reader must not run commands out of it.

## 5. Noise

- One finding once, under its key. Told again only when new, twice as bad, or back after a week.
- At most five a day, worst first. The rest stay on the page.
- A finding **linked to an open issue** is quiet until the issue closes; if it is still there a week
  later, say so once.
- **"Not a problem"** needs a reason and a date to look again. It stays counted.
- Measure the **share taken**: findings linked or solved, out of findings told, per rule per month.
  A rule under one in three is turned off or changed (guess).

## 6. What it sits beside

- **mf-health** (every minute) answers "is it broken now?" and wakes **mf-oncall**. Keep both; the
  digest answers "what is getting worse?" and counts mf-health's alerts. Both are tied to one
  installation, so they are not what ships.
- **mf-pg06 insights:** the same figures. Build one page, not two. Its `job_times` and waiting.rs
  give "usual time" and "waiting on purpose".
- **wicket's alerts** stay wicket's. **Coordinators** receive the message, hold the issues and decide.

## 7. One agent or two

**Two, one per product**, joined at whoever receives both messages: mf must run without wicket, and
wicket without mf.

## What to build first

| # | In mf | Size (1 small, 3 large) |
|---|---|---|
| 1 | A table of every run, passes too, filled at each run's end and once from the notes history; add peak memory and failed test names (includes mf-ediz) | 2 |
| 2 | Count mf's own errors by a fixed word, per day: locked database, store retries and give-ups, unannounced restart, late-queued head, failed publish; age of last good backup, and of upload and mirror push while something waits | 2 |
| 3 | `mf digest`: daily close, API, text and `--json`, cut by grants, a digest-only token | 2 |
| 4 | Rules G, H, D first; findings with key and state; notice to owners | 2 |
| 5 | The page, together with mf-pg06's insights | 1 |
| 6 | Per-test history on main (fails, then passes) on top of 1 | 1 |
| 7 | Skill, pattern list, manifest; only after the trial | 1 |

**Needed from wicket:** a scheduled new agent run with a file as input that reaches only its model
and sends one message (what exists today is not checked); a documented, fixed list of its refusal and
end words; and the same digest shape for its own figures.

## The trial: three nights by hand

No code in mf. One agent session a night, a person's ten minutes to judge.

- **Data:** yesterday, the day before and a week ago: `GET /api/ci/causes`, `mf ci status` of main
  and branch heads, `mf ci log` (case 7's peak is only there), package lists, `mf queue`, the audit
  log and `GET /api/ci/drain`. The operator adds counts from the server's log for the "database is
  locked", "mf: s3:" and "without a deploy" lines.
- **First, a replay** of 25 to 27 December, where CI records begin: apply rules D, F, G and H by hand
  to what is still there (some logs may be gone).
- **Then three live nights:** fill the table, apply the rules, write at most five findings, and mark
  each as true and new, true and known, or false.

**Decided before it starts:**

- Success: the replay finds at least **4 of the 6** noticeable cases from those days (1, 3, 5, 7,
  11, 13; 6 never happened live, and 4, 8 and 10 are from before); over three nights at most **one
  false finding a night**; and at least **one** true finding that somebody turns into an issue.
- Failure: more than **five** false findings in three nights, or nothing anybody acts on.
- Cost: at the guess above, under 100,000 tokens a night, plus the time to collect the figures by
  hand. If collecting takes more than an hour a night, that is an argument for building step 3, not
  against the idea.
