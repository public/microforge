# Credentials

mf accepts its own tokens, OIDC ID tokens and, when configured, a signed caller header. Grants
say what a principal may do on a repository.

## Tokens

Tokens live in the server's SQLite database, `MF_ROOT/mf.db`. An older `users.toml` is imported
once on first start and then ignored. Every token may do everything but move main, unless it is
read-only: for example,

```sh
mf token add --agent ci-puller --repos demo --expires 90d --read-only
```

mints a token that may GET, HEAD and git fetch, and nothing that writes (push, merge, CI runs,
reviews, publishing, minting). It is for a credential held outside the forge's own user, such as
an installation pulling builds. A read-only token mints only read-only tokens, so none ever
widens.

Two more scopes are for agents that submit work to a reviewer agent who decides if it merges:

- `--push 'agent/*'` lets a token push only branches matching its patterns (a trailing `*` for
  the rest of the name; comma-separate several; the update hook refuses any other ref, Beads'
  `refs/dolt` included).
- `--no-merge` makes it a developer's token. It reads, pushes, runs CI (`mf ci run`), asks for
  review (`mf review request`), answers review threads — opens, replies to and marks addressed
  (`mf review comment`, `mf review reply`, `mf review addressed`), never resolves, dismisses or
  reopens — and owns its own branch's queue failure (`mf own`). It does nothing else: no merge,
  merge queue, approval, review verdict, tag, publish, token or administration.

A developer is `--agent dev1 --repos demo --push 'agent/*' --no-merge`; its reviewer is the same
without `--no-merge`. A scoped token mints only tokens as narrow as itself (patterns within its
own; `--no-merge` kept), and every push and merge is recorded as `<agent> for <person>`.

## Grants

mf manages no accounts, only grants: "this principal has this role on this repo" (`*` for all).
The roles each include the one before:

- `read`: fetch and read.
- `write`: push `agent/*` or its own patterns, run CI, ask for review, answer review threads,
  and own a branch's queue failure.
- `maintain`: approve, review verdicts, merge and queue merges.
- `admin`: the repo's grants, settings and tags; an owner's powers on that repo.

```sh
mf -R demo grant add dev1 maintain --push 'agent/*' --expires 30d
mf -R demo grant list
mf -R demo grant rm dev1
```

