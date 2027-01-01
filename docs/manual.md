# The microforge manual

An agent-first code forge for people and their agents: one `mf` binary that serves git over
HTTP, gates `main`, and runs CI. What it is and a first try are in the
[README](../README.md), its design in [DESIGN.md](../DESIGN.md). A guided first run with two
agents, a reviewer and the merge queue is in the [tutorial](tutorial.md); turning on web pages,
passkeys and protecting a path is in [Web pages and passkeys](how-to/web-pages.md). Archiving old branches and
getting them back is in [Archive and restore branches](how-to/archive-branches.md). Keeping a whole repository that nobody can change is in
[Keep a repository as a read-only archive](how-to/keep-a-read-only-copy.md). Big files are in
[Git LFS](how-to/git-lfs.md). Running, configuring and deploying a server is in
[Run, configure and deploy mf](how-to/run-and-deploy.md). Backups are in [Back up and restore](how-to/back-up-and-restore.md), and
git gc in [Repo upkeep](how-to/repo-upkeep.md). How the queue batches and drops branches is in
[The merge queue](explanation/merge-queue.md), with its commands and settings in
[the reference](reference/merge-queue.md).

More reference pages: [Issues (Beads)](reference/issues.md), [Branch notices, events and notifications](reference/notices-and-events.md), [Credentials](reference/credentials.md), and [Push checks and external mirrors](reference/pushes-and-mirrors.md).

## Use it

```sh
export MF_URL=https://forge.example.com:20000 MF_TOKEN=<a token>   # MF_URL outside a clone; inside one, mf reads it from origin
mf repo create demo
mf repo import wicket --from https://host/wicket.git --branch some/branch   # once, for an existing project (https only, unless mf.toml's [import] transports = ["file", "ssh", ...] allows more)
git clone https://alex:$MF_TOKEN@forge.example.com:20000/git/demo.git

# as an agent (MF_TOKEN=<agent token>), inside the clone:
mf whoami                                  # e.g. "alex (agent)": who your token acts as
mf prime                                   # start of a session: the repo's rules (.mf/prime.md on main), your claimed issues and their branches, what's ready
mf setup                                   # once per clone: git credential helper, Claude Code hooks that run mf prime, the microforge skill (--check, --remove)
git push origin agent/mf-1-fix-thing       # queues CI; if the run can't be queued then, the push says so and mf queues it by itself
mf ci wait agent/mf-1-fix-thing            # exit 0 only on pass
mf ci log <run>
mf ci run agent/mf-1-fix-thing             # CI on a head that never had it (imported), or a rerun
mf review draft agent/mf-1-fix-thing       # work in progress: a green head doesn't ask a repo's reviewers by itself
mf review request agent/mf-1-fix-thing     # ask someone to look (whatever its CI); optional
mf review request agent/mf-1-fix-thing -m "tested: cargo test --bin mf; not run: e2e" --replaces agent/mf-0-base   # the reviewer's summary, and the branch this one continues (mf-nqs)
mf review approve agent/mf-1-fix-thing     # in a repo with reviewers, also queues it when green (--no-queue opts out)
mf review approve agent/mf-1-fix-thing --commit <full sha>   # only if the branch is still at the commit you read; `changes` takes it too
mf wait agent/mf-1-fix-thing               # block until CI, a review, a merge or a push; it and mf ci wait outlast mf restarting (refused, 502-504: retried up to 10 min, never past its --timeout)
mf watch [--branch agent/a | --all]        # one line per event on your branches (or one branch/every branch) over one SSE connection; resumes from the last event id
mf queue                                   # this clone's repo: the merge queue and your own branches (--all: every repo's whole board, on request); shows queues when green / needs a passkey
mf queue --by-state                        # the old view: grouped by what each branch waits on (review requests oldest first, the merge queue, merge, CI, the agent)
mf queue --needs-review                    # a reviewer's sweep: green heads with no verdict and unanswered review requests, oldest first (drafts, queued and merged left out; cached board, up to 30 s stale)
mf status agent/mf-1-fix-thing             # what the gate says, and why
mf outcome agent/mf-1-fix-thing            # its whole history: every head and every CI run, reviews, queue drops, the merge, a red main it broke (and the fix), later reverts (still there after the branch is deleted)
mf outcome mf-7b2 --since 2026-12-01       # every bead branch merged since then (--json for footprint's mining)
mf review changes agent/mf-1-fix-thing -m "1. src/x.rs:42 — handle the empty case"   # a note, not a lock
mf merge agent/mf-1-fix-thing              # fast-forwards main once CI is green
mf merge mf-7b2                            # every open branch of an issue or epic, a stack ancestors first
mf merge --queue agent/a agent/b           # the merge queue: tested together on main in one CI run, then fast-forwarded in order
                                          # a branch joins only once its own CI passed on its head (--force queues it anyway)
mf merge --queue --when-green agent/a     # record it now: mf queues it the moment its own CI passes on that head,
                                          # and tells you if that CI fails or the head moves (then the request lapses)
mf merge --queue --first agent/urgent     # leads the next batch when the running one ends (alone on main only while the queue is held on a red main; audited); mf ci run --first does the same for a CI slot
mf tag create v0.1.0 main -m "first release"   # tags name commits on main; protected tags never move

# the agent reads the newest review, even after pushing fixes:
mf review show agent/mf-1-fix-thing
# points on lines of a file, as threads that are answered and settled:
mf review comment agent/mf-1-fix-thing src/x.rs:40-44 -m "handle the empty case"
mf review threads agent/mf-1-fix-thing --open   # what is still to act on, with the lines
mf review reply agent/mf-1-fix-thing r1 -m "Done in the next push."
mf review addressed agent/mf-1-fix-thing r1    # the author; the opener's agent, that person or an owner resolves it
mf review resolve agent/mf-1-fix-thing r1      # or: dismiss r1 -m "why", reopen r1
```

