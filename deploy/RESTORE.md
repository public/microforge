# Restoring microforge (mf) from this backup

This file sits at the top of an mf backup store, beside the backups it describes. mf rewrites it at
every backup. It is written for an agent (or a person) starting from nothing but a key that can read
this store, and it ends with a forge that serves every repository it held.

**This store:** endpoint `{{ENDPOINT}}`, region `{{REGION}}`, bucket `{{BUCKET}}`, every key under the prefix
`{{PREFIX}}`. **Last written** {{WRITTEN}} (UTC).

## What is here

| Key (under `{{PREFIX}}`) | What it is |
|---|---|
| `RESTORE.md` | This guide. |
| `restore.sh` | Rebuilds a data root from a backup tarball (below). |
| `tools/mf`, `tools/mf.sha256` | The mf binary that wrote the newest backup: Linux x86-64, glibc (Debian 12 or newer). Its sha256 beside it. |
| `mf-backup-<UTC time>.tar.gz` (or `.tar.zst`) | One backup each, the newest last by name. Each holds a git bundle of every repository (every ref: branches, tags, CI and review notes, reviews, the audit log, Beads' `refs/dolt`), `mf.db` (tokens, CI's records, merge queue, approvals), `users.toml`, `audit.jsonl` and the CI logs. |
| `mf-backup-<UTC time>.tar.gz.manifest` (or `.tar.zst.manifest`) | Each backup's signed manifest (Ed25519, key {{BACKUP_KEY_ID}}): the sha256 and size of its tarball, of every package file in the store, and of `RESTORE.md`, `restore.sh`, `tools/mf` and `tools/mf.sha256`. The public half is `deploy/backup-signing.pub` in the `microforge` repository. |
| `packages/<repo>/<package>/<version>/<file>` | Every published package file (builds, releases). They never change, so they are kept here once, not in every tarball. |

Not in the backup, and how each comes back:

- **The server's config (`mf.toml`).** The installation's config is in the `microforge` repository
  itself (`deploy/wicket/program/mf.toml` for mf on wicket), restored with it.
- **Its TLS certificate and key.** A new one is made on the first run (`deploy/wicket/program/mf-start`);
  clients that pinned the old certificate must be given the new one.
- **Secrets** (this store's key, and any the config names under `/run/secrets`). They live in the
  owner's secret store (wicket's vault), never in a backup. Ask the owner.
- **Git LFS objects.** Their canonical copies are in the LFS store, not in a tarball; the cache
  that holds some of them locally is a cache. See "Git LFS" below.
