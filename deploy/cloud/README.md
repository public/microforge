# mf in a Claude Code cloud session

Cloud sessions start without a token (mf's API needs one), so the environment's setup script
installs mf from the forge's no-token CLI endpoint instead:

```sh
MF_URL=https://home1.local:20000 sh setup.sh
```

`setup.sh` fetches `/api/cli/mf`, `/api/cli/mf.sig` and `/api/cli/mf.sha256`, verifies the
Ed25519 release signature against the public key pinned in the script, checks the claims name
repo `microforge`, ref `refs/heads/main`, artifact `mf` and environment `mf-ci`, and installs the
binary at `${INSTALL_DIR:-$HOME/.local/bin}/mf`. Set `MF_CA_FILE` to the forge's certificate (PEM)
if MF_URL uses a private CA. Once CI has published a signed build on main, the endpoint serves
the newest version of package `mf-main` whose signature verifies with the server's `[release]`
key. Until then (or with no `[release]` key configured), `/api/cli/mf` and `/api/cli/mf.sha256`
fall back to the server's own binary so unverified installers keep working, but `mf.sig` is 404
and this setup script refuses to install it. Once a signed build exists, the endpoint never
serves the binary the server process happens to run.

The pinned key is the PEM in `deploy/release-signing.pub`, copied verbatim between the
`EOF_RELEASE_PUBKEY` heredoc lines in `setup.sh`. Keep the two copies identical when rotating:
update the pin (and the server's `[release]` key) in the same change, before the server signs a
build with the new key. A setup script still pinning the old key refuses new builds until
updated.

`deploy/verify-release.sh` checks the same signature format outside the cloud script, and
`mf release verify <artifact> <artifact.sig> --pubkey <release-signing.pub>
[--claim-repo microforge] [--ref refs/heads/main] [--environment mf-ci] [--commit <sha>]` does so
without a shell script. Each claim given must match the signature's claims (a missing or
non-string claim fails); each claim omitted is listed on stderr as "(not checked)". Use
`--claim-repo` for the repo claim: `-R/--repo` given on the command line is refused here; `MF_REPO` alone is ignored and repo is listed as not checked.
