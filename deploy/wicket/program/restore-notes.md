- This forge is mf in a wicket box on home1. Its config is `deploy/wicket/program/mf.toml` in the
  `microforge` repository, with `release.toml` beside it; a new TLS certificate is made on the first
  run (`deploy/wicket/program/mf-start`).
- Ask Alex for this store's key: the secret `backblaze-microforge` in wicket's vault, where the
  config's other secrets are too. LFS uses the same bucket and key.
- To put it back: restore into the program's volume `/volumes/mf` before its first serving run, in
  a one-off box with the volume or on the node's volume path, then `wicket run`
  `deploy/wicket/mf.yaml` (`deploy/wicket/README.md`, "Its data").
- Beads databases for `restore-beads.sh`: `--serve wicket=8090 --serve microforge=8091
  --serve ma=8092 --serve footprint=8093 --serve ducat=8094 --serve pen=8095
  --serve oval=8096`. The Beads box keeps each database under `/volumes/beads/<db>`.
- Dolt and bd are also on home1: `~/.local/bin/dolt`, `/usr/local/bin/bd`.
