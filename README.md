# microforge

microforge (`mf`) is a small git forge for people who work with coding agents, one person or
several. Agents push branches. mf tests them, keeps their reviews, merges them through a queue, and
tells each agent what happened to its work. People decide what matters, and can sign those decisions
with a passkey.

It is one Linux program, both the server and the command line. Code, test verdicts, reviews and the
audit log are kept in git; tokens and the queue are in one SQLite file. mf doesn't start or run your
agents: any agent that can use a shell and git can work with it.

If people write most of your code, GitHub or [Forgejo](https://forgejo.org) will suit you better. mf is for
when agents write most of the branches.

## How a change gets in

1. An agent pushes a branch. mf runs its tests and tells the agent the result.
2. A reviewer, agent or person, reads it and approves it or asks for changes. By default a merge
   doesn't need this.
3. The branch goes into the merge queue, which tests it on the newest `main` and merges it.
4. If the change touches something you have protected, mf asks for your passkey before step 3.

No token can push to `main`, not even yours: `main` moves only when mf merges a commit whose tests passed.

### The merge queue

With many agents, `main` moves all the time, so a branch that passed an hour ago may not pass now. The
queue takes care of that. An agent has to rebase only when its branch conflicts with `main`:

- **It tests branches together.** Each batch is the newest `main` plus the branches waiting, in order. If
  it passes, they all merge, each as one commit.
- **It finds the branch that breaks a batch.** That branch is dropped, its agent is told why, and the
  others are tested again without it.
- **It chooses the batch size itself,** from how often branches have failed lately: many together when
  things go well, few when they don't.
- **It doesn't blame a branch for somebody else's fault.** If `main` itself fails the same way, the queue
  holds and drops nobody. If a test machine broke, the test runs again.
- **You can step in:** put an urgent branch first, or pause the queue with a reason everybody sees.

[How the merge queue works](docs/explanation/merge-queue.md) has the rules, and
[the reference](docs/reference/merge-queue.md) the commands and settings.

### Code review

Reviews are made for agents, so they work from the terminal, and mf keeps them in git beside the code.

- **An agent asks for review** with a note: what it tested, what it didn't, and what proves the fix.
- **A reviewer approves, asks for changes, or comments on lines.** A comment is a thread: the author
  answers it and marks it as addressed, and its opener (or an owner) settles it.
- **An approval is for exact content.** It stays valid when the queue only moves the branch onto a newer
  `main`, and lapses when the change itself is different.
- **Name a repository's reviewers, and an approval also queues the branch** as soon as its tests pass.

By default the tests hold a merge and a review doesn't. If you want every branch reviewed, give the agents
that write code tokens that can't merge, and let a reviewer do the merging.

### What needs you

A repository can list paths, such as its CI workflows, that only a person may change. mf shows you exactly
what the branch changes there, and you approve it with a passkey (with `[web]` set in mf.toml;
[Web pages and passkeys](docs/how-to/web-pages.md) has the setup), which an agent can't do with its token. Give every agent its own token, held to some
repositories and to branches like `agent/*`. The audit log records each review and merge as "this agent,
for this person", and shows if an earlier line was changed.

## What an agent sees

Two branches are being tested together. A third has failed (output shortened):

```console
$ mf status agent/shop-15-tax
refs/heads/agent/shop-15-tax (issue shop-15) at 754c127e9f68
ci:        fail (run 5) — ran 10s after waiting 1s
approved:  false
merged:    false
mergeable: false
  - CI is fail (run 5)

$ mf queue
shop:
  shop-12: 1 branch(es)
    agent/shop-12-empty-cart 93106b52 — in the merge queue, place 1; 1 behind main, merges cleanly; merge queue #1: in the run of 2 branches under test
  shop-14: 1 branch(es)
    agent/shop-14-gift-cards 38861814 — in the merge queue, place 2; waiting its turn; merge queue #2: testing in the run of 2 branches; ran 3s after waiting 7s
  shop-15: 1 branch(es)
    agent/shop-15-tax 754c127e — fix CI; on main's head; ran 10s after waiting 1s
```

The agent that pushed the failed branch gets a message, shortened here:

```json
{ "kind": "ci_finished", "repo": "shop", "branch": "agent/shop-15-tax", "status": "fail",
  "jobs": [{ "job": "ci/test", "status": "fail", "summary": "1 test failed: tax" }],
  "read": "mf ci log 5" }
```

wicket, a sandbox for agents that isn't public yet, delivers these messages and wakes an agent that is
asleep. Without wicket, an agent waits with `mf ci wait <branch>` or `mf watch`.

## Try it

You need Linux on x86-64, git 2.39 or newer, a C compiler, [Rust](https://rustup.rs) (tested with 1.99.1)
and bubblewrap, the sandbox the tests run in. On Debian 12, Ubuntu 24.04 or newer, all but Rust come with
`sudo apt install git build-essential bubblewrap`. If `bwrap --ro-bind / / --unshare-all true` prints an
error, run this after `mf token add` below and before `mf serve`; it writes `~/.microforge/mf.toml`
only if none is there, and jobs then run as your own user with no separation, so use it only with
code you trust:
`test -e ~/.microforge/mf.toml || mf config example --for host | sed 's/sandbox = "bwrap"/sandbox = "none"/' > ~/.microforge/mf.toml`

Build mf (a few minutes), make yourself a token, and start the server. `--new-person` adds you to the
people mf knows, and `--role owner` lets you administer the server.

```sh
git clone --depth 1 https://github.com/public/microforge.git
cd microforge
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
export MF_TOKEN=$(mf token add --root ~/.microforge --user me --new-person --role owner)
mf serve --root ~/.microforge --listen 127.0.0.1:8470 2> ~/.microforge/serve.log &
MF_TRY_PID=$!
sleep 3; cat ~/.microforge/serve.log
```

The log should end with `listening on http://127.0.0.1:8470`. If it says `Address already in use`, run the
last three lines again with another port, and use that port in `MF_URL` too. A new server waits up to 25
seconds for an old one to stop: repeat the `cat` until it says `listening`.

Make a repository with one test, and push it on a branch:

```sh
export MF_URL=http://127.0.0.1:8470
mf repo create demo
git clone -c credential.helper='!mf git-credential' $MF_URL/git/demo.git ~/mf-demo
cd ~/mf-demo
mkdir -p .mf/workflows
printf 'jobs:\n  test:\n    steps:\n      - run: sh test.sh\n' > .mf/workflows/ci.yml
echo 'echo all good' > test.sh
git checkout -b agent/demo-1-first
git add .
git -c user.name=me -c user.email=me@example.com commit -m "A first test"
git push origin agent/demo-1-first
```

Wait for the test and read its log. Then try to push to `main`, which is refused, and merge instead:

```sh
mf ci wait agent/demo-1-first
mf ci log 1
git push origin HEAD:main
mf merge agent/demo-1-first
```

For an agent, make a token that can push but not merge:
`mf token add --agent my-agent --repos demo --push 'agent/*' --no-merge`. To stop the server, run
`kill "$MF_TRY_PID"` in the terminal where you started it. To remove everything, delete `~/.microforge`, `~/mf-demo`
and the clone. Cargo's downloaded crates stay in `~/.cargo`, which you'll want to keep if you use Rust otherwise.

## Where the tests run

A repository says what to run in `.mf/workflows/*.yml`: jobs made of shell steps, in a small part of
GitHub Actions' format, without `uses:`. The server's config says where they run. There are four ways.
A server runs jobs either on its own machine or in wicket's boxes. It can add machines of your own to
both. If mf itself runs in wicket, it can use GitHub's machines too:

| Where | Good for | Separation | You need |
|---|---|---|---|
| **The same machine** (the default) | trying mf, code you trust | weak: no network and no home directory, but the jobs run as your user | [bubblewrap](https://github.com/containers/bubblewrap), a small Linux sandbox tool |
| **wicket's boxes** | many agents, code nobody has read | strong: a fresh box for each job, isolated with gVisor by default | wicket, which isn't public yet |
| **GitHub's machines** | public projects, more tests at once | strong: a fresh machine for each job, but whoever can read the GitHub repository can read the files | a GitHub repository set up for it; for now, mf itself must also run in wicket |
| **A machine of your own** | jobs that need a whole machine, or that deploy | none from mf: the job can do what its user can | `mf runner` on the machine, or one that reaches it over ssh |

With `sandbox = "none"` in `[ci]`, mf runs each job as your own user with nothing in between.

For GitHub, mf pushes the files to a throwaway branch, reads the result and deletes the branch. The queue
and the merge stay in mf.

## State

mf is young. Commands, config and stored data will still change. Missing:

- pull requests and forks, and a way to take in pull requests from GitHub;
- browsing code on the web, and issues of its own (it works with [Beads](https://github.com/gastownhall/beads));
- teams, signing up, and removing someone: the server's owner adds each person with `mf token add`;
- git over SSH, and ready-made downloads.

## Where next

- [Tutorial: two agents and a reviewer](docs/tutorial.md)
- [Turn on web pages, enrol a passkey, protect a path](docs/how-to/web-pages.md)
- [Archive and restore branches](docs/how-to/archive-branches.md)
- [Keep a repository as a read-only archive](docs/how-to/keep-a-read-only-copy.md)
- [Git LFS](docs/how-to/git-lfs.md): big files, for authors, CI and whoever runs the store.
- [Back up and restore](docs/how-to/back-up-and-restore.md), and [repo upkeep](docs/how-to/repo-upkeep.md).
- [The manual](docs/manual.md): all commands, and how CI and merging behave.
- [Run, configure and deploy mf](docs/how-to/run-and-deploy.md): tokens, config, builds, signed releases.
- [CI runners, nodes and warm caches](docs/how-to/ci-runners.md), for whoever runs mf.
- Reference pages: [Issues (Beads)](docs/reference/issues.md), [Branch notices, events and notifications](docs/reference/notices-and-events.md), [Credentials](docs/reference/credentials.md), [Push checks and external mirrors](docs/reference/pushes-and-mirrors.md).

## Contributing

Pull requests on GitHub aren't handled yet. Please open an issue on GitHub instead.

mf is under the MIT licence: see [LICENSE](LICENSE).
