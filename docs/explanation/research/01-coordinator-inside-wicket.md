# A coordinating agent inside wicket that approves within its own rights (mf-ufy.1)

Status: design note for Alex to read before any code (Alex, 2026-12-02). Nothing here is built
unless it says so.

## The question

Once mf's development loop runs in wicket (mf-ufy), Claude is itself a wicket agent: the
*coordinator*. It spawns a sub-agent per issue and approves their requests (network reach, capacity,
merges, whatever the policy allows) only within the rights it holds itself, and asks Alex for anything
wider. Done when: a sub-agent's request inside the coordinator's rights is approved by the coordinator
without Alex; one outside them reaches Alex and waits.

Two systems hold the rights: **wicket** (what a box can reach, run, spend and start) and **mf** (what a
token can push, merge, mint and publish). The note takes them in turn, then proposes the shape and
lists what each needs.

## The shape

```
Alex (passkeys: wicket console, mf approvals)
 └─ coordinator: a wicket run (zone Zc, escalation.grant on) holding mf token Tc
     ├─ sub-agent for mf-aaa: spawned child, zone Za ⊆ Zc, mf token Ta minted from Tc
     └─ sub-agent for mf-bbb: spawned child, zone Zb ⊆ Zc, mf token Tb minted from Tc
```

The rule in both systems is the same one: **a right is passed down only narrowed, and a request is
decided by the nearest principal whose own rights cover it.** If none below Alex covers it, it waits
for Alex.

## wicket: most of this exists

Read from wicket's code and docs on 2026-12-02 (paths are in the wicket repo).

- **Children are bounded by their parent.** `spawn` takes a zone that must be a subset of the
  parent's: reach, credentials, model budget, resources, time, images, `max_children`
  (`crates/wicket-core/src/subset.rs`, `docs/reference/agents.md`). The child's token is an attenuated
  Biscuit block, never wider or longer-lived (`docs/explanation/concepts.md`). Asking for a child
  wider than the parent (`escalate`) becomes a SPAWN request only a human decides.
- **An agent already decides its descendants' requests within its own authority** (#50, #291): the
  `decide` tool. It works only for requests from descendants, with `escalation.grant` in its zone, when
  its own zone allows the request by reach at the request's risk and the org layer doesn't refuse it.
  The grant is exact-path, for the asking run, bounded in uses, and ends no later than the agent's own
  authority (`crates/wicket-grants/src/grant.rs`; `docs/explanation/design.md` §11). The check is
  deterministic; no model decides. Each decision is signed by the agent's gateway and audited with
  the chain from the asking run up to the decider.
- **What it can't decide stays pending for a human**, with the reason, and reaches Alex in the
  console's "Needs you" list and by Web Push (`docs/how-to/get-notified-of-approvals.md`). Each human
  decision is signed with a passkey over exactly that decision.

So the acceptance criterion already holds in wicket **for HTTP egress**. It doesn't yet for the other
kinds. Today an agent may decide only `http` (`AGENT_KINDS` in `crates/wicket-grants/src/operators.rs`):

| A sub-agent asks for | Who decides today | Who should, under this design |
|---|---|---|
| A path the coordinator's zone reaches | the coordinator (`decide`) | the same |
| A path outside the coordinator's zone | Alex | the same |
| Prefix or zone-wide reach, a git push window | Alex, unless `operators.yaml` `agents:` widens it | the coordinator, if Alex turns on `prefix` / `git_push` for it |
| A grandchild within its own zone | nobody (no request: it's a subset) | the same |
| Capacity (`request_capacity`) | Alex | the coordinator, out of a capacity grant Alex gave it |
| Connect/link to another run (e.g. to mf) | Alex, again for every new run id | the coordinator for a link its own reach covers; Alex once per zone pair with wk-f8dym |
| An update to its program | Alex | Alex |

## mf: the rights are flat today

mf has nothing to delegate yet: **every token may do everything** (mf-8n4). Any token, an agent's
included, may push any branch but main, and `mf merge` moves main on green CI alone (reviews are notes
and don't hold main). Two things narrow it already:

- **Minting is attenuated** (mf-0sm): over the API, a token can mint only agent tokens for its own
  person, no wider than itself (repos, expiry). A coordinator can mint each sub-agent's token from its
  own.
- **Passkey approvals exist** (mf-ys9.1, live): `mf passkey approve "<action>"` asks Alex to sign one
  exact action, and mf keeps the signature. Human-only paths (`.mf/workflows/**` and `[release]`,
  Alex 2026-12-02; mf-spl.1, mf-spl.6) are where mf will require one.

For delegation to mean something in mf, a token needs rights that can be narrowed:

| Right | Alex | Coordinator | Sub-agent |
|---|---|---|---|
| Push `agent/<issue>-*` for its own issue | yes | yes | yes, only its issue's prefix |
| Push other `agent/*` branches | yes | yes | no |
| Merge to main on green CI | yes | yes | no: it asks the coordinator |
| Change human-only paths, or release | with a passkey approval | no: it asks Alex | no |
| Mint tokens | yes | sub-agent tokens no wider than its own | no |

A sub-agent's merge then goes through the coordinator: the coordinator reviews the branch and merges
it, or, if the branch touches a human-only path, asks Alex with a passkey approval and merges once he
has signed. That is the mf side of the acceptance criterion.

## How escalation reaches Alex

There are two channels today, wicket's console (with Web Push) and mf's approval links. Proposal: keep
each system deciding its own rights and don't proxy one through the other. The coordinator tells Alex
in one place what waits on him: wicket requests by id and mf approvals by link. Wicket's push already
covers the wicket side. For mf, a passkey approval the coordinator asks for is its one link, and
`mf passkey approve --wait` lets the coordinator block on it and carry on as soon as it's signed.

The coordinator also has to learn that a descendant is waiting. Today it polls `pending_requests`.
Nothing pushes a descendant's request to its parent (inferred from the code, not confirmed).

## What each side would need

**mf** (new issues under mf-ufy):
1. Token scopes: a token limited to a branch prefix (push only `agent/<issue>-*`), and a no-merge
   token. Minting over the API keeps "no wider than the caller" for both.
2. Human-only paths with passkey approval (mf-spl.1, mf-spl.6): already planned. The coordinator's
   token may not merge them; Alex's signed approval may.
3. The coordinator merges on a sub-agent's behalf, audited as "coordinator for sub-agent".

**wicket** (to ask the wicket session; none are mf's to build):
1. More agent-decidable kinds: capacity out of a grant the agent holds, and links within the agent's
   own reach (`AGENT_KINDS`).
2. wk-f8dym, standing link grants per zone pair, so each new sub-agent's link to mf doesn't need Alex.
3. Optional: notify a parent agent when a descendant asks for something it could decide.

## Decisions (Alex, 2026-12-02)

1. **The coordinator merges a helper's branch only after its own review:** it records an approve
   verdict on the head commit, then merges on green CI. Branches touching human-only paths still
   wait for Alex's passkey approval.
2. **The coordinator holds no rights to grant.** Each helper starts with what an issue needs: git
   to its own `agent/<issue>-*` branch through a scoped token (`--push`, `--no-merge`, mf-ufy.3),
   and builds and tests run in mf's CI. Anything unexpected (a new registry, a site to read, more
   memory) reaches Alex. Revisit if helpers ask often.
3. **One helper per issue**, for the narrowest token, accepting more boxes and links to approve
   until wicket's standing link grant (wk-f8dym) lands.

So the mf side is: scoped tokens (mf-ufy.3, built), a branch-prefix scope per issue, and the
coordinator's review-then-merge. The wicket side needs nothing new beyond wk-f8dym.