Every client command takes `--json`.

## CI run history

`mf outcome` lists every CI run of a head, oldest first, not only the run the commit's CI note
holds now. Each run keeps its run number, start and end, waiting and running time, result,
failed jobs, mf's cause and each job's attempts, and each job says where it ran: a node's
name, a runner's name, `github`, or null when mf does not know. A rerun of the same head, a
branch deleted after its run, an expired log or a restored backup does not erase these rows.

mf keeps this history in its own database for good, filled as runs happen and from the CI notes'
git history for older runs. Merging, the queue and `mf ci status` do not use it: they still judge
only the notes.

## The rules

- Every token but a read-only one may do everything, except that some acts need a person's own owner token
  (`--role owner`, naming no agent), such as enrolling a passkey, linking an identity, draining CI or
  making a protected tag. A `reader` token is read-only (mf-gah.1). No token can push `main` or `refs/notes/*`: `main` moves only through
  `mf merge`.
- Tags are plain git, as on GitHub (mf-wgx.13): any token that pushes branches may push, move or delete
  one. Main's `.mf/policy.toml` names protected tags (`protected_tags`, `v*` by default; `[]` protects
  none): only a person's own owner token (and admin on the repository when grants exist) makes one,
  by `mf tag create <name> [<commit>]` or a push; it never moves
  and is never deleted; and making one releases the commit's signed build, unchanged, as
  `<package>-release <tag>` (refused when the commit has no signed build, or for `vX`, no build of
  version X). With no commit, `mf tag create vX` tags the newest commit on main with a signed build of
  version X. A tag a release holds is locked.
- A token made with `--repos` reaches only those repos, by git and the API. Agent tokens expire after
  30 days unless `--expires` says otherwise (`12h`, `90d`, an RFC 3339 time, `never`); a token with
  no `--agent` never, unless given one. Tokens made before expiry existed never expire.
- Every decision is in the repo's audit log, `audit.jsonl` on `refs/mf/audit`: review verdicts,
  merges, tags, package uploads and deletions, the repo's creation or import. One line per event,
  each with the sha256 of the line before; no push may touch `refs/mf/*`. `mf audit show` reads it
  from the server and says whether it verifies; `mf audit verify --git-dir <mirror clone>` checks it
  offline, and `mf audit verify --file MF_ROOT/audit.jsonl` checks the token changes' log. Keep the
  head a check prints and pass it back with `--expect`: the chain can't protect its last line alone.
- **After a history rewrite (mf-eh3u.3).** The audit log is never rewritten, so its lines keep the
  old commit ids. Publish the rewrite's `commit-map.txt` as an mf package of the repo, switch main,
  then on the host run `mf audit history-rewrite --repo-name <repo> --old-main <id> --new-main <id>
  --map-package <p> --map-version <v> [--map-sha256 <the script's>] --archive <where the old
  history is kept>`. It checks the map (its sha256, and that it takes old main to new main) and
  that main is at new main. Then it appends one `history_rewrite` line naming the map and its
  sha256. It writes `refs/mf/audit` the way every mf writer does and touches no mf.db, so it is
  safe while mf serve runs, but it belongs in the switch, with mf stopped. Archived merges,
  `mf outcome`, wake's suspects, review lookups and main's last merge then read the ids in older
  lines through the map. If the map is missing, doesn't parse or its sha256 isn't the line's, the
  old ids are shown unchanged and the reader says so: mf outcome under `audit_warnings`, the others
  on mf serve's log. Nothing is guessed. `mf audit show` and `mf audit verify` read the raw lines
  and never the map, so a head kept from before the rewrite still verifies with `--expect`.
- Every record names who acted and for whom: CI notes (`pushed_by`, `on_behalf_of`), reviews
  (`actor`, `on_behalf_of`) and packages (`created_by`, `on_behalf_of`). An agent token made with
  `--agent <name>` acts as that agent on behalf of its `--user`; one without acts as the user.
