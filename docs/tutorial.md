# Tutorial: two agents and a reviewer

This takes an empty directory to two agents' branches merged into `main`: one branch that fails
and is fixed, a review with a comment thread, and the merge queue. It takes about 20 minutes, uses
three tokens you switch between, and calls no model.

You need `mf` built and on your `PATH`, and git 2.39 or newer. The [README](../README.md#try-it)
has the build. This tutorial sets `sandbox = "none"` in `[ci]`: jobs run as your own user with
nothing in between, so use it only for code you trust. Commit ids, times, tokens and ports below
will differ.

## Start a server

In an empty directory:

```sh
mkdir mf-tutorial
cd mf-tutorial
mkdir data
cat > data/mf.toml <<'CONF'
[serve]
listen = "127.0.0.1:8472"
[ci]
sandbox = "none"
timeout_s = 60
jobs = 2
[ci.env]
PATH = "/usr/local/bin:/usr/bin:/bin"
HOME = "/tmp"
CONF
```

Make a token for yourself, one for each agent, and one for the reviewer; these four commands print
nothing and keep the tokens in shell variables. A token tells mf who is acting: `MF_TOKEN` is your
owner's token, the agents' tokens may push `agent/*` but not merge, and the reviewer's may approve
and merge.

```sh
export MF_ROOT="$PWD/data"
export MF_URL="http://127.0.0.1:8472"
export MF_TOKEN=$(mf token add --root "$MF_ROOT" --user me --new-person --role owner)
AGENT_A=$(mf token add --root "$MF_ROOT" --user me --agent agent-a --repos demo --push 'agent/*' --no-merge --expires 1d)
AGENT_B=$(mf token add --root "$MF_ROOT" --user me --agent agent-b --repos demo --push 'agent/*' --no-merge --expires 1d)
REVIEWER=$(mf token add --root "$MF_ROOT" --user me --agent reviewer --repos demo --push 'agent/*' --expires 1d)
```

Start the server and read its log:

```sh
mf serve --root "$MF_ROOT" 2> data/serve.log &
MF_PID=$!
until grep -q 'listening on http://' data/serve.log || ! kill -0 "$MF_PID" 2>/dev/null; do sleep 1; done
cat data/serve.log
```

```text
mf serve: no [retention]: nothing is expired, so logs and packages grow
mf serve: listening on http://127.0.0.1:8472
```

If the log says `Address already in use`, stop what holds the port, or change the port in
`data/mf.toml` and `MF_URL` and start the server again.

Make a repository and clone it:

```sh
mf repo create demo
git clone -c credential.helper='!mf git-credential' "$MF_URL/git/demo.git" demo
```

```text
created demo
clone: git clone http://127.0.0.1:8472/git/demo.git
Cloning into 'demo'...
warning: You appear to have cloned an empty repository.
```

```sh
cd demo
```

## Agent A: a branch that fails

Agent A makes `agent/greet` with a script and a test that wants a comma:

```sh
export MF_TOKEN="$AGENT_A"
git checkout -b agent/greet
mkdir -p .mf/workflows
cat > .mf/workflows/ci.yml <<'WF'
jobs:
  test:
    steps:
      - run: sh test.sh
WF
cat > greet.sh <<'GREET'
name=${1:-world}
echo "hello $name"
GREET
cat > test.sh <<'TEST'
out=$(sh greet.sh)
if [ "$out" != "hello, world" ]; then
  echo "wanted: hello, world"
  echo "got:    $out"
  exit 1
fi
out=$(sh greet.sh Ada)
if [ "$out" != "hello, Ada" ]; then
  echo "wanted: hello, Ada"
  echo "got:    $out"
  exit 1
fi
echo "all good"
TEST
git add .
git -c user.name="Agent A" -c user.email="agent-a@example.com" commit -m "Add greet.sh and its test"
```

```text
Switched to a new branch 'agent/greet'
[agent/greet (root-commit) 2389000] Add greet.sh and its test
 3 files changed, 19 insertions(+)
 create mode 100644 .mf/workflows/ci.yml
 create mode 100644 greet.sh
 create mode 100644 test.sh
```

Push it and wait for the test:

```sh
git push origin agent/greet
mf ci wait agent/greet
```

```text
remote: microforge: CI queued for refs/heads/agent/greet at 2389000358dd
To http://127.0.0.1:8472/git/demo.git
 * [new branch]      agent/greet -> agent/greet
2389000358dd: fail (run 1, not passed: ci/test) — ran 0s after waiting 0s
```

Read the log to see why:

```sh
mf ci log 1
```

```text
===== ci/test
::: step 1: step 1
wanted: hello, world
got:    hello world

::: step 1: exit 1 after 0s
```

mf starts the line that ends a step on a line of its own. After output that ends in a newline,
as here, that leaves one empty line.

Add the comma, commit and push again:

```sh
sed -i 's/echo "hello $name"/echo "hello, $name"/' greet.sh
cat greet.sh
```

```text
name=${1:-world}
echo "hello, $name"
```

```sh
git add greet.sh
git -c user.name="Agent A" -c user.email="agent-a@example.com" commit -m "Add the missing comma"
git push origin agent/greet
mf ci wait agent/greet
```

```text
[agent/greet f70d9d3] Add the missing comma
 1 file changed, 1 insertion(+), 1 deletion(-)
remote: microforge: CI queued for refs/heads/agent/greet at f70d9d3e8ab5
To http://127.0.0.1:8472/git/demo.git
   2389000..f70d9d3  agent/greet -> agent/greet
f70d9d3e8ab5: pass (run 2, 1 job(s) passed) — ran 0s after waiting 0s
```

## The reviewer asks for changes

Agent A asks for review, and the reviewer asks for a change and comments on a line:

```sh
mf review request agent/greet -m "Adds greet.sh and its test. Tested: sh test.sh."
export MF_TOKEN="$REVIEWER"
mf review changes agent/greet -m "Use printf so the output is exact."
mf review comment agent/greet greet.sh:2 -m "Use printf here."
mf review threads agent/greet --open
```

```text
review requested for refs/heads/agent/greet at f70d9d3e8ab5
requested changes on refs/heads/agent/greet at f70d9d3e8ab5494d18178d6c1890efbc7030785f
opened r1 on refs/heads/agent/greet (open)
r1 open on greet.sh:2 at f70d9d3e8ab5
    | echo "hello, $name"
  open reviewer: Use printf here.
```

`r1` is the thread's number.

Agent A uses `printf`, pushes, and answers the thread:

```sh
export MF_TOKEN="$AGENT_A"
cat > greet.sh <<'GREET'
name=${1:-world}
printf 'hello, %s\n' "$name"
GREET
git add greet.sh
git -c user.name="Agent A" -c user.email="agent-a@example.com" commit -m "Use printf for the greeting"
git push origin agent/greet
mf ci wait agent/greet
mf review reply agent/greet r1 -m "Changed to printf."
mf review addressed agent/greet r1
mf review threads agent/greet --open
```

```text
[agent/greet 1f92d20] Use printf for the greeting
 1 file changed, 1 insertion(+), 1 deletion(-)
remote: microforge: CI queued for refs/heads/agent/greet at 1f92d2092d3e
To http://127.0.0.1:8472/git/demo.git
   f70d9d3..1f92d20  agent/greet -> agent/greet
1f92d2092d3e: pass (run 3, 1 job(s) passed) — ran 0s after waiting 0s
replied on r1 on refs/heads/agent/greet (open)
marked addressed: r1 on refs/heads/agent/greet (addressed)
r1 addressed on greet.sh:2 at f70d9d3e8ab5, outdated: those lines have changed since
    | echo "hello, $name"
  open reviewer: Use printf here.
  reply agent-a: Changed to printf.
  addressed agent-a in 1f92d2092d3e:
```

Marking a thread addressed means the agent says it is done; `outdated` means the lines have
changed since the comment.

The reviewer resolves the thread, approves the branch, and merges it:

```sh
export MF_TOKEN="$REVIEWER"
mf review resolve agent/greet r1 -m "Good."
mf review approve agent/greet
mf merge agent/greet
```

```text
resolved r1 on refs/heads/agent/greet (resolved)
approved refs/heads/agent/greet at 1f92d2092d3e569e82726ee6843eb4347bd3d067
main is now 1f92d2092d3e569e82726ee6843eb4347bd3d067
```

Resolving a thread means the reviewer agrees it is done.

## Agent B: through the queue

Agent B starts from `main`, adds `bye.sh`, and updates the test:

```sh
export MF_TOKEN="$AGENT_B"
git fetch origin main
git checkout -b agent/bye origin/main
cat > bye.sh <<'BYE'
name=${1:-world}
echo "bye, $name"
BYE
cat > test.sh <<'TEST'
out=$(sh greet.sh)
if [ "$out" != "hello, world" ]; then
  echo "wanted: hello, world"
  echo "got:    $out"
  exit 1
fi
out=$(sh bye.sh)
if [ "$out" != "bye, world" ]; then
  echo "wanted: bye, world"
  echo "got:    $out"
  exit 1
fi
echo "all good"
TEST
git add .
git -c user.name="Agent B" -c user.email="agent-b@example.com" commit -m "Add bye.sh and test it"
```

```text
From http://127.0.0.1:8472/git/demo
 * branch            main       -> FETCH_HEAD
 * [new branch]      main       -> origin/main
Switched to a new branch 'agent/bye'
branch 'agent/bye' set up to track 'origin/main'.
[agent/bye 82a0e6c] Add bye.sh and test it
 2 files changed, 5 insertions(+), 3 deletions(-)
 create mode 100644 bye.sh
```

Agent B pushes, waits, asks for review, and the reviewer approves:

```sh
git push origin agent/bye
mf ci wait agent/bye
mf review request agent/bye -m "Adds bye.sh and tests it. Tested: sh test.sh."
export MF_TOKEN="$REVIEWER"
mf review approve agent/bye
```

```text
remote: microforge: CI queued for refs/heads/agent/bye at 82a0e6c33ab4
To http://127.0.0.1:8472/git/demo.git
 * [new branch]      agent/bye -> agent/bye
82a0e6c33ab4: pass (run 4, 1 job(s) passed) — ran 0s after waiting 0s
review requested for refs/heads/agent/bye at 82a0e6c33ab4
approved refs/heads/agent/bye at 82a0e6c33ab499cb3d42412d7d809f9bfd7804a6
```

Queue it, look at the queue, and wait for the merge:

```sh
mf merge --queue agent/bye
mf queue
mf wait agent/bye --timeout 60
```

```text
#1 agent/bye — waiting its turn
demo:
  no issue: 1 branch
    agent/bye 82a0e6c3 — in the merge queue, place 1; waiting its turn; merge queue #1: waiting its turn; ran 0s after waiting 0s
      In the merge queue; its test run hasn't started yet. (for 0s, since 14:35Z)
mf: waiting from here on
merged: merged
```

If the merge is already over, `mf queue` says `nothing open` and `mf wait` prints only `merged: merged`.

## Both changes are in main

Fetch and look at `main`:

```sh
git fetch origin main
git log --format=%s origin/main
```

```text
From http://127.0.0.1:8472/git/demo
 * branch            main       -> FETCH_HEAD
   1f92d20..82a0e6c  main       -> origin/main
Add bye.sh and test it
Use printf for the greeting
Add the missing comma
Add greet.sh and its test
```

```sh
git show origin/main:greet.sh
git show origin/main:bye.sh
```

```text
name=${1:-world}
printf 'hello, %s\n' "$name"
name=${1:-world}
echo "bye, $name"
```

Stop the server and remove what this tutorial made:

```sh
kill "$MF_PID"
cd ../..
rm -rf mf-tutorial
```
