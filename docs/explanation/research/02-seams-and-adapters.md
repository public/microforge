# mf's seams: parts another forge can stand in for

Status: design note for Alex to agree before any code (Alex, 2026-12-16). Nothing here is built.

The question began as "how do merge queue tools for GitHub work, and how could GitHub be a pluggable
backend for mf's queue, and mf in general?". Alex then narrowed it: "the idea is that mf's
components can be linked together or swapped out for parts other forges can offer. This exercise is
about finding the right seams."

Decided so far (Alex, 2026-12-16):

- Refactor mf around the seams.
- The adapters are compiled into mf as Rust traits. There is no wire protocol for now.
- This doc comes first; beads for the first refactor come after it.

Where a claim comes from a primary page, it links that page. *(unverified)* marks a claim taken from
a search summary or a vendor's own description.

## The map

```
                 people & agents (CLI, web, API)
                           │
                    [9] identity: who is acting
                           │
   ┌───────────────────────┼─────────────────────────────────┐
   │ mf                    ▼                                 │
   │   ┌────────────── CHANGE REQUESTS ──────────────┐       │
   │   │ branch + review request (mf) · PR (GitHub)  │       │
   │   └──────┬───────────────┬──────────────────────┘       │
   │      [5] reviews     [6] enqueue                        │
   │          ▼               ▼                              │
   │       ┌──────── MERGE QUEUE ────────┐   [8]  HUMAN     │
   │       │ stack · batch · bisect      │◄─────► APPROVAL   │
   │       │ adaptive size               │        passkey    │
   │       └─┬─────────┬─────────────┬───┘                  │
   │  [3] run CI   [4] CI result  [1] land: compare-and-swap │
   │         ▼         │             ▼                       │
   │   ┌──── CI ─────────────┐   ┌──── GIT HOST ──────────┐  │
   │   │ scheduler (spool)   │   │ refs · objects         │  │
   │   │ → runners (boxes)   │◄──┤ [2] push gate (hook)   │  │
   │   │ → results (notes)   │[1]│ "ref changed"          │  │
   │   └─────────┬───────────┘   └──────────┬─────────────┘  │
   │        [7] artifacts             [7] LFS objects        │
   │             ▼                          ▼                │
   │        PACKAGES · RELEASES · LFS (S3)                   │
   └──────────────────────────┬──────────────────────────────┘
                        [10] events out: notify
```

