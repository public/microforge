# Repo upkeep

`[maintenance]` in mf.toml has mf serve run git gc on every repo, ten minutes after it starts and
then every `every_hours`:

```toml
[maintenance]
every_hours = 3
prune_hours = 2
```

Each pass prunes objects that have been unreachable for `prune_hours` (default 3, at least 1) or,
in the older form, `prune_days` (at least 1). Give at most one of the two. Neither may be 0: what a
running step writes before a ref names it is younger than the expiry. Objects a running step still
uses are kept, as candidates and in-flight merges hold refs.

Each pass also sets the repo's `gc.pruneExpire` to the same age (for a `git gc` run on the repo;
the auto gc after a push gets a [date from a confirmed time](#nothing-is-removed-by-age-on-an-unconfirmed-time)
instead), clears `gc.log`, and writes a `maintenance` event to the repo's audit log with the
loose object count before and after (`mf audit`). The same pass runs
[LFS's GC](git-lfs.md#remove-unreferenced-objects).

Without the table mf prunes nothing itself, and git keeps unreachable objects two weeks: mf serve
started without it unsets the `gc.pruneExpire` a pass set (one changed by hand since stays).

## Nothing is removed by age on an unconfirmed time

A machine's clock can be wrong by weeks, its monotonic clock and uptime with it (a virtual machine
whose host was suspended), and everything kept "for n days" then looks old. So before mf removes
anything for its age, it reads the time from a server outside: the `Date` of an answer over TLS
from `[clock] url`, or, without that table, from the `[backup]` store, or the `[lfs]` store. A store
is asked this way only over https and on another machine: one on this machine would answer with
this machine's clock. Name it in `[clock] url` if you mean it.

```toml
[clock]
url = "https://time.example.com"   # any https server you trust to tell the time
# ca_file = "/path/to/ca.pem"      # when its certificate is a private CA's
```

With no source, no answer, or a difference of more than five minutes, this is kept, and mf says why
and what to do:

- `[retention]`: CI logs, clean-pass records and package versions (the whole pass is skipped);
- maintenance and the auto gc after a push: unreachable git objects (`git gc` still packs);
- LFS objects (`mf lfs gc`, whose `--dry-run` still reports);
- the backup store: old backups and unlisted files (the backup itself is still made). A backup
  named for a time to come takes none of the `keep` places;
- Beads notices older than seven days.

A forge with no such store must set `[clock] url` for any of this to be removed.
`url = "local"` trusts the machine's clock on purpose. Behind a proxy that ends TLS, the time
read may be the proxy's; it still comes from outside the machine. An answer marked as a refusal by
such a proxy doesn't count.

The auto gc after a push prunes only what was old at the last confirmed time, and nothing until
there is one.

### When something was skipped

Where the reason shows:

- maintenance: `why` in the `maintenance` event of each repository's audit log (`mf audit show`);
- retention, the backup store's pruning and Beads notices: mf serve's log (`mf backup now` prints
  the backup's too; `mf backup status` doesn't say);
- `mf lfs gc`: its error.

A clock that is ahead or behind is the machine's to correct: set it, or restart the machine or box
that holds it. The next pass asks again; nothing needs to be told to mf.

Then look at `mf backup list` for backups named for a time that hasn't come: they were made on the
wrong clock. A restore and the weekly scrub take the newest **by name**, so they take such a one
until real time has passed it. Restore an earlier one with `mf backup fetch --name <file>`, and
once a good backup is there, delete the misnamed tarball and its `.manifest` from the store.
