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

Each pass also sets the repo's `gc.pruneExpire` to the same age (so git's auto gc between passes
prunes at it), clears `gc.log`, and writes a `maintenance` event to the repo's audit log with the
loose object count before and after (`mf audit`). The same pass runs
[LFS's GC](git-lfs.md#remove-unreferenced-objects).

Without the table mf prunes nothing itself, and git keeps unreachable objects two weeks: mf serve
started without it unsets the `gc.pruneExpire` a pass set (one changed by hand since stays).
