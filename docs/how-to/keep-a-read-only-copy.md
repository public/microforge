# Keep a repository as a read-only archive

An archived repository is a complete copy of another one, with every branch, tag, note and review it
had, that nobody can change. Use it to keep an old history readable, for example before you replace
that history with a new one. This is not the same as [archiving a branch](archive-branches.md).

You register one with a command on the server's machine. **No command undoes it**, or changes who
may read it.

## What an archived repository does

- Nobody can write to it, the owner included: no pushes, merges, reviews, tags, packages, LFS
  uploads or grants.
- mf leaves it alone: no schedules, CI, merge queue, mirrors, branch archiving or `git gc`.
- Only its owner and the readers you name when you register it can read it. Other grants, `*`
  included, don't open it, and the grants commands don't change it.
- The readers can clone it, and open its branches and reviews.
- It is in every backup, and a restore brings it back read only for the same readers, with both its
  marks (below).

Only what is in git is kept. CI logs, packages, grants and queue state of the original are not
copied. A repository that uses Git LFS is refused.

## Register one

You need a shell on the server's machine, as the user mf runs as. If mf serve runs in a box of its own,
run every command here that takes `--root <data root>` inside that box, or stop mf first: opening
`mf.db` from outside the box can crash a running mf.

1. Stop all writes to the original, so that its refs don't change while you copy it.
2. Make a bare snapshot and the list of its refs:

   ```sh
   git clone --mirror <url of the original> demo.git
   git --git-dir=demo.git for-each-ref --format='%(objectname) %(refname)' > demo.refs
   ```

   Compare the list with the original. The command below accepts exactly these refs, no more and no
   fewer.
3. If the list has refs under `refs/notes/mf-tmp/`, remove them from the snapshot and make the list
   again. They are mf's scratch refs, which no backup keeps:

   ```sh
   git --git-dir=demo.git for-each-ref --format='delete %(refname)' refs/notes/mf-tmp/ |
     git --git-dir=demo.git update-ref --stdin
   ```
4. Register it under a new name:

   ```sh
   mf repo register-archive demo-2024 --root <data root> --from demo.git --refs demo.refs \
     --owner person:alex --reader agent:demo-reader
   ```

mf copies the snapshot, checks every ref, all objects and `HEAD` (which must be `main`), and only
then gives the copy its name. If a check fails, nothing is registered.

A reader is a person (`person:<handle>`) or an agent (`agent:<name>`). An agent is known by the name
in its token, so everyone who uses that token can read the archive. The token must also reach the
repository: one limited to other repositories does not.

Registering an agent as a reader reserves its name, as a reviewer's is. From then on only an owner's
own token or the agent's own can make a token with that name, and an agent that signs in with an
OIDC token ([credentials](../reference/credentials.md)) has the name only as the identity you
register for it: one that mf recorded at its first sign-in, which `mf identity list` marks, is not
enough. Tokens that already have the name keep it, and so does an unmarked identity, so look before you
register the archive:

```sh
env -u MF_ROOT mf token list          # a token that already names the agent can read the archive
mf identity list demo-reader          # the identity linked to it: none, or the right one
mf identity add demo-reader wicket spiffe://forge.example.com/a/demo-reader   # before its first OIDC sign-in
```

`mf identity add` needs a person's own owner token. These commands ask the server, which is always
safe. With `MF_ROOT` set, `mf token list` would open that data root's `mf.db` instead, as with
`--root`. From the server it shows only your own person's tokens, so have each person with tokens
look. Or list everyone's from a copy of `mf.db`. Make the copy where mf serve runs, or with mf
stopped, in a directory only you can read, as it holds the tokens' hashes:

```sh
mkdir -m 700 copy && mf db snapshot copy/mf.db --root <data root>
mf token list --root copy             # delete the copy afterwards
```

## Check your archives

On the server's machine (in mf's box, or with mf stopped, as above), or on a data root you have just
restored:

```sh
mf repo check-archives --root <data root>
```

It prints each archive's name, owner and number of refs, and fails naming any that lacks a mark, whose
two marks (below) differ, or whose refs are not the ones registered. To check the objects as well, run
`git --git-dir=<data root>/repos/<name>.git fsck`.

## Before you go back to an older mf

An mf from before this feature doesn't know archived repositories. It would treat one as an ordinary
repository: readable by the ordinary grants, open to pushes, and with its schedules running. So
register one only when you no longer expect to go back to such a version. If you must go back, first
stop mf and move `<data root>/repos/<name>.git` out of the data root. Move it back once the newer
version runs again.

## If mf.db is lost or older than the archive

The archive is marked in two places: in `mf.db`, and in the file `mf-archived.json` in the
repository's directory. If the two differ, or only the file is there, nobody can write and only the
owner can read. If a marker can't be read, mf refuses both reading and writing. In either case,
restore an `mf.db` from a backup made after you registered the archive.

Every backup holds both marks and `restore.sh` puts both back. If it can't, it stops with an error
before any repository is in place.

A backup made by an older mf has only the mark in `mf.db`: its tarball has no
`repos/<name>.archived.json`. An older `restore.sh` leaves the file out too. If the restored repository
has no `mf-archived.json`, it is read only as long as that `mf.db` is kept. Before you serve the
restored root, write the file from it (without `sqlite3`, keep that `mf.db`):

```sh
sqlite3 <data root>/mf.db "select marker from archived_repos where repo = '<name>'" \
  > <data root>/repos/<name>.git/mf-archived.json
```
