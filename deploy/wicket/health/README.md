# mf's health watcher and on-call agent

Alex, 2026-12-12: mf stalled three times in two days and each time a person noticed. This watches
mf from outside it and wakes an agent when something is wrong.

- `mf-health`: run every minute by `mf-health.timer` on mf's host, as the operator user. It checks
  that mf answers and answers in under 5 s; that CI moves (when a run has no box, a new CI box has
  started in the last 10 minutes: it watches box *starts* by id, so one long job can't hide a stall);
  and that no merge queue's batch has waited 15 minutes for a CI slot. After 3 failed checks in a
  row it wakes the `mf-oncall` agent with what it saw, once, and once more when the checks pass
  again. State and a log: `~/.local/state/mf-health/`.
- `mf-oncall.yaml`: the wicket agent it wakes (pi, read-only on mf's API). It confirms the problem,
  sends its operator a diagnosis of at most 15 lines, and hibernates. It is woken by its agent id
  (`wicket session <agt_…>`), which stays the same across wakes: set it in `mf-health` after the
  agent's first run.
- `test-mf-health.sh`: replays the 2026-12-12 outages (a stall behind one long job, a queue batch
  waiting 48 minutes for a slot, mf down, mf slow) and the quiet cases (busy but moving, idle, one
  long job) through canned inputs.

Install:

    install -m 755 mf-health ~/.local/bin/
    cp mf-health.service mf-health.timer ~/.config/systemd/user/
    systemctl --user daemon-reload && systemctl --user enable --now mf-health.timer
    sg wicket-operators -c 'wicket run mf-oncall.yaml'   # once; note its agt_ id

## What its token sees (mf-3z5b)

`mf-health` calls `mf ci drain --status` (GET `/api/ci/drain`) with `~/.config/microforge/agent-token`.
mf shows that view by the token's grants: runs of the repos it may read, and no repo-less jobs
unless it reads every repo (or is a person owner's). The check only needs mf to answer with its
"run(s) still going" line, which any token gets, so a narrower token doesn't make it fail; but the
counts it prints cover only the repos in `MF_HEALTH_REPOS` (microforge, wicket) if the token holds
read grants on exactly those. Give it a read grant on each, or on `*`, for the whole count.
