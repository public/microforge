# Issues (Beads)

Each repository's issues are a Beads (`bd`) database kept in the repository itself, under
`refs/dolt/data`: any token may push that ref, it never passes through the merge gate, and backups
and mirror clones carry it. Every clone has its own embedded copy (`.beads/`), loaded once with
`bd bootstrap --yes` and kept in step with `bd sync` (pull, conflict check, push, with retries
when another clone pushed first). That is the model Beads documents for several machines and a
few agents.

A repository can use a shared Beads server instead. With a shared server, a claim is one
transaction, so two agents can't both take an issue. The server runs `bd serve`, and clients
reach it over HTTP. Its databases and backups live on the server, not in `refs/dolt/data`; its
`.beads/metadata.json` says `"backend": "http"`, and each clone names the server once with
`bd connect`, which writes `.beads/http_target.json` (git ignores it; `bd` in a worktree uses its
main checkout's copy). Put the token as `password` under `[host:port]` in Beads' credentials file
(mode 0600), and point `bd connect` at the server with its CA certificate:

```sh
bd connect https://forge.example.com/demo --ca-file ~/.config/beads/ca.pem
```

`mf setup --check` says whether a clone is connected.
