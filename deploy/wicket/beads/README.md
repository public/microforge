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

The first run clones microforge's Beads database from mf. Every 10 minutes it pushes it back
(refs/dolt in microforge.git), so mf's backups hold it.

A clone uses it with `sync.remote` emptied in .beads/config.yaml and

    BEADS_DOLT_PASSWORD=$(cat ~/.config/beads/password) bd init --server --external \
      --server-host home1.local --server-port <host port> --server-user beads --database microforge

An agent's box connects through a link (its zone listed in `accept_from`).

The sync token (mf-beads-sync) expires: renew it before then (`mf token add --agent beads-sync
--repos microforge --expires <...>` and the second command of step 2).
