# mf as a wicket standing program (mf-mcc)

Why: boxes reach mf by its wicket name (`forge.mf`, an http link, wicket wk-6ynry.46) with the
token injected by the node, so no box holds an mf token. Wicket opens an http link only to a run of
an **installed standing program**, and refuses `forge.mf` today ("no program mf is installed"). So
mf moves from `wicket run mf.yaml` under `mf-wicket.service` to `wicket program install`.

## What changed in the repo

| | before | now |
|---|---|---|
| supervisor | systemd user unit `mf-wicket.service` (`Restart=always`) | wicket itself (`wicket reconcile`), unit deleted |
| first start | unit | `wicket program install --node home1 <manifest>` (once; `deploy.sh` does it too if mf isn't installed) |
| each deploy | switch `current`, `wicket stop <run>`, `systemctl --user restart mf-wicket` | `wicket program deploy mf <manifest>` (the running mf gets SIGTERM, box stopped after 30 s, the new run starts when it ended) |
| rollback | switch `current` back, restart the unit | `wicket program deploy mf <previous commit's manifest>`, then wait for it to hold the name |
| `mf.yaml` | | `restart: { min_wait: 5s, max_wait: 1m }`; `accept_from` + `wicket-coordinator`, `microforge-coordinator`, `footprint-coordinator` (each covers its descendants) |

Kept as they were: the CI drain taken before the restart (lease, renewed while waiting for room,
turned off however deploy.sh ends), the room check (`mf-deploy-room-check` probe), the digest pin
and build.sh's checks, `POST /api/serve/retiring`, the `/livez` + new-holder health check, the public
name `mf` and the edge tunnel (they carry over from run to run while the zone is unchanged).

### The restart backoff, and why

`min_wait: 5s, max_wait: 1m`. Wicket restarts at once after a run that lasted 10 minutes, otherwise
after `min_wait`, doubling per run in a row that didn't last, to `max_wait` (default 1m..1h: a crash
would cost agents their forge for up to an hour). About a dozen deploys a day can come within 10
minutes of each other, so a deploy's replacement start must not wait a minute: 5 s. A crash loop is
retried at least once a minute (5, 10, 20, 40, 60 s). A short wait can't start a second mf: nothing
starts until the old run has ended, and the zone's anti-affinity and `serve.lock` back that up.

### Rollback is tested

`deploy/wicket/test-deploy-room.sh` (run by `tests/deploy_scripts.rs`, so in CI) has fake `wicket`
(`program list|install|deploy`, `names list`): case 8 deploys commit A, then a build B whose mf never
holds the name again; it checks that A's manifest is deployed again after B's, that deploy.sh exits 1,
that `deployed`/`current` stay on A and that the rollback's run holds the name. 8b: no previous
manifest says so and exits 1. 9: first deploy installs (`--node home1`). 10: a manifest wicket refuses
leaves everything as it was. Also checks `restart` and the three `accept_from` entries in mf.yaml.
Health polling is bounded by `MF_DEPLOY_HEALTH_TRIES` (90) and `MF_DEPLOY_HEALTH_POLL_S` (2).

## Does `wicket program deploy` ask for a passkey?

No, as far as wicket's code and docs say (read from wicket's repo, not tried on home1). `program
install|deploy|restart|uninstall` are *privileged* commands through `wicketd`: allowed by the
caller's uid under the node's policy (a member of `wicket-operators`, as `wicket run` is today), with
no passkey step. "A deploy of the program alone asks nothing" (docs/how-to/run-a-program.md). What
does ask, with a passkey in the console Inbox (or `wicket names rebind`), is a deploy that changes
**the zone's definition** (more reach, a secret, or a different `zone.images` pin): the standing
public name binds to the zone it was approved for. So ordinary mf deploys (new digest, same zone)
need no approval each time; a deploy that edits `zone:` in mf.yaml needs one rebind. The first deploy
after this change is one (accept_from changed). Alex's approval of protected files stays where it is,
before the merge queue. Operator: confirm with the first `wicket program deploy` below.

## The switch: commands for the operator, on home1, in order

Do not run before the branch is merged. As the user that runs mf today (it needs
`wicket-operators`; commands wrap `sg wicket-operators -c '…'` where your shell lacks the group).
`SHARE=~/.local/share/microforge/wicket`.

0. **Pause home1's deploy runner first, and keep it paused until step 6 has recorded `deployed`.**
   `deploy.sh` runs from the merged commit as main's deploy job (`.mf/workflows/build.yml`), not from
   `$SHARE`; it refuses to install while the old unit serves mf (exit 1, nothing switched), but a
   paused runner means no deploy job races the cutover. Queue the branch `--first` and merge it by
   hand. Then note where things are, for the rollback:
   ```sh
   systemctl --user stop mf-runner-deploy
   PRE=$(git -C <microforge clone> rev-parse origin/main)    # BEFORE the merge; after it: $(git rev-parse <merge>^1)
   echo "$PRE" > ~/mf-mcc-pre-merge-commit
   git -C <microforge clone> show $PRE:deploy/wicket/mf-wicket.service > ~/mf-wicket.service.saved
   git -C <microforge clone> show $PRE:deploy/wicket/deploy.sh > ~/deploy.sh.pre-mcc
   readlink $SHARE/current; cat $SHARE/deployed
   sg wicket-operators -c 'wicket names list' | grep -i mf   # the public name's id n-… and its run
   sg wicket-operators -c 'wicket pending'                   # nothing mf-related pending
   ```
