# The shared Beads server, in wicket (mf-7b2.6)

One `dolt sql-server` that every agent's `bd` talks to, so a claim is one transaction: two agents
can't both take an issue (with each clone's own embedded Dolt, synced through refs/dolt, they
could, between a pull and a push). It runs as a wicket program on home1, its data on a kept volume.

Once:

1. `deploy/wicket/beads/build.sh` (puts dolt, from ~/.local/bin, in program/; pin the digest it
   prints in beads.yaml).
2. As root: the clients' password and the sync token (both made by the agent user, 0600):

       sudo sh -c 'wicket secret set --hosts home1.local beads-dolt-password < ~agent/.config/beads/password'
       sudo sh -c 'wicket secret set --hosts home1.local mf-beads-sync < ~agent/.config/microforge/beads-sync-token'

3. Install and start it (as the agent user):
   `cp deploy/wicket/beads/beads-wicket.service ~/.config/systemd/user/`, put beads.yaml and
   program/ in ~/.local/share/microforge/beads/, `systemctl --user enable --now beads-wicket`.
4. Approve its public name once: `wicket names list`, then `wicket names approve <n-…>`.

It serves one database per `--db <repo>` in beads.yaml's command (microforge and wicket), each
named after its repo. A database's first run clones it from mf (refs/dolt in <repo>.git); at each
start and every 10 minutes it pulls what clones pushed there and pushes back, so mf's backups hold
it. The sync token must reach every repo listed, and so must the zone.

To add a repo: add `--db <repo>` and its `/git/<repo>.git/**` path to the zone's reach, re-store
mf-beads-sync with a token whose `--repos` includes it, and restart. Widening the zone changes its
digest, so the standing public name is approved again (`wicket names` shows the ask). Then, before
the repo's clones switch: each clone runs a last `bd dolt push`, the server pulls, and the counts
are compared (mf-tj0.1). Only then does the repo's .beads/metadata.json go to server mode
(`dolt_mode: server`, host home1.local, port 20001, user beads, its database). Each machine keeps
the password in ~/.config/beads/credentials:

    [home1.local:20001]
    password = <beads-dolt-password>

An agent's box connects through a link (its zone listed in `accept_from`).

Stale claims (mf-tj0.5): a claim takes a 5-minute lease, renewed by `bd heartbeat`, which `mf
prime` (each session start and compaction) and every mf command on an issue's branch run. Every
10 minutes the server runs `bd reclaim --older-than 2h` (`RECLAIM_AFTER`) on each database, so an
issue whose session died is back in `bd ready` within about two and a quarter hours, with a
recovery note naming its old holder; a session that's alive keeps its claims. build.sh copies
`bd` into program/ for this; without it the server says so and reclaims nothing.

The sync token (mf-beads-sync) expires: renew it before then (`mf token add --agent beads-sync
--repos microforge --expires <...>` and the second command of step 2).
