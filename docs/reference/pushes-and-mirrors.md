# Push checks and external mirrors

mf checks what a git push may carry before any ref moves, and can mirror a repo's selected refs to
an external git remote on a schedule.

## What a push may carry

A `pre-receive` hook checks each push as a whole, before any ref moves. Its objects are still in
git's quarantine then, so a refused push leaves nothing behind. `mf serve` installs the hook into
every repo when it starts. A repo whose hooks folder it can't write is named in a WARNING, and the
start goes on without it.

- **Big files.** A push may not add a blob over `[push] max_blob_mb` (in MB; the default is 50, and
  0 turns the check off). GitHub refuses files over 100 MB, and once such a file is in history only
  a rewrite removes it. Only blobs the push adds count. A branch that carries a file some ref here
  already holds passes, and so do repos on a forge that already hold such files. A repo that needs
  a bigger file keeps it in Git LFS (a pointer is small) or publishes it as an mf package, as the
  Beads database does with dolt. Beads' `refs/dolt/*` are exempt: they hold dolt's database.
  `mf repo import` fetches on the server and runs no hooks, so it imports a history with big files
  as it is; the limit applies to pushes after that.
- **History from before a rewrite.** `[history.<repo>] frontier_file` names a file written by the
  rewrite script. It holds one full commit id per line, and `#` comments are allowed. Each id is
  an old commit whose id the rewrite changed while all its parents kept theirs. A push is refused
  whole if any ref it updates (a branch, a tag, `refs/dolt/*`, anything) lands on a commit that
  descends from one of them. The refusal says what to do: make a fresh clone, or
  `git rebase --onto <new> <old>` with the commit map; `map` is text saying where the map is, and
  the refusal repeats it. Without `map` (history replaced, not rewritten commit by commit) it says
  to carry changes over as patches. `mf merge` makes the same check before main moves, so a branch pushed
  before the guard never lands either. An empty file is no check. A table or file that doesn't read
  refuses every push and merge of that repo, and of no other repo. Deletions always pass.

```toml
[push]
max_blob_mb = 50

[history.demo]
frontier_file = "history/demo.frontier"   # relative to mf.toml's directory
map = "history/commit-map.txt on main"    # where the old -> new list is; named in the refusal (optional)
```

An mf build from before this check refuses a config with `[push]` or `[history]` (unknown table).
Add them only once this build runs. The hook itself works with an older build, as after a deploy
that was rolled back: that build has no `mf hook pre-receive`, so the stub lets the push on to its
update hook, which checks each ref as before. The check adds about 0.1 s to a push.

## Mirroring to external git remotes

mf can push a repo's selected refs to an external git remote (for example a private backup mirror)
on a schedule. Add a `[[mirror]]` entry to `mf.toml` (or a `[mirror.<repo>]` table):

```toml
[[mirror]]
repo = "demo"
url = "https://forge.example.com/owner/mirror.git"
refs = ["main", "tags"]          # aliases: main, branches, tags, notes, audit, dolt, ci, reviews;
                                 # or ref names / globs like "refs/heads/main" or "refs/mf/*"
every_minutes = 15
timeout_seconds = 300            # optional: a push's process group is killed after this
credential_file = "/run/secrets/mirror-token"  # optional, https:// URLs only; read by a git credential helper
# username = "x-access-token"    # optional: HTTPS username for the helper
on_merge = true                  # optional: also push right after a merge (try-lock; skipped if a push is running)
```

`refs = ["notes"]` includes `refs/notes/*` (CI annotations and old review notes) and
`refs/mf/reviews/*`; `ci` is the prefix `refs/notes/ci`; `reviews` is `refs/mf/reviews/*`;
`audit` is `refs/mf/audit`; `dolt` is Beads' `refs/dolt/*`. Archived branches under
`refs/mf/archived/` are never selected, even by `refs/mf/*` or an explicit archived ref pattern; `refs/mf/merged/` is
selected as before. The default `refs = ["main", "tags"]` is the safe public mirror; selected refs
leave this host, so `notes`/`reviews`/`audit` send review text, CI notes and the audit log to the
external remote, and `branches` sends every branch including `agent/*` work branches. A default
installation ships no `[mirror]` entry; adding one is an operator's configuration change.

A mirror URL may be `https://`, `http://`, `ssh://`, `git://`, `file://` or a local path, without
credentials in it: `https://user:token@host/...` is refused, as are a query or fragment.
`credential_file` is accepted only with an `https://` URL (never `http://`, ssh, git or a local path: a token must not
travel in the clear). git receives the token through a short-lived credential helper (never in the
URL, config or a log; error output is redacted). The HTTPS username defaults to `x-access-token`.
Branches, tags and Beads refs are pushed without force; server-written refs (`refs/mf/*`,
`refs/notes/*`) may be forced, and forced updates (`+`) count in `last_pushed`.

`mf serve` retries on the interval. Every push is bounded by `timeout_seconds` (default 300): git
runs in its own process group and is killed at the limit, with HTTP low-speed and SSH
`ConnectTimeout` limits set too. Each result is logged and recorded in `mf.db`. On the server's machine, `mf mirror status --json
--root <root>` shows the last attempt, last success, last error and failure count; `mf mirror push
--root <root>` pushes now, taking the mirror lock or saying "a mirror push is already running". A merge-time push
skips while another push holds the lock, and the schedule retries. A failure streak's start alerts
the owner through `notify.toml` and `[wake] owners` (`mirror_failed`), and a successful push after
a failure sends `mirror_ok`. The remote host must be reachable from the machine running `mf serve`.
