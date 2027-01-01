# Restoring microforge (mf) from this backup

This file sits at the top of an mf backup store, beside the backups it describes. mf rewrites it at
every backup. It is written for an agent (or a person) starting from nothing but a key that can read
this store, and it ends with a forge that serves every repository it held.

**This store:** endpoint `{{ENDPOINT}}`, region `{{REGION}}`, bucket `{{BUCKET}}`, every key under the prefix
`{{PREFIX}}`. **Last written** {{WRITTEN}} (UTC).

## This installation

Written by the backup from the installation's own config. None of it is a secret.

{{INSTALLATION}}

## What is here

| Key (under `{{PREFIX}}`) | What it is |
|---|---|
| `RESTORE.md` | This guide. |
| `kits/<backup file>/` | This backup's own copies of `RESTORE.md`, `restore.sh`, `restore-beads.sh` and `mf.sha256`, which its signed manifest lists (the top-level copies are rewritten at every backup, so no manifest lists them). They never change, so an older backup still verifies and fetches. |
| `restore.sh` | Rebuilds a data root from a backup tarball (below). |
| `restore-beads.sh` | Loads the Beads database dumps in a restored root (`beads/<repo>.sql.gz`) into a fresh Dolt server and starts `bd serve` for each database. See "Beads databases" below. |
| `tools/mf`, `tools/mf.sha256` | The mf binary that wrote the newest backup: Linux x86-64, glibc (Debian 12 or newer). Its sha256 beside it. Rewritten when it changes, so no manifest lists them. |
| `tools/mf-<sha256>` | The same binary under its own hash, kept for as long as a kept backup's manifest lists it. |
| `mf-backup-<UTC time>.tar.gz` (or `.tar.zst`) | One backup each, the newest last by name. Each holds the repositories' git bundles (`repos/<repo>.bundle` for the weekly full, `repos/<repo>.inc.bundle` for a daily increment on the previous backup, `repos/<repo>.refs` listing every ref exactly, and `repos/<repo>.archived.json`, the mark of an archived, read-only repository), `mf.db` (tokens, CI's records, merge queue, approvals), `users.toml`, `audit.jsonl`, each Beads database's newest dump (`beads/<repo>.sql.gz`: microforge, wicket, ma, footprint, ducat, pen, oval) and - in a manual/host backup - the CI logs. mf serve's own backups are `.tar.zst` (zstd written by mf itself) and keep CI logs out of the tarball; they are separate objects below. A daily needs the chain of its `base` manifests and tarballs back to the weekly full. |
| `mf-backup-<UTC time>.tar.zst.manifest` (or `.tar.gz.manifest`) | Each backup's signed manifest (Ed25519, key {{BACKUP_KEY_ID}}): its `base` (none for a weekly full), the sha256 and size of its tarball, of every package file in the store and the object of every CI log the host still had, and of its `kits/<backup file>/` copies of `RESTORE.md`, `restore.sh`, `restore-beads.sh` and `mf.sha256`, and of `tools/mf-<sha256>`. A package file that went from the store's source stays in the store while a kept backup lists it. Step 2 has its public half. |
| `packages/<repo>/<package>/<version>/<file>` | Every published package file (builds, releases). They never change, so they are kept here once, not in every tarball. |
| `logs/<repo>/<log file>.~<sha256>.zst` | Each finished CI log or `$MF_OUT` file, zstd-compressed by mf and uploaded once (again only if it changed). The sha256 is the object's, so a name used again with other content (run numbers repeat after a restore) gets another object. Objects uploaded by an older mf are `logs/<repo>/<log file>.zst`. If an older mf wrote a manifest (after a rollback), fetch its logs with that backup's own `tools/mf-<sha256>`, as this guide does; that old binary reads both forms. The backup deletes none: the store keeps every log without limit, though the host drops them after `log_days`. A manifest lists the size and sha256 of the logs the host still had, not of older ones; to find an old run, list `logs/<repo>/<run>-`. |

Not in the backup, and how each comes back:

- **The server's config (`mf.toml`)**, unless it sits in the data root (`MF_ROOT/mf.toml`), when
  the tarball has it. Otherwise find it where this installation keeps it ("This installation").
- **Its TLS certificate and key.** Make new ones if the old are gone; clients that pinned the old
  certificate must be given the new one.
- **`github.toml`** (beside the config: which GitHub repository each repo may use), if the
  installation had one. Write it again from "This installation".
