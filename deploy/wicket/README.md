# microforge in wicket

mf as a wicket program (mf-7b2.7): `mf serve` in a box, every byte of its state on a kept volume,
published through a standing public name. This is the packaging; how agents' boxes reach it
(mf-7b2.9), its backups (mf-7b2.8), CI from inside wicket and the cutover (mf-7b2.10) are their
own tasks.

| File | What |
|---|---|
| `mf.yaml` | The program: `program/` as its source on an agent image, `MF_ROOT` on the kept volume `mf-data`, one run at a time, on the volume's node. |
| `program/mf.toml` | mf's config in the box (`[serve]` with HTTPS on 443, `[ci]` in child boxes on the CI image), shipped and pinned with the program; `mf-spawn.toml` beside it is the one with CI in child boxes. |
| `program/restore-notes.md` | What the `RESTORE.md` in the backup store says of this installation beyond what `program/mf.toml` does; no secrets. |
| `program/mf-start` | Makes a self-signed certificate for home1.local once (`/volumes/mf/tls/`) and prints its SHA-256; with `--public`, asks for the standing public name `mf` (port 443); then `exec /workspace/mf serve --listen 127.0.0.1:8470 --tls-listen 0.0.0.0:443 …`. Passes `reset-once.toml` to `mf serve`, before it listens; performs `register-once.toml`'s copy beside it (below). |
| `build.sh` | Puts the `mf` mf's CI built for one commit (package `mf-main`, built in the CI image so it links against the box image's glibc) into `program/mf`, checks its sha256, and prints the digest to pin as `program.digest`. When the workflow that built the version (main before the merge in `refs/mf/base/<sha>`, else the commit's own build.yml) declares `sign` for mf, it requires and verifies `mf.sig` against the pinned `deploy/release-signing.pub` (read from that commit: it guards an unsigned or tampered package, not a commit that swaps the pin, so pin changes need review). Older commits keep deploying with just their sha256. |

No image is built: mf is static, so it runs on any agent image (it needs only bash and curl there),
and building it needs no root and no glibc to match. `program.digest` pins the binary.

## Run it

As a wicket operator (`wicket-operators`; approving the name needs root or a passkey):

```sh
deploy/wicket/build.sh main                    # program/mf as CI built main (MF_URL, MF_TOKEN); prints its digest
# put that digest in mf.yaml as program.digest
wicket run deploy/wicket/mf.yaml               # the first run makes the volume (see below)
```

**HTTPS.** Off the box, mf speaks only HTTPS (port 443): plain HTTP stays on the box's loopback,
since every request carries a token. The certificate is self-signed for `home1.local` (and
`mf.prol.etari.at`), made by the first run and kept on the volume, so it stays the same across runs.
Clients trust exactly that certificate: copy `/volumes/mf/tls/cert.pem` out (`mf-start` prints its
SHA-256 at each start), then `MF_CA_FILE=<cert.pem>` for mf and `git config http.sslCAInfo
<cert.pem>` (or `GIT_SSL_CAINFO`) for git. Agents' boxes reach it through egress with an injected
token: the node's `egress-private.json` (wicket wk-4os3u) lists `home1.local` with the
certificate's SHA-256, and their zone's reach names `home1.local`.

**Publishing it.** Change the manifest's command to `[./mf-start, --public]` (the public name
relays port 443 on the node; the installation's `names.public.ports` must include it) and approve
the name once:

```sh
wicket names list                              # mf-start's ask for the public name `mf` (n-…)
wicket names approve <n-…>                     # once; later runs take it up
```

**Placement.** mf runs on the node labelled `publish=true` (home1), beside its kept volume
(`affinity` on `mf-data`), and never twice (`anti_affinity` on zone `mf`): a supervisor that
restarts mf during a wicket update can't start a second one. Spawned CI children inherit neither
rule (wicket wk-3wnq7). `serve.lock` in the data root backs this up.

The installation needs `names.public` in its settings (as for examples/forgejo).

**Its data.** A fresh volume is an empty data root. To move an existing forge in, restore a backup
into the volume before the first serving run (`deploy/restore.sh <tarball> /volumes/mf` in a
one-off box with the volume, or on the node's volume path), then mint agents' tokens over mf's API
from any machine with a token (`mf token add --agent <name> --repos <r> --expires 30d`: no
wider than the token that mints it), and pipe one into wicket's vault for a box to have injected.

## Keep it running, deploy main

mf is a wicket **standing program** (mf-mcc, wicket wk-57mdt): wicket keeps one run of it going and
starts it again when it ends, with `restart: { min_wait: 5s, max_wait: 1m }` from `mf.yaml`; no
systemd unit supervises it. [STANDING-PROGRAM.md](STANDING-PROGRAM.md) has the switch from the old
unit, the commands and the rollback. `deploy.sh` deploys `main` when it moves (home1's main
deploy CI job runs it; there is no retry timer installed, so a deploy that did not finish is
retried by the next main deploy or by hand): it builds the commit as the program (`build.sh`), pins
its digest in a copy of `mf.yaml` under `~/.local/share/microforge/wicket/<commit>/`, runs `wicket program install --node home1` the first time and `wicket program deploy mf <manifest>`
after (the running mf gets SIGTERM, and the new one starts once it has ended), and deploys the
previous commit's manifest again (rollback) if mf doesn't hold its public name and answer
`MF_URL/livez` over HTTPS within two minutes (liveness stays outside the request slots, so a busy server isn't
rolled back; `/healthz` is the health view). Before stopping the running mf, it checks that home1
has room for another box of mf's own size beside it (a one-line `wicket run` probe). If the refusal
says there is no room, it turns CI's drain on with a lease (`mf ci drain --for 300`: no new runs
start and the line offers nothing, while running boxes finish), renews the lease before each probe
(`MF_DEPLOY_ROOM_DRAIN_LEASE_S=300`, `MF_DEPLOY_ROOM_POLL_S=10`, both at least 1), and polls the
probe for up to 30 minutes (`MF_DEPLOY_ROOM_WAIT_S`; each probe is capped by its 180 s timeout and
the time left) as running jobs finish and free room. Once the probe passes it stops the old mf and
deploys; it turns the drain off however it ends. If the deploy is killed outright (SIGKILL, OOM,
reboot) the lease lapses by itself and mf logs that CI goes on. Jobs of the deploy job's own run
wait too: the deploy job is a runner job outside the line, and its run's build/test already passed
before the signed publish. If the bound passes first, or any other probe failure happens, it exits
1 without stopping the old mf and turns the drain off. Thus no box can take mf's room while it
restarts (mf-wjg, 2026-12-12; mf-8o9.4).

**Deploys are grouped (mf-pvjf).** Each restart is a window of 502s for agents and the CI feed (six
on 2026-12-23), so at most one deploy runs per `MF_DEPLOY_WINDOW_S` (1800, 30 minutes; 0 turns the
grouping off) after the last successful one (`$SHARE/wicket/deployed-at`). A deploy job that is
due sooner waits, before it builds or drains anything, and says so in its log: which commit, until
when, and why. While it waits `$SHARE/wicket/next-deploy` holds the same (`sha`, `due` as epoch
seconds, `why`). It re-reads main every `MF_DEPLOY_WAIT_POLL_S` (30): when main has moved on it exits
0 and leaves the deploy to the newer commit's own job (only when that commit's build is published, since its deploy job exists only then; otherwise it deploys its own commit when the window ends and says so), so the newest commit of the window is the one
that deploys. A commit whose message has the trailer line `Deploy: now` (any commit not yet
deployed, up to the one deploying) deploys at once, as does `MF_DEPLOY_NOW=1` on a manual run.
Later (b): once wicket starts the new mf and switches only when it is ready (wicket wk-cn0tq.3),
restart without a gap and drop the window. Tested in `test-deploy-room.sh`, case 14.
`~/.config/microforge/deploy.env` gives it `MF_TOKEN_FILE`, `MF_URL` (`https://home1.local`) and
`MF_CA_FILE` (mf's certificate). The token in `MF_TOKEN_FILE` must be a person's own
owner token (no agent name, not read-only, not `--no-merge`): turning the drain on or off needs one.
`MF_DEPLOY_PREPARE_ONLY=1 deploy.sh` builds and pins a commit's
directory and switches nothing.

```sh
install -m 755 deploy/wicket/deploy.sh ~/.local/share/microforge/wicket/
# Optional five-minute timer where one is wanted (not installed on home1):
# cp deploy/wicket/mf-wicket-deploy.{service,timer} ~/.config/systemd/user/
# systemctl --user enable --now mf-wicket-deploy.timer
```

A restart no longer stops a CI job's box: a job's box survives mf's run (wicket `survive_parent`), mf records it in `mf.db`, and the restarted mf adopts the boxes wicket still runs (mf-vgm; runner jobs keep their own takeover, mf-7b2.27). A box that ended while mf was down, without posting a status, leaves its run queued again as before (`mf ci run` reruns it).

## Never open mf.db from the host while mf runs

mf serve runs under gVisor, whose file locks the host can't see: a host process that opens
`mf.db` (even `sqlite3 -readonly`) finds it unlocked, resets `mf.db-shm` under the running mf, and
mf dies with SIGBUS (twice on 23 Dec, from a host poll:
[the incident](../../docs/incidents/2026-12-23-host-reader-sigbus.md), mf-axpi). Ask mf instead
(its commands and API), or open a copy made inside its box (`mf db snapshot OUT`, or a backup's).
`mf db snapshot` refuses to run outside mf's box while mf is live.

## Who hears of mf's own trouble

`program/mf.toml`'s `[wake] owners = ["alex"]` (mf-qiix; Alex alone) names who mf tells of a failed
backup (and the first one that works again), a restart that was no deploy, a branch that needs a
passkey, and every review request (mf-8xx.7). An owner is told only through their linked wicket
identity, kept in mf.db, so link it once on the running mf (needs an owner token; the principal is
Alex's wicket identity, `wicket principals` / `whoami` show its `spiffe://…` form):

```sh
mf identity add alex wicket spiffe://<trust domain>/t/<tenant>/z/<zone>/a/<agent>
mf identity list        # alex  wicket  spiffe://…
```

Until then mf only logs "nobody to tell". Dry run of a failed-backup notice: with the identity
linked, `[backup]` pointed at an unreachable store makes the next attempt send `backup_failed` to
Alex; the unit test `the_deployed_mf_toml_names_alex_and_a_failed_backup_reaches_him` (src/wake.rs)
loads this very mf.toml and checks it.

## Making a read-only copy

Nobody has a shell in mf's box, so a [read-only copy](../../docs/how-to/keep-a-read-only-copy.md) of a
repository mf holds is asked for by a file, `program/register-once.toml`, shipped with the program.
No file: nothing happens. **No command undoes a registration**, so merge the file only once its
refs list is agreed.

```toml
name = "demo-2024"           # the archive to make
source = "demo"              # the repository in the data root to copy
owner = "person:sam"         # must be in `mf person list`
readers = ["agent:demo-reader"]
refs_sha256 = "..."          # of `git for-each-ref --format='%(objectname) %(refname)'`,
refs = 123                   # without refs/notes/mf-tmp/*, and its number of lines
audit = "..."                # the commit of refs/mf/audit in that list
report = "demo-tools"        # a third repository, whose audit log gets the result
```

mf refuses a wrong person name but accepts any agent name, and nothing changes an archive's readers afterwards: before you merge, check each `agent:` name against that agent's token or identity (`mf token list`, `mf identity list`; see [Register one](../../docs/how-to/keep-a-read-only-copy.md#register-one)).

Before you merge it, stop everything that writes to the source: pushes, CI, merge queue and reviews,
and also what isn't a push, such as tags and releases made through the API and branches archived,
restored or deleted by hand. Nothing writes to it from before the list is taken until [both
checks](#comparing-the-archive-with-the-agreed-list) have passed and its history has been replaced.
Deploy when CI and
the queue are empty and away from the daily backup: the step needs room in mf's box. A `schedule:`
workflow on the source's main writes a CI note even then, so none may fire until the step is done.
Take the list from the running mf: a new version may add a ref of its own to a repository when it
starts. Take it after an upkeep pass that followed the last merge, so no landed branch still waits to
be archived, and check `mf audit verify` on a mirror clone of the source. Once the source is stopped,
note the commit of its audit log (`FROZEN` [below](#comparing-the-archive-with-the-agreed-list)):

```sh
git ls-remote --refs "$MF_URL/git/demo.git" refs/mf/audit
```

Check too that the source **isn't listed in the live `program/github.toml`**. For each repository
listed there mf imports GitHub's runs every 15 minutes, stopped or not, and writes them into
`refs/notes/ci-github`: a ref that moves after the list is taken, which fails the step. Unlisting
it needs a person's approval and a deploy, before the list is taken.

One ref may move after the list is taken: `refs/mf/audit`, because mf adds to that log by itself
(each upkeep pass, and `mf ci drain`, which a deploy may run). It must still hold the `audit` commit
in its history, with the log of that commit unchanged at the start of the new one. The archive keeps
the log as copied, so its refs' sha256 then differs from the agreed `refs_sha256`, by this ref only.

The source also needs `refs/heads/main` and no Git LFS pointers: registering refuses it otherwise, at
step `register`, without saying why. Check both beforehand.

At each start `mf-start` runs `mf repo register-once` beside the serving mf, once it answers:

1. It waits until 700 MiB of the box's memory are free (page cache the kernel can drop counts,
   shared memory doesn't), at most 15 minutes, before the copy and again before registering.
2. It copies the source into `register-once/` in the data root with a local `git clone --mirror`.
   That hard links the object files, which is lighter on the server than fetching them; if the
   source is repacked meanwhile the clone can fail, and it is tried three times. Registering fetches
   and checks the copy again, so a bad copy registers nothing. The refs compared are the copy's.
3. It runs what `mf repo register-archive` does, then `mf repo check-archives`, and removes the copy.

It does this at most once per version of the file. **After a failure, or a restart that killed it, it
does not try again until the file changes** (a changed comment is enough). Once the archive is
registered, a start only checks it.

### Reading the result

Each change of the result is a line in the audit log of `report`. From anywhere, with a token that
reads that repository:

```sh
mf audit show -R demo-tools --json | jq -c '.lines[] | select(.event == "register_once") | {at, result, step, refs, refs_sha256, audit_commit}'
```

The line carries no archive name, and `report`'s log may have lines from earlier runs: take the
latest `done`, and check that its `at` is from this run.

`result` is `started`, `done` or `failed`; `step` is `start`, `source`, `owner`, `memory`, `copy`,
`refs`, `register` or `check`. On `done`, `refs`, `refs_sha256` and `audit_commit` are those of the
archive as registered: `audit_commit` is the full commit of the source's audit log at the moment of
the copy. Ref names and git's messages are never written, nor printed. No line at
all means it never started: no file, a file that doesn't parse, a `report` repository it can't
write to, or mf took more than about a minute to answer `/livez`.

### Comparing the archive with the agreed list

The commands below read the archive, the source and `report`'s audit log, so use a token that reads
all three, with git set up to use [mf's credential
helper](../../docs/reference/credentials.md#a-git-credential-helper). `AUDIT`, `REFS_SHA256` and
`REFS` are the switch file's `audit`, `refs_sha256` and `refs`:

```sh
git ls-remote --refs "$MF_URL/git/demo-2024.git" | tr '\t' ' ' |
  sed "s|^.* refs/mf/audit\$|$AUDIT refs/mf/audit|" > refs
test "$(sha256sum < refs | cut -d' ' -f1) $(wc -l < refs)" = "$REFS_SHA256 $REFS" &&
  echo "the refs are the agreed ones" || echo "STOP: the refs differ from the agreed list"
```

Then prove the audit log: the archive must hold every entry the source had when it was copied. That
commit is written down by the step itself, as `audit_commit` in the `done` line of `report`'s audit
log ([Reading the result](#reading-the-result)). Whoever checks the archive reads it from there, from
the latest `done` line, as `COPIED`; the line stays, so the check can be repeated later against the
same commit. Right after that line appears, read the source's again, as `AFTER`, with the
`git ls-remote` above.

```sh
# The clone fails, so the check does, if archive.git is left from an earlier try: remove that first.
git clone --quiet --mirror "$MF_URL/git/demo-2024.git" archive.git &&
  test "$(git -C archive.git rev-parse refs/mf/audit)" = "$COPIED" &&
  git -C archive.git merge-base --is-ancestor "$AUDIT" refs/mf/audit &&
  git -C archive.git merge-base --is-ancestor "$FROZEN" refs/mf/audit &&
  mf audit verify --git-dir archive.git &&
  git -C archive.git fetch --quiet "$MF_URL/git/demo.git" refs/mf/audit &&
  git -C archive.git merge-base --is-ancestor refs/mf/audit "$AFTER" &&
  echo "the audit log is complete" || echo "STOP: the audit log check failed"
```

**If either check prints `STOP`, or doesn't print its line, stop: don't go on to replace the source's
history.**

Before you replace the history, have each agent in `readers` read the archive with its own token (`git ls-remote --refs "$MF_URL/git/demo-2024.git"`). If one can't, stop: correct the name and register another archive under a new `name` while the source is still there.

The last three commands show that the archive's log is the source's up to the copy, and that what
the source has beyond it was added later. The fetch brings `AFTER`'s objects and moves no ref of the
clone.

### If a restart killed it

The last line is `started`, with nothing after it until mf is up again. The next start says what
happened, so wait for its line:

- `done` at `check`: the archive was registered before the kill. Nothing more to do.
- `failed` at a step: it was not registered. The copies are removed. Check that the source is still
  as agreed, change a comment in the file and deploy again.
- `failed` at `check`: a repository of that name is registered but is not as the file or its marks
  say. Nothing tries again; find out why first.

When it is `done`, remove the file in a later change.

## Replacing a repository's history

`program/reset-once.toml` replaces one repository by a fresh one holding only what one agreed commit
reaches. `mf-start` passes this optional switch to `mf serve`. The same root lock covers the
transition and the server's startup: nothing serves or runs jobs until recovery and the switch are
done. Each version of the file is considered once.
The old repository is not deleted: it moves to `archive/<repo>-old.git` in the data root, read only,
where mf serves nothing and no backup looks. Only its [read-only copy](#making-a-read-only-copy) is
kept by backups.

```toml
action = "reset"
repo = "demo"
report = "demo-tools"        # a third repository, whose audit log gets the result
archive = "demo-2024"        # the read-only copy, holding what demo has now
old = "..."                  # demo's main now
tip = "..."                  # the commit the new main is at: the same files as old, CI passed
root = "..."                 # the only root of tip
# ci_from = "..."            # optional, only old: see below
# dead_jobs = [1, 2]         # optional: claimed runner jobs, silent over a day and their timeout, which idle passes over
```

The order:

1. Push the prepared branch to the repository and let its CI pass.
2. Ship the history guard's list, every root of the old history, as
   `[history.<repo>] frontier_file` in mf.toml. From that start on, pushes of the old history are
   refused: the start prints `refusing pushes of history from before its rewrite (N frontier
   commits)`. With it, make the [read-only copy](#making-a-read-only-copy).
3. Check the copy, then ship `reset-once.toml` and remove `register-once.toml`. If the new main
   will follow an existing remote again, first check that the remote's current main is an ancestor
   of `tip`. Stop if it isn't. The previous deployment must already use a build that can
   recover this journal and have the same frontier. Reapplying that manifest after a startup
   timeout is not a history rollback: inspect the reset report and main before continuing.

Nothing changes unless all of this holds, and otherwise the line says at which `step` it stopped:
main is at `old` (`main`); `root` is the only root of `tip`, and `tip` has `old`'s files (`target`);
CI passed on `tip`, which is still the prepared branch's head (`ci`; with `ci_from` the run on
`tip` only has to have ended, and `old`'s own passing result is written on the new main, its summary
saying so, for checks such as a diff against main that can't run on a branch sharing no history
with it); the archive passes its ref
and Git object integrity checks, and the repository still has its refs, the audit log only longer
(`archive`); nothing of the repository is queued, running, or waiting to merge when green (`idle`);
it is not listed in the server's `github.toml` (`github`); the guard lists exactly the roots of the
old history and the prepared root is not one of them (`frontier`). A scheduled workflow writes a
CI note, which counts as a change: none may fire between the list for the copy and the reset.

Read the result, a `reset_once` line, with `mf audit show -R demo-tools`. The new repository has the
branch's CI note, so main counts as passed without a run; workflows that run only on a push to main
have not run on it. Reviews, other CI notes and mf.db's rows about old branches are gone from it
(the Git records are in the copy and the affected rows are saved in the reset journal); grants,
tokens and packages, with their versions and pins, stay. Every clone has to be made anew.

**Back:** before any merge onto the new main or activation in `github.toml`, set the file to
`action = "back"` (with `repo` and `report`) and empty the guard's list to comments in the same
change. The old repository and its saved bookkeeping return together; the replacement is kept as
`archive/<repo>-new.<operation-id>.git`. The first merge or GitHub activation permanently disarms
rollback, even if main is later moved back to the expected commit or the mapping is removed. A
refused rollback does not let the replacement serve with its guard off: restore the frontier file
before restarting.

The journal in `mf.db` records the intent before either repository is moved, and marks the
bookkeeping complete in the same transaction that changes those rows. Startup resumes an
interrupted transition even without its switch. If the disk and journal disagree, startup stops
instead of exposing either half of the transition. Keep the data root unchanged for repair.

## What it can't do yet

- **Stay up by itself.** Done: wicket restarts the standing program when it ends (at
  `limits.timeout` 720h, a crash, a deploy), within `restart.min_wait`..`max_wait`.
- **CI.** `mf-start` turns it off on a fresh data root (`sandbox = "off"`, from mf-7b2.3):
  `sandbox = "bwrap"` can't nest in a box, and `sandbox = "wicket"` runs `wicket run` on the host.
  From inside a box, mf needs an executor that starts each job's box through the gateway's `spawn`
  tool (mf-7b2.13, with wicket wk-ti49a's `program.max_children`).
- **Reach mf from agents with a token they never hold.** Done: a box whose zone reaches
  `home1.local` and injects `Authorization: Basic {basic:mf}` from a vault secret (an agent token
  minted over the API, mf-0sm) clones and pushes through egress, pinned to mf's certificate.
- **Notify off the box.** Its zone reaches only B2's S3 endpoint (for backups, `[backup]` in
  program/mf.toml): `notify.toml`'s command can't leave it (wicket wk-wk561).
