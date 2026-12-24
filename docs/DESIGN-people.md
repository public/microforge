# People in mf: OIDC sign-in, mf's own authorization (mf-spl.7)

Status: design, revised after review (mf-spl.7.1, round 2). Nothing here is built yet. The
build beads are mf-spl.7.2 to .7.7 (see [Build order and beads](#build-order-and-beads)).

## In one paragraph

mf stops depending on wicket to know who a person is. A **person** is an OIDC subject,
`(issuer, sub)`, from the provider mf is configured with (Alex's: Pocket ID at
`https://id.prol.etari.at`). With no provider configured mf keeps its own passkey sign-in, as
today. **What anyone may do is mf's own** (typed grants, groups, forge roles), never the
provider's. **Agents stay as they are**: mf tokens and signed identity tokens from issuers mf
trusts (wicket's among them). An agent's token may name the person it acts for in an
`acting_for` claim, and then gets no more than both may do. **Services** (runners, health checks,
wicket's egress) belong to the forge, not to a person. **Approvals** stay passkeys owned by a
person, behind a small approver interface. A person mf can no longer **verify** at the provider
loses their rights within days; **removing** a person ends everything they and their agents hold,
at once, audited. Today's `alex` becomes a person without rewriting history.

## What is there today

What this builds on, and the weak points the review found in it:

- **Tokens** (`tokens` in mf.db): a hash, a `user` string (the person, typed at `mf token add
  --user`), an optional `agent`, flags, expiry. The `user` string is the only notion of a person.
- **Grants** (mf-hz1.2): `(principal, repo, role)`, with principal a bare string: an agent's name
  or a person's. `grants::held` gives `Held::Legacy` to a principal with no grant **and no
  token**, which then keeps its own flags. Today only ID-token principals land there; any new
  kind of principal would too, so it is fail-open.
- **ID tokens** (`oidc.rs`, mf-9o4): a JWT from a configured issuer works as a bearer; mf.toml
  rules map its claims to `user = "alex"` plus flags. The actor is the `agent` claim, else the raw
  `sub`; only the claim is name-checked. Agents from two issuers with the same actor name share
  that name's grants.
- **Passkeys** (`passkeys`, `sessions`, `approvals`): keyed by the `user` string. A passkey signs
  a person in (a read-only page session) and signs approvals of exact actions (protected merges;
  token renewals, mf-hz1.6). `approvals.rs` is already a seam (`Approvals` trait, mf-01i.2).
- **Caller headers** (`caller.rs`, mf-dlf.7): attribution only, never authorization.
- **Records** name actors by string: review verdicts, `branch_owner`, the merge queue's `by`,
  `identities`, both audit logs (hash-chained: a line is never edited).
- **Service tokens are alex's agents**: `runner.<profile>` tokens, mf-health's token and the mf
  token wicket injects for developers all have `user = alex`.
- **Hard-coded people**: `[wake] owners = ["alex"]`; whose passkey approves a protected merge is
  the merging token's `user`.

## Principals

Every grant, role and record is about a **typed principal**. Four kinds:

| kind | key | who | example |
|---|---|---|---|
| `person` | handle | a human, signed in by the provider or a passkey | `person:alex` |
| `group` | (issuer, group name) | a provider group, by its `groups` claim | `group:https://id.prol.etari.at#mf-devs` |
| `agent` | (source, name) | an agent: `source` is `mf` for an mf token's agent name, else the identity issuer's URL | `agent:mf#dev-identity-5`, `agent:https://wicket…#spiffe://…/a/dev1` |
| `service` | name | a forge-owned non-human: runners, health, wicket's egress | `service:runner.deploy`, `service:mf-health` |

Rules:

1. **Kinds never collide.** Grants store `kind`, `scope` and `name` as separate columns, so a
   `sub` of `person:alex` from an agent issuer is the agent `(that issuer, "person:alex")`, not a
   person. Agents from two issuers with the same name are two principals.
2. **Names are checked against everything.** An agent name may not equal a person's handle (live
   or tombstoned, see Migration) or a service name; `reserved_actor` reads `people` and
   `services`, not only `tokens.user`.
3. **Fail closed.** `Held::Legacy` (keep your own flags) survives only for old mf-token agents
   during the change, and never for a `person`, a `group`, a `service`, or any request that
   carries `acting_for`: those have exactly what grants give them, and nothing without one. This
   ships in .2, before `admit` can create a person with no grants.
4. **The display form** `person:alex` is for people and logs; mf matches on the columns.

## Data model

New tables in mf.db; existing tables gain columns where they name a principal.

```text
people
  handle         TEXT PRIMARY KEY  -- mf's stable key ("alex"); never changes, never reused
  display_name   TEXT NOT NULL     -- from the provider; always shown beside the handle
  email          TEXT              -- informative only (never used to match)
  state          TEXT NOT NULL     -- active | suspended (unverified) | removed | tombstone
  last_verified  INTEGER           -- last sign-in or refresh the provider accepted
  refused_since  INTEGER           -- first invalid_grant since then (starts the verify clock)
  created, created_by, removed_at, removed_by, removed_why

person_logins                     -- how a person proves who they are
  issuer, sub    PRIMARY KEY       -- the provider's iss and sub; "mf:local"/handle for passkey-only
  handle         TEXT NOT NULL REFERENCES people
  refresh_token  BLOB              -- `current`, sealed with mf's key; for verification (below)
  refresh_next   BLOB              -- a rotated token written before `current` is replaced
  bound_at, bound_by, last_signin

group_members                     -- the provider's `groups` claim, per verification
  issuer, grp, handle  PRIMARY KEY
  seen           INTEGER NOT NULL  -- expires on the person's verification clock

services
  name           TEXT PRIMARY KEY  -- runner.deploy, mf-health, wicket-egress
  created_by, created, note

forge_roles
  kind, scope, name, role  PRIMARY KEY   -- role: admin | steward (see Authorization)

removals                          -- one row per removal, for crash-safe completion
  handle, started, by, why, done
```

Changed:

- `grants`: `kind`, `scope`, `name` replace the bare `principal` (kept, written, for rollback);
  new `for_person` (a handle) on agent grants: the person this agent acts for.
- `tokens.principal_kind/name`: an mf token is a person's, an agent's (with `person`, the handle
  it acts for) or a service's. The old `user` column stays written.
- `sessions`: `person`, `method` (`oidc` | `passkey`), `issuer`, `sid`, `csrf`.
- `passkeys.user`, `approvals.user`: hold the handle.

Records (reviews, queue entries, audit lines) keep writing the bare name (`alex`,
`dev-identity-5`), as today. Handles and agent names can never collide (rule 2), so a bare name
in a record resolves to exactly one principal; nothing historical is rewritten.

## Configuration

```toml
[auth.people]
issuer        = "https://id.prol.etari.at"   # the people provider; absent: passkey sign-in only
label         = "pocket"                     # shown only; groups are keyed by the issuer URL
client_id     = "mf"
client_secret_file = "/run/secrets/mf-oidc"   # confidential client (mf holds it, never the CLI)
redirect_uri  = "https://home1.local:20000/auth/callback"
scopes        = ["openid", "profile", "email", "groups", "offline_access"]
admit         = "listed"     # listed: only people an admin added | "group:<name>" | any
verify_days   = 7            # refused (invalid_grant) this long: suspended (rights empty)
# unreachable_suspend_days = 30  # off by default: an unreachable provider suspends no one
session_hours = 12
cli_token_hours = 24         # a device login's person token (sliding, never past verification)
# passkey_signin = "admins"  # break-glass while the provider is down: admins | all | off

[[auth.oidc]]                # agents' identity tokens, as today, plus:
issuer = "https://wicket.example"
acting_for = "required"      # off (default: a claim is refused) | trusted | required
```

`[auth.people]` (who people are) and `[[auth.oidc]]` / `[auth.caller]` (who vouches for agents)
stay separate.

## Verification: how mf learns a person is gone at the provider

The provider decides whether a person exists; mf must hear about it within days, not at token
expiry. Only **an answer from the provider** counts: a provider mf can't reach says nothing about
anyone.

Each person has `last_verified` and, once the provider has refused their refresh token,
`refused_since`:

- a sign-in (browser or device) sets `last_verified` and clears `refused_since`;
- an hourly **refresh** pass: for each active person with a stored refresh token, mf exchanges it
  at the token endpoint (mf holds the client secret). Success sets `last_verified`, clears
  `refused_since` and replaces `group_members` from the new ID token's `groups`;
- **`invalid_grant`** (user deleted or disabled, but also an expired or rotated-away refresh token,
  or consent revoked by mistake) sets `refused_since` if unset. On that **first** refusal mf
  tells the person (their linked identity, else `[wake] owners` as "X has no inbox", as mf-hz1.6
  does) and `[wake] owners`: "sign in again within `verify_days` days or lose access". The
  person has the whole window to fix it, not a notice at the cut;
- **the provider unreachable** (connection refused, timeout, 5xx, a broken discovery or JWKS)
  changes nothing about anyone: rights are kept, the clock doesn't start, `[wake] owners` are
  warned once per outage (and again daily while it lasts), and the people page shows "provider
  unreachable since T". A hard cut-off for long outages is an explicit setting,
  `unreachable_suspend_days`, **off by default**;
- back-channel logout does not verify (it only ends sessions).

A person refused for `verify_days` (from `refused_since`) is **suspended**: their effective
rights are empty, so by the intersection so are their agents'; their `group_members` rows are
expired on the same clock; mf tells `[wake] owners` and lists them on the people page. Signing in
again lifts it. Suspension is not removal: nothing is deleted, and an admin decides whether to
remove.

**Rotation.** A provider may rotate refresh tokens: each exchange returns a new one and the old
stops working. A crash between the exchange and storing the answer would lose the only valid
token, and the next pass would get `invalid_grant` for a person who did nothing. So mf stores a
person's refresh tokens as a pair, `current` and `next`: it writes the new token to `next`
(committed) as soon as the provider answers, then promotes it to `current` and drops the old
one. A pass tries `next` first if it is set, then `current`; only when both are refused is it
an `invalid_grant`. A crash at any point leaves at least one token the provider accepts.

Passkey-only people (no provider) are not suspended: there is nothing to verify against.

To confirm before .2: Pocket ID issues refresh tokens for a confidential client with
`offline_access`. If it doesn't, the fallback is its admin API (an API key) polled for the
person's `sub`, with the same clock.

## Flows

### 1. A person signs in in a browser (authorization code + PKCE)

1. `/ui/signin` (or a `/ui/` page without a session) sends the browser to the provider's
   `authorization_endpoint` (from discovery, cached as `oidc.rs` caches JWKS), with
   `response_type=code`, random `state` and `nonce`, and `code_challenge` (S256). mf keeps
   `(state → verifier, nonce, next, expires 10 min)`.
2. The provider redirects to `/auth/callback?code&state`.
3. mf takes the `state` row (single use), exchanges the code with the verifier and its secret,
   and verifies the ID token: JWKS signature, `iss`, `aud` = client_id, `exp`/`iat` within skew,
   `nonce` equal to the stored one.
4. mf looks up `person_logins(iss, sub)`:
   - active or suspended person: go on (suspension lifts);
   - removed: refused, naming who removed them and when; audited;
   - unknown: admitted per `admit` (`listed`: refused, "ask an admin to add you"; a group in
     the claim; `any`). A new person gets a handle from `preferred_username`, made unique and
     never equal to an existing handle, tombstone, agent or service name. **No grants**: they see
     nothing until granted (rule 3).
5. mf replaces `group_members`, updates `display_name`, `last_signin`, `last_verified`, stores
   the refresh token, and starts a session (cookie `HttpOnly; Secure; SameSite=Lax`, with a
   per-session CSRF token required on every write). Audited `signin`.

An OIDC session carries the person's own rights (today's passkey session is read-only pages), so
CSRF protection ships with it in .2.

### 2. A person signs in from the CLI (device code)

The client secret stays with mf, so mf runs the device flow and the CLI only talks to mf:

1. `mf login` → `POST /api/login/device` (no token). mf starts the provider's device
   authorization and returns **its own** link, `/ui/login/device/<id>`, and the user code. The
   CLI prints both.
2. mf's page shows the code, where the request came from (address, time, `mf` version) and asks
   the person to check it matches their terminal before it forwards them to the provider's
   verification page (RFC 8628 §5.4: a phished code shows the victim someone else's request).
3. The CLI polls `GET /api/login/device/<id>`; mf polls the provider as RFC 8628 says.
4. On success mf verifies the ID token as in flow 1 and mints a **person token**: short-lived
   (`cli_token_hours`), extended on use while the person is verified, bound to the login's
   `sid`. Audited `signin` with `method=device`.

### 3. The provider signs a person out (back-channel logout)

mf registers `/auth/backchannel-logout`. It verifies the `logout_token`: signature, `iss`, `aud`,
`iat` within the last 10 minutes (the same window it remembers `jti`s for, so a replay is caught),
a fresh `jti`, the back-channel logout `events` claim, no `nonce`. Then it ends the sessions and
device person tokens with that `sid`, or with only `sub`, all of that person's. Agents' tokens and
passkeys stay: a logout is not a removal. Audited `signout` with `by: provider`.

### 4. No provider configured

Today's behaviour: passkey sign-in, enrolment by an owner token's one-time code. The person has
the login `("mf:local", handle)`. When a provider is added, the person binds their provider login
to the same handle (Migration), and the local login stays only as break-glass `passkey_signin`.

### 5. A passkey is enrolled

While signed in, `POST /api/passkeys/enrol` returns a one-time code for **the session's person**.
The passkey belongs to that person and goes when they go. The owner-token path stays for flow 4.

### 6. A person approves an action

mf's checks ask an **approver**, today's `Approvals` trait narrowed:

```rust
trait Approver {
    /// Ask `person` to approve exactly `action`, waiting until `until`; or find the approval
    /// already given or waiting for it.
    fn ask(&self, person: &Handle, action: &str, asked_by: &str, until: i64) -> Result<Ask>;
    fn state(&self, ask: &Ask) -> Result<Approval>;   // Pending | Approved(Proof) | Refused | Expired
    fn withdraw_all(&self, person: &Handle) -> Result<usize>;   // for removal
}
```

The only approver built is mf's passkeys (`PasskeyApprover`). Changes: with a provider, the
approval page needs the approver signed in as that person; prompts always show the handle beside
the provider's display name; a suspended or removed person can't approve.

**Not built now**: CIBA, RAR, a wicket approver. Possible later fallback for people without a
passkey: an OIDC re-sign-in (`prompt=login`, `max_age=0`) whose `nonce` is the action's digest,
accepted when `auth_time` is within a minute. Weaker than a passkey (a fresh sign-in, not presence
on a held device), so it would be per-repo opt-in.

### 7. An agent acts for a person

Agents keep their ways in: an mf token minted by a person, and an identity token from a trusted
issuer.

**The claim** (agreed with Oval; wicket uses the same name and shows it as its acting-for chain):

```json
"acting_for": { "iss": "https://id.prol.etari.at", "sub": "4f1c…" }
```

`sub` stays the agent. This is not RFC 8693's `act`, which names the *actor* with `sub` the party
acted for; mf documents `acting_for` as "the subject this agent acts for".

**Who may say it.** Each identity issuer sets `acting_for`:
- `off` (default): a token carrying the claim is refused;
- `trusted`: the claim is honoured; a token without it gets its own grant, but only a grant with
  no `for_person`;
- `required`: a token without the claim is refused.

**Agent grants name their person.** A person (or an admin) granting an agent writes `for_person`
on the grant. A token for that agent must act for that person: an identity token's `acting_for`
must resolve to `for_person`, an mf token's `person` must equal it. An issuer can't attribute an
agent's records or approval asks to anyone else, and an agent that drops the claim gets nothing
from a `for_person` grant.

**The rights** are the intersection, per repo: the lower role of (the agent's grant, the
person's effective role with their groups), push patterns intersected, `no_merge` and read-only if
either has them. The person must be active and verified. An `acting_for` naming an unknown,
suspended or removed person is refused, never downgraded.

## Services

Runners, mf-health and wicket's egress token are not anyone's agents. A **service** is a
forge-owned principal: created by an admin (`mf service add runner.deploy`), granted like anyone,
**not intersected with a person** and not ended by a person's removal. Its tokens are minted by an
admin and audited with who minted them. `runner.<profile>` tokens become services (the profile
name stays the token's agent name, so the runner API is unchanged).

The token wicket injects for developer boxes (today `mf-dev`, an agent of alex) is a service too,
`service:wicket-egress`, until wicket sends per-agent identity tokens with `acting_for`; then
those take over and the service's grant can be narrowed.

**Until then, removal does not reach agents using the injected token.** `wicket-egress` keeps
today's rights with no person behind it: removing or suspending a person ends their sessions,
their own tokens and agent tokens, and their agents' identity-token access, but an agent in a
wicket box using the injected token goes on working. To cut such an agent off in that step, stop
its box in wicket or narrow the service's grants. The removal preview and the people page say
so while `wicket-egress` exists.

## Authorization

- **Grants** as today, on typed principals; groups may hold grants (mf-njg). A person's effective
  role on a repo is the best of their own grant and their groups' grants on it or on `*`, and
  nothing while suspended.
- **Forge roles**, beside per-repo grants:
  - `admin`: today's "owner of everything": people, services, forge roles, every repo's
    settings and grants, server operations. Bootstrapped from the migrated owner.
  - `steward` (below admin): create and import repos (getting admin on what they create), see the
    whole CI board and drain, run server CI operations; cannot manage people, services, forge
    roles, or grants on repos they don't administer.
  A group may hold a forge role.
- **No rule names Alex.** Who approves a protected merge is per repo (mf-hz1.5):
  `approvers = ["person:alex", "group:pocket#release"]` in `.mf/config.toml`; none listed: the
  repo's admins. `[wake] owners` take `person:` and `group:` entries (a bare name is a handle).
- The provider never authorizes: `groups` only says membership; a group with no grants gives
  nothing.

## Removal

One admin action (`mf person remove <handle> -m why`, or the people page's button) ends
everything the person holds and everything that acts for them. It is crash-safe and audited:

0. **Guards**: refuse to remove the last active admin. The preview lists what will end
   (counts per step), with the handle beside the display name, and services the person minted
   (which stay).
1. **Intent**: append `person_remove_started` to the token log and insert a `removals` row.
   If mf stops before step 9, it finishes the removal at its next start (every step is
   idempotent).
2. **State**: `people.state = removed`. From here every request check refuses the person and
   anything acting for them (checks read mf.db per request).
3. **Sessions** deleted; **live streams** (log streams, `/api/watch`) of the person or their
   agents are closed (each stream re-checks its principal every few seconds, or on a removal
   signal).
4. **Tokens**: the person's tokens and every agent token with `person = handle` revoked.
5. **Agent grants** with `for_person = handle` deleted: identity-token agents lose them whatever
   their claims say.
6. **Merge queue**: entries and when-green requests queued by the person or their agents are
   dropped (their authors told why); and the queue re-checks the queuer's current rights when it
   builds a batch, so nothing queued by someone without them merges as `mf-queue`.
7. **CI**: queued and running jobs of pushes by the person or their agents are cancelled (main's
   CI of already-merged commits is not theirs and runs on).
8. **Approvals** waiting for them withdrawn (requests waiting on them lapse, telling the asker);
   **passkeys** deleted; their own grants, forge roles and `group_members` deleted; logins kept,
   marked removed, so the same `(issuer, sub)` is refused at sign-in, not admitted anew.
9. **Done**: `removals.done` set and `person_remove` appended, with the counts; `[wake] owners`
   told.

Repo settings that still name the person (`approvers`, `reviewers`, `main_watchers`) are listed
on the admin page as dangling; a repo whose only approver is gone refuses protected merges,
saying so. An `[[auth.oidc.rules]]` entry naming a removed or unknown person is disabled (logged
loudly at start and on each match), not fatal: mf still starts.

`mf person restore` lifts the removal of the login only; nothing else comes back.

**At the provider**: deleting or disabling a person there makes the next refresh fail with
`invalid_grant`, which warns them and the owners at once and suspends them `verify_days` later
(Verification); back-channel logout ends their sessions at once; an admin removes them in mf
for an immediate cut. Agents on wicket's injected token are not reached until wicket sends
`acting_for` (Services).

## Pages

- **My page** (`/ui/me`): what waits for me (approvals, review requests, merges needing my
  passkey: today's `/ui/needs`), my sessions (end one), my tokens and agents with last use and
  expiry (revoke; mf-hz1.6 renewals), my passkeys, my groups and when they were last verified.
- **People** (`/ui/people`, admins): each person with handle, display name, state, logins, last
  verified, groups, forge roles, and the repos they may use with which role (own and by group);
  services with their grants and minters; add a person (by issuer + sub, or pre-admit by
  username); **one Remove button** per person, which shows the preview (step 0) and asks for a
  passkey approval of "remove person <handle> (<display name>)".

## Migration (today's `alex`)

At the first open of mf.db by the new build, once, in one transaction:

1. Every distinct `tokens.user`, `passkeys.user`, `sessions.user`, `approvals.user` becomes an
   active `people` row (handle = that string, login `("mf:local", handle)`). An owner gets the
   forge role `admin`.
2. **Tombstones**: every other name found in both audit logs, review notes, `branch_owner`,
   `identities` and grants that is neither a token agent nor a person becomes a `tombstone`
   handle: reserved, no login, never admitted or bound except by an admin naming it explicitly.
   No later sign-in can take a handle and inherit its history.
3. **Grants rewritten** to typed principals: a name that is a person → `person`; a token's agent
   name → `agent:mf#name` with `for_person` = its token's `user`; `runner.*` and agent names an
   operator lists (`mf-health`, `mf-dev`) → `service`, with their tokens moved to the service.
   Grants are state, not the chain, so they are rewritten, with one `grants_migrated` audit line
   listing old → new.
4. One `people_migrated` line in the token log: the people, tombstones and services made.
5. Git refs, review notes and audit logs are not touched; bare names in them resolve to one
   principal each (rule 2), and the chain still verifies.

**Binding to the provider** (needs .2's callback): `mf person bind <handle>` (an admin, or the
person by local passkey session) returns a one-time link; following it signs in at the provider
and binds that `(iss, sub)` to the handle. Audited `person_bind`. Alex does this once for Pocket
ID. Until bound, `admit = "listed"` (the default) refuses an unknown login, so no second "alex"
appears.

Rollback: the bare-name grant rows stay written (see below), so the previous build runs on a migrated mf.db.

### What mf-spl.7.3 built, where it differs from the above

Agreed with the coordinator during mf-spl.7.3; .2/.4 build on these.

- **One typed key in the existing column**, not new `kind`/`scope`/`name` columns: a person's
  grants are held as `person:<handle>`, an agent's under its bare name (agent names carry no
  `:`). The primary key and every agent grant stay as they are, so the previous build still
  reads them. `grants_typed` (one transaction with its meta key, so a restart mid-way changes
  nothing and a second run does nothing) copies a person's bare grants to `person:<handle>`
  and keeps the bare row, with one `grants_typed` audit line. Until a later bead drops it,
  every write and removal of a person's grant is mirrored to the bare name (not for a name
  that is also an agent's: that bare row is the agent's), so the previous build still runs on
  a migrated mf.db; the new build reads people only under `person:`, and the API doesn't list
  the mirrors. `agent:mf#name`, `for_person` and services come with .2/.7.7.
- **The grants API** takes `person:<h>`, `agent:<name>` or a bare name. A bare name matching
  both an active person and a token's agent is refused ("say person:X or agent:X");
  `agent:` naming a person is refused.
- **Tombstones by how the name was seen.** A name seen as a person (a `user`, `on_behalf_of`)
  is reserved for both people and agents. A name seen only as an actor reserves it as a
  person's handle but not as an agent name, since agent names (`rev-<bead>`) are reused.
- **One ID-token actor name, one issuer** (until .2/.4 key agents by `(iss, sub)`): the first
  issuer to name an actor keeps it, recorded in `oidc_actors(actor, issuer, first_seen)`; a
  second issuer naming it is refused, as is an actor naming a person mf holds. The claim is made
  only once every other check passed. The first issuer after this build is deployed wins, not
  the one that named it before: mf kept no issuer per name until now.
- **A fresh data root migrates silently**: `people_migrated` and `people_history_scanned` lines
  are written only when something was made. Each repo's history (audit log, review verdicts,
  threads) is scanned once at `mf serve` start (`people_history_scanned`), not in the mf.db
  transaction.
- **Forge admin**, in the migration and from a token added on the server's machine: only a
  person with an unexpired owner token of no agent, every repo (`repos` unset), not read-only or
  no-merge, AND a live `admin` grant on `*`.
- **A name both a person's and an agent's** (possible before): the person is made all the same
  (`also_agents` in `people_migrated`); the agent keeps its bare grants, and `agent:<name>`
  names it in the API. A person that can't be made is listed in `skipped` with why.
- A token minted over the API never makes a person: its user must already be one.
- `mf token add --root --user` must name an active person; `--new-person` creates one.
  `mf person list` shows people and tombstones.

## Build order and beads

| order | bead | what | depends on |
|---|---|---|---|
| 1 | **mf-spl.7.3** migration, typed principals | `people` (with tombstones), typed grant principals and the rewrite, `tokens.principal_*`, name checks against people/services, `--user` must name a person, audit lines | — |
| 2 | **mf-spl.7.7** services (new) | `services`, `mf service add`, runner/health/egress tokens moved to services | .3 |
| 3 | **mf-spl.7.2** OIDC sign-in | `[auth.people]`; flows 1–3; **`mf person bind`** (moved from .3: needs the callback); **CSRF** on session writes; **Legacy closed** for people, groups, services and `acting_for`; verification and suspension; mf's device page | .3 |
| 4 | **mf-spl.7.4** approver, acting-for, removal | `Approver` over passkeys; `acting_for` with per-issuer `off/trusted/required` and `for_person` grants; the intersection; removal steps 0–9 including queue and CI | .3, .7, .2 |
| 5 | **mf-spl.7.5** groups, roles, owners | `group_members` from the claim (expiring with verification); group grants (mf-njg); `steward`; per-repo `approvers` (mf-hz1.5); `[wake] owners` as people/groups | .2, mf-njg, mf-hz1.5 |
| 6 | **mf-spl.7.6** pages | `/ui/me`, `/ui/people` with the Remove preview and button | .4 (.5 for groups) |

Changes from the filed split, from the review:
- **New bead mf-spl.7.7 (services)**, before .4: without it the intersection and removal break CI
  and health, which run as alex's agents.
- **.3 grows**: typed principals and the grants rewrite, tombstones.
- **.2 grows**: `mf person bind` (from .3), CSRF, Legacy closed, verification/suspension. If too
  big, split as .2a browser + bind + CSRF + Legacy, .2b device + back-channel + verification.
- **.4 grows**: queue and CI in removal, the intent line, the last-admin guard, `for_person`.
- **mf-hz1.6** (token renewal, in review) works unchanged: asks are by handle; a suspended person
  can't approve, which renewals inherit.
- **wicket's side** (persons as OIDC `(iss, sub)`, sending `acting_for`) is wicket's bead; mf's
  issuer setting stays `trusted` until wicket sends the claim on every token, then `required`.

## What it breaks

For **people (Alex)**:
- Nothing on migration day: tokens, passkeys, sessions and history keep working.
- `mf token add --root --user <name>` for a name that isn't a person is refused (`mf person add`
  first). Tokens for runners and health checks are minted as services.
- With a provider, page sign-in goes through it; passkey sign-in stays as break-glass.
- A person the provider refuses (invalid_grant) for 7 days is suspended, warned from the first
  refusal; a provider outage suspends no one unless `unreachable_suspend_days` is set.
- While the provider is down nobody can sign in through it: break-glass passkey sign-in (admins by
  default) lets an admin in, with their own rights (a suspended admin keeps admin for that
  session, audited `break_glass`); it verifies nothing and lifts no one's suspension.

For **agents**:
- An agent's rights become the intersection with its person's. Alex's agents: no change while
  Alex is admin and verified.
- An identity token with `acting_for` from an issuer set to `off` is refused; one naming an
  unknown, suspended or removed person is refused (was: its own flags).
- An agent can no longer use a name equal to a person, tombstone or service.
- An `[[auth.oidc.rules]] user` naming no active person disables that rule (was: maps to it).

For **wicket**:
- `[auth.caller]` and `Wicket-Caller` unchanged (attribution only).
- The injected developer token becomes `service:wicket-egress`: same secret, same rights, no
  longer ended by removing alex.
- Once wicket sends `acting_for` naming the people provider's `iss` and `sub`, mf intersects; the
  deploy's mf.toml sets wicket's issuer `acting_for = "trusted"`, later `"required"`.
- deploy's mf.toml gains `[auth.people]` and the client secret (a wicket secret, as a file).

## Testing without a real provider

A **fake people provider** in `testfx` (tiny_http, as `oidc.rs`'s tests already serve discovery
and JWKS):

- discovery with every endpoint below; JWKS (EdDSA and RS256, rotatable);
- `/authorize` that redirects at once with a code for a test-chosen `(sub, name, groups)`,
  remembering `code_challenge` and `nonce`;
- `/token` for codes (checks secret and PKCE verifier), refresh tokens (can answer
  `invalid_grant` for a deleted user) and device codes (pending, `slow_down`, approved, expired);
  switches for a wrong `nonce`, `aud`, `iss`, expiry or signature;
- a signer of `logout_token`s that POSTs them to mf.

A **fake agent issuer** (a second JWKS server) that signs identity tokens with or without
`acting_for`, and a **third issuer** with the same actor names, for the collision cases.

Tests per bead (unit tests against `serve_here`; the e2e ones against `mf serve`):

- **.3**: a today-shaped mf.db (tokens, passkeys, grants, audit lines naming a revoked user)
  migrates: people, tombstones, typed grants, both audit lines; history resolves; the chain
  verifies; a second open changes nothing; the old build's columns still read; `--user` of an
  unknown name refused; an agent named like a tombstone refused.
- **.7**: runner, health and egress tokens work as services after migration and survive
  removing their minter.
- **.2**: refresh with rotation: the provider rotates, mf crashes (the test stops the pass)
  after the exchange and before `current` is replaced, and the next pass still verifies with
  `next`; an unreachable provider (the fake stopped, then 503) keeps rights, warns owners once,
  and starts no clock; the first `invalid_grant` warns the person and owners, the suspension
  comes `verify_days` later, and a sign-in in between clears it;
  code flow; each wrong claim refused; `state` single use; PKCE mismatch; `admit`
  listed/group/any; an admitted person with no grant sees nothing (Legacy closed); bind; CSRF
  missing → refused; device flow through each provider answer, with mf's page showing the code;
  back-channel logout by sid and by sub, a replayed or old `iat` refused; refresh passing keeps a
  person verified, `invalid_grant` for `verify_days` suspends them and empties their agents'
  rights and groups, a sign-in lifts it; no provider = today's passkey tests unchanged.
- **.4**: the passkey approver passes today's approval tests through the interface (software
  passkey, as mf-hz1.6's tests sign); `acting_for` off/trusted/required; `for_person` mismatch
  refused; the intersection per repo; a sub of `person:alex` from the agent issuer is an agent;
  same actor from two issuers, two principals; removal with a queued merge and a running CI job
  in flight: the entry dropped, the job cancelled, sessions, tokens, agent grants, approvals and
  passkeys gone, one started and one done line; a crash between steps finished at restart; the
  last admin can't be removed; a rule naming the removed person is disabled and mf restarts.
- **.5**: groups from the claim replace the snapshot and expire with verification; group grants;
  `steward` limits; per-repo `approvers`; `[wake] owners` groups.
- **.6**: pages for a person and an admin; the Remove preview's counts match what removal ends.

## Open questions for Oval and Alex

1. `admit` default `listed`, or membership of a Pocket ID group?
2. `verify_days = 7` after the first refusal: right for Alex? (An outage suspends no one unless
   `unreachable_suspend_days` is set.)
3. Is `steward` the forge role wanted, or two (repo creator; server operator)?
4. Which tokens besides `runner.*`, mf-health and mf-dev become services at migration?
