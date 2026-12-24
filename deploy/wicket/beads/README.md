# The shared Beads server, in wicket (mf-7b2.6)

One `dolt sql-server` that every agent's `bd` talks to, so a claim is one transaction: two agents
can't both take an issue (before the shared server, each clone had its own embedded Dolt, so they
could, between a pull and a push). It runs as a wicket program on home1, its data on a kept volume.

Once:

1. `deploy/wicket/beads/build.sh` (puts dolt in program/: the version and sha256 `dolt.lock`
   pins, from mf's package `dolt` through `fetch-dolt.sh`, or `build.sh <dolt>` for a file you
   have, checked the same; pin the digest it prints in beads.yaml). See "dolt" below.
2. As root: the clients' password and the dump-upload token (both made by the agent user, 0600):

       sudo sh -c 'wicket secret set --hosts home1.local beads-dolt-password < ~agent/.config/beads/password'
       sudo sh -c 'wicket secret set --hosts home1.local mf-beads-sync < ~agent/.config/microforge/beads-sync-token'

3. Install and start it (as the agent user):
   `cp deploy/wicket/beads/beads-wicket.service ~/.config/systemd/user/`, put beads.yaml and
   program/ in ~/.local/share/microforge/beads/, `systemctl --user enable --now beads-wicket`.
4. Approve its public name once: `wicket names list`, then `wicket names approve <n-…>`.

It serves one database per `--db <repo>` in beads.yaml's command (microforge, wicket, ma,
footprint, ducat, pen and oval), each named after its repo. Each database must already be on the
kept volume (`/volumes/beads/<repo>`): restored from a backup dump with `deploy/restore-beads.sh` or
moved from a clone's Dolt directory. Since mf-8i1.2 `beads-start` no longer clones, pulls or
pushes mf's git refs (there is no `refs/dolt` sync); the nightly logical dumps below are its
backup. The `mf-beads-sync` token now only authenticates those dump uploads; it must reach every
repo listed, and so must the zone.

bd's HTTP API (`bd serve`, wk-6ynry.11) runs beside the server for each `--serve <db>=<port>`
(wicket on 8090, microforge on 8091), under the internal name `bd-<db>`: a box in a zone that
`accept_from` lists (mf-dev, wicket-dev, wicket-review) reaches it with
`connect(name: "bd-wicket.beads")`, then `http://bd-wicket.beads.wicket.internal:8090/v0/...`.
It has no login of its own (loopback): who may connect is accept_from alone.

