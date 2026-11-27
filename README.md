# microforge

An agent-first personal code forge: one `mf` binary that serves git over
HTTP, gates `main`, and runs CI. Design in [DESIGN.md](DESIGN.md).

## Run it

```sh
cargo build --release
MF=target/release/mf
$MF token add --user alex --role owner     # prints a token once
$MF token add --user alex --role agent
$MF serve --listen 127.0.0.1:8470          # data in ~/.microforge
```

## Use it

```sh
export MF_URL=http://127.0.0.1:8470 MF_TOKEN=<owner token>
mf repo create demo
mf repo import wicket --from /path/to/clone --branch some/branch   # once, for an existing project
git clone http://alex:$MF_TOKEN@127.0.0.1:8470/git/demo.git

# as an agent (MF_TOKEN=<agent token>), inside the clone:
mf whoami                                  # e.g. "alex (agent)": who your token acts as
git push origin agent/mf-1-fix-thing       # queues CI
mf ci wait agent/mf-1-fix-thing            # exit 0 only on pass
mf ci log <run>
mf review request agent/mf-1-fix-thing     # ready for review (needs green CI)
mf wait agent/mf-1-fix-thing               # block until CI, a review, a merge or a push

# as the owner:
mf queue                                   # what needs you, what waits on CI or agents
mf status agent/mf-1-fix-thing             # what the gate says, and why
mf review changes agent/mf-1-fix-thing -m "1. src/x.rs:42 — handle the empty case"
mf approve agent/mf-1-fix-thing            # or: mf review approve <branch> -m "..."
mf merge agent/mf-1-fix-thing              # fast-forwards main

# the agent reads the newest review, even after pushing fixes:
mf review show agent/mf-1-fix-thing
```

Every client command takes `--json`.

## Credentials

Never put a token in a remote URL: `bd` copies the URL into
`.beads/config.yaml`, which is tracked. Use `mf` as git's credential helper
instead. Configure it globally, since `bd dolt push` runs git outside the
checkout:

```sh
git config --global credential.http://127.0.0.1:8470.helper \
  "$HOME/.local/bin/mf git-credential --token-file $HOME/.config/microforge/token"
```

`MF_TOKEN`, when set, wins over the file.

## The rules

- No token can push `main`, tags or `refs/notes/*`; agents can push only `agent/*`.
- `mf merge` moves `main` only to a commit with a `pass` CI note and an owner approval of that exact SHA.
  Each owner's latest verdict counts: approving and then requesting changes blocks the merge.
- CI comes from the repo: `.mf/workflows/*.yml` at the pushed commit, an
  Actions-like subset (`on.push.branches`, `jobs` with `runs-on`, `needs`,
  `env`, `timeout-minutes`, `steps` with `run`). Each job runs in its own fresh
  checkout under bubblewrap: no network, no home directory, no data root. The
  worker writes the verdict to `refs/notes/ci`; the commit passes when every
  triggered job passes. `runs-on` picks a runner profile in the server's
  `MF_ROOT/ci.toml`, which sets what a job gets (read-only paths such as a
  toolchain, env, the timeout cap); see `deploy/ci.toml.example`.

## Deploy (home1)

`deploy/mf.service` is the systemd user unit. `deploy/deploy.sh` builds
`main` from the forge (only if its CI passed), installs it, restarts the
service, and rolls back if it doesn't come back healthy.

## Backups

`deploy/backup.sh` writes one tarball per run to `~/.microforge-backups`
(newest 14 kept): a git bundle per repo with every ref (branches, CI and
review notes, Beads' `refs/dolt`), plus `users.toml`, `ci.toml` and the CI
logs. With `MF_BACKUP_DEST=user@host:dir` it also rsyncs each one off the
box. `deploy/mf-backup.timer` runs it nightly; `deploy/restore.sh <tarball>
<new-root>` rebuilds a data root you can point `mf serve` at.

## Not yet

The CI sandbox runs as your own user and still sees `/etc`, so it isn't
strong isolation. There is no web UI, no policy file, no merge queue and no
notifications.

## Notifications

When an agent requests review, or CI fails on a branch that is up for
review, `mf` runs the command in `MF_ROOT/notify.toml` with the message on
stdin (and `MF_EVENT`, `MF_REPO`, `MF_REF`, `MF_ISSUE` in its environment):

```toml
command = ["curl", "-fsS", "-H", "Title: microforge", "-d", "@-", "https://ntfy.sh/<your-topic>"]
```
