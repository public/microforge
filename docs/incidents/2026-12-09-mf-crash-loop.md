# 2026-12-06 to 2026-12-09: mf serve crashed with SIGBUS, and backups stopped

**Status:** resolved 2026-12-09 19:15. The fix (`agent/mf-backup-scratch-on-volume`) merged at 18:36
and was live at 19:09; the first backup since Dec 5 (221 MB) was uploaded at 19:15, its scratch
copy cleaned up, and mf serve has not crashed since.

> **See also:** [2026-12-23](2026-12-23-host-reader-sigbus.md), the same SIGBUS from another
> cause: a host process opened mf.db while mf ran. Nothing on the host may open mf.db while mf runs.

## What happened

mf serve's box (wicket zone `mf`) has 2 GB of memory, and its `/tmp` is a tmpfs inside that
allowance. mf's daily backup (`deploy/backup.sh`, run by mf serve) built its copy in `mktemp -d`,
which in the box is that `/tmp`: a bundle of every repo (wicket's alone is about 970 MB) plus every
CI log (426 MB). That no longer fits. The copy fails with "No space left on device", and while
`/tmp` is full, mf serve itself can't get memory; under gVisor that kills the process with signal 7
(SIGBUS) rather than an out-of-memory kill.

A failed backup isn't stamped as done, so mf serve tries again every 5 minutes. Each try fills
`/tmp` again for a while, and any try that coincides with mf needing memory takes it down. systemd
then restarts it, CI's interrupted runs are queued again (some dropped from the merge queue), and the
next try starts the cycle again.

## Timeline (UTC)

| When | What |
|---|---|
| Dec 5 22:48 | The last successful backup (`backups/last-uploaded`). |
| Dec 6 17:58, 19:58, 20:08 | mf serve crashes with SIGBUS (wicket `run.exit_cause`). The backup wasn't due yet; these were memory exhaustion without it, on a day of heavy CI. Not investigated at the time: the restarts were taken for deploys. |
| Dec 6 22:48 | The backup is due; every try since has failed. |
| Dec 9 08:40, 10:59, 11:01 | SIGBUS crashes, between deploys, again taken for deploys. |
| Dec 9 17:29, 17:42, 17:48 | Three crashes in 20 minutes. The 17:48 one interrupted 9 CI runs; mf-gc2 and mf-j9m were dropped from the queue as "interrupted". |
| Dec 9 ~17:50 | Found: the merge queue's "the server stopped during this run", then systemd's restart counter, wicket's `crashed: signal 7 (SIGBUS)`, and mf's stderr ("mf backup: … No space left on device"). |
| Dec 9 17:52 | Fix written and tested; queued first. Stopping the retries by hand (marking the backup done) was not possible from the agent session or for Alex at the time. |
| Dec 9 18:12 | Another crash. |
| Dec 9 18:36 | Fix merged (its own CI run got through between crashes). |
| Dec 9 19:09 | Fix live (deploy). |
| Dec 9 19:15 | First successful backup since Dec 5, uploaded to B2. |

## Impact

- **10 crashes** of mf serve with SIGBUS from Dec 6 17:58 to Dec 9 18:12. Each one dropped every
  CI run in progress (queued again by restart recovery; the merge queue dropped three entries as
  "interrupted") and made the forge unreachable for about 15 s.
- **No backup for four days** (Dec 5 22:48 to Dec 9 19:15). Nothing was lost: the data root
  is intact on home1's kept volume. But a loss of that volume in that window would have lost four
  days of repos, reviews and audit, and mf.db.
- Several crashes were taken for deploys and nobody looked, for three days.

## Cause

1. The backup's scratch copy was in `$TMPDIR`, which inside mf's box is a small tmpfs counted
   against the box's 2 GB. It fit when the data was small; it stopped fitting as wicket's repo and
   the CI logs grew.
2. A failed backup is retried every 5 minutes, indefinitely, with nothing but a line on stderr.
3. mf serve's restarts look the same in systemd whether a deploy or a crash caused them, and
   nothing reports a crash or a missed backup to anyone.

## Fix

`deploy/backup.sh` now makes its copy in a hidden directory beside the tarballs, on the data volume
(134 GB free), and removes it afterwards. The upload and the keep-newest cleanup ignore it. Tested
with `TMPDIR` pointing nowhere: the tarball is made and nothing is left behind.

## Follow-ups (filed: mf-5y9, mf-zow, mf-2xh, mf-ni4)

- Tell the owner when a backup fails, and when none has succeeded for more than a day, the way a red
  main is told (through wicket messages).
- Tell the owner when mf serve restarts other than for a deploy (wicket's `run.exit_cause` says
  "crashed: …").
- Build the backup tarball without copying everything first (stream the bundles and logs into tar),
  so it needs no scratch space at all.
- Look at mf's own box memory (2 GB) against what mf serve uses on a busy day: the Dec 6 crashes
  happened before the backup was due.