- **Human-only paths (mf-spl.1, mf-spl.6).** `.mf/policy.toml` on main lists paths a merge may
  change only with a person's passkey approval: `human_only = [".mf/workflows/**",
  "deploy/wicket/program/release.toml", "deploy/wicket/deploy.sh", "deploy/wicket/mf.yaml",
  "deploy/wicket/build.sh", "deploy/verify-release.sh", "deploy/release-signing.pub",
  "deploy/wicket/program/github.toml"]` (`**` any
  segments, `*` within one). The policy file itself always is. How to write the policy and approve a
  merge is in [Web pages and passkeys](how-to/web-pages.md); a merge that changes one is held until
  the token's person approves exactly that merge (repo, branch, commit and paths), and the audit
  names the approval. The policy is always main's, never the branch's. Everything else merges on
  green CI.
  What a branch changes is read from its merge base with main (mf-o17n), so a branch based before
  a change to a protected file doesn't read as reverting it; with no common history, several merge
  bases, or a git that can't say, it is compared with main itself (an error never means "nothing
  protected"). The approved digest covers each path's tree entry (mode, type and object) at that
  base and in the branch. What lands is a fast-forward of main, checked
  against main itself: when main changed a signed file meanwhile, the merged version is asked
  for once more, and the branch queues by itself once that is approved.
  An approval (and a reviewer's approve or changes verdict) carries over when the merge queue
  rebases a branch onto a newer main and the branch's own diff against its merge base keeps the
  same patch-id (whitespace included; patch-id also hashes context lines, so a rebase changing a
  neighbouring line in the same hunk does not carry); for a passkey, every human-only path must
  also hold the same tree entry (mode, type and blob) in the approved and rebased trees. A changed branch diff (including an
  indentation-only change), a main change to the same human-only file, or a diff over 16 MiB
  asks again. This comparison needs `git patch-id --verbatim` (git 2.39 or newer; the Debian
  bookworm agent image mf runs in has 2.39.5); on an older git it fails and approvals simply do
  not carry.
- **Unresolved threads (mf-t50.5), opt-in.** `unresolved_threads_hold = true` in `.mf/policy.toml`
  holds a branch's merge while its review has threads open or addressed, naming each; resolved
  and dismissed ones don't hold it. Off by default: threads, like verdicts, are notes.
- **Passkeys (mf-ys9.1).** Turning on `[web]`, enrolling a passkey, protecting a path and approving
  a merge are in [Web pages and passkeys](how-to/web-pages.md). Approvals ask that person to approve
  one exact action with it: `mf passkey approve "<action>" [--wait S]` prints a link; the page shows
  the action and signs a challenge bound to that text, and mf keeps what was signed. `mf passkey
  list` and `revoke` manage them. A merge that changes human-only paths is approved the same way
  (mf-sxdi): the queue asks as soon as the branch is approved and green (it stays out of the queue
  until the approval exists, then queues itself), and the signed text names the commit, the
  protected paths and a sha256 of what the merge changes in them (each path's blob in main and in
  the branch, worked out by mf from the repo, never from the page), so a changed protected file, or
  main changing it, is another action the old approval doesn't cover.
  A merge's request has no end time (mf-elq1), and `/ui/needs` shows one per branch. It stays open
  while the branch's head is the commit it names, its protected files read as it says and something
  still waits for it. A new head is not signable until its merge is asked for; the same version of
  the protected files then keeps the request (same link), another one replaces it. The request also
  ends when the branch is merged or gone, or its queue entry or `--when-green` request goes (a
  dropped entry, "changes requested", failed CI), and for a direct `mf merge`, which nothing holds,
  when a reviewer asks for changes after it was last asked for. main changing a protected file alone ends nothing: the
  merged version is asked for when the branch takes main in, or at landing. What mf can't read (main's
  policy, the branch) ends neither the request nor its `--when-green`: mf looks again. An old link says what
  happened and leads to the branch's open request. Signing starts a challenge of its own, for the
  text the page shows, good for 5 minutes and once; after that, the same page starts another. mf
  works the protected change out again at signing and refuses if it differs, or if it can't read
  it. Free-text requests (`mf passkey approve`) have no branch to compare with and keep 1 hour.
  ES256 passkeys only, with user verification. The pages and their public
  ceremony endpoints need no token (an enrolment has its code, an approval needs the person's
  passkey); everything else does.
  `<origin>/ui/signin` signs a browser in with a passkey: a session cookie (12 hours, HttpOnly,
  Secure, SameSite=Strict) that acts as the person, read-only, for mf's pages and API but never
  git. The person's role is that of their own live tokens, checked on every request, so revoking
  their tokens ends their sessions. Changes still take a passkey approval each time.
- **The CI page (mf-ys9.4).** `<origin>/ui/ci` lists the repos; `/ui/ci/<repo>` its branches with
  their CI (main first, then the latest), refreshed while any runs; `/ui/ci/<repo>/<branch>` the
  head's run, its jobs, and a log that follows a running job, with "Run CI again". Log lines have
  links to that run, job and line; use search to find text in the whole log, including folded steps.
  "First failure" opens the first failed step; "Latest" returns to new output after scrolling up.
  Lines scroll sideways by default; "Wrap lines" fits them to the log. To keep a hostile log
  responsive, the browser drops excess styling after 16 styled runs on a line or 8,000 styled spans
  across the view; the text is not cut. A browser that isn't signed in is sent to `/ui/signin` and
  back. `GET /api/repos/<repo>/ci/branches` is the same list for a token.
- **A job's or run's time is waiting and running, apart (mf-og6).** `mf ci status`, `mf status`,
  `mf queue`, `mf outcome`, the CI page and `--json` say e.g. `ran 1m11s after waiting 9m34s`,
  never one total. Waiting is the queue, room for the fetch box, the fetch box itself and room for
  the job's box; running starts when the job's own box fetches its payload and ends with the job.
  The job log says, with times, when it began waiting for room, got it, ran the fetch box, and
  started the job box; an older note without the split still shows its one duration.
- `mf serve --tls-listen 0.0.0.0:443 --tls-cert C --tls-key K` also serves HTTPS, beside
  plain HTTP on `--listen` (then keep that on loopback). A client trusts a self-signed certificate with
  `MF_CA_FILE=<cert.pem>`; git with `http.sslCAInfo`. The mf client goes direct when
  `NO_PROXY`/`no_proxy` names the server (exact host, a domain and its subdomains, an IP, an
  optional port, or `*`; blanks and case ignored, and lower-case `no_proxy` wins), as it does
  for loopback, and otherwise uses the environment's proxy; `MF_CA_FILE` applies either way.
- A repo's own settings are `.mf/config.toml` on `main` (never a branch's copy):
  `ignore_branches = ["__dolt_*"]` gives the branches it matches no CI and leaves them out of the
  queue; `reviewers = ["..."]` names who hears of every review request (as `main_watchers` do of a
  red main); `issue_url = "https://beads.example/microforge/{issue}"` says where an issue id in a
  branch name links, the template's `{issue}` filled in.
  `commit_author = "Name <address>"` makes the merge queue's squashed commits by that identity (author
  and committer; dates stay the squash time). The message then ends with one trailer block: the
  trailers found in the squashed messages (`Signed-off-by`, `Fixes`...) once each, and a
  `Co-authored-by` for each other writer of the branch's commits and for the agent that pushed it
  (the recorded wicket caller), as `<name> <<name>@agents.invalid>` for an agent. A model's or tool's
  `Co-authored-by` and "Generated with" lines are dropped; a bot is a person here. A branch whose
  commits are all by one bot keeps it as author (the committer is still `commit_author`). A branch
  that already is one commit on main's head lands as pushed. Unset or not `Name <address>` (logged
  once): as before.
  `squash_title = "first"` or `"last"` (default) chooses which commit's subject titles a squashed
  commit: the first commit the branch brings, or its last. The rest of the message is unchanged.
  Commits that the branch it is stacked on already carries don't title it.
  Any other value counts as `"last"`, is logged once, and fails CI's config check.
  `auto_quarantine = false` (default `true`) turns automatic quarantine off; see "Test warnings and
  quarantine" below. An older mf that doesn't know `squash_title` ignores the key, and its config
  check refuses it. A key this mf
  doesn't know in `.mf/config.toml` is ignored (logged once) when read, and refused by CI's config
  check. The approval page also shows the commit author, who
  pushed the branch and its co-authors. The queue also leaves out a branch whose
  every change is already on `main`, such as one whose squashed copy was merged.
- **A lockfile only some jobs need:** a `package.json` with
  `"microforge": {"fetchJobs": ["ci/test"]}` (`<workflow stem>/<job id>`) has its
  `package-lock.json` fetched only for those jobs, so the others don't fail when the npm registry
  does. Without the key, every job of a profile that fetches gets it. A job left off the list
  has no packages from that lockfile.
- **A git dependency of a web project (mf-zumk):** one of a public GitHub repository under
  `public/`, pinned to a commit, is fetched by the fetch box from codeload.github.com as an archive.
  Nothing of it runs there: npm's scripts are off, and each npm the fetch box starts, the one npm
  starts inside itself to prepare such a dependency too, is given on its command line the settings
  by which an `.npmrc` could run scripts or name a program. Only an npm mf has tried (`NPM_TRIED` in
  `src/ci.rs`, today 11.20.0) fetches such a dependency: with another, where a dependency in a
  `package.json` or `package-lock.json` isn't surely harmless (resolved under
  `https://registry.npmjs.org/`, a version, range, tag or `npm:` alias, or `file:` or `workspace:`),
  no npm package is fetched and the log names the version and the entry. A git dependency's built
  files are made by its `prepare` script in the **job's** `npm ci --offline`: a job that uses
  `--ignore-scripts` gets none (no `dist/`, say), and `prepare` must need no network. A package that
  can't meet that commits its built files, or is used as a packed `.tgz`.
