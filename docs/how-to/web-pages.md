# Turn on web pages, enrol a passkey, protect a path

This turns on mf's web pages, enrols a passkey, protects a path in a repository, and approves a
change to it: first on `localhost`, then at an HTTPS name. You need a browser on the machine that
can open the server, `mf` on your `PATH`, git, and `curl` and `openssl` for the HTTPS example.
The `[ci]` block below uses `sandbox = "none"`, which runs jobs as your own user: use it only with
code you trust (the [tutorial](../tutorial.md) builds this same setup from the start). Commit ids,
times, tokens and approval ids below will differ.

## On localhost

In an empty directory, write a server configuration with `[web]`, and check it. In `[web]`,
`origin` is the exact address the browser opens (with its port, if any) and `rp_id` is its host
name without a port:

```sh
mkdir mf-web
cd mf-web
mkdir data
cat > data/mf.toml <<'CONF'
[serve]
listen = "127.0.0.1:8473"
[web]
origin = "http://localhost:8473"
rp_id = "localhost"
[ci]
sandbox = "none"
timeout_s = 60
jobs = 2
[ci.env]
PATH = "/usr/local/bin:/usr/bin:/bin"
HOME = "/tmp"
CONF
mf config check --config data/mf.toml
```

```text
data/mf.toml: ok
```

Make yourself an owner token, start the server, and read its log:

```sh
export MF_ROOT="$PWD/data"
export MF_URL="http://localhost:8473"
export MF_TOKEN=$(mf token add --root "$MF_ROOT" --user me --new-person --role owner)
mf serve --root "$MF_ROOT" 2> data/serve.log &
MF_PID=$!
until grep -q 'listening on http://' data/serve.log || ! kill -0 "$MF_PID" 2>/dev/null; do sleep 1; done
cat data/serve.log
```

```text
mf serve: passkeys for localhost (pages at http://localhost:8473)
mf serve: no [retention]: nothing is expired, so logs and packages grow
mf serve: listening on http://127.0.0.1:8473
```

If the log says `Address already in use`, stop what holds the port, or change the port in `listen`,
`origin` and `MF_URL` and start the server again.

Make a repository with a workflow and a file on `main`:

```sh
mf repo create demo
git clone -c credential.helper='!mf git-credential' "$MF_URL/git/demo.git" demo
cd demo
git checkout -b agent/start
mkdir -p .mf/workflows
cat > .mf/workflows/ci.yml <<'WF'
jobs:
  test:
    steps:
      - run: echo ok
WF
echo hello > hello.txt
git add .
git -c user.name=me -c user.email=me@example.com commit -m "Start demo"
git push origin agent/start
mf ci wait agent/start
mf merge agent/start
```

```text
created demo
clone: git clone http://localhost:8473/git/demo.git
Cloning into 'demo'...
warning: You appear to have cloned an empty repository.
Switched to a new branch 'agent/start'
[agent/start (root-commit) 21fa976] Start demo
 2 files changed, 5 insertions(+)
 create mode 100644 .mf/workflows/ci.yml
 create mode 100644 hello.txt
remote: microforge: CI queued for refs/heads/agent/start at 21fa976e6350
To http://localhost:8473/git/demo.git
 * [new branch]      agent/start -> agent/start
21fa976e6350: pass (run 1, 1 job(s) passed) — ran 0s after waiting 0s
main is now 21fa976e6350212e9d1e5f2de0665fc55c8050d7
```

### Enrol a passkey

List your passkeys (there are none yet), then ask for an enrolment link:

```sh
mf passkey list
mf passkey enrol
```

```text
no passkeys (mf passkey enrol)
Open this in your browser within 10 minutes to make a passkey for me:
http://localhost:8473/ui/enrol?code=23cb7bce1302f58de401292d84db35d8fb6d94050852f36f
```

The enrolment link works once and for 10 minutes. Open it in your browser on this machine. Type
`laptop` under **Name it**, click **Make the passkey**, and approve the browser's passkey prompt.
The page says:

```text
Enrolled laptop for me.
```

Back in the shell, list it:

```sh
mf passkey list
```

```text
izW77TKggyWls3SSMegE7IA3pvvmWmFGJ9Q9qMELJmE  laptop  2026-12-28T14:37:55Z
```

### Protect a path

On a branch from `main`, add `.mf/policy.toml` naming the path `secret.txt` as human-only, push it,
and wait for its tests:

