# microforge in wicket

mf as a wicket program (mf-7b2.7): `mf serve` in a box, every byte of its state on a kept volume,
published through a standing public name. This is the packaging; how agents' boxes reach it
(mf-7b2.9), its backups (mf-7b2.8), CI from inside wicket and the cutover (mf-7b2.10) are their
own tasks.

| File | What |
|---|---|
| `mf.yaml` | The program: `mf-start` in `microforge/mf`, `MF_ROOT` on the kept volume `mf-data`, one run at a time, on the volume's node. |
| `image/Dockerfile` | The installation's agent image plus `mf`, built from one commit's source on the pinned Rust image wicket's agent image builds its forwarder on (Debian bookworm, so the glibc matches). |
| `image/mf-start` | Writes `sandbox = "off"` into a fresh data root's `ci.toml`; with `--public`, asks for the standing public name `mf` (port 8470); then `exec mf serve --listen 0.0.0.0:8470 --root /volumes/mf`. |
| `build.sh` | Stages a commit's tree (`git archive`) and runs `wicket image --dir`; tags `microforge/mf:<commit>`, and `microforge/mf:main` for main's commit. |

## Run it

As a wicket operator who may build images (root, or a passkey in the console):

```sh
deploy/wicket/build.sh main                    # microforge/mf:<commit> and :main
wicket zone pin deploy/wicket/mf.yaml          # pin image: and zone.images to the digests
wicket run --node <node> deploy/wicket/mf.yaml # the first run: the volume is made on that node
```

**Publishing it.** mf serves plain HTTP and every request carries a token (Basic or Bearer), while
a public name relays raw bytes with no TLS. So never publish it bare: put a TLS-terminating proxy
in front of the node's published port first, with a certificate for the name people use. Then
change the manifest's command to `[mf-start, --public]` and approve the name once:

```sh
wicket names list                              # mf-start's ask for the public name `mf` (n-…)
wicket names approve <n-…>                     # once; later runs take it up
```

**First run on a single-node installation.** A required volume affinity has no node before the
volume exists, and `--node` refuses this host's built-in node (wicket wk-2aeoc). Until that is
fixed, the first run needs another enrolled node.

The installation needs `names.public` in its settings (as for examples/forgejo). Later runs need
no `--node`: the volume's affinity places mf where its data is.

**Its data.** A fresh volume is an empty data root. To move an existing forge in, restore a backup
into the volume before the first serving run (`deploy/restore.sh <tarball> /volumes/mf` in a
one-off box with the volume, or on the node's volume path), then make the owner's and agents'
tokens there as before (`mf token add --root /volumes/mf ...`).

## What it can't do yet

- **Stay up.** A run lives as long as its `wicket run` process and stops at `limits.timeout`
  (720h). Until wicket keeps a long-lived program running (wicket wk-57mdt), supervise it from
  outside: a systemd unit running `wicket run deploy/wicket/mf.yaml` with `Restart=always`.
- **CI.** `mf-start` turns it off on a fresh data root (`sandbox = "off"`, from mf-7b2.3):
  `sandbox = "bwrap"` can't nest in a box, and `sandbox = "wicket"` runs `wicket run` on the host.
  From inside a box, mf needs an executor that starts each job's box through the gateway's `spawn`
  tool (mf-7b2.13, with wicket wk-ti49a's `program.max_children`).
- **Reach mf from agents with a token they never hold.** wicket injects credentials only over
  HTTPS to an outside host; see mf-7b2.12.
- **Notify or back up off the box.** Its zone has no reach: `notify.toml`'s command and
  `MF_BACKUP_DEST` (rsync over SSH) can't leave it (mf-7b2.8, wicket wk-wk561).
