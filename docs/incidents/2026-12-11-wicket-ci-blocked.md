# 2026-12-10 to 2026-12-11: two mf changes blocked wicket's merge queue

**Status:** mf's part is fixed (`7418e731`, live 2026-12-11 08:36). wicket's queue stays blocked
until wicket's lockfile clears four new RustSec advisories (cause 2): wicket's change, in progress
as wk-6ynry.87. No data was lost; only CI results and merge time.

## What happened

Two changes of mine to microforge's CI broke wicket's CI one after the other.

1. **Shared fetches raced the job's packing (mf-3i7, live 2026-12-10 ~12:35).** mf-3i7 lets the
   jobs of a run share one fetched-crates archive, hard-linked into each job's box directory. When
   one job packs its box directory (`tar -c`) while a sibling links or unlinks the same archive,
   the shared inode's change time moves and tar fails: "packing the job: tar: ./.mf-fetched.tar:
   file changed as we read it". No byte changed. The merge queue dropped the candidate.
2. **A fresh advisory database failed cargo deny (the CI image switch, live 2026-12-11 08:08).**
   I switched CI to an image rebuilt with git-lfs (mf-1l2.7). Rebuilding it also refreshed the
   RustSec advisory database it carries, from Dec 3 to Dec 11. Advisories published in between
   (RUSTSEC-2026-0543, -0649, -0650, -0659 in serde_json, and yanked serde, serde_core, serde_derive
   and ecdsa) are in wicket's `Cargo.lock`, so wicket's `ci/checks` (`cargo deny`) fails on every
   run.

## Timeline (UTC)

| When | What |
|---|---|
| 12-10 10:51 | mf-3i7 merges (one fetch per lockfile set, shared by a run's jobs). |
| 12-10 ~12:35 | It deploys. |
| 12-10 12:47 | First packing failure, wicket run 3094. |
| 12-10 21:41 | wicket's last commit on main (b2b5b5dc). |
| 12-10 12:47 to 12-11 06:19 | 105 wicket jobs in 69 runs fail packing (ci/checks 49, ci/clippy 37, tests 14, build 5). mf's and ma's runs had none: their jobs rarely took one archive at the same moment. |
| 12-11 08:08 | My CI image switch goes live (`microforge/ci@sha256:2df039ff…`). |
| 12-11 ~08:15 | Wicket reports the packing failure as wk-gaox4: its queue blocked for about 10 hours. |
| 12-11 08:22 | Fix: each job (and the cache) gets a copy of the archive, not a hard link (`7418e731`), queued first. |
| 12-11 08:36 | The fix is live. By 08:49 seven wicket jobs took shared crates without a packing failure. |
| 12-11 08:30 onwards | wicket's ci/checks fails `cargo deny` on the new advisories (runs 3350, 3356, 3359). |
| 12-11 ~08:50 | I misread run 3350 as a second mf bug: "Cannot mkdir: Read-only file system" lines from unpacking npm's cache onto the image's read-only `/opt/npm-cache`. That noise has been in wicket's logs since Dec 4 and never failed a job. I fixed it anyway (`753202c7`, live 09:10) and told Wicket it was the blocker. |
| 12-11 ~09:00 | Reading 3350 to its end: step 2, `cargo deny`, "advisories FAILED". Wicket told, with the advisories and the fix it needs; it starts wk-6ynry.87 (serde_json ≥ 1.0.157, off the yanked versions). |

## Impact

- wicket: nothing merged from 2026-12-10 ~22:20 (its queue's last merge) until wicket's advisory
  fix lands: link resume's reland, the pi push and the ma vendoring among the candidates dropped.
  Developers' and the reviewer's time spent re-queueing and reading failures.
- microforge and ma: no packing failures; their CI was unaffected.

## Cause

- **The hard link.** I treated a kept fetch archive as immutable, so a hard link seemed as good as
  a copy and cheaper. But tar's "file changed" check compares the inode's change time before and
  after reading, and a link or unlink anywhere moves it. mf-3i7's tests ran jobs one at a time; none
  packed one job while another linked the same archive.
- **The image.** Before switching I checked the new image against mf's whole suite and that
  wicket's dependencies resolve offline, but not wicket's own CI jobs, so `cargo deny` with the new
  advisory database never ran against wicket's lockfile.
- **Slow detection.** A queue drop looks like the candidate's own failure. Nothing told anyone that
  one repo's queue was dropping every candidate on the same mf error, so it ran all night.
- **My misdiagnosis.** I read run 3350's first errors, not how the job ended, and gave Wicket the
  wrong cause for about 20 minutes.

## Fix

- `7418e731` (wk-gaox4): a job's fetched archive, and the cache's, are copies of their own, never
  hard links. A test checks each is its file's only link.
- `753202c7`: when the image's npm cache isn't writable, fetched npm packages go to a cache of the
  job's own (`$HOME/.npm-cache`) and npm is pointed there. Removes the read-only noise, which never
  failed a job.
- The advisories: wicket updates the named crates (wk-6ynry.87) on a branch queued first.

## Follow-ups (filed: mf-cgr, mf-7iv, mf-x9b, mf-1gy)

- **mf-cgr:** an mf-side setup failure (packing the job, its payload, the prelude) is mf's own: the
  job runs again once, and a queue candidate is never dropped on one.
- **mf-7iv:** when one repo's queue drops several candidates in a row on the same failure line, mf
  tells its watchers and the owner, with the line and the runs.
- **mf-x9b:** before pinning a CI image, run every repo's main CI jobs (deny included) in it, or pin
  the advisory database separately, so a refresh is a change a repo can prepare for.
- **mf-1gy:** a test where several jobs of one run take one fetched archive at once and pack, in the
  CI-like box.
