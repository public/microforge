# microforge

microforge (`mf`) is a small git forge for one person who works with coding agents. Agents push
branches. mf tests them, keeps their reviews, merges them through a queue, and tells each agent what
happened to its work. The person decides what matters, and signs those decisions with a passkey.

It is one Linux program, both the server and the command line. Code, test verdicts, reviews and the
audit log are kept in git; tokens and the queue are in one SQLite file. mf doesn't start or run your
agents: any agent that can use a shell and git can work with it.

## Why not GitHub or Forgejo?

If people write most of your code, use one of those. They do much that mf doesn't: pull requests from
strangers, issues, browsing and editing code on the web, search, teams, ready-made CI actions. Far more
people have tested them. You can host Forgejo yourself too, and GitHub also has a merge queue.

mf is for when agents write most of the branches:

- **No token can push to `main`, not even yours.** `main` moves only when mf merges a commit whose tests
  passed.
- **Some changes need you, not a token.** A repository can list paths, such as its CI workflows, that
  only a person may change. mf then asks for a passkey approval of exactly that change, which an agent
  can't give with its token.
- **Every agent has its own name and limits.** A token can be held to some repositories, to branches like
  `agent/*`, and to pushing without merging. The audit log records each review and merge as "this agent,
  for this person", and shows if an earlier line was changed or removed.
- **The queue does the waiting.** It tests queued branches together on the newest `main`, finds the one
  that breaks the tests, drops it and merges the rest. A branch without conflicts needs no rebase.
- **Everything an agent needs is in the terminal,** as text or JSON. The web pages are for the person.

By default the tests hold a merge and a review doesn't. If you want every branch reviewed, give the
agents that write code tokens that can't merge, and let a reviewer do the merging.

## What an agent sees

Two branches are being tested together. A third has failed:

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
error, your system doesn't allow such sandboxes, and the test below will fail.

Build mf (a few minutes), make yourself a token, and start the server. `--new-person` adds you to the
people mf knows, and `--role owner` lets you administer the server.

```sh
git clone --depth 1 https://github.com/public/microforge.git
cd microforge
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
export MF_TOKEN=$(mf token add --root ~/.microforge --user me --new-person --role owner)
mf serve --root ~/.microforge --listen 127.0.0.1:8470 2> ~/.microforge/serve.log &
sleep 3; cat ~/.microforge/serve.log
```

The log should end with `listening on http://127.0.0.1:8470`. If it says `Address already in use`, run the
last two lines again with another port, and use that port in `MF_URL` too. The new server can wait half a
minute for the old one's lock: repeat the `cat` until it says `listening`.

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
`kill %1` in the terminal where you started it. To remove everything, delete `~/.microforge`, `~/mf-demo`
and the clone.

## Where the tests run

A repository says what to run in `.mf/workflows/*.yml`: jobs made of shell steps, in a small part of
GitHub Actions' format, without `uses:`. The server's config says where:

- **On the same machine**, in bubblewrap, with no network and no home directory. The jobs run as your own
  user, so this is not strong protection against hostile code.
- **In wicket's boxes**, a fresh one for each job, isolated with gVisor by default.
- **On GitHub's machines.** mf pushes the files to a throwaway branch of a GitHub repository you name,
  reads the result and deletes the branch. Whoever can read that repository can read the files. For now
  this needs mf itself to run in wicket.

## State

mf is young. One person uses it every day. Commands, config and stored data will still change. Missing:

- pull requests and forks, and a way to take in pull requests from GitHub;
- browsing code on the web, and issues of its own (it works with [Beads](https://github.com/gastownhall/beads));
- teams, and signing up: the server's owner adds each person with `mf token add`;
- git over SSH, and ready-made downloads.

[The manual](docs/manual.md) has everything else: all commands, the queue's rules, tokens, passkeys,
backups, mirrors, Git LFS, and running mf in wicket.

## Contributing

Pull requests on GitHub aren't handled yet. Please open an issue on GitHub instead.

mf is under the MIT licence: see [LICENSE](LICENSE).
