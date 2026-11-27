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
git clone http://alex:$MF_TOKEN@127.0.0.1:8470/git/demo.git

# as an agent (MF_TOKEN=<agent token>), inside the clone:
git push origin agent/mf-1-fix-thing       # queues CI
mf ci wait agent/mf-1-fix-thing            # exit 0 only on pass
mf ci log <run>

# as the owner:
mf status agent/mf-1-fix-thing             # what the gate says, and why
mf approve agent/mf-1-fix-thing
mf merge agent/mf-1-fix-thing              # fast-forwards main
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
- CI runs `.ci/run` from the commit in a fresh checkout under bubblewrap:
  no network, no home directory, no data root. The worker writes the
  verdict to `refs/notes/ci`. `MF_CI_TIMEOUT` (seconds, default 1800) and
  `MF_CI_BIND` (colon-separated read-only paths, e.g. a toolchain) tune it.

## Not yet

The CI sandbox runs as your own user and still sees `/etc`, so it isn't
strong isolation. There is no web UI, no policy file, no merge queue and no
notifications.
