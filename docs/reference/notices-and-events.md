# Branch notices, events and notifications

mf tells a branch's owner about its branch instead of making the owner poll, streams branch events
over a long-lived connection, and can run a command when something needs attention.

## Telling a branch's owner (identities)

mf tells the owner of an `agent/<issue>-…` branch of its CI results, review verdicts and merge. A
principal, an actor as mf's records name it (an agent's name or a person), can be linked to its
identity at another provider. An owner does this:

```sh
mf identity add dev1 wicket spiffe://forge.example.com/agent/dev1
mf identity list
mf identity remove dev1 wicket
```

There is one link per provider. Through `mf identity`, any token may list links, but only an
owner with a person token may add, replace, or remove them.

One provider delivers today: `wicket`. When mf has a message gateway configured, it sends that
principal a `wicket` message, which can wake a sleeping agent. The message body is JSON with
`kind`, `repo`, `branch`, `issue`, `work`, `sha`, and fields for the kind.

Notices that use the owner rule — `ci_finished`, `ci_running`, changes-requested verdicts,
`behind_main`, `merged`, `queue_failed_nearby` and queue notices — pick the owner as the agent in
the branch's latest review request, else the bead's assignee, else whoever pushed it last. With
caller attribution on, `ci_finished`, `ci_running`, changes verdicts, `behind_main`, `merged` and
`queue_failed_nearby` go to the requester's caller, else the pusher's (its session when
`[wake] sessions = true`, else its agent), before that rule; see
[Credentials](credentials.md#who-is-calling-wicket-caller). Queue notices go to the agent that
queued the branch, the branch's owner and, on a drop, its reviewer, through their linked
identities; they do not use caller attribution.

Approval, thread, `change_request_note`, `batch_failed` and `queue_held` notices go to the
recorded caller, else the branch's last pusher through a linked identity. They do not fall back to
the review requester or the bead's assignee.

A branch head's CI result goes to its owner once per current head: kind `ci_finished` with
`status`, `run`, the failing `jobs`, the first lines of failure and `mf ci log <run>`. A green
result does not wake a hibernated agent when that head already has its review requested, is set to
queue when green, or is already queued or merged; the skipped notice is logged, and the result
stays in `mf status`. An approval that queues the branch, or queues it when green, likewise skips
a hibernated owner; an approval that does not queue (changes requested, or `--no-queue`) still
tells them. While a job is still running, marked failures send `ci_running` with progress and a
`--job` log command; it is not sent for main, queue candidates or a head that has moved.

A changes-requested verdict goes to the branch's owner with the verdict's first lines and
`mf review show <branch>`: kind `review`, `verdict = "changes"`, `by`, `comments`. Other verdicts
send kind `review` with `verdict` and `by`; an approval that queued the branch is quiet for a
hibernated owner. A review thread that changes sends `review_thread`; a changed note on a changes
request sends `change_request_note`.

When main moves past an approved branch and it now conflicts with main, its owner hears kind
`behind_main`, naming the conflicting files, once per main move. A branch only behind main is
rebased by the merge queue, so it is not messaged. A queued branch, or one waiting for review,
hears the same kind at once when a merge makes it conflict, with `queued` and `caused_by` (the
merged branch and main's new commit), so it can rebase before the queue reaches it: only for a new
conflict, never again while it conflicts on the same files.

Other notices include `merged` when the branch lands, `queue_dropped` and
`queue_requeued` (with `queued_by`, `owner`, `told` and `you`; a drop also tells the branch's
reviewer), `batch_failed`, `queue_failed_nearby`, `queue_held`, `merge_ready`, `needs_passkey`,
`when_green_lapsed`, `scrub_failed` for a failed backup scrub, and `scrub_unfinished` for one that
has not finished in two days. Main failures and recovery are
`main_failed` and `main_green`.

Some notices nobody has to act on while asleep skip a hibernated agent (when the gateway says it
is `hibernated`): the approval notice when it queued the branch or queued it when green, `merged`
when the repo's `.mf/notices.toml` on main sets `quiet_merged_hibernated = true`,
`queue_failed_nearby`, and `batch_failed`. The skip is logged; an awake, not-listed or failed
lookup sends as before, with one log line per receiver saying why (agent state, not listed, or the
failed lookup's cause; a failed lookup is tried once more first). `behind_main` conflicts,
`queue_dropped` and changes-requested verdicts always wake a hibernated owner. A missing,
unreadable or invalid `.mf/notices.toml` means off, logged once; it is a separate file so an older
mf on rollback still reads `.mf/config.toml`.

### Project coordinator

Set `coordinator = "project-coordinator"` in `.mf/coordinator-notices.toml` on
`main` to opt in. Use an mf actor name (letters, digits, `-`, `_` or `.`), not a
provider identity or session. mf reads this file from current main, never from the
merging branch before it lands. It uses only that actor's existing `wicket` link,
which must name a Wicket agent. It does not infer a route, pick a session or fall
back to another provider.

Before enabling notices, the forge owner should explicitly set the intended link
with `mf identity add` and verify it with `mf identity list`. The lookup does not
check who created the link: configured OIDC can establish an absent link for an
eligible authenticated actor.

An absent file means no coordinator notices. An invalid value or unknown key
(including `principal`) disables only coordinator notices and is logged. Older mf
versions without coordinator notices ignore this separate file without changing how
they read repo or developer-notice settings.

If the link is missing or invalid, mf skips the notice without claiming a send
attempt. It checks the link again on each event. The diagnostic is logged at most
once per forge root, repo and actor per process, for the first 256 such keys; this
limit does not affect delivery.

An `agent/*` landing can send one `merged` notice with `repo`, `sha` (the exact landed
commit) and `branch`. This is independent of developer notices, including
`quiet_merged_hibernated`. mf uses the existing Wicket gateway; Wicket still decides
whether it may deliver to that principal. The merge does not wait for the send.

mf records the send attempt in `mf.db` before contacting the gateway. This avoids repeat
attempts across duplicate events or restart, but a crash, refused route or ambiguous reply
can lose the notice. There is no replay or backfill.

The merge notice may also include `checks.state`: `none` (no mf checks planned for a
push to main), `settled`, `outstanding`, or `unknown`. `carried_jobs` lists kept passes,
with `carry_source` of `queue` for queue carry-over or `prior` for other kept results.
A kept pass is not a new execution on the landed SHA. `outstanding_workflows` lists
workflows with checks still planned on main; it does not promise an execution or choose
where it runs. If mf cannot establish what is left, it says `unknown`. The merge notice
does not wait for CI or publication. A branch the queue closes because another one held it
lands at that one's `sha`, and its own notice says `unknown`: the other's has the checks.

Only a notice that announced `outstanding` can get a `checks_settled` follow-up. It
names the same `repo`, `sha`, and `branch`, and gives the exact main CI `checks.run`,
`checks.status`, and verdicts of that run's own jobs in `checks.jobs` (`job`, `status`).
This includes mf jobs dispatched to GitHub; externally imported GitHub runs are not
required checks. Job verdicts do not establish that a deployment or publication happened.
An eligible run concluded after a restart counts too, and a manual main run may supply
the exact SHA's result. A newer commit's result never stands in for this SHA, even in the
same queue batch. Superseded, replaced, or incomplete results may get no follow-up.

The merge claim records whether it announced outstanding work, and a separate claim
prevents a second follow-up attempt. Older claims do not qualify. Both notices are best
effort: a crash, refusal, or ambiguous reply can lose an attempt, and a restart does not
replay notices. Publication still held or owed does not count as settled.

### Reviewers

A repo's `.mf/config.toml` may name `reviewers` (actors). It says whose verdict counts: their
approve or changes verdicts count as review (an owner's does too), an approval from one queues the
branch when its CI passes, and the first verdict from one of them records the branch's reviewer.
It does not name who is woken.

A review request notice goes to the branch's recorded reviewer — the caller who gave its first
verdict as one of the repo's `reviewers`, when caller attribution is on — in its session when
`[wake] sessions = true` (else its agent), and to each actor in `[wake] owners`. No
standing reviewer in `reviewers` hears a request. Before any verdict, only `[wake] owners` are
told. The message is kind `review_requested`, with `repo`, `branch`, `issue`, `sha`, the head's
`ci` state and `requested_at`, the request's time. In a repo with `reviewers`, a head whose CI
passes and that has no verdict is requested by itself, once per head, with the head commit's
message as the request's notes; a draft branch (`mf review draft <branch>`) opts out until
`mf review request` or a new head. `mf review request -m` on a head already requested only updates
its notes, with no second notice.

### Automatic reviewers

Off by default. For a forge running CI through a wicket gateway, `auto_reviewer_count` in main's
`.mf/config.toml` sets the number of automatic reviewers that may run at once in that repo. If no
repo has a positive count when `mf serve` starts, enabling the first one takes a server restart.
A repo also needs a `reviewers` list and a valid wicket manifest at `.mf/reviewer.yaml` on main.
The verdict is recorded under the first reviewer name, with the wicket run named in the report.

A developer's review request and a green head are both required, in either order. Use
`mf review request --own-reviewer` if you already have a reviewer. Kept-home branches and changes
matching main's `auto_reviewer_page_globs` do not start one. `mf queue` shows when a request is
waiting for a place and why. Lack of room does not use an attempt; after two attempts without a
verdict, ask for a review another way.

Branch code can try to talk the reviewer into approving it. The reviewer has no forge credential,
can give a verdict only for the pinned head, and cannot substitute for a passkey on protected files.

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

## Notifications

When an agent requests review (`review_requested`), CI fails on a branch that is up for review
(`ci_failed`), a repo's merge queue keeps dropping candidates on the same failure line
(`queue_stuck`) or holds while main fails as its batch did (`queue_held`), a mirror push succeeds
after a failure or a failure streak starts (`mirror_ok`, `mirror_failed`), or a backup scrub fails
(`scrub_failed`) or has not finished in two days (`scrub_unfinished`), `mf` runs the command in `MF_ROOT/notify.toml` with the message on stdin and
`MF_EVENT`, `MF_REPO`, `MF_REF` and `MF_ISSUE` in its environment:

```toml
command = ["curl", "-fsS", "-H", "Title: microforge", "-d", "@-", "https://ntfy.sh/<your-topic>"]
```

Delivery is best-effort and does not hold up a request: the command gets at most 15 s, is killed
if it runs longer, and a failed or timed-out command or an unreadable file is logged. The
`scrub_failed` and `scrub_unfinished` notifications are waited for (at most 15 s), since `mf backup scrub` can exit at
once. A missing file or an empty command means off.