From outside wicket (mf-z75), `--front 8443` runs program/beads-front.js: one HTTPS port, under the
standing public name `beads-https`, with the server's TLS certificate, that sends `/<db>/...` to
that database's `bd serve`. Every request needs `Authorization: Bearer <token>`; the tokens are the
vault secret `beads-http-tokens`, one `client token` per line, or `client token db,db` for a token
only those databases take (the wicket cloud developers' is `wicket` only), re-read when it changes, kept on
home1 in ~/.config/beads/http-tokens (0600). A client connects with
`bd connect https://home1.local:<port>/<db> --ca-file ~/.config/beads/tls/ca.pem`, its token as
`password` under `[home1.local:<port>]` in ~/.config/beads/credentials.

bd is 1.4.0 everywhere that opens these databases: home1's /usr/local/bin/bd,
the box's program/bd, and agents' boxes (prepare.sh copies home1's). bd 1.3.x is locked out of
them. A bd 1.4 workspace confirms the server once with `BEADS_DOLT_SERVER_HOST=home1.local` in its
environment (pinned in ~/.config/beads/trusted-endpoints.json).

To add a repo whose Beads starts here (footprint, mf-pko): put its database on the kept volume
(for a new repo, `bd init --prefix <p>` in a clone and copy the Dolt directory to
`/volumes/beads/<repo>`; or restore it from a dump with `deploy/restore-beads.sh`). For the HTTPS
front to serve it, it also needs `--serve <repo>=<port>` and `--project-id <repo>=<id>`
(2026-12-12: pen had only `--db` and the front said 404). Each `--serve` also asks for an internal
name `bd-<db>`, but a workload holds at most 3, so the fourth and later have none (footprint is
served through the HTTPS front only).

To add a repo: add `--db <repo>` and its `/api/repos/<repo>/beads-dump` path to the zone's reach,
re-store `mf-beads-sync` with a token whose `--repos` includes it, and restart. Widening the zone
changes its digest, so the standing public name is approved again (`wicket names` shows the ask).
Then the repo's .beads/metadata.json goes to server mode (`dolt_mode: server`, host home1.local,
port 20001, user beads, its database). Each machine keeps the password in
~/.config/beads/credentials:

    [home1.local:20001]
    password = <beads-dolt-password>

An agent's box connects through a link (its zone listed in `accept_from`).

Stale claims (mf-tj0.5): a claim takes a 5-minute lease, renewed by `bd heartbeat`, which `mf
prime` (each session start and compaction) and every mf command on an issue's branch run. Every
10 minutes the server runs `bd reclaim --older-than 2h` (`RECLAIM_AFTER`) on each database, so an
issue whose session died is back in `bd ready` within about two and a quarter hours, with a
recovery note naming its old holder; a session that's alive keeps its claims. build.sh copies
`bd` into program/ for this; without it the server says so and reclaims nothing.

The dump-upload token (`mf-beads-sync`) expires: renew it before then (`mf token add --agent
beads-sync --repos microforge --expires <...>` and the second command of step 2).

## dolt (mf-j9wr)

dolt is not in the repository (GitHub refuses files over 100 MB; it was 126 MB). `dolt.lock`
names its version and the sha256 of the `bin/dolt` binary of each architecture's release tarball
(amd64 and arm64). `fetch-dolt.sh` gets it from mf's package `dolt` (repo microforge, version as
pinned, files `dolt-linux-amd64` and `dolt-linux-arm64`; the default), from GitHub's release
(`--github`, for a machine without mf such as a GitHub-hosted runner), or from a file
(`--from`, e.g. a backup's `packages/microforge/dolt/<version>/`), and refuses one whose sha256
isn't pinned, writing nothing. `--check <file>` checks one already there.

The dump/restore round trip (`tests/deploy_scripts.rs`, `test-restore.sh`) runs the dolt in `DOLT`
or on PATH and refuses one that isn't pinned. Where there is none it skips, with a `SKIP:` line
naming the test (shown even when it passes), and `MF_REQUIRE_DOLT=1` makes that a failure. Our CI
image as pinned has no dolt (ci-image/Dockerfile installs the same release at the same sha256, from
the next image build), so on our nodes it skips until then; run it yourself with
`DOLT=<the package's file> MF_REQUIRE_DOLT=1`. A GitHub-hosted job fetches dolt first:

    sh deploy/wicket/beads/fetch-dolt.sh --github -o "$RUNNER_TEMP/dolt/dolt"
    echo "DOLT=$RUNNER_TEMP/dolt/dolt" >> "$GITHUB_ENV"
    echo "MF_REQUIRE_DOLT=1" >> "$GITHUB_ENV"

The operator publishes a new version (on home1, with the owner's mf token; then pins the
sha256s in `dolt.lock`, the amd64 one also in `ci-image/Dockerfile`, and rebuilds the CI image):

    v=2.7.7; d=$(mktemp -d) && cd "$d" && mkdir out
    for a in amd64 arm64; do
      curl -fsSLO https://github.com/dolthub/dolt/releases/download/v$v/dolt-linux-$a.tar.gz
      tar -xzf dolt-linux-$a.tar.gz && install -m 0755 dolt-linux-$a/bin/dolt out/dolt-linux-$a
    done
    (cd out && sha256sum dolt-linux-amd64 dolt-linux-arm64 | tee SHA256SUMS)
    mf package upload -R microforge dolt $v out/dolt-linux-amd64 out/dolt-linux-arm64 out/SHA256SUMS
    mf package pin -R microforge dolt $v

Check each tarball against the digest GitHub lists for the release asset first. Pinned, the
version is kept from `[retention]`, and every backup carries it (`packages/microforge/dolt/...`),
so restoring Beads never needs a running mf.

## Nightly database dumps (mf-8i1.1)

The server also makes a logical backup of each `--db` database for mf's signed B2 backups:
at each start and then every 24 hours `program/beads-dump` runs `dolt dump` on every database,
gzips the SQL, and PUTs it to mf at `https://home1.local:20000/api/repos/<db>/beads-dump` with the
injected `mf-beads-sync` token. mf verifies the gzip (refusing a non-gzip body, more than
256× decompressed growth or 8 GiB, or an upload over `[serve] max_push_mib`, and keeping the last
good dump), audits each accepted (`beads_dump_upload`: repo, bytes, sql_bytes, sha256) and rejected
(`beads_dump_rejected`: repo, bytes, error) upload on the repo, stores it as `beads/<db>.sql.gz`
in its data root, and every backup tarball (`deploy/backup.sh`) carries the newest dump of each
database to B2 with the same signed manifest and retention as mf's repos. After three failed dump
nights for a database, `beads-start` logs a loud `ALERT` line naming it. The zone's reach must allow
PUT and each repo's `/api/repos/<repo>/beads-dump` path (already listed in beads.yaml); the
dump-upload token (`mf-beads-sync`) is the same, so adding a repo's Beads database means adding
that path and re-storing the token too.
Deploying the widened reach and new `beads-dump` changes the program/zone digest, so the program
digest is pinned again and the standing public names are approved again (`wicket names`).

`deploy/restore-beads.sh` (published in the backup store beside `restore.sh`; also in this repo)
loads a restored root's `beads/<db>.sql.gz` dumps into a fresh Dolt sql-server and starts a
`bd serve` for each database, each with its own bd workspace on loopback. `deploy/RESTORE.md`
describes the whole backup/restore path and how to verify the restored issue count and comments.
`deploy/wicket/beads/test-restore.sh` runs the round trip against a fixture database with its own
local Dolt servers (never the live Beads server); CI runs it through `tests/deploy_scripts.rs`.
The Beads program directory (`program/`) includes `beads-dump`; copy the updated directory when
deploying the server. Since mf-8i1.2 `beads-start` no longer pulls from or pushes to `refs/dolt`:
these dumps are the server's backup. Deleting `refs/dolt/data` from the forge repos and their gc
is separate from that change.

## The web UI (mf-ufy.2)

b9s web (github.com/vanderheijden86/b9s) replaces Scotty (Alex, 2026-12-05: "I hate Scotty"):
`--b9s <owner email>` in beads.yaml's command runs it on port 3000, under the same public name and
the same edge login. It reads every database over TLS from dolt (b9s.patch adds that; stock b9s
has no TLS) and writes through bd, one project per `--db` (`--projects-root` .bd). Behind the
edge it trusts X-Auth-Request-Email, which oauth2-proxy sets and the edge strips from clients, and
serves only the owner. Build: `B9S_SRC=<checkout> deploy/wicket/beads/build.sh` (Go 1.25). Scotty's
files stay; dropping `--b9s` brings it back.

Bead Me Up, Scotty runs in the same box (`--scotty <host name>` in beads.yaml's command): bd
reaches dolt on 127.0.0.1 with the password the box already has, each `--db` is a project, and its
settings stay on the kept volume (`/volumes/beads/.scotty`) with usage statistics off. Alex,
2026-12-02: one box rather than two, and reached behind the edge's Pocket ID login like
forge.prol.etari.at, since Scotty has no login of its own.

- Build: `SCOTTY_SRC=<a git checkout of github.com/brendan-appstart/bead-me-up-scotty>
  deploy/wicket/beads/build.sh` builds tag v0.4.0 with `scotty.patch` (the Demo project hidden;
  Next.js 16.4.6, since 16.4.1 has advisories and its build refuses to run) standalone into
  program/scotty. It runs on the agent image's node. Upgrades: a new tag, the patch redone
  against it, and a rebuild; Scotty's in-app "Update now" doesn't apply.
- Its public name `scotty` (port 3000) is asked for at each start; approve it once
  (`wicket names list`, `wicket names approve <n-…>`). The edge serves beads.prol.etari.at, behind
  Pocket ID, relayed to that name's port on home1. Scotty answers only `--scotty`'s host name (and
  addresses), so another name that reaches the port gets a refusal, not the UI.

## TLS (mf-7b2.26)

Alex, 2026-12-02: "why dont we just turn TLs on?". dolt serves TLS for home1.local with a
certificate from a small CA of its own, name-constrained to home1.local, localhost, 127.0.0.1 and
192.168.68.62 (so trusting it vouches for nothing else). On home1, as the agent user:
`~/.config/beads/tls/` holds the CA (`ca.pem`, key `ca-key.pem` 0600) and the server's
certificate (`server.pem`, 825 days) and key (`server-key.pem` 0600); build.sh copies the two
public files into program/ (`tls-cert.pem`, `tls-ca.pem`).

- The server's key is a vault secret, as root:
  `sudo sh -c 'wicket secret set beads-dolt-tls-key --hosts home1.local < ~agent/.config/beads/tls/server-key.pem'`.
  beads-start turns TLS on when it's there (and refuses `--require-tls` without it).
- Clients: bd verifies the server by default (Go's TLS against the system's CAs: an unknown CA is
  refused) once TLS is on for it: `"dolt_server_tls": true` in a clone's `.beads/metadata.json`,
  or `BEADS_DOLT_SERVER_TLS=1`. Trust the CA in the system store
  (`/usr/local/share/ca-certificates/beads-dolt-ca.crt`, `update-ca-certificates`) or point Go at
  it with `SSL_CERT_FILE`. A box dials home1.local so the name verifies.
- Once every client speaks TLS, add `--require-tls` to beads.yaml's command: plaintext is refused.
- Renewal: before the server certificate's expiry, sign a new one with the CA (same SANs), store
  the new key in the vault, rebuild and restart. Clients keep trusting the CA.
