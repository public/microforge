# A Claude agent working on microforge, in wicket (mf-7b2.2)

`mf-dev.yaml` runs one agent in a box on home1. It reaches only mf (with its own scoped token
injected at egress, so the box never holds it), the crate registry and its model route.

Once: mint the agent's token over mf's API (any token may, no wider than itself), then as root store
it in the vault, bound to mf's host, so wicket injects it:

    mf token add --agent mf-dev --repos microforge --expires 25d > ~/.config/microforge/mf-dev-token
    sudo wicket secret set --hosts home1.local mf-dev < ~agent/.config/microforge/mf-dev-token

Each run:

    d=$(mktemp -d) && deploy/wicket/agent/prepare.sh "$d" <issue>
    sg wicket-operators -c "wicket run --node local --workdir $d deploy/wicket/agent/mf-dev.yaml"

It claims the issue, pushes `agent/<issue>-…`, waits for CI, merges when green, and closes the
issue (AGENTS.md has the steps). mf's gate decides what lands.