Only an owner or the repo's admin changes grants; each change is audited. A principal is the
actor records name (a token's agent, else its person). Tokens made before grants migrated once to
the equivalent grant (owner: admin, agent: maintain, `--no-merge`: write, `--read-only`: read,
`--repos` and `--read-repos` per repo), and a new token writes its own.

A request's rights are its principal's grant on the repo (the repo's own grant beats `*`); the
token's flags only narrow them, so a second token of the same principal never widens. A principal
with tokens and no grant on a repo reaches nothing there. One mf holds no token for (such as one
from an ID token) keeps its rule's flags until it has a grant; an ID token's person uses its
rule's flags everywhere, because mf records nothing to cap them by.

- `admin` lifts only an owner-role token: an agent's token with an `admin` grant is capped at
  `maintain`, as a token's own flags always cap its grant. Give an owner's token admin.
- A repo's own grant that expired is no access, not a fall back to `*`.
- Requests about no one repo read the grants too: tokens, identities and repo creation take the
  token's flags capped by the principal's best grant; owner powers there (identities,
  `mf repo import` needs admin, `mf repo create` needs maintain) need the role on `*`. A principal
  with tokens and no live grant gets nothing but `whoami`. Repo lists show the repos it may read.
- Minting a token over the API is capped by the minter's grant on every repo the new token covers
  (read mints nothing, write mints only no-merge tokens within its push patterns) and never raises
  a grant. Only a principal mf has no grant or token for gets grants, equal to the new token, so
  naming an existing or removed principal revives and widens nothing.
- `mf hook` tag checks read the role the server set from the resolved grant (`MF_ROLE`,
  `MF_NO_MERGE`).

## OIDC ID tokens

mf also accepts a JWT ID token from a trusted issuer, as `Authorization: Bearer` or as git's
Basic password, beside mf tokens. The issuer and its JWKS are fetched over https (http only from
localhost), and `mf config check` and `mf serve` refuse a broken `[[auth.oidc]]`. It checks the
JWT itself, not an RFC 8693 exchange: the caller can only attach the token it holds, and the token
is already short-lived and per run. In `mf.toml`, read per request:

```toml
[[auth.oidc]]
issuer = "https://issuer.example.com"   # = the token's iss and the discovery document's issuer
audience = "mf"
# jwks_url = "..."  ca_file = "/path/ca.pem"  max_lifetime_s = 3600  skew_s = 60
# jwks_ttl_s = 3600  jwks_min_refresh_s = 30   # keys are cached, refreshed on an unknown kid
[[auth.oidc.rules]]                      # in order; first match wins; none matching: 403
match = { zone = "dev" }                 # claim == value, or one of a list; an array claim contains it
user = "me"                              # the person it acts for
repos = ["demo"]                         # required: ["*"] for every repo
push = ["agent/*"]
read_repos = ["*"]                       # optional: repos it may only read
no_merge = true                          # also read_only = true, or role = "reader"; never owner
```

ES256, EdDSA and RS256 verify against the issuer's JWKS. `alg: none` and the rest are refused, as
are a wrong issuer, audience, signature, an expired or not-yet-valid token, or one living longer
than `max_lifetime_s`. The actor is the `agent` claim (a plain name, never `runner.*`), else the
`sub`, whatever its form (`spiffe://...`, `repo:...`), but never `person:...`: that is how mf names a
person. It is audited as that, and the sub is recorded as its identity at the `wicket` provider on
first use. It never replaces a link already there, and it is recorded only when the name is the whole
sub or its last path segment: the `agent` claim is the issuer's word, so a JWT cannot claim another
actor's name for its sub. CI and review notices then reach it with no `mf identity add`.

A name with a right of its own (a repo's reviewer, an agent that reads an archived repository or the
backup status) is accepted only from the identity an owner registered for it with `mf identity add`,
so register that first. One recorded on first use, which `mf identity list` marks, doesn't count: add
it to register it. Links that an mf before this distinction recorded are not marked and do count, so
look at the name's link before you give the name a right. While mf can't read whose a name is, it
answers 503.

A repo whose `.mf/config.toml` doesn't parse on main has no reviewers until it is mended. Agents still
sign in, but while such a file doesn't parse or can't be read, only an owner's own token can mint a
token with a new agent name; any other token mints its own name only. mf's log names the repo. An
archived repository's file doesn't count.

With several issuers, an actor's name belongs to the first one that used it, and the others are
refused it. To give it to another:

1. Stop the old issuer from naming it (its rules in `mf.toml`), or it may take the name back first.
2. Stop mf, run `sqlite3 <data root>/mf.db "DELETE FROM oidc_actors WHERE actor = '<name>'"` and start
   mf again. A `'` in the name is written twice. The next issuer to use the name has it.
3. The name's identity stays as it was. Link the new one: `mf identity add <name> wicket <sub>`.

## Who is calling: `Wicket-Caller`

A trusted proxy can add `Wicket-Caller` to a request to mf: a signed envelope naming the calling
agent (a spiffe id) and, when it has one, its session. mf verifies the header and records the
caller per branch: the last push's, the last review request's, and the first verdict's from one of
the repo's configured `reviewers` (the branch's reviewer). It is attribution, never authorization:
the mf token still decides what a request may do. A forged, expired or misdirected header is
logged and ignored, as is a broken `[auth.caller]`; a missing header is ignored silently, and the
request goes on as it always did. In `mf.toml`, read per request:

```toml
[auth.caller]
aud = ["forge.example.com:8443"]  # the host:port names mf is served under; the envelope's aud must be one
skew_s = 60
[[auth.caller.jwks]]              # the issuer's key, pasted from its JWKS
kty = "OKP"
crv = "Ed25519"
kid = "..."
x = "..."
```

The identity JWS in the envelope must verify against a pasted key (EdDSA, `wicket-id+jwt`, not
issued in the future and not expired), the envelope against the identity's `cnf` key (EdDSA,
`wicket-caller+jwt`), and its `aud`, `method` and `path` (no query) must match the request, within
`skew_s` of its `iat`. A session name, when present, is 1 to 32 of `a-z`, `0-9` and `-`. There is
no `jti` dedupe: the `jti` is logged with the caller.

Branch notices routed to the owner (`ci_finished`, `ci_running`, `review` changes, `behind_main`,
`merged` and `queue_failed_nearby`) go to the requester's caller, else the pusher's, else the old
rules (requester, assignee, pusher via `mf identity`). Queue notices use no caller attribution: they
go to the agent that queued the branch, the branch's owner and, on a drop, its reviewer, through
their linked identities. A review request goes to the reviewer's recorded caller and `[wake] owners`
as described in
[Branch notices, events and notifications](notices-and-events.md#telling-a-branchs-owner-identities).
Notices carry the session too (`send_message`'s `session`, with `if_gone: agent`) only with
`[wake] sessions = true`.

## A git credential helper

Never put a token in a remote URL: `bd` copies the URL into `.beads/config.yaml`, which is
tracked. Use `mf` as git's credential helper instead. Configure it globally, since `bd sync` (and
`bd dolt push`) runs git outside the checkout:

```sh
git config --global credential.https://forge.example.com.helper \
  "!$(command -v mf) git-credential --token-file $HOME/.config/microforge/token"
```

`MF_TOKEN`, when set, wins over the file.
