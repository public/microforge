# Back up and restore

There are two ways to back up an mf server:

- **mf serve backs up by itself** to an S3-compatible object store, with incremental backups and
  signed manifests ([Back up to an S3 store](#back-up-to-an-s3-store),
  [Restore from the store](#restore-from-the-store)). Use this where mf can't reach another machine
  by ssh, such as mf in a wicket box.
- **A host runs `deploy/backup.sh` on a timer** and can copy each tarball elsewhere with rsync
  ([Back up on a host](#back-up-on-a-host), [Restore a host backup](#restore-a-host-backup)).

The commands below run on the server's machine. Every command here that takes `--root <data root>`
(or reads `MF_ROOT`) opens that data root directly: run it inside mf's box, on a restored root nobody
serves, or with mf stopped. Given the data root of a live mf serve from outside its box it refuses,
because opening `mf.db` there can crash mf with
[SIGBUS](../incidents/2026-12-23-host-reader-sigbus.md).

## What a backup holds

Both ways run `deploy/backup.sh`, which writes one tarball per run:

- a git bundle per repo with every ref (branches, CI and review notes, Beads' `refs/dolt`), and
  `repos/<repo>.refs` listing every ref exactly; `repos/<repo>.archived.json` marks an
  [archived repository](keep-a-read-only-copy.md);
- a consistent copy of `mf.db` (tokens and more), made with `mf db snapshot`. `MF` must name the
  mf binary; mf serve sets it for its own backups. The snapshot is refused from another box or
  machine while mf serve runs, since opening `mf.db` from there would crash it
  ([what happened](../incidents/2026-12-23-host-reader-sigbus.md)): run it inside mf's box, or stop
  mf first;
- `users.toml`, `audit.jsonl`, `mf.toml` (and `ci.toml` on older roots), Beads' dumps, and in a
  host backup the CI logs.

LFS objects are not in a tarball: the [LFS store](git-lfs.md) is canonical and its cache refills
on demand. Secret files the config names are not in one either: keep those yourself.

The tarball is zstd where it's installed, else gzip; `restore.sh` takes either, and unpacks zstd
with mf itself (`mf backup unpack`), so no zstd(1) is needed. It is made in one pass over what it
holds: the CI logs and the small files are read where they are (tar follows links to them), so
nothing is copied beside it but each repo's bundle and `mf.db`'s copy, which go when it does.

A bundle is made before its refs listing, and an entry is written only when its object is in the
bundle or the base chain (a ref moved or created while the backup ran is left out with a warning
rather than naming an object the chain lacks). Restore skips with a warning a `refs/mf/queue/*`
entry whose object is absent (a queue candidate that no longer matters), while any other missing
ref fails.

## Back up to an S3 store

### Make the signing key

Each backup uploads `<name>.manifest`, signed with a dedicated Ed25519 key. It lists the sha256
and size of the tarball, every package file in the store and the restore kit. `mf backup fetch`
and `restore.sh` refuse a backup without one.

The public half is built into mf from `deploy/backup-signing.pub` (an Ed25519 PEM). The key in
this repository belongs to its own installation, so for yours, make a key, put its public half in
that file, and build mf again:

```sh
openssl genpkey -algorithm ed25519 -out /etc/mf/backup-signing.key    # keep it secret, and a copy elsewhere
openssl pkey -in /etc/mf/backup-signing.key -pubout -out deploy/backup-signing.pub
cargo build --release --locked
```

`[backup] signing_key_file` is optional and checked by `mf config check`. If it is unset, missing,
unreadable or not the key built into mf, the backup still uploads the tarball, packages and restore
kit, without a manifest, and the run fails loudly (status, notify) rather than losing the data.

### Turn it on

```toml
[backup]
every_hours = 24
at = "22:00"                        # optional: a time of day in UTC; every_hours must then be 24
script = "/opt/mf/backup.sh"        # deploy/backup.sh
dir = "/var/lib/mf/backups"         # where tarballs are made, on the data root's disk
keep_local = 2                      # tarballs kept in dir
keep = 14                           # tarballs kept in the store
signing_key_file = "/etc/mf/backup-signing.key"
[backup.s3]
endpoint = "https://s3.example.com"
bucket = "microforge-backups"
region = "us-east-1"
prefix = "mf/"
access_key_id = "..."
secret_file = "/run/secrets/mf-backup-s3"    # requests are signed with SigV4
```

mf serve then makes a backup every `every_hours`, or at the fixed time `at`: with `at`, a backup is
due once none has succeeded since that time, so its own length never moves the next one. It runs
`backup.sh` and uploads the tarball and any package files the store lacks. `mf backup now` makes one
at once:

```sh
mf backup now --root "$HOME/.microforge"
mf backup list --root "$HOME/.microforge"      # the tarballs in the store
mf backup status --root "$HOME/.microforge"    # the schedule, the last upload and the last scrub
```

These three open the data root directly, so run them inside mf's box (or with mf stopped).

Without `--root` (and `MF_ROOT`), `mf backup status` asks the server (`GET /api/backup/status`), so
you can see from your own machine whether the last backup worked. It says when one last succeeded and
when the next is due, whether one is running or the last one failed or was cut off, and whether mf has
no agent to message about a failure. The server answers an owner's own token with the admin role on
every repo; a read-only one is refused. To let someone else read it, such as an agent that watches
the backups, name them in mf.toml as their grants do (an agent's name, or `person:<name>`):

```toml
[wake]
backup_readers = ["watcher"]
```

`person:<name>` lets in all of that person's tokens, read-only ones too, and their signed-in page.
An agent's name is reserved once it is in the list: only an owner's own token or the agent's own can
make a token with it, and an agent that signs in with an OIDC token needs its identity registered
first (`mf identity add watcher wicket spiffe://…/a/watcher`), also when `mf identity list` shows one
marked as first use. Tokens that already have the name keep it, and so does an unmarked identity, so
look before you add it: `mf identity list watcher` and `env -u MF_ROOT mf token list`. Both ask the
server; the second shows only your own person's tokens, so have each person with tokens look, or
[list everyone's from a copy of `mf.db`](keep-a-read-only-copy.md#register-one). `mf token list
--root` refuses the data root of a live mf from outside its box: opening `mf.db` there can crash it.

### Full and daily backups, and what is kept

mf serve makes a full backup every seven days and a daily incremental one in between, relative to
the previous successful backup (`repos/<repo>.inc.bundle`, with the previous refs as negatives when
their commits still exist, and `repos/<repo>.refs` for deletions and moved refs). Each manifest
names its `base` (none for a full). The base only advances after the tarball and its signed
manifest are uploaded. (`backup.sh` run without mf's environment makes full bundles.)

Retention keeps the newest `keep` tarballs plus every ancestor in a kept backup's chain, so it
never drops the full that a kept daily needs. If a kept backup's manifest cannot be read or
verified, pruning deletes nothing and fails loudly. Nothing is pruned either while mf
[can't confirm the time](repo-upkeep.md#nothing-is-removed-by-age-on-an-unconfirmed-time), and a
tarball named for a time to come stays without taking one of the `keep` places.

Package files never change, so their size and sha256 are kept in `mf.db` by store key when uploaded
or first hashed: a later backup neither re-hashes local package copies nor downloads packages from
the store.

A backup that was killed leaves its working files in the backup directory (`.backup-XXXXXX/`,
`.next-refs-*`, `.backup-log-<pid>.zst`, `.manifest-pkg-*`, `.upload-*`, `mf-backup-*.part`, and
`<pid>` copies of `.backup-state`, `.backup-logs` and `.backup-logs-status`). Each backup mf runs
first removes those older than a day.

### CI logs

mf compresses the tarballs it makes with zstd itself (`...tar.zst`, since a box has no zstd(1))
and keeps CI logs out of them. Each finished log (settled for half an hour) goes up once as a zstd
object, `logs/<repo>/<log>.~<sha256>.zst`. The sha256 is the object's own, so a name used again with
other content, as run numbers are after a restore, never overwrites. An older mf wrote
`logs/<repo>/<log>.zst`, and those stay. The backup never deletes an object under `logs/`: the store
keeps CI logs and test reports without limit.

A manifest lists the size and sha256 of the logs the host still has (without the `.~<sha256>`;
`fetch` writes them under their own names), not of those gone from it. A log gone, or replaced,
moves from `.backup-logs` in the backup directory to `.backup-logs-gone` there, one JSON line with
its name, key, size and sha256, only ever appended to. While `logs/` is missing or empty, the
manifest lists what `.backup-logs` knows and the store still holds; a restored host with neither
lists no log.

The first backup uploads any existing finished logs (up to 5000 per run, so a large backlog spreads
over later backups). Unsafe or unreadable logs are skipped with a warning, and an S3 error stops the
log pass without failing the backup or its manifest (warnings are in the run summary and `mf backup
status`).

## Check backups and hear of failures

Once a week `mf serve` runs `mf backup scrub`, which you can also run by hand:

```sh
mf backup scrub --root "$HOME/.microforge"
```

Run it inside mf's box (or with mf stopped), like the other direct `--root` commands above.

It picks the newest tarball that has a signed manifest, re-checks the manifest's signature, every
file it lists (its tarball, every package file in the store, every CI log object and the restore
kit) and its chain's manifests and tarballs, streaming each from S3 into sha256 with nothing written
to disk. It also rebuilds a random sample of 8 LFS objects from their manifests and chunks, checking
each chunk and the whole object against its oid. The report's `backup_bytes` is the size of every
manifest-listed file downloaded (the LFS sample's manifests and chunks are extra). A signed backup
older than `every_hours` plus 24 hours fails the scrub. A scrub checks what is stored; it is not a
restore.

A large store takes hours to check, and a restart of mf cuts the scrub off. The next run goes on
with the same backup after the last file that was right, even if a newer backup has come since. It
starts from the first file of the newest backup if the unfinished one has left the store or is over a
week old, and from the first file if its manifest has changed. The report then says when the scrub first began, and `mf backup status` shows how far an unfinished one is.
One still unfinished after two days is told to the owner, then once a day (`MF_EVENT=scrub_unfinished`),
the same ways as a failed one.

After a restart, `mf serve` goes on with its weekly scrub within about 5 minutes. A scrub you ran by
hand and that was cut off waits for you to run it again, or for the next weekly one.

A failed scrub alerts the owner through `notify.toml` (`MF_EVENT=scrub_failed`, the report on
stdin) and `[wake] owners`, and is kept in `mf.db`: `mf backup status` and `mf lfs status` show the
last scrub's report.

A backup that fails is told, not just logged. mf tells its owner on the first failure of a streak,
and once a day while none succeeds, naming the error and when a backup last worked; the backup that
ends such a streak tells them it works again. The owner is mf.toml's `[wake] owners`, each an actor
at its linked wicket identity (`mf identity add alex wicket spiffe://…/a/alex`), as a branch's owner
is reached. With no `[wake] owners` (or no gateway) nobody is told and mf only logs.

## Restore from the store

Each backup also puts what a restore from scratch needs at the top of the store, beside the tarballs
rather than inside them: `RESTORE.md` ([deploy/RESTORE.md](../../deploy/RESTORE.md), filled in with
the store's endpoint, bucket, prefix, backup key and the installation's facts: a guide an agent can
follow with nothing but the store's key), `restore.sh`, and the mf that wrote the backup as `tools/mf` with its `tools/mf.sha256`
(uploaded when it changes). Start there when the server is gone. It verifies the manifest with the
installation's signing key, and checks `tools/mf` and `restore.sh` before running either.

The guide's "This installation" section is written from the config at each backup: the config's
path, `[wake] owners`, the names mf is served under, the LFS store, the paths of the files the
config names (never their contents) and the Beads databases that have a dump. Put what the config
doesn't say (who holds the store's key, how mf is deployed) in a file `restore-notes.md` beside the
config. It is copied into the store's guide as it is, so no secrets. Without the file the guide has
only the facts above; if it can't be read, the backup still uploads and its result says so.

With an mf and a config that has `[backup]` ([RESTORE.md](../../deploy/RESTORE.md) shows a minimal
one), fetch and restore into an empty directory:

```sh
mf backup list  --root . --config fetch.toml
mf backup fetch --root . --config fetch.toml --into fetched            # the newest; --name <file> for another
MF_BIN=$(command -v mf) sh deploy/restore.sh fetched/mf-backup-<time>.tar.zst new-root fetched/packages
```

Leave out `fetched/packages` if the fetch brought no package files. Then point `mf serve` at
`new-root`.

### What fetch checks

`mf backup fetch` checks each manifest's signature against the key built into mf (or a
`--key-fingerprint` given on the command line: the full 64-hex sha256 of the key's raw 32 bytes,
never just the key the bucket's manifest names). It follows the manifest's `base` chain, downloads
the chain's manifests and signatures, then its tarballs (the full and each daily it needs), then the
restore kit and package files, and, only with `--logs`, the CI log objects last. Every size and
sha256 is checked, packages and logs download four at a time, and it prints one progress line per
stage. An interrupted fetch resumes, keeping files already there with the right size and sha256 (a
mismatched file is refused, naming it and saying to delete it and run the command again).

Without `--logs`, the summary gives how many logs and bytes were left out and the
`mf backup fetch --logs` command that adds them later into the same directory, naming the backup just
fetched with `--name` so a newer backup appearing later does not change what the command brings. With
`--logs` it brings the zstd log objects and a decompressed copy beside them.

To check a fetched backup again:

```sh
mf backup verify fetched/mf-backup-<time>.tar.zst.manifest
```

It checks the manifest, its chain and files, with fetched logs optional, while the tarball, package
and kit files stay required.

### What restore.sh does

`restore.sh` checks the manifest beside the tarball before extracting and prints the result: its
signature, the tarball's size and sha256, its chain's manifests and tarballs, every present log's
signed zstd object and decompressed copy, and, when given `<packages-dir>`, every package file under
it. Missing logs are counted as missing (naming at most the first ten when some logs are present, and
only the count when none are), not an error, so a verify or restore works without logs or with only
some of them.

It then applies the chain oldest first and sets every ref from each backup's `repos/<repo>.refs`,
and copies the plain logs into `<new-root>/logs/`. For a backup with a manifest it copies only plain
logs whose signed `F.zst` object is beside them, so leftovers of an interrupted fetch (`.part`,
`.unzst.part`, an object with no plain copy) are not copied, and a real artifact named `foo.zst`
(whose object is `foo.zst.zst`) is kept. The repositories get their place, `<new-root>/repos`, only
once all are restored, the [archived ones](keep-a-read-only-copy.md) are marked and `mf.db` is there:
a restore that stops earlier leaves none to serve, so start again with an empty directory. If you have
archived repositories and the backup is from an older mf, [write their mark](keep-a-read-only-copy.md#if-mfdb-is-lost-or-older-than-the-archive)
before you serve the root.

A single tarball with no manifest is refused unless `--unverified` is given, which then copies logs
as they are.

## Back up on a host

`deploy/backup.sh` writes to `~/.microforge-backups` and keeps the newest 14 tarballs
(`MF_BACKUP_DIR`, `MF_BACKUP_KEEP`). These tarballs are full backups with no manifest.
`deploy/mf-backup.timer` runs it nightly, as a systemd user unit:

```sh
mkdir -p ~/.local/share/microforge ~/.config/microforge ~/.config/systemd/user
cp deploy/backup.sh deploy/restore.sh ~/.local/share/microforge/
cp deploy/mf-backup.service deploy/mf-backup.timer ~/.config/systemd/user/
systemctl --user enable --now mf-backup.timer
```

The unit snapshots `mf.db` with `~/.local/bin/mf`. If `mf` is elsewhere, name it in
`~/.config/microforge/backup.env`: `MF=/path/to/mf`. Run by hand, `backup.sh` needs `MF` set too.

To copy each tarball off the machine, add `MF_BACKUP_DEST=user@host:dir` (and `MF_BACKUP_KEY`, the
ssh key to use) to `backup.env`. It rsyncs each new tarball there, and packages (whose files never
change) to `MF_BACKUP_DEST/packages/` incrementally rather than in every tarball. A deleted version
stays there. Without `MF_BACKUP_DEST`, packages are only in the data root.

## Restore a host backup

`restore.sh` needs an empty directory for the new data root, and `--unverified`, because a host
backup has no manifest:

```sh
MF_BIN=$(command -v mf) sh deploy/restore.sh --unverified <tarball> <new-root> [<packages-dir>]
```

`<packages-dir>` is your copy of `MF_BACKUP_DEST/packages`. It prints `restored <n> repo(s) into
...`. If an older mf made the backup and it has archived repositories,
[write their mark](keep-a-read-only-copy.md#if-mfdb-is-lost-or-older-than-the-archive) now. Then point
`mf serve` at the new root (`mf serve --root <new-root>`).
