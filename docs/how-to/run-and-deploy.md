# Run, configure and deploy mf

For whoever runs mf: starting a server and making its tokens, its config, the builds and signed
releases it serves to installations, and keeping a deployed server on `main`. The commands an
agent or person uses every day are in [the manual](../manual.md).

## Run it

```sh
cargo build --release
MF=target/release/mf
$MF token add --root ~/.microforge --user alex --new-person --role owner   # prints a token once; --role owner lets it enrol a passkey; --new-person makes alex one of mf's people (mf person list --root)
$MF token add --root ~/.microforge --user alex --agent claude   # records name claude, acting for alex
$MF token add --root ~/.microforge --user alex --repos wicket --expires 7d   # one repo, a week
$MF token list --root ~/.microforge        # ids, people, repos, expiry; never the tokens
$MF token revoke --root ~/.microforge 3f2a9c01   # by id; ends it at once
$MF config example --for host > ~/.microforge/mf.toml   # once: mf serve wants a config; see Configure it
$MF serve --root ~/.microforge             # as its mf.toml says
```

`mf token list` also says when each token was last used. A week before a token that was used in
the last 30 days expires, mf asks its person to keep it 90 more days, with a passkey (turning on
`[web]` and enrolling: [Web pages and passkeys](web-pages.md)), and tells them at their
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
mf token add --agent builder --repos wicket --expires 30d | sudo wicket secret set --hosts forge.example.com mf-builder
mf token list                                # your person's tokens
mf token revoke 3f2a9c01
```

## Configure it

The server's config is `MF_ROOT/mf.toml` (or `mf serve --config FILE`): `[serve]` (where it
listens, optional TLS, and caps on what it takes on: requests at once, push size, tokens per
person and mints per hour, and how long a client may take: `header_timeout_s` to send a
request's headers, `io_timeout_s` for a body to stall either way) and `[ci]` (sandbox, jobs at
once, timeouts, env, profiles). `[serve]`'s caps have built-in defaults, and mf serve refuses to
start without the file. At most six git fetches are served at once: clones and fetches over
HTTP, and the fetches CI's boxes make through the job feed (a checkout's missing blobs and
`[ci.spawn.git_reads]`). Neither HTTP nor the feed holds more than four of them, so each always
has two, and one job's box has at most two (its two kinds counted together). A clone over HTTP
waits up to `io_timeout_s` for a place and then gets 503 with `Retry-After`, while pushes, the web
pages and the API are not held up; it has no limit on its total time. A box's fetch, `git_reads`
ones included, waits up to 10 minutes and then gets the 503, is stopped after 5 minutes of running,
and ends with its box. Each runs with one pack thread and a 16 MiB delta base cache. `mf config example --for host|box` prints a complete one; `mf config check
--config FILE` checks one. A data root from before mf.toml gets one written once, by its first
`mf serve --listen ADDR`, from its `ci.toml` and that address, with the values that server ran
with spelled out; `ci.toml` becomes `ci.toml.migrated`.

## Builds for installations

What an installation that updates itself from the forge asks (any token):

```sh
mf commit 1a2b3c4d                    # full id, on main?, commits behind main's head
mf commit 1a2b3c4d --since 0f9e8d7c   # ...and does it descend from that commit?
mf package list builds                # versions, newest first
mf package download builds <version> <file> -o here   # checked against its sha256
mf update [--version <sha>] [--allow-unsigned]
                                      # replace this mf with the newest mf-main build (or that version)
```

`mf update` checks the downloaded `mf` against the sha256 the package states and verifies its
`mf.sig` against the release key pinned in this binary (`deploy/release-signing.pub`, the same
key `deploy/verify-release.sh` uses), requiring the signature's claims to name repo `microforge`,
ref `refs/heads/main`, environment `mf-ci` and commit equal to the version being installed. A
version with no `mf.sig` is refused, saying what is missing, that nothing was changed and to pass
`--allow-unsigned` to install it anyway; that flag applies to that one call only and checks just
the package's sha256, and the install says it is unsigned. A signature that is present and wrong,
or a differing claim, is always refused before the file replaces anything, with the flag too. It
writes over the running binary when a temp file beside it can be made and persisted (else into
`$MF_BIN_DIR`, default `/workspace/bin`), prints the path, and for a fallback says to put it first
on `PATH`.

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
(see [Back up and restore](back-up-and-restore.md#ci-logs)).
Without it nothing is removed, and
[nothing is on a time mf can't confirm](repo-upkeep.md#nothing-is-removed-by-age-on-an-unconfirmed-time).

## Signed releases

A job may say what it publishes, and mf signs it (mf-22u) with a CI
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

## Signed mf CLI for a cloud session

`deploy/cloud/setup.sh` is the setup script (mf-smm) for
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
`[release]` key (wherever the server reads it from, such as a vault secret) and replace the pinned public key in both
`deploy/release-signing.pub` and the `EOF_RELEASE_PUBKEY` heredoc of `deploy/cloud/setup.sh`
(they are two copies; keep them identical) before the server signs with the new key. Existing
copies of the setup script pin the old key and will refuse builds signed by the new one until
updated; an unsigned or differently signed build is always refused.

## Deploy

One way to keep a server on `main`: a host install under systemd (a server in a wicket box is
at the end).

`deploy/mf.service` is the systemd user unit, for the user that owns `MF_ROOT` (for example a
`forge` user of its own, with lingering on). `deploy/deploy.sh` builds `main` from the forge (only if its CI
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
[deploy/wicket/README.md](../../deploy/wicket/README.md).