- **Test jobs on GitHub-hosted runners (mf-200p).** Main's `.mf/github.toml` (never a branch's
  copy): `repo = "owner/name"`, `jobs = ["ci/test"]` (`<workflow stem>/<job id>`), `home =
  ["sec/*"]` (branches never sent), `leave_out = ["big/file"]` (paths never pushed; the job's log
  names them) and `author_name`/`author_email` (who the pushed commits are by; else microforge
  <mf@localhost>). The server too must name that pair (mf-ym0a): `github.toml` beside `mf.toml`
  (as `release.toml`) has one table `[repos]` mapping each mf repo to the one GitHub `owner/name`
  it may use, e.g. `microforge = "public/microforge"`. mf uses GitHub only when the list has
  exactly the pair: a repo not listed, a different GitHub repo, or a missing, unreadable or
  malformed `github.toml` (unknown tables, malformed names, or one GitHub repo listed for two mf
  repos, case-insensitive) sends nothing to GitHub; its test jobs run here with a line in the
  job's log, and `push_main` pushes nothing and says why in `mf mirror status` and the behind
  notice. The list is read at every use, so a change needs no restart. The shipped
  `deploy/wicket/program/github.toml` names `microforge = "public/microforge"`,
  `ducat = "public/ducat"`, `oval = "public/oval"`, `footprint = "public/footprint"`,
  `ma = "public/ma"` and `pen = "public/pen"`. It sends
  those jobs of a branch or queue candidate to that GitHub repo: mf
  pushes one commit without parents, dated 1970, the tested tree with `.github/` replaced by main's
  `.mf/workflows/github/mf.yml` (the wrapper, human-only) and the job's script in `.mf-github/`, to
  a throwaway branch `mf/<repo>/<run>/<job>-<attempt>-<nonce>`; reads the run of exactly that
  commit, branch, workflow and a push; writes its jobs, steps, annotations (the failed tests) and
  logs to the job's log with a link; and deletes the branch with a push. GitHub's conclusion is the
  verdict. Whatever else happens there (a refused push, no run, no runner, a cancelled run, no
  answer for 10 minutes) runs the job here instead, as planned: one verdict. mf can't cancel a run
  (its token reads Actions only): one it stopped waiting for ends at the wrapper's time limit. Never
  there: publishing jobs, scheduled runs, a tree with a blob over 100 MiB, a repo whose
  setting is unreadable. Main's runs go as any branch's: the setting's `jobs` alone decides, so
  main's `ci/test` goes and its build and deploy jobs stay home. What a job there leaves in
  `$MF_OUT` comes back as a home job's does (mf-x4dd): the wrapper tars it and uploads the tar as
  the run's artifact `mf-out-<attempt>`, kept a day and **downloadable by anyone signed in to
  GitHub**; the GitHub box fetches that one artifact of its own run and sends the tar to mf, which
  reads it into the run's `.out` under the same limits (64 MiB, 1000 files, plain files and
  directories) before it judges the job. Fetching itself never changes the verdict: an artifact
  that is missing, too big or unreadable is a line in the job's log, and an empty tar from a failed
  checkout is no output. But a good artifact is read before judging as a home job's is: its JUnit
  report feeds the same flaky and quarantine rules (see Test warnings and quarantine), so on
  `main` a failed GitHub job whose only failures are quarantined tests can become a pass with
  warnings, as a home job's does (mf-v7q1). An artifact that arrives in time is fetched after the
  verdict with its own deadline, and the box keeps eight minutes after fetching to send it and its
  result. A wrapper without the upload works, with no reports. The GitHub side is `mf ci github-box --request req.json --out
  result.json`, which pushes from a bundle of mf's commit and writes the run's verdict; `mf ci
  github-request` writes such a request by hand, for a trial. **What goes is public**: the tree,
  the job's steps and its log; nothing names the tested branch (the env's `MF_REF` is the throwaway
  branch). A branch stays home if its name matches `home`, or if a commit of it
  (since main, merges too) has the line `mf: home`. A merge queue candidate also stays home for
  what it holds: a branch squashed into it (itself, or one stacked below it) that either rule keeps
  home, or that has a commit, or a commit's patch, in common with a branch matching `home`. The
  queue records that for each candidate as it builds it, so a branch queued behind changes nothing
  ahead of it. A candidate with no record (built by an older mf) stays home if either rule keeps
  any branch in the queue home. The `mf: home` line keeps a branch home
  only from the commit that has it: commits pushed before it may have run on GitHub already. So a
  security fix starts on a branch whose name matches `home`, or has the line in its first commit.
  A repo in git's sha256 object format goes the same way, to a GitHub repository of that format.
  A push of main is a plain fast-forward, never forced: if GitHub's main has commits mf's lacks,
  `mf mirror status` and the "behind" notice say so and what to do (bring them into mf's main
  through an `agent/` branch and review, or have the GitHub repository's owner reset its main to a
  commit of mf's main), and mf tries again every 5 minutes.
  The setting is its own file because an older mf reads a `.mf/config.toml` with a key it doesn't
  know as broken: such an mf (a rollback) never reads `.mf/github.toml`, and only runs every job
  here. **mf itself never reaches GitHub**: it decides, builds the commit and its bundle, and spawns
  a small box (`mf-github`: mf's image and binary, a 512 MiB limit for packing and pushing but a
  reserve of 128 MiB and 0.05 vCPU, as it mostly sleeps; the job's time plus 30 min) whose zone
  alone has GitHub's reach, of the setting's repo only (`/<repo>.git/info/refs` and
  `/<repo>.git/git-receive-pack` on github.com, GET under `/repos/<repo>/` on api.github.com, GET on
  `*.blob.core.windows.net` for the job logs) and the token `github-write-pat` that wicket adds on
  those same paths; no job box has either (a test checks). mf's own zone must hold the same, for
  every repo `github.toml` lists, or wicket refuses the box. The box sends its `result.json` back;
  mf takes a verdict only of its own commit and branch. A box that ends without one, or waits over
  10 minutes for room, means the job runs here. If wicket refuses the box for a reason that lasts
  (its zone is beyond mf's: the reach and token are added by hand after the deploy; or every node
  refuses it, as one whose CA doesn't cover GitHub's hosts does), or mf's sandbox isn't `spawn`, mf's
  log says so in one line, GitHub is off for that repo for an hour, and its jobs run here with no
  box asked for. Nodes short only of room never turn it off. At most `[ci.spawn] github_boxes`
  (default 6; 0 sends nothing) run at once, past which a job runs here: each is one of mf's
  children while it waits for GitHub, so six of them leave job boxes ten of the manifest's 16
  `max_children`. An mf restart ends a GitHub box, but not the run on GitHub: the job's run is queued
  again, and its GitHub job pushes nothing, waits for the run mf already started (the same branch
  and commit) from a new box, and takes its result. If mf already saved the verified verdict but
  stopped before recording the CI job's result, recovery uses that verdict and its kept evidence.
  That applies only to the same interrupted work, tracked by its original spool entry (or the same
  run and attempt without a spool entry), never to a new request for the same ref and commit.
  A failed waiter or timeout does not prove GitHub finished: mf leaves the branch alone. Only after
  observing the matching run complete will mf try to delete its branch; if that delete fails, a
  later box can retry it. If mf stopped before the push reached GitHub, there is no run to find,
  and the job runs here.
- **GitHub Actions runs mf did not start (mf-wtcx).** For each repo of the server's `github.toml`,
  one small box reads GitHub every 15 minutes (GET only; three quarters of the hourly limit at
  most) and mf keeps each finished run it did not start as a run of its own, numbered like any:
  `mf ci log <run>` and `mf ci artifact <run>` read its logs and artifacts, `mf ci status <branch>`
  and the branch's CI page show the runs on its head. On those pages they are listed with mf's own runs
  and jobs, each marked as run on GitHub; the repo's CI page has the newest
  (`GET /api/repos/<repo>/ci/github`). That answer's `connection` (mf-uaa4.1) and
  `mf ci status` also say, to whoever may read the repo, whether it is connected to GitHub and
  to which repo, which jobs run there, main's last push there with its commit and time, since when
  it is behind and why, and why a setting isn't used. What names the server's own paths or other
  repos is left to the server's log. The first poll looks back a day. A fork's run says which
  repository it came from. Kept on `refs/notes/ci-github`, apart from mf's own results, **they are
  evidence only**: they never let a branch merge, hold main or the queue, change what mf said of a
  commit, quarantine a test or count in job times. A failure on main, or of a scheduled run, tells
  the repo's `main_watchers` once (not one that ended before the import began). A log, annotation
  or artifact GitHub fails to give for now is tried again for six hours after the run ended. Left out, with a line in the job's log: GitHub Pages' artifact,
  a zip over 8 MiB or holding anything but plain files with plain names, and what is over the
  import's size limits.
- `mf merge` moves `main` only to a commit with a `pass` CI note, as a fast-forward. Reviews
  (approve, changes, request) are notes for whoever reads them; they don't hold `main`.
- CI comes from the repo: `.mf/workflows/*.yml` at the pushed commit, an
  Actions-like subset (`on.push.branches`, `jobs` with `runs-on`, `needs`,
  `env`, `timeout-minutes`, `steps` with `run`). Each job runs in its own fresh
  checkout under bubblewrap: no network, no home directory, no data root. The
  worker writes the verdict to `refs/notes/ci`; the commit passes when every
  triggered job passes. `runs-on` picks a runner profile in the `[ci]` table of
  the server's config, which sets what a job gets (read-only paths such as a
  toolchain, env, the timeout cap).
- With `sandbox = "wicket"` in `[ci]`, each job runs instead in a fresh one-job wicket box
  (`wicket run`, so mf's user must be in `wicket-operators`): a program with no reach, so no
  network, seeing only a copy of its checkout and script, under wicket's isolation (gVisor by
  default). Its exit status and output come back to mf, which alone writes the note. A box can't
  see host paths, so a profile names an `image` with the job's tools (and `memory`, `cpus`); its
  `ro_binds` and `overlays` then name paths in that image, linked (read-only) or copied (writable)
  where the job looks for them, since a box's own filesystem is read-only. `MF_TEST_WICKET=1 cargo test ci_in_wicket_boxes` runs the gate this way.
- With `sandbox = "spawn"`, mf running in a wicket box (deploy/wicket) starts each job's box
  itself, as a child through its box's gateway (wicket's `spawn` tool; mf's manifest needs
  `program.max_children`). The child has no reach and holds no token: it links back to mf's job
  feed (`[spawn] feed_port`, 8471, never mf's own port), fetches its checkout and script by a
  per-job secret, and streams its output and exit status back. Its checkout is partial (mf-ggmp):
  every commit and tree, but only the blobs of the commit it checks out (microforge: a 45 MB `.git`
  instead of 385 MB). The rest come when the job reads them (`git show <old>:<file>`, `git diff
  main`), from the job's own repo through the feed (`$MF_FEED/origin`, its checkout's `origin`):
  fetch only, no ref advertised, for as long as the job's box has its slot. Other sandboxes have no
  feed and keep whole checkouts. A box that hasn't fetched its job
  within `[spawn] start_timeout_s` is not yet a failure (mf-kqun): wicket can hold a box for room
  ten minutes and more before refusing it (`refused_for_room`), and shows it running meanwhile, so
  the job log says it may be held and wicket's word decides: a refusal for room asks for a box again
  (as does the wait's cap, 6 start timeouts from the spawn); any other end fails as before. One its
  node had no room for is
  asked for again every 30 s until the job's time runs out. Profiles name an `image`, as for
  `"wicket"`. Each box records the node it ran on (spawn's answer, else its `run_finished`); a
  box that ends for the infrastructure's sake, not the job's (no status, its payload never
  fetched, or a fetch box with no output or network errors), runs once more with that node
  avoided, saying `retried on <node>: <why>` in the job log. A job's box that reaches its time
  limit runs once more too, on main as on a branch, since a busy node can take a passing job past
  it (mf-9sp4): the log says `retried on <node>: its box reached its <N>s time limit`, then where
  the retry ran (avoiding a node is a preference, so it may be the same one). A second time limit
  is the job's own failure; the first counts against its node only when the retry passes on
  another. A job gets one retry in all, whatever the causes. A publishing job is run again only
  if mf took none of the first box's files. Jobs on a runner or on GitHub are not run again, and
  running out of the box's own memory is still the job's own failure. A failure of mf's own setup before
  the box starts (packing its payload, writing its files, taking a fetched archive's copy) is
  mf's too: it is tried once more, saying `retried: mf's own setup failed: <why>`, and a second
  one ends the job as an error whose summary starts `mf:` (its result records `mf_setup`, so the
  merge queue tests the candidate again; mf-cgr). A node with three such failures in
  an hour is suspect: every spawn avoids it, and every ten minutes a canary box (the CI image
  running `true`, `only: [node]`) tests it, taking it back into CI when one passes. `mf ci drain
  --json` names the suspect nodes.
  `/api/ci/drain`'s `waiting` list says why each job still waits in words
  (mf-8h24): one job a line, what its box needs ("needs 4 CPUs, 7 GB"), and wicket's refusal as
  its cause (a box a node ended: "home1: no room for the box: CPU: ..."), or, when no node may take
  it, each node's free room ("no node has room: home1 1.8 CPUs 7.9 GB free, ..."; revoked nodes
  left out). `[ci.spawn] local_node` names wicket's built-in node "local" there (e.g. "home1").
  `refused_raw` keeps wicket's own text, for the API only.
- **The server's config, signed releases and the signed CLI** are in
  [Run, configure and deploy mf](how-to/run-and-deploy.md).
- **Runner profiles, which nodes a job uses and warm caches** are on their own page:
  [CI runners, nodes and warm caches](how-to/ci-runners.md).
- **`continue-on-error: true` on a job (mf-pvx.9):** its own verdict still shows (`fail`, its
  log, its summary), but it doesn't decide the run's: the run passes when every other job does,
  saying which jobs it let through. A result is judged by the definition that ran it, also
  when another workflow's scheduled run of the commit keeps it. For checks still being brought to green, such as new suites.
- **A job's own output (mf-pvx.1).** Each job gets an empty directory, `$MF_OUT`, beside its
  checkout. After the job, whatever its status, mf copies out what it holds to
  `MF_ROOT/logs/<repo>/<run>-<job>.out/`: plain files and directories only (symlinks and hard
  links are refused and named in the log), and nothing at all past 64 MiB or 1000 files. The
  job's log ends saying what was kept. With `sandbox = "wicket"` a job's files stay in its box,
  so it gets no `$MF_OUT`. Retention expires these with the logs.
- **Artifacts (mf-pvx.5).** What a job leaves in `$MF_OUT/artifacts/` (coverage, reports,
  binaries) is kept with its run: `mf ci artifact <run>` lists them, `mf ci artifact <run>
  <path> [--job wf/job] [-o file]` fetches one. Any token that reads the repo may. Not packages:
  no versions, no signing, and they expire with the run's logs under `[retention]`.
- **A job's summary (mf-pvx.3).** A job may leave Markdown in `$MF_OUT/summary.md` (headings,
  tables, code blocks; kept up to 64 KiB). Its first heading, as plain text of at most 200
  characters, is the job's line in `mf status` and the queue in place of `exit N` (mf's own
  words for a timeout or a failed box still win); `mf ci summary <run> [--job wf/job]` prints
  it, as text. It comes from the job, so it's untrusted: nothing renders it as HTML.
- **Annotations (mf-pvx.2).** One JSON object per line in `$MF_OUT/annotations.jsonl`:
  `level` (`error`, `warning`, `notice`), `message` (Markdown), and optionally `gate`, `file`
  (a path in the checkout), `line` and `title` (one line of plain text). mf checks each (a bad
  line is named in the job's log), keeps up to 200 a job, and records them on the commit in
  `refs/notes/ci-annotations`, by job; `mf ci annotations <branch>` lists them.
- **Marked lines: `MF_MARK` (mf-h97j).** Each job attempt gets `MF_MARK`, a fresh random marker
  (32 lowercase hex characters) that mf never prints: a served log (`mf ci log`, the live stream)
  shows `MF_MARK.........` (as long as the marker) wherever the job wrote it. A job reports as it runs by writing whole
  log lines, at column 0, of the form `::<MF_MARK> <kind>[ <key>=<value>]*::<message>`:
  - `test-failed`: a failed test. Keys `test` (required), `classname`, `file`, `line`; the
    message is the first lines of why.
  - `error`, `warning`, `notice`: an annotation, as in `annotations.jsonl`. Keys `file`, `line`,
    `title`, `gate`; a message.
  - `progress`: keys `n` (required) and `total`, integers; the latest wins.
  - `waiting`: key `until` (required, unix seconds); the message says what the job waits for. `mf queue`
    and the branches page show it until then (mf-pg06.8); the latest wins. A deploy's wait for
    its next turn, say. A job that goes on before that time ends the wait with a mark whose
    `until` is now (`until=$(date +%s)`, with any message).

  In values escape `%`, CR, LF, space and `:` as `%25`, `%0D`, `%0A`, `%20` and `%3A`; in the
  message `%`, CR and LF (the first `::` ends the keys). Keys are lowercase, each at most once;
  unknown keys are ignored. A `test` or `classname` with a control character, an unknown kind, a missing required key, a bad escape, a `file`
  outside the checkout or a line over 8 KiB makes the line ignored, named in the job's log at
  its end. A line with another marker, or none, or not at column 0, is ordinary output, so
  output that echoes a log can't forge one. mf tails the running job's log: what failed so far
  and the progress show on the job in its CI note (`live`, and `mf ci status`) before it ends,
  and the branch's owner is told at once (wicket message kind `ci_running`: `job`, `failed`,
  `errors`, `progress`, `log`), debounced so a burst is one notice (2 s quiet, at most 10 s).
  Not for `main` or a merge queue candidate's run. At the job's end its marks become its
  annotations, beside `annotations.jsonl` (read until mf-ysoe) and its JUnit report (a failed
  test both name is said once). JUnit stays for test results; the verdict stays the exit code.
- **Test warnings and quarantine (mf-wqy.1, mf-wqy.2).** A nextest test that passed only after a
  retry (`<flakyFailure>` in its JUnit report) keeps its job and run `pass` (so gates and the
  queue go on), shows as `pass with warnings`, and is counted per repo/test over time in
  `mf.db`. A test that fails in a JUnit report on `main` is quarantined automatically: `main` and
  merge-queue batches show it as a warning and pass, so batches fail only on new failures; the
  test's Beads issue is filed or commented on and the commit's people are told (kind
  `test_quarantined`). More than 5 failing tests (or more than 2% of the run's tests) on `main`
  is a broken main, not a quarantine: nothing is quarantined and the job stays failed. A job
  that runs one of N parts of a suite says so with `MF_TEST_PART: "K/N"` in its `env`, and gets
  its share of the 5 (5/N, rounded down), so splitting a suite doesn't raise the ceiling. A
  truncated report (fewer than 90% of the tests the last passing `main` run of that job ran, as
  fail-fast makes it) never converts quarantined failures to a pass. Quarantine is keyed by the
  test's JUnit classname and name, so same-named tests in different binaries stay apart. A test
  still runs while quarantined and its failures are counted; `mf ci tests` shows each quarantined
  test's count and last failure. A pass on `main` lifts the quarantine; so does a clean pass
  (passed without a retry) by a branch or merge-queue candidate whose passing job main takes over,
  if that run started after the mark was set. An owner may mark or lift
  one with `mf ci quarantine <test> [--classname <crate>] [-m why]` / `mf ci unquarantine <test>
  [--classname <crate>]`. `mf ci tests` lists the repo's quarantined and flaky tests with
  since-when, where they last failed and their issue. Setting `auto_quarantine = false` in
  `.mf/config.toml` on `main` turns automatic quarantine off: tests failing on `main` stay failed
  (no automatic marks are added) and automatic marks made earlier are ignored on `main`, branches
  and merge-queue batches. Owner marks still count. Annotations, timings, flaky warnings and prior
  failures are kept either way. An unknown value is refused by CI's config check and read as the
  default (`true`) with one log line.
- **Prior failures: `MF_PRIOR_FAILURES` and `MF_BISECT` (mf-zgot).** A job may be told which
  of its tests failed before, so a retest reports them early. `MF_PRIOR_FAILURES` is a path in
  the job's box to a JSON Lines file, one object per failed test from the job's JUnit report
  (`$MF_OUT/junit.xml`): `name` (the testcase name) and, when the report has them, `classname`
  (nextest's binary), `file` (a path in the checkout) and `line`, e.g.
  `{"classname":"mf","name":"ci::tests::a_test","file":"src/ci.rs","line":42}`. It is set
  only when there are tests to name, and only for the same job (`<workflow>/<job>`):
  - in a merge queue bisect retest (a candidate the queue runs to find which branch broke a
    failed batch), the tests that job failed in the batch's run. Such a run also gets
    `MF_BISECT=1`, with or without a file; no other run does. A batch's first run, and a batch
    rebuilt after a drop, get neither, and still run in full before `main` moves.
  - on a branch run, the tests that job failed in that branch's latest earlier run that failed
    with a report; a pass of the job on the branch clears them. Never on `main`.

  Tests quarantined (below) are left out. mf never narrows or chooses tests itself: a job that
  ignores both variables runs as before. A job that uses them runs **all** the named tests
  first, without stopping at the first failure, and reports every one that still fails (its
  JUnit report as usual). Then: on a bisect retest (`MF_BISECT=1`), if any of them still failed
  it stops there, failing, and skips the rest of the suite; if they all passed it runs the full
  suite. On any other run it always goes on to run the full suite to the end, reporting every
  failure: the named tests run first only so their failures are known early. Stopping early
  never turns a failure into a pass, so a retest's verdict is as sound as a full run's. The
  tests step (`deploy/ci-tests.sh`) selects them by test name only, so a hint whose `classname`
  names a binary the build no longer has still runs the test wherever it is; only nextest's
  exit 100 (tests failed) means a named test still failed, and any other nonzero exit from that
  first pass is logged and the full suite decides, on a bisect retest too. Jobs of an outside
  runner (`mf runner`) get neither variable yet.
- **Flaky rerun on a merge queue candidate (mf-hpwj).** mf sets `MF_QUEUE_CANDIDATE=1` only for
  a real candidate's run (a spooled run whose `refs/mf/queue/<id>` names its commit), in local
  boxes, outside runners and GitHub jobs; never for main or a branch, and a profile's own env
  cannot set it there. `deploy/ci-tests.sh` uses it only when `MF_BISECT` is not 1 and an earlier
  pass did not already fail: if the full `nextest` run fails with tests failed, its readable
  report names every failed test the root's failures/errors count, there are at most 3, and none
  failed by timeout, it runs exactly those tests once more in the same box (`--retries 0
  --no-tests=fail`). If all pass and the rerun report names exactly them, it rewrites the full
  report with each passed and a `<flakyFailure>` carrying the first failure's text, so mf shows
  the job "pass with warnings" and counts them in `mf ci tests`; any failure, timeout, unreadable
  report, missing python3, or report mismatch leaves the original report and failure as today.
  A branch's own run stays strict.
- `sandbox = "off"` turns CI off: every push gets an `error` verdict saying so, and no job runs.
  For a server that has no sandbox for jobs.
- Several commits' runs go side by side, and within a run every job whose `needs` have passed
  goes at once (a publishing job on main with no dependent job builds at once, its `needs` only
  gating its publish until the gating jobs pass; see [Signed releases](how-to/run-and-deploy.md#signed-releases)). `[ci] jobs` bounds only
  the job processes mf starts itself (`bwrap`, `none`, `wicket run`), across all runs, and a
  freed one goes to the waiting job first in the line's order: main's, then a merge-queue
  candidate's, then a branch's, each oldest first. A spawn sandbox's boxes wait in the line for
  wicket's room instead, and a runner's jobs run elsewhere; neither counts against it.
  Two pushes of the same commit never run at once (they share its note).
- A job that passed for a commit never runs again for it. `mf merge` queues a
  run for `main`, which runs only the jobs `main` adds (a workflow filtered to
  `branches: [main]`, such as a release build) and keeps the rest; with none,
  the commit's verdict stays as it was. `mf ci status` names the run of a kept
  job's log.