```sh
git fetch origin main
git checkout -b agent/policy origin/main
cat > .mf/policy.toml <<'POL'
human_only = ["secret.txt"]
POL
git add .
git -c user.name=me -c user.email=me@example.com commit -m "Protect secret.txt"
git push origin agent/policy
mf ci wait agent/policy
```

```text
From http://localhost:8473/git/demo
 * branch            main       -> FETCH_HEAD
 * [new branch]      main       -> origin/main
Switched to a new branch 'agent/policy'
branch 'agent/policy' set up to track 'origin/main'.
[agent/policy 16cb157] Protect secret.txt
 1 file changed, 1 insertion(+)
 create mode 100644 .mf/policy.toml
remote: microforge: CI queued for refs/heads/agent/policy at 16cb157642ba
To http://localhost:8473/git/demo.git
 * [new branch]      agent/policy -> agent/policy
16cb157642ba: pass (run 2, 1 job(s) passed) — ran 0s after waiting 0s
```

Once signed in, the queue is at `http://localhost:8473/ui/queue` (this repository's queue:
`http://localhost:8473/ui/queue/demo`), the branches at `http://localhost:8473/ui/branches` (this
repository's branches: `http://localhost:8473/ui/branches/demo`), and this branch at
`http://localhost:8473/ui/ci/demo/agent/policy` (its review at
`http://localhost:8473/ui/review/demo/agent/policy`). Merged branches leave the branches page.

Merge it. The policy file is always human-only itself, so this merge waits for your passkey:

```sh
mf merge agent/policy
```

```text
mf: merge agent/policy: merge waits for me's passkey approval: it changes human-only paths (HTTP 409)
  - changes human-only paths (.mf/policy.toml): approve it with your passkey at http://localhost:8473/ui/approve/afc922c289b63b6d14f613c8b2806d4f, then merge again
```

The approval page shows the change to the protected files from where the branch left `main`, the
branch's title, who wrote and reviewed it, and a link to the whole diff. Open the link, check it,
and click **Approve with my passkey**. The page says:

```text
Approved.
```

Retry the same merge:

```sh
mf merge agent/policy
```

```text
main is now 16cb157642bae7f23686053dd6fe58a95ef51423
```

### Change a protected path

Start a new branch from `main`, add `secret.txt`, and push it:

```sh
git fetch origin main
git checkout -b agent/secret origin/main
echo "top secret" > secret.txt
git add secret.txt
git -c user.name=me -c user.email=me@example.com commit -m "Add secret.txt"
git push origin agent/secret
mf ci wait agent/secret
```

```text
From http://localhost:8473/git/demo
 * branch            main       -> FETCH_HEAD
   21fa976..16cb157  main       -> origin/main
Switched to a new branch 'agent/secret'
branch 'agent/secret' set up to track 'origin/main'.
[agent/secret 924978a] Add secret.txt
 1 file changed, 1 insertion(+)
 create mode 100644 secret.txt
remote: microforge: CI queued for refs/heads/agent/secret at 924978a46eb0
To http://localhost:8473/git/demo.git
 * [new branch]      agent/secret -> agent/secret
924978a46eb0: pass (run 3, 1 job(s) passed) — ran 0s after waiting 0s
```

Merge it; it waits because it changes `secret.txt`:

```sh
mf merge agent/secret
```

```text
mf: merge agent/secret: merge waits for me's passkey approval: it changes human-only paths (HTTP 409)
  - changes human-only paths (secret.txt): approve it with your passkey at http://localhost:8473/ui/approve/4e771fe7e99395a204569c0913446748, then merge again
```

Open the link: the page shows **Protected files: secret.txt** and a diff adding `+top secret`.
Click **Approve with my passkey**; the page says `Approved.`. Merge again:

```sh
mf merge agent/secret
```

```text
main is now 924978a46eb0f28f283f2e5795dd785b426da1f5
```

Fetch and read the file from `main`:

```sh
git fetch origin main
git show origin/main:secret.txt
```

```text
From http://localhost:8473/git/demo
 * branch            main       -> FETCH_HEAD
   16cb157..924978a  main       -> origin/main
top secret
```

Stop the localhost server and go back to the server's directory:

```sh
kill "$MF_PID"
cd ..
```

If you stop here, remove what this page made; if you go on to the HTTPS part, keep `mf-web`:

```sh
cd ..
rm -rf mf-web
```

## At an HTTPS name

### Try the listener

These commands point mf at `forge.example.org` with a self-signed certificate for trying the TLS
listener:

```sh
DOMAIN=forge.example.org
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout data/key.pem -out data/cert.pem -days 1 \
  -subj "/CN=$DOMAIN" -addext "subjectAltName=DNS:$DOMAIN" >/dev/null 2>&1
cat > data/mf.toml <<CONF
[serve]
listen = "127.0.0.1:8473"
tls_listen = "0.0.0.0:8443"
tls_cert = "$PWD/data/cert.pem"
tls_key = "$PWD/data/key.pem"
[web]
origin = "https://$DOMAIN:8443"
rp_id = "$DOMAIN"
[ci]
sandbox = "none"
timeout_s = 60
jobs = 2
[ci.env]
PATH = "/usr/local/bin:/usr/bin:/bin"
HOME = "/tmp"
CONF
mf config check --config data/mf.toml
```

```text
data/mf.toml: ok
```

Start the server again and read its log:

```sh
mf serve --root "$MF_ROOT" 2> data/serve.log &
MF_PID=$!
until { grep -q 'listening on http://' data/serve.log && grep -q 'TLS on' data/serve.log; } || ! kill -0 "$MF_PID" 2>/dev/null; do sleep 1; done
cat data/serve.log
```

```text
...
mf serve: passkeys for forge.example.org (pages at https://forge.example.org:8443)
mf serve: no [retention]: nothing is expired, so logs and packages grow
mf serve: listening on http://127.0.0.1:8473
mf serve: TLS on 0.0.0.0:8443
```

If the log says `Address already in use`, stop what holds the port, or change the port in
`tls_listen`, `origin` and `MF_URL` and start the server again.

Check that the HTTPS listener answers for the name with that certificate:

```sh
curl -sS --resolve "$DOMAIN:8443:127.0.0.1" --cacert data/cert.pem -o /dev/null -w '%{http_code}\n' "https://$DOMAIN:8443/ui/signin"
```

```text
200
```

That is all the self-signed certificate is good for: checking that mf's HTTPS listener and `[web]`
load. A browser will not trust it, and `forge.example.org` does not point at this machine.

```sh
kill "$MF_PID"
```

### With your own name

Use a name whose DNS points at this machine and a certificate and key for it that the browser and
`mf` trust. Put the certificate and key at `data/cert.pem` and `data/key.pem`; `data/cert.pem` must
be the whole certificate chain in PEM. Set `DOMAIN` to that name and update `data/mf.toml`: `origin`
is `https://` plus that name (with `:8443`, or without it on 443), `rp_id` is that name, and
`tls_listen` is `0.0.0.0:443` if you serve on 443. On 443, `mf` needs the right to open that port
(ordinary users usually don't), and `MF_URL` drops `:8443` too. If a private CA issued the
certificate, point `mf` at its CA certificate and trust the same CA in the browser:

```sh
export MF_CA_FILE=/path/to/ca.pem
```

Start the server again the same way.

```sh
mf serve --root "$MF_ROOT" 2> data/serve.log &
MF_PID=$!
until { grep -q 'listening on http://' data/serve.log && grep -q 'TLS on' data/serve.log; } || ! kill -0 "$MF_PID" 2>/dev/null; do sleep 1; done
cat data/serve.log
```

Point `MF_URL` at the HTTPS origin (`https://$DOMAIN` on 443, `https://$DOMAIN:8443` otherwise) and
run `mf passkey enrol`:

```sh
export MF_URL="https://$DOMAIN:8443"
mf passkey enrol
```

Open the link it prints, at the HTTPS origin, and make a passkey with the same browser. That
enrolment is described here, not shown with output, because it needs your own name and a trusted
certificate. A passkey is made for one host name, the `rp_id`: a passkey made for `localhost` does
not sign for `forge.example.org` or for a different `rp_id`, so the new origin needs its own
enrolment. The old passkey stays in `mf passkey list` until you remove it with
`mf passkey revoke <id>`.

### Through a reverse proxy

If a TLS reverse proxy already serves the name and forwards to mf, keep `listen` on loopback. Omit
`tls_listen`, `tls_cert` and `tls_key`. Set `[web]` to the public HTTPS origin and host. The proxy
must keep the `Host` header and send `X-Forwarded-Proto: https`; mf uses them for the addresses
git-lfs uses. mf's per-address connection limit then counts all clients as the proxy's address;
`anon_per_ip` in `[serve]` can be raised.

## Removing what this page made

`rm -rf mf-web` deletes the server's data (its repository, tokens and passkeys). If you are keeping
a server from "With your own name", leave `mf-web` alone. If you only tried this page out, stop any
server you started under "With your own name" with `kill "$MF_PID"`, then:

```sh
cd ..
rm -rf mf-web
```
