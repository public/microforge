# CI runners, nodes and warm caches

For whoever runs mf: which machine a CI job runs on, what it reserves there and what it keeps
between runs. The sandboxes themselves, and what a workflow may say, are in [the manual](../manual.md).

## Runner profiles: jobs that need a whole machine

A profile with `runner = true`
(and the `repos`, `workflows` and `refs` it serves) isn't run in mf's sandbox: its jobs wait in
mf.db for an outside runner, `mf runner --profile <name> --workdir <dir> --ssh user@host` (or `--local`), which
needs a runner token: an agent token named `runner.<profile>`, which may only take that profile's
jobs and fetch its repos. The runner clones the commit where it runs (the job's machine holds no
token), runs the job there, streams its log to mf, sends `$MF_OUT` and reports its exit; mf
writes the verdict as for any job. On a ref the profile doesn't serve the job isn't planned; a
job no runner takes in 6 hours, or whose runner goes quiet for 2 minutes, ends as an error. Its
environment is only `CI=1` and the profile's own `env` (`PATH` and `HOME` required). wicket's
Docker/gVisor suites run this way, in a VM on a host: see [deploy/ci-vm](../../deploy/ci-vm).
**Run one runner process per profile token.** A job is never run twice by one runner process,
even when mf restarts or an answer is lost (mf-g9fu); two processes on the same profile's token
are one runner to mf, and may then both run a job or leave one unrun.

## A warm cache for main

`warm = "<runner profile>"` on a profile sends that
profile's jobs on main to the runner profile, where the runner's machine keeps a build cache
between runs (say where in its env, e.g. `CARGO_TARGET_DIR`); everywhere else they run as before,
cold. mf checks the warm runner serves `refs = ["refs/heads/main"]` and nothing else, so no
branch's code reads or writes the cache. A job the warm runner's repos or workflows don't name
stays cold on main too. Main keeps the jobs its commit passed on the branch, so the warm runner
speeds up main-only jobs, such as a release build.

## Which nodes a profile's jobs use

With `sandbox = "spawn"`: `prefer = ["<node>", ...]` asks wicket
to place the profile's job boxes on those nodes first, and to use another only when none of them
has room; `only = [...]` allows those nodes and no others (wicket refuses the spawn when none of
them fits). Both go with every job box and its retry, beside the nodes mf avoids. For a heavy
job on the fast machine: mf's own tests take about 4 minutes on a fast node and 25 on a slow one.

## CPU a job box reserves

With `sandbox = "spawn"` (mf-v3lw): each job box's spawn carries
`limits.cpus_reserve` beside its unchanged `cpus` limit, so a node packs only the jobs it can run
and wall-clock tests don't flake. The numbers are fixed, per repo and job id, in the server's
mf.toml (`[ci.cpus_reserve.<repo>]`, see deploy/mf.toml.example). A job with no number reserves
its whole `cpus` limit; a number is held between 0.25 (the zone's floor, below which wicket
refuses a child) and the limit. `cpu_reserve = false` under `[ci]` asks for none: wicket then
reserves each box's whole `cpus` limit, as before. A spawn wicket refuses for its `cpus_reserve` is asked again once
without it (one line in the job log), as for the memory reserve: a wrong number never fails CI.

## A warm cargo target directory