- **Secrets** (this store's key, and the files the config names). They live in the installation's
  secret store, never in a backup. Ask whoever runs it.
- **Git LFS objects.** Their canonical copies are in the LFS store, not in a tarball; the cache
  that holds some of them locally is a cache. See "Git LFS" below.
- Caches and working directories (CI's work, fetched crates): rebuilt as CI runs.

## What you need

- A key that can read this store: its key ID and secret. Ask whoever runs this installation.
  **Never print the secret, put it in a command
  line, a commit or a log**: keep it in a file only you can read (`chmod 600`), as below.
- A Linux x86-64 machine with glibc (Debian 12 or newer), `git` (2.39 or newer), `curl` (7.75 or newer),
  `openssl` (1.1.1 or newer), standard coreutils (`sha256sum`, `base64`, `find`), `tar` (gzip or
  zstd tarballs; restore.sh decompresses zstd itself with mf, so no zstd(1) is needed), and free
  disk of about four times the newest tarball's size.
- Put scratch space on a real disk, not a small `/tmp`: `export TMPDIR=$HOME/restore/tmp`.

## 1. Get mf, restore.sh, restore-beads.sh and the store's key into place

```sh
mkdir -p ~/restore/tmp && cd ~/restore && umask 077
export TMPDIR=$HOME/restore/tmp
# The key, in curl's config file and in a file of its own (the secret alone) for mf.
printf 'user = "%s:%s"\n' '<key ID>' '<secret>' > s3.curl      # type the values in; don't echo them elsewhere
printf '%s' '<secret>' > s3.secret
S3='{{ENDPOINT}}/{{BUCKET}}/{{PREFIX}}'
# This backup's own copies (its manifest lists them), so an older {{BACKUP_NAME}} works as well as the newest.
curl -fsS -K s3.curl --aws-sigv4 'aws:amz:{{REGION}}:s3' "${S3}tools/mf-{{MF_SHA}}" -o mf
for f in restore.sh restore-beads.sh; do
  curl -fsS -K s3.curl --aws-sigv4 'aws:amz:{{REGION}}:s3' "${S3}kits/{{BACKUP_NAME}}/$f" -o "$f"
done
curl -fsS -K s3.curl --aws-sigv4 'aws:amz:{{REGION}}:s3' "${S3}{{BACKUP_NAME}}.manifest" -o newest.manifest
# The public key this installation signs backups with. Compare it with a copy from elsewhere if you
# have one (mf's default is deploy/backup-signing.pub in the microforge repository).
cat > backup-signing.pub <<'EOF_PUBKEY'
{{BACKUP_PUBKEY_PEM}}
EOF_PUBKEY
[ "$(openssl pkey -pubin -in backup-signing.pub -outform DER | tail -c 32 | sha256sum | cut -c1-16)" = "{{BACKUP_KEY_ID}}" ] || {
  echo "backup-signing.pub is not the backup key {{BACKUP_KEY_ID}}" >&2; exit 1; }
# Verify newest.manifest's Ed25519 signature over "mf-backup-manifest-v1\0" and its payload.
b64url() { s=$(tr '_-' '/+'); case $(( ${#s} % 4 )) in 2) s="$s==";; 3) s="$s=";; esac; printf '%s' "$s" | base64 -d; }
sed -n 's/^  "payload": "\([^"]*\)".*$/\1/p' newest.manifest | b64url > manifest.payload
sed -n 's/^  "sig": "\([^"]*\)".*$/\1/p' newest.manifest | b64url > manifest.sig
{ printf 'mf-backup-manifest-v1\0'; cat manifest.payload; } > manifest.msg
openssl pkeyutl -verify -pubin -inkey backup-signing.pub -rawin -in manifest.msg -sigfile manifest.sig
# Expected output of the line above: Signature Verified Successfully
# The first 16 hex digits of the key's sha256 are its display key id ({{BACKUP_KEY_ID}}); the full
# 64 hex digits below are --key-fingerprint for another key: {{BACKUP_FINGERPRINT}}
# Check mf, restore.sh and restore-beads.sh against the signed manifest before running any.
want() { grep -o "\"key\":\"{{PREFIX}}$1\",\"size\":[0-9]*,\"sha256\":\"[0-9a-f]*\"" manifest.payload | sed 's/.*"sha256":"\([0-9a-f]*\)".*/\1/'; }
check() { got=$(sha256sum "$1" | cut -d' ' -f1); [ "$got" = "$2" ] || {
  echo "$1: sha256 $got, the signed manifest says $2" >&2; exit 1; }; }
check mf "$(want tools/mf-{{MF_SHA}})"
check restore.sh "$(want kits/{{BACKUP_NAME}}/restore.sh)"
check restore-beads.sh "$(want kits/{{BACKUP_NAME}}/restore-beads.sh)"
chmod 755 mf
./mf --version
# Expected output: the openssl line prints "Signature Verified Successfully", and ./mf --version prints
# e.g. "mf 0.1.0" (any version beginning "mf " means the checked binary runs).
```

If `curl` is older than 7.75 (no `--aws-sigv4`), any S3 client works the same way, e.g.
`aws s3 cp s3://{{BUCKET}}/{{PREFIX}}tools/mf-{{MF_SHA}} mf --endpoint-url {{ENDPOINT}}` with the key in
`AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.

## 2. List the backups and fetch one

mf reads the store from a small config of its own (it needs every `[backup]` field, though `list` and
`fetch` use only `[backup.s3]`):

```sh
cat > fetch.toml <<EOF
[ci]
sandbox = "off"
jobs = 1
timeout_s = 60
[backup]
every_hours = 24
script = "$HOME/restore/unused.sh"
dir = "$HOME/restore/unused"
keep_local = 1
keep = 14
# signing_key_file is optional here: list and fetch don't sign, and fetch checks with the key step 3 names.
[backup.s3]
endpoint = "{{ENDPOINT}}"
bucket = "{{BUCKET}}"
region = "{{REGION}}"
prefix = "{{PREFIX}}"
access_key_id = "<key ID>"
secret_file = "$HOME/restore/s3.secret"
EOF
./mf backup list --root . --config fetch.toml
./mf backup fetch --root . --config fetch.toml --into ~/restore/fetched{{KEY_FLAG}}   # the newest; --name <file> for another
./mf backup fetch --root . --config fetch.toml --into ~/restore/fetched --logs{{KEY_FLAG}}   # later or now, also the CI logs
```

`fetch` downloads the newest manifest and the chain's other manifests, checks their signatures
against the key built into mf, or the one `--key-fingerprint <64 hex digits>` names: the full sha256
of its raw 32-byte public key (this installation's is `{{BACKUP_FINGERPRINT}}`)
and checks each manifest. It then downloads into `~/restore/fetched/`, in stages: the chain's
tarballs, the restore kit, every package file, and last - only with `--logs` - every CI
log object it lists, writing a decompressed copy of each log beside its `.zst` object. It prints one
progress line per stage and runs several package and log downloads at a time (four). Every file
it downloads is checked for its size and sha256, a mismatch refuses the fetch and names what
failed, and a file already in the directory with the right size and sha256 is kept: the same
command resumes an interrupted fetch. Without `--logs`, the summary says how many log objects and
bytes were left out and gives the `mf backup fetch --logs ...` command that adds them later into
the same directory; that command includes `--name <this backup>` so running it later, after a
newer backup appears in the store, still fetches only this backup's logs. A file already there
that does not match the manifest is refused, naming the file and saying to delete it and run the
same command again. Restoring does not need the logs. The manifests are left beside their
tarballs for `restore.sh` and `mf backup chain` to apply the chain.

## 3. Rebuild the data root

`restore.sh` verifies the manifest beside the tarball before extracting and prints that check
result: its signature with the key built into mf (or the one `--key-fingerprint <64 hex digits>`
names), the tarball's size and sha256, its chain's manifests and tarballs, and - when
`<packages-dir>` is given - the size and sha256 of the package files under it, by their paths
below `packages/`, and every fetched CI log present beside the tarball: its signed zstd object
and decompressed copy must match. Logs not fetched (whether `logs/` is absent or only part of
the manifest's logs is there, as an interrupted `--logs` fetch leaves it) are counted as missing
by the check (named up to the first ten when some logs are present, and only the count when none
are), not refused, so a restore works with no logs or with only some of them. It then applies
the chain oldest first (a weekly full, then each daily incremental), sets every repository's
refs from each backup's `repos/<repo>.refs` (so a deleted branch and a forced ref move restore;
a `refs/mf/queue/*` entry whose object is absent is skipped with a warning, any other missing
ref fails restore), removes a repository that a later layer's listing no longer has, copies the
plain CI logs from `~/restore/fetched/logs/` into `<new-root>/logs/` (if any), and fsck's each
repository. For a backup with a manifest it copies only a file F from `~/restore/fetched/logs/`
when its signed object `F.zst` is beside it: that restores the plain logs and a real artifact
named `foo.zst` (whose object is `foo.zst.zst`), and leaves out what an interrupted fetch left
behind (`*.part`, `*.unzst.part`, or an object with no plain copy). `--unverified` copies logs
as before.
A single tarball with no manifest beside it is refused unless `--unverified` is given, for a local
full copy in `MF_BACKUP_DIR` which has no manifest. It refuses a directory that isn't empty, and
installs mf's git hooks in every repository with the `mf` named by `MF_BIN`. The repositories appear
in `<new-root>/repos` only once all are restored, the archived ones have their mark
(`mf-archived.json`) back and `mf.db` is in place. If it stops before that, there is nothing to serve:
start again with an empty directory.

```sh
MF_BIN=$HOME/restore/mf sh restore.sh{{KEY_FLAG}} ~/restore/fetched/{{BACKUP_NAME}} ~/restore/root ~/restore/fetched/packages
```

It prints `restored <n> repo(s) into ...` (about 15 s for 4 repositories and 600 MB) and copies
the newest Beads database dumps to `<new-root>/beads/`.

## 3a. Beads databases

Skip this if "This installation" lists no Beads databases. The Beads server dumps each database
with `dolt dump`, compresses it with gzip, and PUTs it to mf at `/api/repos/<repo>/beads-dump`;
mf stores it as `beads/<repo>.sql.gz` in the data root, so every backup tarball carries it to this
store with the same signed manifest and 14-backup retention as the rest of mf's state.

To load the restored dumps into a fresh Dolt server and serve each database with `bd serve` (needs
`dolt`, `bd`, `gzip` and `curl`): `dolt` is release 2.7.7, the Beads server's. It is not in the
repository (mf-j9wr), and do not fetch it from mf: mf may be what you are restoring. It is in this
backup, as mf's package `dolt`: `mf backup fetch` above brought it, with the rest of the packages,
checked against the signed manifest, to
`~/restore/fetched/packages/microforge/dolt/2.7.7/dolt-linux-amd64` (and `dolt-linux-arm64` for
an arm64 machine; the store's key is `packages/microforge/dolt/2.7.7/dolt-linux-<arch>` under the
prefix). Check it against the sha256 the repository pins in `deploy/wicket/beads/dolt.lock`:
`1a2860c712b6f82ec631a3fa3a6d4f50d630e99ee4399b5862d8ba466acb2a36` for amd64 (`sha256sum` it),
or with the repository's `deploy/wicket/beads/fetch-dolt.sh --from <that file> -o ~/restore/dolt`,
which checks it and refuses a wrong one. If the backup has no package, the same binary is the
`bin/dolt` of `https://github.com/dolthub/dolt/releases/download/v2.7.7/dolt-linux-amd64.tar.gz`
(`fetch-dolt.sh --github -o ~/restore/dolt`), checked the same way. `bd` is the Beads CLI (1.4.0;
build it with `deploy/wicket/beads/build.sh`; it is not in the backup). Give each database you
serve its own `--serve <name>=<port>`:

```sh
DOLT=$HOME/restore/dolt
BD=$HOME/restore/bd
sh restore-beads.sh --dolt "$DOLT" --bd "$BD" --dolt-port 3306 \
  --serve <name>=8090 \
  ~/restore/root ~/restore/beads-root
```

It waits for the fresh Dolt server on `127.0.0.1:3306`, loads every dump in `~/restore/root/beads`
(oldest names first; they are independent databases), then starts one `bd serve` per `--serve`
database on loopback (each with its own bd workspace under `~/restore/beads-root/bd/<db>`) and
prints `restore-beads: restored <n> database(s) into ...; ready`, writing
`~/restore/beads-root/ready`. It runs until stopped (`Ctrl-C` or SIGTERM stops Dolt and every
`bd serve` with it). Check the restored data through `bd serve`:

```sh
curl -fsS http://127.0.0.1:8090/v0/beads/stats
curl -fsS 'http://127.0.0.1:8090/v0/beads/issues/<issue id>?include_comments=1'
```

Compare `summary.total_issues` with the database's before it went away, and the named issue's
`comments`; both come from the restored dump. `--no-bd` starts only the fresh Dolt server (for a
Dolt-only check where `bd` is not installed). To put the restored data back into service, stop the
old Beads server first, replace each database's directory with
`~/restore/beads-root/dolt-data/<db>` (keeping the other files), and start it again; `bd` reads the
same schema. `deploy/wicket/beads/test-restore.sh` in the
`microforge` repository is the round-trip check: it starts its own Dolt servers, dumps a fixture
database, restores it, and compares the issue count and one issue's comments (through `bd serve`
where `bd` is installed).

## 4. Check it before anything uses it

Serve it on loopback with CI off (a restored CI queue would otherwise start running jobs), then read
every repository through it with a short-lived read-only token:

```sh
printf '[serve]\nlisten = "127.0.0.1:47760"\n[ci]\nsandbox = "off"\njobs = 1\ntimeout_s = 60\n' > verify.toml
./mf config check --config verify.toml
if command -v sqlite3 >/dev/null; then sqlite3 root/mf.db 'pragma integrity_check'; fi   # ok
./mf token add --user restore-check --new-person --role reader --read-only --expires 1h --root ./root | tail -1 > tok
./mf serve --root ./root --config verify.toml > serve.log 2>&1 & echo $! > serve.pid
# Wait for it to answer, up to 60 s; a server that exited or never answered says so.
# In a subshell, so pasting this into an interactive shell doesn't end it; sh -eu stops on it.
(
  deadline=$(($(date +%s) + 60))
  until curl -fsS --max-time 1 http://127.0.0.1:47760/healthz >/dev/null 2>&1; do
    if ! kill -0 "$(cat serve.pid)" 2>/dev/null; then
      echo "mf serve exited before answering /healthz; see serve.log" >&2; exit 1
    fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
      echo "mf serve did not answer /healthz within 60 s; see serve.log" >&2; exit 1
    fi
    sleep 1
  done
)
curl -fsS http://127.0.0.1:47760/healthz && echo
for r in root/repos/*.git; do
  n=$(basename "$r" .git)
  echo "$n: served $(git -c credential.helper= ls-remote "http://x:$(cat tok)@127.0.0.1:47760/git/$n.git" | wc -l) refs, on disk $(git --git-dir="$r" for-each-ref | wc -l)"
done
kill "$(cat serve.pid)"
```

Each repository serves its refs on disk plus `HEAD`. Clone one if in doubt. An archived repository
is the exception: only its owner and named readers may read it, so `restore-check` is refused and its
line says `served 0 refs`. That is not a loss. `sqlite3 root/mf.db 'select repo from archived_repos'`
names them. Each should also have its mark, the file `root/repos/<repo>.git/mf-archived.json`. If it
has none, an older mf made the backup (its tarball has no `repos/<repo>.archived.json`) or an older
`restore.sh` restored it, and only this `mf.db` keeps that archive read-only. Write the file from `mf.db` before you serve the root for good:

```sh
sqlite3 root/mf.db "select marker from archived_repos where repo = '<repo>'" > root/repos/<repo>.git/mf-archived.json
```

Without `sqlite3`, keep this `mf.db`: with a new one, or one from before the archive was registered,
the archive would be an ordinary repository that can be written to.

`./mf repo check-archives --root ./root` then checks every archive that has a row or a mark: both
there, the same, and exactly the refs they name. It changes nothing. (An older mf has no such command.)

The tokens people and agents had are in `mf.db` and work again once the forge serves.

## Git LFS

LFS objects are not in a tarball. Their canonical copies are in the store `[lfs.s3]` in the
installation's config names: its endpoint, bucket, prefix and key ("This installation" has the
first three; LFS may share this store's bucket and key or have its own). Point `[lfs.s3]` at the same bucket and prefix it used before, and
nothing has to be copied or migrated.

What the tarball did bring is `mf.db`, which records which repository holds which oid, and the
repositories themselves (their pointers). With those, mf serves the objects from the store; the
local cache (`MF_ROOT/lfs/cache`) is not in the backup and needs no restoring, it refills on
demand. Check it once the installation's config (the one with `[lfs]`, from the `microforge`
repository restored in step 3, or a copy of it with its paths changed to this root) is here as
`mf.toml`:

```sh
./mf lfs status --root ./root --config mf.toml
# One object downloads from the LFS store with the cache empty; its sha256 is its oid. An oid is
# in a pointer in a restored repo (in a clone: git show <commit>:<path>), or in the store's
# lfs/manifests/ keys.
REPO=microforge   # a repo under ./root/repos
OID=...           # an oid that repo's pointers name
./mf lfs download "$REPO" "$OID" -o ~/restore/one-object.bin --root ./root --config mf.toml
sha256sum ~/restore/one-object.bin
```

`status` reads the store's object count and bytes from `mf.db`, so it answers even before mf can
reach the store; `download` is the check that the store really has them. A clone with `git lfs`
works once mf serves with that config, as it did before the restore.

## 5. Put it back in service

- **mf on a host:** point `mf serve --root <the restored root>` at the installation's config, with
  its paths changed to the host's, and put back the secret files it names.
- **mf in a wicket box:** follow `deploy/wicket/README.md` in the restored `microforge` repository
  ("Its data"): restore into the program's kept volume before its first serving run.
- "This installation" says where this one ran and anything else it needs.
- Tell clients the new certificate if it changed, and check a push, a CI run and a merge.

Then make a backup at once (`mf backup now`), so the store holds one from the restored forge.