| Seam | What crosses it | mf's part | GitHub's part |
|---|---|---|---|
| 1 refs | read refs; compare-and-swap a ref; "ref changed" events | bare repo, post-receive hook | [Git refs API](https://docs.github.com/en/rest/git/refs#update-a-reference) (`force: false` is fast-forward only); `push` webhook |
| 2 push gate | accept or refuse one ref update, knowing who and what | `update` hook, before the push lands | rulesets: fixed rules, no custom code |
| 3 CI trigger | "run this repo's jobs on sha X of ref R" | spool row | push to a branch; `workflow_dispatch` |
| 4 CI result | pass/fail and jobs for sha X | CI note (git notes) | check runs; commit statuses |
| 5 reviews | a verdict, by whom, on head sha X | mf reviews | PR reviews |
| 6 change request | "this branch wants review and merge" | branch + review request | pull request |
| 7 artifacts | packages, release files, LFS objects | mf packages + S3 | Packages, Releases, LFS |
| 8 human approval | "a person signed off on exactly this" | passkey: a WebAuthn signature over the action's text, kept as proof (`src/passkeys.rs`) | environment required reviewers, which pause a deployment until someone approves; and [custom deployment protection rules](https://docs.github.com/en/actions/deployment/protecting-deployments/creating-custom-deployment-protection-rules), where a GitHub App decides *(unverified: page not read)* |
| 9 identity | which principal, with which rights | mf tokens | users; GitHub Apps |
| 10 events out | CI ran, a review was given, a merge happened | notify.toml | webhooks |

What the map shows:

- **The queue consumes seams 1, 3, 4, 5 and 8. It is not itself a seam.** So mf's queue can run over
  GitHub's git host, while GitHub's queue cannot run over mf's.
- **CI is three parts: a scheduler, runners and a results store.** Through seams 3 and 4, mf's
  runners can report as GitHub check runs, and mf can read results that GitHub Actions produced.
- **Seam 8 works in both directions.** mf could use GitHub as the approver: it creates a deployment
  to an environment such as `land-human-only` for one candidate's sha, and the environment's
  required reviewers approve it. Or GitHub could use mf as the approver: mf's App answers a custom
  deployment protection rule, after Alex signs the exact action with his passkey. The two differ in
  strength. A GitHub approval is a click in a signed-in session. An mf approval is a signature over
  the action, which anyone can check again later.
- **Seam 2 is the weak seam.** Only mf runs code before a push lands. On another host, mf can only
  refuse to *land* a change, through seam 1. That holds as long as nothing but mf may move main.

## The design

### One trait per seam, with mf's code as the first adapter

A sketch. The names and signatures are not final.

```rust
trait Refs           { fn resolve(&self, r: &str) -> Option<Sha>;
                       fn swap(&self, r: &str, new: Sha, old: Sha) -> Swap;  // Ok | Moved(now)
                       fn sync(&self) -> Result<()>; }                        // into the working copy
trait CiTrigger      { fn run(&self, r: &str, sha: Sha, why: Why) -> Result<()>; }
trait CiResults      { fn result(&self, sha: Sha) -> Option<CiNote>; }
trait Reviews        { fn verdicts(&self, head: Sha) -> Vec<Review>; }
trait ChangeRequests { fn open(&self) -> Vec<Change>;
                       fn landed(&self, c: &Change, at: Sha);
                       fn say(&self, c: &Change, msg: &str); }
trait Approvals      { fn ask(&self, action: &Action) -> Ask;
                       fn state(&self, a: &Ask) -> Approval; }  // Pending | Approved(Proof) | Refused | Expired
// Artifacts, Identity, Notify: the same pattern.
```

### Four rules

1. **The queue is a state machine over these traits and nothing else.** It makes no `git::` calls
   and reads no notes directly. Its tests run against fakes; `testfx` is most of the way there.
2. **The working copy is not a seam.** Candidates are always built in mf's local bare repo, because
   squashing, `merge-tree` and bisection need real git, and GitHub's API has no cheap form of them.
   The `Refs` adapter keeps that copy in step with wherever the refs really live. (The other choice,
   a trait under every git call, was looked at and rejected: it would put GitHub's API under each
   of the queue's 34 git and CI-note calls and still need a local clone.)
3. **Events come in, and a reconcile repairs what they miss.** Each adapter turns its webhooks or
   hooks into one internal event type: a ref moved, CI finished, a review was given, an approval
   was signed. A periodic `reconcile()` per adapter fixes missed events. The queue never assumes it
   heard everything. rust-lang bors does the same: it resyncs every few minutes and ignores GitHub's
   check-suite-completed event, which can arrive early
   ([design](https://github.com/rust-lang/bors/blob/main/docs/design.md)).
4. **Adapters declare capabilities, and policy checks them.** For example:
   - mf's `Refs` declares `gates_pushes`.
   - GitHub's `Refs` declares `only_we_land` once mf's App is the only bypass actor on main.
   - An `Approvals` adapter declares whether it gives a verifiable `Proof`.

   mf refuses a repo's config if it would weaken a rule. A repo with human-only paths needs either
   an approval adapter that gives proof, or an explicit "a click is enough" in its config. The weak
   seams then show up as a refused config at startup, not as a silent gap.

### Choosing adapters, per repo

```toml
[repo.wicket]
refs      = "github:<owner>/wicket"
ci        = "mf"            # trigger + results
reviews   = "github"
changes   = "github"
approvals = "mf-passkey"    # can also answer GitHub's deployment protection rule
```

A repo with no section uses mf's adapter for every seam, which is today's behaviour.

## What isn't clean today

Modules that reach past each seam directly, on main at 16ef7d91:

| Seam | Modules calling it directly |
|---|---|
| 1 refs (`git::`) | audit, ci, diff, forge, hooks, issues, merge_queue, outcome, policy, repoconf, review, server |
| 4 CI result (`ci_note`, `write_ci_note`) | ci, forge, logstream, merge_queue, outcome, testfx, wake |
| 5 reviews | forge |
| 8 approvals (`passkeys::`, `human_only`) | forge, main, outcome, policy, server, web |
| 10 notify | ci, forge, merge_queue |

Not every `git::` call is seam 1. Reading trees, diffs and blobs works on the working copy, which
stays. Seam 1 covers only resolving, swapping and syncing the refs that *live elsewhere*.

## Worked example: GitHub

### How GitHub's merge queue tools work

| Tool | Where the candidate lives | Where the CI result comes from | How it lands |
|---|---|---|---|
| GitHub's own queue | a `gh-readonly-queue/<base>/pr-<n>-<sha>` branch per group | required checks; `merge_group` triggers Actions ([changelog](https://github.blog/changelog/2022-08-18-merge-group-webhook-event-and-github-actions-workflow-trigger)) | GitHub merges the group. FIFO; no bisection, no adaptive size ([docs](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)) |
| Mergify | a draft PR per batch *(unverified)* | the draft's checks | merges the originals; splits a failed batch ([batches](https://docs.mergify.com/merge-queue/batches)) |
| Trunk | `trunk-temp/*`, then `trunk-merge/*` | checks on `trunk-merge/*` | the App pushes; it is **Exempt** on a "Restrict updates" ruleset ([setup](https://docs.trunk.io/merge-queue/getting-started/configure-branch-protection)) |
| Aviator | a draft PR holding every PR ahead of it ([parallel mode](https://docs.aviator.co/mergequeue/concepts/parallel-mode)) | the draft's checks | a squash by default; opt-in fast-forward ([fast-forwarding](https://docs.aviator.co/mergequeue/concepts/fast-forwarding)) |
| Graphite | stacks *(unverified)* | checks on the batch | the App is on the bypass list, "Always allow" ([setup](https://graphite.com/docs/set-up-merge-queue)) |
| rust-lang bors | `automation/bors/auto-merge`, then pushed to `automation/bors/auto` for CI | the workflow-completed webhook, then a listing of the check suite | `PATCH .../git/refs/heads/{branch}` with `{sha, force}` ([operations.rs](https://github.com/rust-lang/bors/blob/main/src/github/api/operations.rs)) |

What they share is what the GitHub adapters must do:

- **The candidate is a real branch.** Actions and third-party CI fire on `refs/heads/*`, so mf's
  `refs/mf/queue/<id>` would run nothing on GitHub. If GitHub CI must run, `CiTrigger` pushes
  `mf-queue/<id>`.
- **Landing is a compare-and-swap by an App that may bypass the rules.** A GitHub App can be a
  bypass actor ([about rulesets](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/about-rulesets)).
  A 422 means main moved. `step_repo` already rebuilds when main moves, since it resolves main
  fresh on each step.
- **A PR shows "merged" when its head becomes reachable from the base**
  ([about PR merges](https://docs.github.com/en/pull-requests/collaborating-with-pull-requests/incorporating-changes-from-a-pull-request/about-pull-request-merges)).
  mf already moves a branch to its tested candidate before main fast-forwards, so the PR is marked
  merged. That needs a push to the PR's branch: easy for branches in the repo, but possible for a
  fork only if its author allows edits by maintainers. Otherwise `ChangeRequests::landed` closes
  the PR with a link to the commit.

### GitHub's adapters

| Seam | GitHub adapter |
|---|---|
| 1 refs | fetch on `push` webhooks and on reconcile; `PATCH` with `force: false`; declares `only_we_land` |
| 3 / 4 CI | either mf's adapter (mf runs CI and posts a check run to the PR), or GitHub's (push `mf-queue/<id>`, read check runs into a `CiNote`) |
| 5 reviews | PR reviews on the head sha become `Review`s, so the approve-on-head rule (mf-5k5) holds |
| 6 changes | open PRs become queue entries; mf comments when it drops a PR and closes the PR when it lands |
| 8 approvals | mf's passkey, also answering GitHub's deployment protection rule; or GitHub environments, if a click is enough |
| setup (Alex's) | a GitHub App with contents, pull requests and checks read/write; installed on the repo and exempt on main's "Restrict updates" ruleset |

## Plan

1. **Seam 1 and seam 4 behind traits, with mf's adapters only.** No change in behaviour, and the
   queue's tests pass unchanged. The queue needs these two first.
2. **Seams 5, 6 and 8 behind traits.** Same rule: mf's adapters only, no change in behaviour.
3. **Capabilities and per-repo adapter config.** A repo with no section behaves as today. A config
   that would weaken a rule is refused.
4. **GitHub adapters for seams 1, 4, 5 and 6, then 8**, against a fake GitHub API. Tests cover a
   422 on landing, a fork PR without maintainer edits, and a missed webhook healed by reconcile.
5. **First user:** wicket's GitHub mirror (parked on wk-wk561). It would stop being a one-way copy
   and start taking PRs.

Steps 1–3 are worth doing even if 4 never happens: the queue becomes a state machine testable
against fakes, and each seam's rules sit in one place.

## What a host with no push gate loses

mf refuses some pushes before they land (`src/hooks.rs`). On GitHub, each of those checks becomes:

| mf refuses at push time | On GitHub |
|---|---|
| any push to main except through `mf merge` | kept: a ruleset on main that only mf's App may bypass |
| a release tag moved, deleted or reused; a protected tag made by anyone but an owner | kept: tag rulesets |
| a push to anything but a branch | kept: GitHub accepts only branches and tags |
| an agent's token pushing outside its own branches (e.g. only `agent/*`) | lost: anyone with write access can push any branch without a ruleset |
| a Git LFS pointer whose object was never uploaded | lost at push; mf refuses to land it instead |

So main and release tags stay protected. Two checks weaken: agents' branch scopes, and the LFS check,
which moves from push time to landing. Nothing lands without the queue either way.

Decided (Alex, 2026-12-16): "if you swap out a different backend some capabilities might change."
A repo whose adapters can't do a check loses it. Rule 4 makes that visible: mf lists, per repo, the
checks its adapters can't do, rather than hiding the gap.