With `sandbox = "spawn"` (mf-9yp): `warm_target = true` on a profile
asks wicket's warm directories (wk-mb5un) for `/workspace/target` in each of its job boxes and
sets `CARGO_TARGET_DIR` to it. The key is repo, job, path, image and toolchain (the profile's
`RUSTUP_TOOLCHAIN`), not the lockfile: cargo reuses what hasn't changed. A run on main of a
commit on main publishes, and so does a merge queue candidate's (the commit main fast-forwards
to): main keeps the jobs a commit passed in the queue and never runs them again, so a job like
`ci/test` would otherwise never publish. A candidate's run is known by the candidate ref
(`refs/mf/queue/<id>`) the queue alone records in its spool row, which must still name the
commit when the job starts; no push sets it, whoever pushes. A branch's run starts from the last
base and its writes are discarded. Wicket saves a publishing box's directory whatever its exit
status, so a main run or candidate that dies mid-build still becomes the base; cargo rebuilds
any unit without a complete fingerprint. A fetch box keeps nothing warm. mf's own zone must
declare the same path and key (wicket refuses a warm entry its parent doesn't declare): turn it
on only once it does. A fresh checkout's new mtimes make cargo rebuild the workspace's own
crates, not the registry's.

## Pruning a warm cargo target before it is published

A warm directory keeps what a
later build can start from, not everything a build wrote. When a box's warm directory publishes
(a run on main or of a queue candidate) and is a cargo target (it has `CACHEDIR.TAG`), the box
drops, after the job and before wicket saves it: `tmp/`, each profile's `incremental/` and the
units (`.fingerprint/`, `build/`, `deps/` entries ending in cargo's 16-hex hash) that the job
neither wrote nor read, so the layer holds one build's worth, not every commit's. Units are only
dropped where the filesystem records reads (a probe reads a fresh file twice, a second apart, and needs the second read recorded: `relatime`, which records a read only when atime is behind mtime or ctime or a day old, fails it, as does `noatime`); otherwise
only `tmp/` and `incremental/` go, and the log says so. A name it doesn't recognise stays. The job
log says how much went: `microforge: warm: pruned /workspace/target before it is published:
dropped 812 MiB (...)`. A branch's run publishes nothing and prunes nothing. Incremental state is
dropped too: a warm job's checkout has new mtimes, so cargo rebuilds the workspace's own crates
anyway, and CI's `cargo build` and `clippy` pay only their own cost (set `CARGO_INCREMENTAL=0`
in a job that wants none written at all).

## Warm base size and the units list

The prune above can't tell a unit the build
reused from a stale one where reads aren't recorded (gVisor), and a mounted base has no
`CACHEDIR.TAG` (cargo writes it only when it creates the directory; `.rustc_info.json` or a
profile's `.fingerprint/` mark a target too). So a job names its units. **The contract, for any
repo's job:** after its cargo builds, with the same cargo arguments (features, `--workspace`,
`--release`, `--target`: another argument is another hash), it runs `"$MF_UNITS_SH"`, a script mf
puts in every job box (`/workspace/.mf-units.sh`; executable, and a no-op where nothing publishes).
Each argument is one cargo command line without `cargo`, run again with `--offline --locked
--message-format=json` unless the line already has them (quick when all is fresh): `"$MF_UNITS_SH"
'build --release' 'test --no-run --workspace'`; no arguments is `clippy --all-targets`, `build`,
`test --no-run`; `cargo build --message-format=json | "$MF_UNITS_SH" -` takes JSON the job already
made. When it fails, its `no unit list` line gives the first line of cargo's error. It writes
`$MF_BOX/.mf-units`: one 16-hex unit hash per line, sorted and unique, added to by a later call;
it never fails the job. The prune then keeps those units and what the job wrote, drops the rest,
with or without atime. With no list (and no atime) units stay while the base is within its
**cap**, and above it the base is published clean (only what this job wrote); the prune's line
says no units list was written and that a job writes one by running `"$MF_UNITS_SH"` after its
cargo builds. The cap is per warm
key: twice the size of the key's first clean build (a publish that started on no base, so a new key
or `mf-ci/vN` bump, measured before pruning; at least 512 MiB), 4 GiB until one was seen, so one
honest build over 4 GiB doesn't turn its cache off. The log says `warm: pruned ...: dropped N MiB
(...; why nothing went); base A MiB before, B MiB after` and `warm: base <path>: N KiB (key K;
built B KiB; cap C KiB)`; a base left over 4 GiB adds a `WARNING` line. mf keeps each key's last
size and clean-build size: `/api/ci/drain` carries them and warns over 4 GiB (`/api/ci/drain`'s `warm_sizes` and `warm_text`). **What a copy costs:** wicket
copies a base into each job box before it starts, against its 120 s start limit, so size alone
isn't the measure. mf times each job box's start (`warm: box start took Ns from spawn to payload
fetch`) against the base it started with, and keeps a speed per node (averaged, boot included so
it errs slow; 60 MB/s until one is measured). The job log gives each base's copy
time at the slowest node's speed (`copy ~S s at R MB/s`), and warn when it passes half the start
limit (`MF_WARM_COPY_BUDGET_S`, default 60) or the base passes 4 GiB. The cap for a key without a
units list is the smaller of twice its clean build and what copies within that budget, so it is
never set where a copy can't start.

## A job's own warm directories (`warm:`)

With `sandbox = "spawn"` (mf-9yp.1), a job in
`.mf/workflows/*.yml` may say which directories are worth keeping warm, as `warm: [target]` (a
path under `/workspace`, beside the checkout `/workspace/work`) or
`warm: [{ path: /workspace/target, env: CARGO_TARGET_DIR }]` (`env` names a variable the job
gets set to the path). It replaces its profile's `warm_target` default; `warm: []` turns that
off. Paths are as wicket takes them (absolute under `/workspace`, segments of `a-z`, `0-9`, `_`
and `-`, a leading `.` allowed), never mf's own (`work`, `out`, `job.sh`, `run.sh`, `.mf*`), none
twice or inside another, at most 4. The workflow names the directory, nothing else: mf builds
the key (`mf-ci/v2/<repo>/<job>/<path>/<image>/<toolchain>`) and decides whether a run publishes
as for `warm_target`, so a branch's workflow can name a warm directory but never publish one.
Each path must also be declared in mf's own zone (a `key_prefix` entry for that path, as
`deploy/wicket/mf.yaml` has for `/workspace/target`): wicket refuses one it doesn't, and the job
then starts cold, saying so. A path the runner profile links or copies into the box is the
profile's: no warm directory there.

## On main, only the newest commit's runner jobs run

When a main commit queues a
runner job, the same job still waiting for a runner for an older main commit of that repo is
skipped ("superseded by a newer main commit"): the newer commit holds everything before it. The
older run records it as skipped, and it doesn't decide that run's verdict.

## The bubblewrap sandbox

The bubblewrap CI sandbox runs as your own user and still sees `/etc`, so it isn't
strong isolation (`sandbox = "wicket"` is). With `sandbox = "none"` in `[ci]`, mf runs each job as
your own user with nothing in between (no bubblewrap, no network or home isolation). Use it only
for trying mf out with code you trust.
