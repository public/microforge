# Git LFS

Git LFS keeps big files out of git: the commit holds a small pointer, and the bytes travel
through LFS. This page shows how to [use it as an author](#use-it-as-an-author), [use it in
CI](#use-it-in-ci) and [run the store](#run-the-store). LFS is off until the server's `mf.toml` has
`[lfs]` ([Turn it on](#turn-it-on)).

## Use it as an author

With LFS on, plain `git lfs` pushes and clones big files through mf with an mf token. Run `mf setup`
once in the clone. Its credential helper answers git and git-lfs both, so the token never enters a
URL. Then track the file, and commit `.gitattributes` with it:

```sh
git lfs track big.bin                 # writes .gitattributes; commit it with the file
git add .gitattributes big.bin
git commit -m "add the big file"
git push origin agent/mf-1-fix-thing  # git-lfs uploads the object before the branch
```

`mf setup` also checks git-lfs is installed and that the clone has its filters
(`git lfs install --local`; `mf setup` sets them, `--remove` takes them out). It also sends the
repo's LFS endpoint a batch for no objects with the clone's token: a server with LFS on must
answer, and one without is a note ("LFS files stay pointers"), not a failure. `mf setup --check`
says what is missing.

A push carries a pointer only when this repo holds its object. The update hook reads
each added pointer and refuses the push when the oid isn't recorded for the repo, naming the file
and saying to run `git lfs push --all origin <branch>`; do that, then push the branch again.
(Ordinary `git push` already uploads the objects first through git-lfs's pre-push hook.)

A review shows a changed LFS file as what it is: "LFS object", the old and new size
and short oid, and a link that downloads the new object (the page's session cookie reads it as a
token reads any of the repo's objects), never the pointer's lines. A review thread on it is on the
file.

Not supported: locking (`git lfs lock`; mf answers 404 so pushes don't warn), SSH remotes (use
mf's http(s) remote; LFS transfers are basic and always go through mf, never straight to the store), and custom
transfer agents. `git lfs env` should name `<your mf URL>/git/<repo>.git/info/lfs` as the
endpoint.

## Use it in CI

CI doesn't need git-lfs. A job that needs the real files says `lfs: true` and mf
replaces its checkout's pointers with the store's objects before the job starts, with
no network and no git-lfs inside the job; without it the job sees pointers. A missing object
fails the job before it runs, naming the file, and a server without `[lfs]` fails it saying LFS
is not enabled. `lfs: true` on a runner's job fails it before it runs: a runner can't get LFS
files from mf. Run the job as a home job, or drop `lfs: true` and let it read the pointers.

```yaml
jobs:
  test:
    lfs: true
    steps:
      - run: cargo test
```

A job's checkout, mf's or a runner's, runs no git-lfs filters, even where git-lfs is installed
system-wide or for the user. So git-lfs on the machine doesn't change what a job sees.

## Run the store

### Turn it on

Add `[lfs]` to the server's `mf.toml`. The store is any S3-compatible object store:

```toml
[lfs]
cache_gb = 20         # whole objects kept on the data root's volume; the least recently used go first
max_object_mb = 500   # one object's cap
gc_grace_days = 14    # how long an object no ref reaches stays before mf lfs gc removes it
gc = "list"           # "delete" (default) removes what gc finds; "list" only writes what it would remove
inline_max_kb = 64    # off by default (0): an object up to this many KiB is one PUT, in its manifest
[lfs.s3]
endpoint = "https://s3.example.com"
bucket = "microforge-lfs"
region = "us-east-1"
prefix = "lfs/"
access_key_id = "..."
secret_file = "/run/secrets/mf-lfs-s3"   # the LFS bucket's own key, never the backups'
```

### Import a repository that uses LFS

`mf repo import` brings a source repository's LFS objects with it: every pointer the
imported refs hold is fetched from the source's own LFS endpoint (the git URL's `<url>/info/lfs`,
with the `user:token@` credentials the URL carries, as basic auth, sent to that host only: a
download href the source answers with on another host gets the action's own headers and never our
credentials, as git-lfs sends them, and a href must be an http(s) URL) into the store, and
recorded for the new repo once the import has moved it into place. The pointers decide what comes
and how big it is: the batch answer only supplies each object's download href, and one it names
that no pointer holds is ignored. So a clone of the import gets the files. One the source no
longer has, or one past `max_object_mb`, stays a pointer, named in the import's answer; with no
`[lfs]` here nothing is fetched and the answer says so.

### How objects are stored and served

The store is the canonical copy: each object is a manifest, `lfs/manifests/<oid>`, naming its
chunks under `lfs/chunks/<aa>/<bb>/<hash>`, each zstd-compressed when that is smaller and raw
otherwise (every object is one chunk for now; FastCDC later). With `inline_max_kb` set, an object
up to that size (64 KiB is a sensible cap) carries its bytes in the manifest itself instead
(zstd-compressed when that is smaller, base64), so a small file -- the many JSON, XML and
thumbnail files of a reference archive -- costs one PUT rather than a chunk PUT and a manifest
PUT; a reader and a GC pass take either form, and every object already stored keeps its chunk. It
is off by default (0), in two steps: the build that reads both forms is deployed with
it off, so nothing new is written and a rollback can still read the store; only once that build
has stayed is it turned on, and then it is cheap to turn off again. The upload summary `mf lfs
status` shows counts each form's PUTs (`chunk_puts`, `manifest_puts`); turn the switch on once
someone has looked at that summary and seen the second request dominate for small objects, and
leave it off while the evidence is only the per-object counts. Clients only ever talk to mf. mf
answers an upload only once the store has it, checks every upload's size and sha256 as it streams
and keeps nothing on a mismatch, and rebuilds an object from the store when the cache has lost
it, so the cache can be emptied at any time. Which repo holds which oid is in `mf.db`, and a repo
serves only its own. A read-only token downloads LFS objects and never uploads them. Without
`[lfs]`, LFS is off and the batch API says so. A chunk's PUT is signed with the sha256 that names
it, so the bytes are read once to send them, not once more to hash them; the store
checks them against the oid on every read.

### Check the store and fetch one object

These commands, like `mf lfs gc`, run on the server's machine: give `--root <data root>`, or set
`MF_ROOT`.

`mf lfs status` shows the cache's size against its cap, the store's object count and bytes (from
`mf.db`, so it asks the store nothing), and what the last GC pass removed (or, for a `gc = "list"`
pass, what it would remove, or that it did not finish and why). It also shows the last
upload summary: every 100 uploads (or a minute with uploads) mf serve writes one stderr line with
the median and p90 of each step of an upload, and status shows the last one it announced. `mf lfs download
<repo> <oid> -o FILE` writes one object out, which checks that the store still has it. LFS
objects are not in a backup tarball: the store is canonical, the cache refills on demand, and a
backup carries `mf.db`'s record of which repo holds which oid ([RESTORE.md](../../deploy/RESTORE.md#git-lfs) says how a
restore brings them back).

### Remove unreferenced objects

`mf lfs gc`, on the server's machine, removes an object whose manifest no ref of any repo holding it reaches, once
`gc_grace_days` has passed since it was uploaded or a pass last saw a ref reach it; `--dry-run`
lists what would go and why, deleting nothing and recording nothing. Deleting needs a
[confirmed time](repo-upkeep.md#nothing-is-removed-by-age-on-an-unconfirmed-time). Every repo's refs count
(`refs/heads`, tags, `refs/mf/*` such as reviews and the queue, and `refs/notes/*`), and a repo
that no longer exists drops its claims.
Each object's record goes first, in one transaction with a last look: a push that brought the
object back meanwhile (its batch or upload found it held, and marked it seen) keeps it. Then its
manifest, then every chunk no remaining manifest names (so a chunk shared by another object
stays), then the cache copy. A pass that stops between steps leaves only a manifest or chunks
nothing names: kept or removed later, never an object a ref needs. mf serve runs the
same pass with its `[maintenance]` schedule, beside git gc; without `[maintenance]` run it from
a timer.

A pass reads manifests with a small fixed number of workers (8), and its reads and listings use the
S3 client's retries (a connection failure, 408, 429 or 5xx is tried a few times with a short wait);
its DELETEs are still sent once (see below). If a manifest still cannot be read, no chunk is
deleted; the pass is recorded unfinished with the reason, `mf lfs status` says so (`did not
finish: ...`), and a `gc = "list"` pass leaves its list marked incomplete. A pass logs a line as it
starts and when each phase ends, with how long it took (`mf lfs gc: ...` on mf serve's stderr).

Uploads and imports go on while a pass runs; one pass runs at a time. A pass removes nothing put
into the store since it began, nor in the 7 days before (so an object uploaded in the last 7 days
stays even with a shorter `gc_grace_days`). An upload of the very object a pass is deleting waits
for that delete, at most 10 seconds. If a delete did not succeed (the store did not answer it, or
answered with an error), or the pass was killed in the middle of one, uploads of that one object
are refused for 15 minutes, because the store may still apply it: HTTP 503, "this object is being
cleaned up; try again in N minute(s)". git-lfs 3.3.0 tried such an upload 9 times before it failed
with that sentence: over 36 seconds when each answer came at once, over about 2 minutes when each
came after 10 seconds.

### List before you delete

Set `gc = "list"` in `[lfs]` to see what a pass would remove before any pass removes it. It makes the pass a listing only: it deletes nothing (no record, claim, manifest,
chunk or cache copy), marks referenced objects seen so the grace is not lost, writes the full list
to `MF_ROOT/lfs/gc-list.txt` -- one `would drop claim`, `would delete object` or `would delete
chunk` line each, with its reason -- and records the pass in `mf lfs status`. The file's header
says `# complete: true` when the whole pass finished; a pass removes the old list and any old
check result first, then writes `# complete: false` (and status records it unfinished), so one mf
stopped, killed part way, or unable to write the list leaves no old complete list standing, and
such a list is no ground for deleting anything.

After a list pass that finished completely, run the second-way check by hand with
`mf lfs gc-check`; it writes the result beside the list as `MF_ROOT/lfs/gc-check.txt`. mf serve's
scheduled pass does not run it until mf-8zv8 gives its scan a memory bound (mf-mj7p): it keeps
every commit's `diff-tree` output in memory (about 1.5 GB on a large mirror), so by hand it needs
that memory and does not belong in a box with a small limit. `mf lfs status` shows the result,
naming the list it belongs to (the list file and its started and finished times), and the log
gets one line. It needs no git-lfs: using git only, independently of the
pass's scan, with replacement objects disabled and git grep's line-number, column and color
output turned off, it reads every ref of every repository (branches, tags, `refs/mf/*` and
`refs/notes/*`, including a ref that points at a tree or a blob) and searches the pointers in the
trees of every commit each ref reaches, not only the tip. It lists `repos/` itself and fails on
any error, treats a warning such as a broken ref as a failure, greps only blobs up to 64 KiB
(larger ones are sized and skipped, and failing to size one fails the check), reads the manifests
of those referenced objects and compares them and the listed objects and chunks with the list.
The result names its own and the list's started and finished times, repositories, refs and
commits searched, objects found, referenced objects without a manifest (by name), the overlap
(by name), and as its last line `result: clean` or `result: NOT clean: <why>`. An unfinished or
malformed list, a list whose lines do not match its own `# would remove` counts, no repository
found, or a failed git or store call is never clean. The check re-reads every referenced object's
manifest from the store, so a list pass costs about two manifest reads. The result switches nothing on; switching `gc` back to
`"delete"` is its own later change, made only after an operator has read the list and the result.
`mf lfs gc-check` refuses a saved list that does not check clean (failing with the result line).

### Older mf versions

Rollback warning: an older mf does not know `gc` in `[lfs]` (`deny_unknown_fields`), so with a
`mf.toml` that has it, it refuses the LFS configuration: LFS answers errors and every branch push is
refused by the LFS hook check; it deletes nothing. But the example deploy script (`deploy/wicket/deploy.sh`) rolls back the previous `mf.toml`
too, which has no `gc`, so after a rollback the older mf's DELETING pass runs again. After a
rollback and forward, an older mf's upsert of the `lfs_gc` row leaves the newer columns as they
were, so `mf lfs status` may call a deleting pass "list only" until a new pass runs.

Do not run an older mf's `mf lfs gc` beside a newer server. Every upload then waits for that pass's
whole run, and the pass does not see what the newer server has registered, so it can delete what an
upload or an import is putting.
