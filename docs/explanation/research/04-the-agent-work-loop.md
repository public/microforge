# The agent work loop: from an agreed bead to a merged change, without a coordinator in the middle

Status: design note for Alex to read before any code (Alex, 2026-12-17). Nothing here is built
unless it says so. The notice beads it builds on (mf-wbi.1 to .4) are filed; mf-wbi.1 is merged.

## The question

Today a change reaches main because the coordinator (a Claude session outside wicket) carries it
through every step: it writes each developer's brief by hand, wakes developers when something happens
to their branch, requests reviews they forgot, queues branches the reviewer approved, closes beads,
and writes the next list when a developer runs out. When the coordinator isn't looking, work stops:
on the night of 2026-12-16 mfpi3 slept five hours on three approved branches that had fallen behind
main and a changes-requested verdict, and two green branches were never offered for review.

The question is the whole loop: how work starts, what a developer is told, how the reviewer starts
and knows what to look at and when, and how both hear what they need to act on, so that the
coordinator only agrees work with Alex and keeps lanes fed.

## The loop today

| Stage | How it works | Where it breaks |
|---|---|---|
| 1. Work comes in | Alex agrees work with the coordinator, who files beads (done-when, lane, priority). | Works. |
| 2. A developer starts | The coordinator writes a manifest per agent (zone, reach, model) whose task names specific beads in order, then `wicket run`s it. New work means editing that task and restarting, or messaging the agent. | Briefs are hand-written and drift (some say `mf ci wait`, some don't). The image's mf client is two weeks old: neither the reviewer's (`wicket-dev:bd14`, built 2026-12-03) nor the pi developers' has `--when-green` or `--read-repos`. All developers share one mf token, so mf guesses who owns a branch. |
| 3. The developer works a bead | Branch, test, push, `mf ci wait`, `mf review request`, message the coordinator, next bead. | `mf ci wait` is cut off by the agent's shell tool time limit. Agents forget the review request (mf-414 and mf-smm, 2026-12-17). Some sessions end instead of hibernating, and an ended agent can't be woken (mfpi1 and mfseams, 2026-12-17). |
| 4. The reviewer starts | One standing agent, started by the coordinator. It hibernates and wakes on a wicket message; `.mf/config.toml` `reviewers` names it. | It hears of a branch only through `mf review request`. It never looks for itself, so a lost or missing message leaves a branch unreviewed. |
| 5. The review's result | Approve: it queues the branch. Changes: it messages the author. | Approving before CI finished left branches approved and unqueued (five on 2026-12-16). A changes verdict reaches nobody whose session ended. |
| 6. Queue and merge | mf batches, tests, merges and deploys. | Drops now reach the owner (mf-wbi.1). A branch that needs Alex's passkey tells nobody. |
| 7. After the merge | The coordinator closes the bead by hand (18 on 2026-12-17). | The developer isn't told. It doesn't take its next bead; it idles until the coordinator writes it a new list. |
| 8. Keeping it fed | The coordinator, polling every agent, log and queue. | Everything above lands here. |

## The proposed loop

```
 Alex ⇄ coordinator: agree work ──► beads (done-when, lane, priority, assignee = a lane's agent)
                                         │
                ┌────────────────────────┘ bd ready --assignee <me> --claim
                ▼
     ┌─► developer (standing, one per lane, own identity) ── push ──► CI on the head
     │        ▲  ▲  ▲  ▲                                               │        │
     │        │  │  │  └──── ci failed (wbi.3) ──────────────────────────┘        │ green, no verdict
     │        │  │  └─────── changes requested / conflicts with main (wbi.2) ◄───┐ ▼
     │        │  └────────── dropped from the queue (wbi.1) ◄──────────┐        reviewer (standing)
     │        └───────────── merged: bead closed, take the next ◄───┐  │        wakes on a notice,
     │                                                              │  │        and sweeps the queue
     │                                                    merge queue ◄─ approve = queue when green (wbi.4)
     │                                                              │
     └── lane empty ──► coordinator ──► Alex          needs a passkey (wbi.4) ──► Alex
```

1. **Work comes in.** Unchanged: Alex agrees work with the coordinator, who files beads with a
   done-when, and sets each bead's assignee to a lane's agent and its order by priority.
2. **A developer is a standing agent per lane, with one generic brief.** Its manifest fixes its zone,
   reach and model, and gives it its own identity at mf, so mf knows which agent owns a branch
   without guessing. Its brief is the same for every developer: the microforge skill. It names no
   beads, so changing a lane's work never needs a restart. At start the agent fetches mf's current
   client from the forge's `mf-main` package, so the image's copy can't go stale.
3. **A developer pulls its own work.** `bd ready --assignee <me> --claim` gives it the next ready bead
   and marks it in progress. With none, it tells the coordinator "lane empty" and hibernates.
4. **A developer pushes and hibernates.** The head commit's message is the review notes. Nobody waits
   on CI: a failure wakes the developer with the failing job (mf-wbi.3); a pass on a head with no
   verdict is a review request by itself, which tells the reviewers (mf-wbi.3). `mf review draft`
   keeps an unfinished branch from asking.
5. **The reviewer wakes on events and sweeps.** It wakes on "green and needs review", and every time
   it wakes it also lists every branch that needs review (`mf queue`), so a lost message can't
   strand a branch. Approving queues the branch when its CI is green (mf-wbi.4). Changes wake the
   developer (mf-wbi.2).
6. **Queue and merge.** A drop wakes the developer and the reviewer (mf-wbi.1). A conflict with main
   wakes the developer (mf-wbi.2). A branch that needs a passkey tells Alex (mf-wbi.4).
7. **A merge closes its bead and wakes the developer.** The bead the merged commits name is closed
   with the merge's commit; the developer is told and takes its next bead (step 3).
8. **The coordinator keeps lanes fed.** It wakes on two signals only: "lane empty", and "an agent
   holding open beads ended instead of hibernating" (from wicket), which it restarts. It reports to
   Alex and agrees the next work.

## What each step needs

| Step | Exists | To build |
|---|---|---|
| 2. Own identity per agent | OIDC ID tokens from wicket (mf-9o4, merged); mf-hz1 "agents reach mf without hand-minted tokens" | Agents' boxes present their wicket identity to mf instead of the shared mf-dev token (under mf-hz1). |
| 2. Current mf client | `mf-main` package on every main build | The skill's first step downloads it to `/workspace/bin`; the manifest puts that first on `PATH`. |
| 2. One brief | The microforge skill | The skill describes this loop; manifests' tasks shrink to "you are mf's developer for lane X; follow the microforge skill". |
| 3. Pull work | `bd ready --assignee --claim` | The skill says it. The coordinator assigns to the lane agent's name. |
| 4. CI result and reviewable heads | `wake::review_requested`, `wake::queue_notice` | mf-wbi.3. |
| 5. Reviewer sweep | `mf queue` | Its brief: on every wake, review what `mf queue` says needs review. A filter for that state if `mf queue` lacks one. |
| 5. Approve queues when green | `mf merge --queue --when-green` (mf-6ub) | mf-wbi.4. |
| 6. Changes, conflicts, passkey | `wake::queue_notice` | mf-wbi.2, mf-wbi.4. |
| 7. Close on merge, wake the developer | Commits name beads; mf-8oh lists open ones nightly | mf closes a bead when the merge it names lands (Beads over its link), and tells the bead's owner. |
| 8. Ended agents | wicket knows a session ended | wicket tells the agent's starter when an agent with open work ends without hibernating (to ask wicket). |

## Not proposed

- A scheduler inside mf that starts agents. Starting, sizing and stopping agents stays wicket's and
  the coordinator's; mf only says what happened.
- Agents choosing their own beads from the whole backlog. The coordinator assigns, so Alex's priorities
  hold; agents only pull what is assigned to them.

## Decision

For Alex: whether this is the loop to build, and in what order.