1. Prepare the merged commit (builds, pins the digest, switches nothing). This also installs the new
   `deploy.sh` into `$SHARE` (`install -m 755 … $SHARE/deploy.sh`):
   ```sh
   set -a; . ~/.config/microforge/deploy.env; set +a        # MF_TOKEN_FILE, MF_URL, MF_CA_FILE
   MF_DEPLOY_PREPARE_ONLY=1 sh <microforge clone>/deploy/wicket/deploy.sh   # prints "prepared $SHARE/<sha> …"
   P=$SHARE/<sha>
   ```
   Optional, unverified: `wicket manifest check --file $P/mf.yaml mf` (per `--help` it compares
   with a manifest saved as NAME in the `manifests` root; skip it if mf isn't saved there).
2. Rebind the name for the changed zone **before** the standing program starts (passkey in the console).
   Check the form first with `wicket names rebind --help` (never tried here; per wicket's cli.md it is
   `wicket names rebind <ID> --manifest <MANIFEST>`, ID the name's `n-…`):
   ```sh
   sg wicket-operators -c "wicket names rebind <n-… of mf> --manifest $P/mf.yaml"
   ```
   (If wicket says the name already matches, skip.)
3. Drain CI, stop the unit and its run (CI job boxes survive and the new mf adopts them):
   ```sh
   mf ci drain --for 600
   systemctl --user disable --now mf-wicket     # stopping the unit doesn't end the box
   sg wicket-operators -c 'wicket stop <the run holding mf's name>'
   sg wicket-operators -c 'wicket names list'   # wait until the run has ended
   ```
   mf is down from here until step 4 comes up (about a minute).
4. Install it as the standing program (once; `--node home1` where `mf-data` is kept):
   ```sh
   sg wicket-operators -c "wicket program install --node home1 $P/mf.yaml"
   sg wicket-operators -c 'wicket reconcile'    # only if the installation's own --every pass hasn't started it
   sg wicket-operators -c 'wicket program list' # mf  sha256 …  running: run …  restart 5s..1m
   ```
   If wicket asks for the name again (`nr-…` in `wicket pending`), `wicket names rebind <nr-…>`.
5. Check it:
   ```sh
   sg wicket-operators -c 'wicket names list --json' | jq '.[] | select(.kind=="public")'   # live, new holder
   curl -fsS --cacert $MF_CA_FILE $MF_URL/livez
   git ls-remote https://home1.local:20000/git/microforge.git refs/heads/main      # MF_URL as set in deploy.env
   mf ci drain --off
   ```
6. Record it so deploy.sh sees it as current: `printf '%s\n' <sha> > $SHARE/deployed`; `ln -sfn $P $SHARE/current`.
   The unit file may be deleted: `rm ~/.config/systemd/user/mf-wicket.service; systemctl --user daemon-reload`.
   **Only now resume the deploy runner:** `systemctl --user start mf-runner-deploy`.
7. Agents' side (their own zones, not this change): `links: [{ name: forge.mf, http: true, program: mf }]`,
   an inject for host `forge.mf.wicket.internal` with `Basic {basic:mf}` from a vault secret bound to
   that host (`wicket secret set <name> --hosts forge.mf.wicket.internal`), and a token whose caller
   audience is in mf.toml `[auth.caller] aud` (already `forge.mf.wicket.internal:8470`). Then in a
   coordinator box: `connect("forge.mf")` and `curl http://forge.mf.wicket.internal:8470/healthz`.
   Closing: a deploy closes open http links within seconds (they must be re-opened with `connect`).

## Later deploys

`deploy.sh` (home1's main deploy CI job) does the whole sequence once mf is installed (it never installs beside a serving mf or an active `mf-wicket` unit, nor when `wicket program list` fails; `MF_DEPLOY_INSTALL=1` overrides; tested, cases 9b-9e): build, pin, room check (drain
if needed), `retiring`, `wicket program deploy mf $SHARE/<sha>/mf.yaml`, wait for a new holder
and `/livez`, record `deployed`; on failure deploy the previous manifest. By hand:

```sh
MF_URL=… MF_CA_FILE=… MF_TOKEN_FILE=… sh $SHARE/deploy.sh
sg wicket-operators -c 'wicket program list'
sg wicket-operators -c 'wicket program restart mf'     # the same snapshot again (SIGTERM, then a new run)
```

## Rollback commands

- **A bad build** (automatic in deploy.sh; by hand): `sg wicket-operators -c "wicket program deploy mf $SHARE/<previous sha>/mf.yaml"`,
  then `ln -sfn $SHARE/<previous sha> $SHARE/current; printf '%s\n' <previous sha> > $SHARE/deployed`, and check as step 5.
  (If wicket asks for a rebind because the zone differs, `wicket names rebind <nr-…>`.)
- **mf is down and won't start**: `wicket program list` (its run, wait), `wicket program restart mf`,
  and the newest `programs/mf/logs/<run>.log` in wicket's data directory.
- **Back to the systemd unit** (abandoning the standing program): 
  ```sh
  sg wicket-operators -c 'wicket program uninstall mf'        # its run is asked to stop, none starts again
  sg wicket-operators -c 'wicket names list'                  # wait until the run has ended
  PRE=$(cat ~/mf-mcc-pre-merge-commit)    # saved in step 0
  git -C <microforge clone> show $PRE:deploy/wicket/mf-wicket.service > ~/.config/systemd/user/mf-wicket.service
  install -m 755 ~/deploy.sh.pre-mcc $SHARE/deploy.sh
  ln -sfn $SHARE/<last good sha> $SHARE/current
  systemctl --user daemon-reload && systemctl --user enable --now mf-wicket
  ```
  (Agents' links to `forge.mf` then close: no program mf is installed. Keep the deploy runner paused until this is done.)