- Caches and working directories (CI's work, fetched crates): rebuilt as CI runs.

## What you need

- A key that can read this store: its key ID and secret. Ask the owner (Alex). For home1's forge it is
  the secret `backblaze-microforge` in wicket's vault. **Never print the secret, put it in a command
  line, a commit or a log**: keep it in a file only you can read (`chmod 600`), as below.
- A Linux x86-64 machine with glibc (Debian 12 or newer), `git` (2.39 or newer), `curl` (7.75 or newer),
  `tar` with `gzip` or `zstd`, and free disk of about four times the newest tarball's size.
- Put scratch space on a real disk, not a small `/tmp`: `export TMPDIR=$HOME/restore/tmp`.

## 1. Get mf, restore.sh and the store's key into place

```sh
mkdir -p ~/restore/tmp && cd ~/restore && umask 077
export TMPDIR=$HOME/restore/tmp
# The key, in curl's config file and in a file of its own (the secret alone) for mf.
printf 'user = "%s:%s"\n' '<key ID>' '<secret>' > s3.curl      # type the values in; don't echo them elsewhere
printf '%s' '<secret>' > s3.secret
S3='{{ENDPOINT}}/{{BUCKET}}/{{PREFIX}}'
for f in tools/mf tools/mf.sha256 restore.sh; do
  curl -fsS -K s3.curl --aws-sigv4 'aws:amz:{{REGION}}:s3' "$S3$f" -o "$(basename "$f")"
done
sha256sum -c mf.sha256 && chmod 755 mf
./mf --version
```

If `curl` is older than 7.75 (no `--aws-sigv4`), any S3 client works the same way, e.g.
`aws s3 cp s3://{{BUCKET}}/{{PREFIX}}tools/mf . --endpoint-url {{ENDPOINT}}` with the key in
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
# signing_key_file is optional here: list and fetch don't sign, and fetch uses the pinned public key.
[backup.s3]
endpoint = "{{ENDPOINT}}"
bucket = "{{BUCKET}}"
region = "{{REGION}}"
prefix = "{{PREFIX}}"
access_key_id = "<key ID>"
secret_file = "$HOME/restore/s3.secret"
EOF
./mf backup list --config fetch.toml
./mf backup fetch --config fetch.toml --into ~/restore/fetched      # the newest; --name <file> for another
```

`fetch` downloads the tarball and every package file into `~/restore/fetched/`.

## 3. Rebuild the data root

`restore.sh` refuses a directory that isn't empty, and installs mf's git hooks in every repository
with the `mf` named by `MF_BIN`:

```sh
MF_BIN=$HOME/restore/mf sh restore.sh ~/restore/fetched/mf-backup-<time>.tar.gz ~/restore/root ~/restore/fetched/packages
```

It prints `restored <n> repo(s) into ...` (about 15 s for 4 repositories and 600 MB).

## 4. Check it before anything uses it

Serve it on loopback with CI off (a restored CI queue would otherwise start running jobs), then read
every repository through it with a short-lived read-only token:

```sh
printf '[serve]\nlisten = "127.0.0.1:47760"\n[ci]\nsandbox = "off"\njobs = 1\ntimeout_s = 60\n' > verify.toml
./mf config check --config verify.toml
sqlite3 root/mf.db 'pragma integrity_check'                      # ok (if sqlite3 is installed)
./mf token add --user restore-check --role reader --read-only --expires 1h --root ./root | tail -1 > tok
./mf serve --root ./root --config verify.toml > serve.log 2>&1 & echo $! > serve.pid
sleep 2; curl -fsS http://127.0.0.1:47760/healthz && echo
for r in root/repos/*.git; do
  n=$(basename "$r" .git)
  echo "$n: served $(git -c credential.helper= ls-remote "http://x:$(cat tok)@127.0.0.1:47760/git/$n.git" | wc -l) refs, on disk $(git --git-dir="$r" for-each-ref | wc -l)"
done
kill "$(cat serve.pid)"
```

Each repository serves its refs on disk plus `HEAD`. Clone one if in doubt. The tokens people and
agents had are in `mf.db` and work again once the forge serves.

## Git LFS

LFS objects are not in a tarball. Their canonical copies are in the store `[lfs.s3]` in the
restored config names: its endpoint, bucket, prefix and key. On home1's forge that is this same bucket
and key, under the prefix `home1/lfs/`; another installation may give LFS a bucket and key of its own
(ask the owner for that key). Point `[lfs.s3]` at the same bucket and prefix it used before, and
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

- **mf on wicket (home1's forge):** follow `deploy/wicket/README.md` in the restored `microforge`
  repository ("Its data"): restore into the program's kept volume (`/volumes/mf`) before its first
  serving run, in a one-off box with the volume or on the node's volume path, then `wicket run`
  `deploy/wicket/mf.yaml`. The config is `deploy/wicket/program/mf.toml` from that repository, with `release.toml`
  (`[release]`, the signing key's path) beside it. Its
  secrets (`/run/secrets/...`) come from wicket's vault.
- **mf on a host:** point `mf serve --root <the restored root>` at a config copied from that file,
  with its paths changed to the host's.
- Tell clients the new certificate if it changed, and check a push, a CI run and a merge.

Then make a backup at once (`mf backup now`), so the store holds one from the restored forge.
