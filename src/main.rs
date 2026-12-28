mod adapters;
mod approvals;
mod archive;
mod audit;
mod audit_map;
mod backup;
mod base;
mod beads;
mod change_requests;
mod ci;
mod caller;
mod ci_line;
mod ci_causes;
mod ci_nodes;
mod ci_prune;
mod ci_publish;
mod ci_workers;
mod ci_attempts;
mod ci_drain;
mod ci_github;
mod ci_results;
mod ci_settings;
mod ci_spawn;
mod ci_worker;
mod client;
mod config;
mod credit;
mod diff;
mod forge;
mod git;
mod hooks;
mod hook_commands;
mod push_guard;
mod push_pending;
mod grants;
mod identity_api;
mod http;
mod lfs;
mod issues;
mod logstream;
mod marks;
mod watch;
mod changes;
mod git_reads;
mod wake;
mod merge_asks;
mod merge_queue;
mod mirror;
mod notify;
mod oidc;
mod outcome;
mod packages;
mod package_store;
mod release;
mod restart;
mod retention;
mod scrub;
mod runner;
mod runner_api;
mod repoconf;
mod s3;
mod serve_lock;
mod maintenance;
mod orphans;
mod store;
mod server;
mod setup;
mod tls;
mod webauthn;
mod passkeys;
mod people;
mod policy;
mod prior_failures;
mod refs;
mod reviews;
mod waiting;
mod web;
mod token_api;
mod token_renewal;
mod workflow;
mod review;
mod routes;
#[cfg(test)]
mod testfx;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, parser::ValueSource};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// microforge: an agent-first code forge for people and their agents.
#[derive(Parser)]
#[command(name = "mf", version)]
struct Cli {
    /// Print JSON instead of human text.
    #[arg(long, global = true)]
    json: bool,
    /// Repo to act on (default: from this clone's origin URL).
    #[arg(short = 'R', long, global = true, env = "MF_REPO")]
    repo: Option<String>,
    /// Server URL for client commands (default: from this clone's origin URL,
    /// `<server>/git/<repo>.git`).
    #[arg(long, global = true, env = "MF_URL")]
    url: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum ReleaseCmd {
    /// Make a CI release key (Ed25519, PKCS#8 PEM, 0600) at --out, which must not exist, and print
    /// its public key and id. Keep it where only mf's server reads it ([release] key_file).
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Print a key's public key (base64url) and id (the first 16 hex digits of its sha256).
    Pubkey {
        #[arg(long)]
        key: PathBuf,
    },
    /// Verify a CI release signature (<artifact>.sig) against a pinned public key. Checks the
    /// claims given with --claim-repo, --ref, --environment and --commit; each omitted claim is
    /// listed on stderr as not checked.
    Verify {
        /// The artifact file (e.g. mf).
        artifact: PathBuf,
        /// Its .sig file.
        sig: PathBuf,
        /// The pinned public key: PEM SubjectPublicKeyInfo or base64url raw (e.g. deploy/release-signing.pub).
        #[arg(long)]
        pubkey: PathBuf,
        /// The artifact name the claims must name (default: the file's name).
        #[arg(long)]
        name: Option<String>,
        /// Require the claims to name this repo (the global -R/--repo on the command line is refused here; MF_REPO is ignored).
        #[arg(long = "claim-repo")]
        claim_repo: Option<String>,
        /// Require the claims to name this ref.
        #[arg(long = "ref")]
        git_ref: Option<String>,
        /// Require the claims to name this environment.
        #[arg(long)]
        environment: Option<String>,
        /// Require the claims to name this commit.
        #[arg(long)]
        commit: Option<String>,
    },
}

#[derive(Subcommand)]
enum BackupCmd {
    /// One backup, as mf serve makes them on its schedule.
    Now {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Download a backup from the S3 store for restore.sh: manifests, the chain's tarballs, restore kit and package files; --logs adds CI logs last.
    Fetch {
        /// Where to put them: <into>/<tarball> and <into>/packages/.
        #[arg(long)]
        into: PathBuf,
        /// A tarball's file name, as mf backup list shows it (without the prefix).
        #[arg(long)]
        name: Option<String>,
        /// Also download the current CI log objects and their decompressed copies, last (restore works without them).
        #[arg(long)]
        logs: bool,
        /// The backup key's full fingerprint (64 hex digits: sha256 of its raw 32-byte public key), when it isn't the committed backup-signing.pub key.
        #[arg(long, alias = "fingerprint")]
        key_fingerprint: Option<String>,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Verify a backup manifest's signature and every file it lists (size and sha256).
    Verify {
        /// The manifest file, beside the backup's downloaded files.
        manifest: PathBuf,
        /// Where the backup's files are (default: the manifest's directory).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The backup key's full fingerprint (64 hex digits: sha256 of its raw 32-byte public key), when it isn't the committed backup-signing.pub key.
        #[arg(long, alias = "fingerprint")]
        key_fingerprint: Option<String>,
        /// Require the manifest to be for this tarball's file name.
        #[arg(long)]
        backup: Option<String>,
        /// Verify only what restore.sh uses: the tarball in --dir and the package files in --packages-dir.
        #[arg(long)]
        restore: bool,
        /// Where the package files are for --restore, by their paths below packages/.
        #[arg(long)]
        packages_dir: Option<PathBuf>,
    },
    /// Unpack a backup tarball (zstd, gzip or plain) into a directory; zstd is decompressed
    /// in-process, so no zstd(1) is needed (restore.sh uses this).
    Unpack { file: PathBuf, dir: PathBuf },
    /// List a manifest's backup chain oldest first: the weekly full, then each daily increment to this one (for restore.sh).
    Chain {
        /// The manifest file whose chain to read.
        manifest: PathBuf,
        /// Where the backup manifests are (default: the manifest's directory).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The backup key's full fingerprint (64 hex digits: sha256 of its raw 32-byte public key), when it isn't the committed backup-signing.pub key.
        #[arg(long, alias = "fingerprint")]
        key_fingerprint: Option<String>,
    },
    /// What the S3 store holds: each tarball's name, size and time, and the package files' count and size.
    List {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Check the newest backup's signed manifest and files and a random sample of LFS objects now.
    Scrub {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// The backup schedule, last upload, and the last scrub's result.
    Status {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum MirrorCmd {
    /// Push every configured mirror now (or -R's repo), recording the results.
    Push {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Each configured mirror's schedule, last attempt, last success and last failure.
    Status {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum LfsCmd {
    /// Remove LFS objects no ref reaches after [lfs] gc_grace_days; with --dry-run, list them.
    Gc {
        /// List what would go and why; delete nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// The cache's size against its cap, the store's object count and bytes, and the last GC pass.
    Status {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Write one object a repo holds to a file, from the cache or the store (a restore check).
    Download {
        /// The repo that holds the object.
        repo: String,
        /// The object's oid (its sha256).
        oid: String,
        /// Where to write it.
        #[arg(long, short)]
        out: PathBuf,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print a complete mf.toml to start from: `host` (CI in bubblewrap on this machine)
    /// or `box` (mf in a wicket box, CI in child boxes).
    Example {
        #[arg(long = "for", value_parser = ["host", "box"])]
        kind: String,
    },
    /// Check a config file: every field mf serve needs, and nothing it doesn't know.
    Check {
        #[arg(long, env = "MF_CONFIG")]
        config: PathBuf,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server (git over HTTP, API, CI worker), as its config file
    /// (MF_ROOT/mf.toml, or --config) says.
    Serve {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        /// The config file, if not MF_ROOT/mf.toml.
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
        /// Overrides [serve] listen. On a data root with no mf.toml yet (one
        /// from before it), mf writes mf.toml once from its ci.toml and this.
        #[arg(long)]
        listen: Option<String>,
        /// Overrides [serve] tls_listen (with --tls-cert and --tls-key).
        #[arg(long, requires_all = ["tls_cert", "tls_key"])]
        tls_listen: Option<String>,
        /// The certificate chain for --tls-listen (PEM).
        #[arg(long)]
        tls_cert: Option<PathBuf>,
        /// Its private key (PEM).
        #[arg(long)]
        tls_key: Option<PathBuf>,
    },
    /// CI release keys (mf-22u): make one, or show one's public key for wicket's trust records.
    Release {
        #[command(subcommand)]
        cmd: ReleaseCmd,
    },
    /// Back up the data root to the S3 store mf.toml's [backup] names, now.
    Backup {
        #[command(subcommand)]
        cmd: BackupCmd,
    },
    /// Push selected refs of repos to external git remotes on a schedule (mf-msg).
    Mirror {
        #[command(subcommand)]
        cmd: MirrorCmd,
    },
    /// Post the open issues commits on main name on each repo's standing Beads bead now (mf-qqn).
    Orphans {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// One-time pass: archive branches mf's audit says landed under refs/mf/merged/, leaving
    /// unmerged branches and branches pushed to since alone (mf-dlf.6).
    Archive {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Git LFS: remove objects no ref reaches, after [lfs] gc_grace_days.
    Lfs {
        #[command(subcommand)]
        cmd: LfsCmd,
    },
    /// The server's own database (mf.db: tokens), on the server's machine (mf-chb.1).
    Db {
        #[command(subcommand)]
        cmd: DbCmd,
    },
    /// The server's config file (mf.toml).
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Manage tokens (on the server's machine).
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// The people mf knows (mf-spl.7.3), on the server's machine: handles, admins, and the names
    /// its records hold that no new person may take (tombstones).
    Person {
        #[command(subcommand)]
        cmd: PersonCmd,
    },
    /// A principal's identities at other providers (mf-7b2.4): `mf identity add dev1 wicket
    /// spiffe://…/a/dev1`. mf tells a branch's owner of its CI, review and merge there.
    Identity {
        #[command(subcommand)]
        cmd: IdentityCmd,
    },
    /// Grants (mf-hz1.2): which role a principal has on a repo: read, write, maintain or admin.
    /// `mf grant add fpdev1 maintain`. Owners and the repo's admins only.
    Grant {
        #[command(subcommand)]
        cmd: GrantCmd,
    },
    /// List or create repos.
    Repo {
        #[command(subcommand)]
        cmd: RepoCmd,
    },
    /// What the gate says about a branch.
    Status { branch: String },
    /// A branch's (or bead's) whole outcome history (mf-em5): every head and CI run, each review
    /// request and verdict, queue entries and drops, the merge, a red main that its merge broke
    /// (and the revert or fix), and any later revert. Reads refs and mf.db, so it still answers
    /// after the branch is gone. With
    /// --since and no branch or bead: every bead branch merged since then.
    Outcome {
        /// A branch, or a bead id (every branch of it). Omit with --since for the batch.
        target: Option<String>,
        /// An RFC 3339 time or YYYY-MM-DD: only branches merged since then.
        #[arg(long)]
        since: Option<String>,
    },
    /// A commit's full id, whether it is on main and how far behind its head;
    /// with --since, whether it descends from that commit.
    Commit {
        rev: String,
        #[arg(long)]
        since: Option<String>,
    },
    /// Print microforge's MIT licence and the third-party notices for the released binary.
    License,
    /// Replace the running mf client with the newest mf-main build (or --version's). Checks the
    /// package's sha256; when the version has mf.sig it verifies it against the pinned release
    /// key and requires claims repo microforge, ref refs/heads/main, environment mf-ci and commit
    /// equal to the version, else reports the build unsigned (only the package's own sha256 was
    /// checked). Writes over the running binary when writable, else into $MF_BIN_DIR (default /workspace/bin).
    Update {
        /// A specific mf-main version (usually the main commit id) instead of the newest.
        #[arg(long)]
        version: Option<String>,
    },
    /// The audit log: every verdict, merge, tag, package and repo change, hash-chained.
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },
    /// Tags: an owner tags a commit on main; tags never move and no push makes one.
    Tag {
        #[command(subcommand)]
        cmd: TagCmd,
    },
    /// Files published by version: builds and releases (owner publishes, any token reads).
    Package {
        #[command(subcommand)]
        cmd: PackageCmd,
    },
    /// CI results and logs.
    Ci {
        #[command(subcommand)]
        cmd: CiCmd,
    },
    /// The merge queue and your own branches (all repos, or -R one); --all is the whole board.
    Queue {
        /// Every repo and every branch: the whole board, computed on request.
        #[arg(long)]
        all: bool,
        /// Grouped by what each branch waits on (review, merge, CI, the agent), not by issue.
        #[arg(long)]
        by_state: bool,
        /// Only the branches a reviewer should look at now (green heads with no verdict, and
        /// unanswered review requests; drafts, queued and merged branches left out), oldest
        /// first. Answers from the cached board, so it can be up to 30 s stale (queue_age_s in
        /// --json); the background rebuild keeps it fresh.
        #[arg(long)]
        needs_review: bool,
        #[command(subcommand)]
        cmd: Option<QueueCmd>,
    },
    /// What a session needs first (mf-tj0.2): the repo's rules (.mf/prime.md on main), your
    /// claimed issues with their branches, CI and review, then the top of bd ready.
    Prime {
        /// How many ready issues to show.
        #[arg(long, default_value_t = 5)]
        ready: usize,
    },
    /// Own a failed merge-queue batch for your branch (mf-26o): when mf tells you a batch with your
    /// branch failed and the failure is your branch's, say so. mf drops it with your reason and
    /// retests the rest without it, instead of searching for the branch that broke the batch.
    Own {
        branch: String,
        /// Why the failure is this branch's.
        #[arg(short = 'm', long)]
        message: String,
    },
    /// Which person and role your token acts as.
    Whoami,
    /// Your passkeys (mf-ys9.1): what you approve human-only actions with.
    Passkey {
        #[command(subcommand)]
        cmd: PasskeyCmd,
    },
    /// Run a runner profile's jobs outside mf's sandbox (mf-chb.9): over ssh on another machine
    /// (--ssh user@host), or in a directory here (--local). Needs a runner token: an agent token
    /// named runner.<profile>, limited to the profile's repos.
    Runner {
        /// The runner profile ([ci.profile.<name>] runner = true).
        #[arg(long)]
        profile: String,
        /// Run jobs on this machine over ssh (user@host).
        #[arg(long, conflicts_with = "local")]
        ssh: Option<String>,
        #[arg(long, default_value_t = 22)]
        ssh_port: u16,
        #[arg(long)]
        ssh_key: Option<PathBuf>,
        #[arg(long)]
        known_hosts: Option<PathBuf>,
        /// Run jobs in a directory here instead.
        #[arg(long)]
        local: bool,
        /// Where jobs are staged here (each in its own directory, removed after).
        #[arg(long)]
        workdir: PathBuf,
        /// Take one job, then stop.
        #[arg(long)]
        once: bool,
        /// A shell command that starts the machine jobs run on (mf-myo.3: ci-vm), run before a job
        /// when it isn't up; with --ssh, the runner then waits for ssh to answer.
        #[arg(long)]
        start_cmd: Option<String>,
        /// A shell command that stops that machine once no job came for --idle-stop seconds.
        #[arg(long)]
        stop_cmd: Option<String>,
        #[arg(long, default_value_t = 900)]
        idle_stop: u64,
    },
    /// Ready this clone for an agent session (mf-tj0.3): git's credential helper, Beads' config,
    /// Claude Code hooks that run mf prime (and BEADS_ACTOR for an agent token), the microforge
    /// skill. Idempotent.
    Setup {
        /// Only report what's in place; exit 1 if anything is missing.
        #[arg(long, conflicts_with = "remove")]
        check: bool,
        /// Undo what mf setup set.
        #[arg(long)]
        remove: bool,
    },
    /// Block until CI finishes, a review lands, the branch merges or moves.
    Wait {
        branch: String,
        /// Seconds to wait (default 4 hours).
        #[arg(long, default_value_t = 14400)]
        timeout: u64,
    },
    /// Stream one line per event on branches (CI ended, review, queued, queue place changed,
    /// dropped, merged, needs rebase) over one long-lived connection (mf-83s). Without flags:
    /// the branches you pushed; reconnects resume from the last event id.
    Watch {
        /// Watch this branch only.
        #[arg(long, conflicts_with = "all")]
        branch: Option<String>,
        /// Watch every branch in the repo (coordinator, reviewer).
        #[arg(long)]
        all: bool,
    },
    /// Approve a branch's head commit (owner). Same as `mf review approve`.
    /// Each a branch, or an issue or epic id, as for merge.
    Approve {
        #[arg(required = true)]
        targets: Vec<String>,
        /// Don't record a --when-green queue request (in a repo with reviewers).
        #[arg(long)]
        no_queue: bool,
    },
    /// Review verdicts and comments.
    Review {
        #[command(subcommand)]
        cmd: ReviewCmd,
    },
    /// Fast-forward main to a branch, if the gate allows it (owner).
    /// Each a branch, or an issue or epic id (every open branch for it, ancestors first). A batch
    /// stops at the first branch that can't merge, saying why (mf-grr.3).
    Merge {
        #[arg(required = true)]
        targets: Vec<String>,
        /// Put them in the merge queue instead: mf squashes each onto main in turn (one commit,
        /// keeping every commit's message), reruns its CI, and fast-forwards when green (mf-ab8).
        #[arg(long)]
        queue: bool,
        /// With --queue: to the front of the queue, behind only a branch already in its CI (mf-62g).
        #[arg(long, requires = "queue")]
        first: bool,
        /// With --queue: queue it even though its own CI hasn't passed on its head. Without it, a
        /// branch joins the queue only once its own CI passed, so a batch fails only on a clash.
        #[arg(long, requires = "queue")]
        force: bool,
        /// With --queue: record it now and queue it the moment its own CI passes on this head. mf
        /// tells you (and the request lapses) if that CI fails or the head moves (mf-6ub).
        #[arg(long, requires = "queue", conflicts_with = "force")]
        when_green: bool,
    },
    /// Git credential helper: answers git's `get` with your token, so no
    /// token goes in a URL. Configure:
    ///   git config --global credential.http://HOST:PORT.helper \
    ///     "$HOME/.local/bin/mf git-credential --token-file ~/.config/microforge/token"
    #[command(name = "git-credential")]
    GitCredential {
        /// get | store | erase (only get answers)
        action: String,
        /// Read the token from this file when MF_TOKEN is not set.
        #[arg(long)]
        token_file: Option<PathBuf>,
    },
    /// Git hooks; installed into each repo, not run by hand.
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        cmd: HookCmd,
    },
}

#[derive(Subcommand)]
enum DbCmd {
    /// Write a consistent copy of mf.db to OUT (which must not exist) while the server runs:
    /// what backup.sh puts in the tarball.
    Snapshot {
        out: PathBuf,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum GrantCmd {
    /// Give a principal (an agent's name, or a person) a role on the repo (-R): read (fetch),
    /// write (push agent/*, run CI, request review), maintain (approve, merge, queue) or admin
    /// (grants, settings). A repeat replaces the principal's grant.
    Add {
        principal: String,
        role: String,
        /// Branch patterns a write or maintain grant may push (default for write: agent/*).
        #[arg(long)]
        push: Vec<String>,
        /// When it ends: 30d, 12h, an RFC 3339 time. Default: never.
        #[arg(long)]
        expires: Option<String>,
    },
    /// The repo's grants.
    List,
    /// Take a principal's grant on the repo away.
    Rm { principal: String },
}

#[derive(Subcommand)]
enum PersonCmd {
    /// Every person and tombstone.
    List {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum IdentityCmd {
    /// Link a principal (an agent's name, or a person) to its identity at a provider; one per
    /// provider, so a new one replaces it. Owners only.
    Add { actor: String, provider: String, subject: String },
    /// Every link, or one principal's.
    List { actor: Option<String> },
    /// Unlink a principal at a provider. Owners only.
    Remove { actor: String, provider: String },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Mint a token. Printed once (the token alone, for a pipe); only its hash is stored.
    /// With --root (or MF_ROOT), in that data root, for any person. Without, over mf's API: an
    /// agent token for your own person, no wider than the token you use (mf-0sm).
    Add {
        /// The person. Required with --root; over the API, yours (and may be left out).
        #[arg(long)]
        user: Option<String>,
        /// A label for the token, kept for older tools: every token may do
        /// everything (mf-8n4). Default: agent.
        #[arg(long, default_value = "agent")]
        role: String,
        /// For an agent token: the agent's name, which its records name as the
        /// actor, on behalf of --user.
        #[arg(long)]
        agent: Option<String>,
        /// Limit the token to these repos (comma-separated); without it, every repo.
        #[arg(long = "repos", value_delimiter = ',')]
        repos: Vec<String>,
        /// Further repos it may only read, not write (comma-separated, or * for every repo): a
        /// fetch, the read API, never a push, review, queue or CI run there (mf-hz1.1).
        #[arg(long = "read-repos", value_delimiter = ',')]
        read_repos: Vec<String>,
        /// When it stops working: 30d, 12h, an RFC 3339 time, or never.
        /// Default: 30d for agent tokens, never for owner and reader tokens.
        #[arg(long)]
        expires: Option<String>,
        /// Reads only: GET and HEAD, git fetch; never push, merge, publish or mint. For an
        /// installation that pulls builds.
        #[arg(long)]
        read_only: bool,
        /// Push only branches like these (comma-separated; a trailing * for the rest, e.g.
        /// agent/*), never others (mf-ufy.3). Without it, any branch but main.
        #[arg(long = "push", value_delimiter = ',')]
        push: Vec<String>,
        /// A developer's token: it pushes, runs CI, asks for review, opens, replies to or marks
        /// addressed review threads and owns its own branch's queue failure; never settles a
        /// thread, merges, approves, queues, tags, publishes, mints or administers (mf-ufy.3).
        #[arg(long)]
        no_merge: bool,
        /// With --root: --user is a new person, made now (mf-spl.7.3). Without it, --user must
        /// already be one of mf's people (mf person list), so a typo makes no one.
        #[arg(long)]
        new_person: bool,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
    /// Every token: id, person, role, agent, repos, expiry. No secrets. Over the API (no
    /// --root): your person's.
    List {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
    /// Remove a token by its id (at least 8 hex digits, from mf token list). Over the API
    /// (no --root): one of your person's.
    Revoke {
        id: String,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum RepoCmd {
    List,
    Create { name: String },
    /// Import an existing project once (owner): main, all tags and --branch ones.
    /// The source is read by the server: a path on its machine or a URL it can fetch.
    Import {
        name: String,
        #[arg(long)]
        from: String,
        /// Also import this branch (repeatable).
        #[arg(long = "branch")]
        branches: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ReviewCmd {
    /// Approve the branch's head commit (owner).
    Approve {
        branch: String,
        /// Optional note.
        #[arg(short, long)]
        message: Option<String>,
        /// Don't record a --when-green queue request (in a repo with reviewers).
        #[arg(long)]
        no_queue: bool,
    },
    /// Request changes on the head commit (owner). Comments from -m, -F or stdin.
    Changes {
        branch: String,
        #[arg(short, long)]
        message: Option<String>,
        /// Read comments from a file ("-" for stdin).
        #[arg(short = 'F', long)]
        file: Option<PathBuf>,
    },
    /// The newest review on the branch, with its comments (what agents read).
    Show { branch: String },
    /// Mark the branch's head as a draft (work in progress), so a green head doesn't ask the
    /// repo's reviewers by itself; --off clears the draft. A push starts a new head undrafted,
    /// and `mf review request` ends the draft too.
    Draft {
        branch: String,
        #[arg(long)]
        off: bool,
    },
    /// Say the branch head is ready for review, whatever its CI. A note (-m/-F) is the
    /// submission summary the reviewer reads: what was tested, what not, and the evidence it
    /// fails without the fix. --replaces names the branch this one continues, so the reviewer
    /// diffs from the last commit reviewed there.
    Request {
        branch: String,
        #[arg(short, long)]
        message: Option<String>,
        /// Read the note from a file ("-" for stdin).
        #[arg(short = 'F', long)]
        file: Option<PathBuf>,
        /// The branch this one continues: its last reviewed commit is where the reviewer starts.
        #[arg(long)]
        replaces: Option<String>,
    },
    /// Open a thread: on lines of a file (src/ci.rs:120 or src/ci.rs:120-134), or on the whole
    /// branch (no location). Text from -m, -F or stdin.
    Comment {
        branch: String,
        /// path:line or path:first-last, in the branch's head commit.
        at: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
        #[arg(short = 'F', long)]
        file: Option<PathBuf>,
    },
    /// Reply on a thread.
    Reply {
        branch: String,
        thread: String,
        #[arg(short, long)]
        message: Option<String>,
        #[arg(short = 'F', long)]
        file: Option<PathBuf>,
    },
    /// Say a thread is addressed, by the branch's head or --in a commit. Its opener resolves it.
    Addressed {
        branch: String,
        thread: String,
        #[arg(long = "in")]
        commit: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Resolve a thread (its opener or an owner).
    Resolve {
        branch: String,
        thread: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Dismiss a thread, saying why (its opener or an owner).
    Dismiss {
        branch: String,
        thread: String,
        #[arg(short, long)]
        message: String,
    },
    /// Reopen a resolved, dismissed or addressed thread (its opener or an owner).
    Reopen {
        branch: String,
        thread: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// The branch's review threads, with where each points and what was said.
    Threads {
        branch: String,
        /// Only those still to act on: open and addressed.
        #[arg(long)]
        open: bool,
    },
}

/// Text from -m, or -F FILE ("-" for stdin): review comments and thread messages.
fn text_of(message: &Option<String>, file: &Option<PathBuf>) -> Result<String> {
    Ok(match (message, file) {
        (Some(m), None) => m.clone(),
        (None, Some(f)) if f.as_os_str() == "-" => std::io::read_to_string(std::io::stdin())?,
        (None, Some(f)) => std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?,
        (None, None) => bail!("give the text with -m TEXT or -F FILE"),
        (Some(_), Some(_)) => bail!("use -m or -F, not both"),
    })
}

#[derive(Subcommand)]
enum CiCmd {
    /// The CI result for the branch's head commit.
    Status { branch: String },
    /// Block until CI finishes; exit 0 only on pass.
    Wait {
        branch: String,
        /// Seconds to wait.
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
    },
    /// Run CI on the branch's head: one that never had it (an imported
    /// branch), or a rerun. Jobs that passed are kept. Agents: agent/* only.
    Run {
        branch: String,
        /// Ahead of everything waiting for a CI slot, across repos (mf-62g). Audited.
        #[arg(long)]
        first: bool,
    },
    /// Drain the server's CI before a restart (mf-ils): start no new run (queued ones wait), and
    /// say what still runs. --for <SECONDS> leases the drain (ask again to renew; it clears
    /// itself and CI goes on when it runs out). --in-turn: take a turn in the queue instead, so
    /// what's queued now still runs first and only later commits wait (a deploy waits like a
    /// job). --off resumes; --status only says; --wait blocks until nothing runs or waits before
    /// the turn (exit 2 if something does after that many seconds). A restarted server starts
    /// undrained.
    Drain {
        #[arg(long, conflicts_with_all = ["status", "in_turn", "lease"])]
        off: bool,
        #[arg(long, conflicts_with_all = ["off", "in_turn", "wait", "lease"])]
        status: bool,
        #[arg(long)]
        in_turn: bool,
        #[arg(long)]
        wait: Option<u64>,
        /// Not this run (`<repo>@<commit>`), a deploy job's own: --wait doesn't wait for it, and a
        /// drain lets it through, jobs and all (mf-ivaz). In a CI job ($MF_SHA set) it defaults to
        /// the job's own run.
        #[arg(long, conflicts_with_all = ["off", "status"])]
        except: Option<String>,
        /// Keep the drain on for this many seconds unless renewed; when it runs out mf clears it
        /// and CI goes on (for a deploy that renews it while it waits).
        #[arg(long = "for", value_name = "SECONDS", conflicts_with_all = ["off", "status", "in_turn", "wait"])]
        lease: Option<u64>,
        /// Why CI is drained, in a few words ("wicket deploy"): the queue page says it with who
        /// and until when (mf-vkss). A renewal without it keeps the last one.
        #[arg(long, conflicts_with_all = ["off", "status", "in_turn"])]
        why: Option<String>,
    },
    /// The GitHub box's program (mf-200p): push the request's commit to GitHub, wait for its
    /// run, print its report, delete the branch, write the result. Run by mf in its own box.
    #[command(name = "github-box", hide = true)]
    GithubBox {
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// mf's side of a GitHub job, by hand (a trial): the bundle and req.json for `mf ci
    /// github-box`, from a bare repo's commit, or why it stays home.
    #[command(name = "github-request", hide = true)]
    GithubRequest {
        #[arg(long)]
        git_dir: PathBuf,
        #[arg(long)]
        sha: String,
        /// The branch it is tested as.
        #[arg(long)]
        branch: String,
        /// <workflow>/<job>.
        #[arg(long)]
        job: String,
        #[arg(long, default_value_t = 1)]
        run: u64,
        #[arg(long)]
        dir: PathBuf,
        /// The server's config (default: mf.toml in the data root above git-dir); its directory
        /// also holds github.toml.
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Print a run's log (every job's, or --job <workflow>/<job>).
    Log {
        run: u64,
        #[arg(long)]
        job: Option<String>,
        #[arg(long)]
        tail: Option<usize>,
    },
    /// A run's artifacts ($MF_OUT/artifacts/, mf-pvx.5): listed, or one fetched by its path.
    Artifact {
        run: u64,
        /// A path inside the job's artifacts/; without it, every artifact is listed.
        path: Option<String>,
        /// <workflow>/<job>, when more than one job kept that path.
        #[arg(long)]
        job: Option<String>,
        /// Where to save it (default: its file name, here).
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// A branch's (or commit's) CI annotations ($MF_OUT/annotations.jsonl, mf-pvx.2), by job.
    Annotations { branch: String },
    /// A run's job summaries ($MF_OUT/summary.md, mf-pvx.3), as Markdown text: one job's with
    /// --job <workflow>/<job>, else each job's under a header.
    Summary {
        run: u64,
        #[arg(long)]
        job: Option<String>,
    },
    /// Quarantined and flaky tests for the repo, with since-when (mf-wqy.1, mf-wqy.2).
    Tests,
    /// Mark a test quarantined (owner, mf-wqy.2): it warns instead of failing main and batches
    /// until it passes on main again.
    Quarantine {
        test: String,
        /// The test's JUnit classname (nextest's binary/crate), when it has one.
        #[arg(long)]
        classname: Option<String>,
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        line: Option<u64>,
        /// Why it is quarantined (kept with it, and in its Beads issue).
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Lift a test's quarantine (owner, mf-wqy.2).
    Unquarantine {
        test: String,
        /// The test's JUnit classname (nextest's binary/crate), when it has one.
        #[arg(long)]
        classname: Option<String>,
    },
}

#[derive(Subcommand)]
enum AuditCmd {
    /// The repo's log from the server, and whether it verifies.
    Show {
        /// Only the last N lines.
        #[arg(long)]
        tail: Option<usize>,
    },
    /// Check a log offline: a repo's refs/mf/audit in a local clone (a mirror,
    /// or a bare repo), or a log file (the server's token log).
    Verify {
        #[arg(long, conflicts_with = "file")]
        git_dir: Option<PathBuf>,
        #[arg(long)]
        file: Option<PathBuf>,
        /// A head an earlier check printed: the log must still hold that
        /// line, which also guards its last line against an edit.
        #[arg(long)]
        expect: Option<String>,
    },
    /// On the host, after a history rewrite (mf-eh3u.3): append the repo's history_rewrite line,
    /// naming the commit map (an mf package of the repo) that readers translate old ids through.
    /// Offline: it writes refs/mf/audit as every mf writer does and touches no mf.db, so it is
    /// safe while mf serve runs; it belongs in the switch, with mf stopped.
    HistoryRewrite {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        /// The repo whose history was rewritten.
        #[arg(long = "repo-name")]
        repo_name: String,
        /// Main's full id before the rewrite.
        #[arg(long)]
        old_main: String,
        /// Main's full id after it (main must be there already).
        #[arg(long)]
        new_main: String,
        /// The package holding the commit map, and its version.
        #[arg(long)]
        map_package: String,
        #[arg(long)]
        map_version: String,
        /// The map's file in the package.
        #[arg(long, default_value = audit_map::DEFAULT_FILE)]
        map_file: String,
        /// The map's sha256 as the rewrite script printed it: checked, if given.
        #[arg(long)]
        map_sha256: Option<String>,
        /// Where the old history is kept (an archive ref, a backup name).
        #[arg(long)]
        archive: String,
    },
}

#[derive(Subcommand)]
enum TagCmd {
    /// Every tag, in version order, with the commit it names.
    List,
    /// Tag a commit on main (owner): `mf tag create v0.1.0 [<commit|main>] -m "..."`. With no
    /// commit, the newest on main whose signed builds were published (its whole run passed).
    /// A tag releases the commit's signed builds under its name (wicket-main -> wicket-release).
    Create {
        name: String,
        rev: Option<String>,
        /// The tag's message (default: its name). Who tagged it is added.
        #[arg(short, long)]
        message: Option<String>,
    },
}

#[derive(Subcommand)]
enum PackageCmd {
    /// The repo's packages, or one package's versions (newest first).
    List { package: Option<String> },
    /// One version and its files (size, sha256).
    Show { package: String, version: String },
    /// Upload files to a version (owner). Files never change once uploaded.
    Upload {
        package: String,
        version: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Download a file (to -o, default its own name here), checked against its sha256.
    Download {
        package: String,
        version: String,
        file: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Delete a whole version (owner), e.g. an upload cut short. A pinned one is refused until unpinned.
    Delete { package: String, version: String },
    /// Keep a version from [retention], e.g. the build an installation runs.
    Pin { package: String, version: String },
    /// Let retention expire a version again.
    Unpin { package: String, version: String },
    /// The repo's pinned versions.
    Pins,
}

/// An owner's pause of a repo's merge queue (mf-zy1d).
#[derive(Subcommand)]
enum QueueCmd {
    /// Pause this repo's merge queue (owner): no new candidates, runs, drops or merges until it
    /// is resumed. A run already going finishes; `mf merge --queue` still takes branches.
    Pause {
        /// Why, shown in mf queue and on the queue page.
        #[arg(short = 'm', long)]
        message: String,
    },
    /// Resume this repo's merge queue (owner).
    Resume,
    /// End the queue's hold on a failed main by hand (owner): the held batch runs again, or with
    /// --rerun main alone is run once more and decides. Recorded with who and why.
    Release {
        /// Why, kept in the audit and shown on the held branches.
        #[arg(short = 'm', long)]
        message: String,
        /// Run main alone again instead of releasing at once.
        #[arg(long)]
        rerun: bool,
    },
}

#[derive(Subcommand)]
enum PasskeyCmd {
    /// A one-time link (10 minutes) to make a passkey in your browser.
    Enrol,
    /// Your passkeys.
    List,
    /// Remove one of your passkeys.
    Revoke { id: String },
    /// Ask yourself to approve an action with a passkey; prints the link, and waits for it with --wait.
    Approve {
        action: String,
        /// Seconds to wait for the approval (exit 0 only if approved).
        #[arg(long)]
        wait: Option<u64>,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    /// The whole push's checks: old history, blobs over the size limit (mf-eh3u.2).
    PreReceive,
    Update { refname: String, old: String, new: String },
    PostReceive,
    /// (Re)install mf's hooks into a bare repo, e.g. after a restore.
    Install { path: PathBuf },
}

/// The repos in the data root, by name.
fn forge_repo_names(root: &config::Root) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(root.repos_dir()) else { return vec![] };
    let mut v: Vec<String> = rd.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".git")).filter(|n| !n.starts_with('.')).map(str::to_string)).collect();
    v.sort();
    v
}

/// The data root, from --root or MF_ROOT: never guessed.
fn default_root(root: Option<PathBuf>) -> Result<config::Root> {
    let dir = root.context("which data root? give --root or set MF_ROOT")?;
    Ok(config::Root::new(dir))
}

fn main() {
    let matches = Cli::command().get_matches();
    let repo_from_cli = matches.value_source("repo") == Some(ValueSource::CommandLine);
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let code = match run(cli, repo_from_cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mf: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli, repo_from_cli: bool) -> Result<i32> {
    let client = || -> Result<client::Client> {
        let token = client::token_from_env()?;
        let url = cli.url.clone().or_else(client::url_from_origin).context(
            "which microforge server? run this in a clone whose origin is an mf remote (<server>/git/<repo>.git), or set MF_URL or --url",
        )?;
        Ok(client::Client { url, token, json: cli.json })
    };
    let repo = || -> Result<String> {
        cli.repo
            .clone()
            .or_else(client::repo_from_origin)
            .context("no repo: pass -R <repo> or run inside a clone")
    };
    match &cli.cmd {
        Cmd::Serve { root, config, listen, tls_listen, tls_cert, tls_key } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            root.ensure()?;
            if !root.config.exists() {
                match (config, listen) {
                    (None, Some(l)) => {
                        config::serve::migrate(&root, l)?;
                        eprintln!("mf serve: wrote {} from this data root's ci.toml and --listen", root.config.display());
                    }
                    _ => bail!("no {}: write one first (mf config example --for host, or --for box)", root.config.display()),
                }
            }
            let file = config::serve::Serve::load(&root.config)?;
            let repo_adapters = adapters::load(&root, &adapters::Catalog::mf())?;
            oidc::load(&root)?;
            let listen = listen.clone().unwrap_or_else(|| file.listen.clone());
            let tls = match (tls_listen, tls_cert, tls_key) {
                (Some(l), Some(c), Some(k)) => Some((l.clone(), c.clone(), k.clone())),
                _ => match (file.tls_listen.clone(), file.tls_cert.clone(), file.tls_key.clone()) {
                    (Some(l), Some(c), Some(k)) => Some((l, c, k)),
                    _ => None,
                },
            };
            let ci = ci_settings::Settings::load(&root)?; // fail at start on a broken [ci]
            // Warn only (never stop, never change a setting) when bubblewrap can't run here.
            if matches!(&ci.sandbox, ci_settings::Sandbox::Bwrap)
                && let Some(warning) = ci_settings::bwrap_serve_warning(&ci_settings::bwrap_check())
            {
                eprintln!("mf serve: warning: {warning}");
            }
            // CI-signed releases (mf-22u): the key's public half, once, for wicket's trust records.
            if let Some(rc) = release::ReleaseConfig::load(&root)? {
                release::check_key_hidden(&rc, &ci_settings::Settings::load(&root)?)?;
                let (public, id) = release::public(&release::load_key(&rc.key_file)?);
                eprintln!("mf serve: signing CI releases (environment {}) with key {id}: {public}", rc.environment);
            }
            // One server per data root (mf-74s), before anything touches it.
            let timing = serve_lock::timing();
            serve_lock::acquire(&root.dir, timing)?.keep(timing);
            // Git locks a killed git left (mf-my3c: an OOM loop's, on wicket's CI notes, stopped its
            // CI for hours): anything older than this moment is no process of this server's.
            git::clear_stale_locks(&root.repos_dir(), std::time::SystemTime::now());
            // Every repo gets this build's hooks (mf-eh3u.2: pre-receive, for repos made before it).
            let failed = hooks::install_all(&root.repos_dir());
            if !failed.is_empty() {
                eprintln!("mf serve: {} repo(s) without this build's hooks: {}", failed.len(), failed.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "));
            }
            // [push] is the forge's own: a broken one stops the start. A broken [history.<repo>]
            // refuses only that repo's pushes, so it is said here and serving goes on.
            push_guard::max_blob_bytes(&root).map_err(anyhow::Error::msg)?;
            for name in forge_repo_names(&root) {
                match push_guard::frontier(&root, &name) {
                    Ok(f) if !f.commits.is_empty() => eprintln!("mf serve: {name}: refusing pushes of history from before its rewrite ({} frontier commits)", f.commits.len()),
                    Ok(_) => {}
                    Err(e) => eprintln!("mf serve: WARNING: {name}: {e}: every push to {name} is refused until it reads"),
                }
            }
            // A start after a run that ended for no deploy tells the owner (mf-zow), once the root
            // is ours: two servers starting at once would tell of each other.
            restart::on_start(&root);
            if let Some(b) = backup::BackupConfig::load(&root)? {
                eprintln!("mf serve: backing up every {}h to {} (bucket {}), scrubbing weekly", b.every_hours, b.s3.endpoint, b.s3.bucket);
                backup::spawn(root.clone(), b.clone());
                scrub::spawn(root.clone(), b);
            }
            let mirrors = mirror::MirrorEntry::load(&root)?;
            if !mirrors.is_empty() {
                eprintln!("mf serve: mirroring {} repo(s) to {} external remote(s)", mirrors.iter().map(|m| m.repo.as_str()).collect::<std::collections::BTreeSet<_>>().len(), mirrors.len());
                mirror::spawn(root.clone(), mirrors);
            }
            // Main to GitHub where main's .mf/github.toml says push_main (mf-eh3u.5).
            ci_github::push_main::spawn(root.clone());
            if let Some(m) = maintenance::at_serve_start(&root)? {
                eprintln!("mf serve: gc'ing repos every {}h, pruning objects unreachable since {}", m.every_hours, m.prune_expire());
                maintenance::spawn(root.clone(), m);
            }
            if let Some(o) = orphans::OrphansConfig::load(&root)? {
                eprintln!("mf serve: reporting open issues named by commits on main every {}h on each repo's standing bead", o.every_hours);
                orphans::spawn(root.clone(), o);
            }
            // The repos' records' names, once (mf-spl.7.3): none of them may become a new person.
            match people::scan_history(&root) {
                Ok(made) if !made.is_empty() => eprintln!("mf serve: reserved {} name(s) from the repos' records as tombstones", made.len()),
                Ok(_) => {}
                Err(e) => eprintln!("mf serve: scanning the repos' records for people's names: {e:#} (tried again at the next start)"),
            }
            if let Some(w) = passkeys::WebConfig::load(&root)? {
                eprintln!("mf serve: passkeys for {} (pages at {})", w.rp_id, w.origin);
                // Asks a token's person to keep it, a week before it expires, if in use (mf-hz1.6).
                token_renewal::spawn(root.clone());
            }
            for r in &repo_adapters {
                if !r.losses.is_empty() {
                    eprintln!("mf serve: repo {} loses: {}", r.repo, r.losses.join(", "));
                }
            }
            let mut forge = forge::Forge::new(root);
            forge.limits = file.limits();
            let forge = Arc::new(forge);
            match retention::RetentionConfig::load(&forge.root)? {
                Some(r) => {
                    eprintln!("mf serve: expiring CI logs after {} day(s) and all but the newest {} version(s) of each package (and pinned ones)", r.log_days, r.versions);
                    retention::spawn(forge.clone(), r);
                }
                None => eprintln!("mf serve: no [retention]: nothing is expired, so logs and packages grow"),
            }
            ci_workers::spawn_worker(forge.clone(), ci.jobs);
            ci::spawn_scheduler(forge.clone());
            watch::spawn(forge.clone());
            issues::spawn_outbox(forge.root.clone());
            merge_queue::spawn(forge.clone());
            push_pending::spawn(forge.clone());
            forge::spawn_queue_warmer(forge.clone());
            // Copies review notes into review refs, once per repo (mf-t50.1), off the start's path.
            let f = forge.clone();
            std::thread::spawn(move || forge::migrate_all(&f));
            let tls = match tls {
                Some((tl, c, k)) => Some((tl, tls::config(&c, &k)?)),
                None => None,
            };
            server::serve(forge, &listen, tls, file.timeouts())?;
        }
        Cmd::Db { cmd: DbCmd::Snapshot { out, root } } => {
            let root = default_root(root.clone())?;
            serve_lock::refuse_outside_reader(&root.dir, serve_lock::timing())?;
            store::snapshot(&root.dir, out)?;
        }
        Cmd::Backup { cmd: BackupCmd::Now { root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let b = backup::BackupConfig::load(&root)?.context("mf.toml has no [backup]")?;
            println!("{}", backup::run_once(&root, &b)?);
        }
        Cmd::Orphans { root, config } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            println!("{}", orphans::run_once(&root)?);
        }
        Cmd::Archive { root, config } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let done = archive::archive_recorded(&root)?;
            if cli.json {
                let rows: Vec<_> = done.iter().map(|(repo, git_ref, archived)| serde_json::json!({ "repo": repo, "ref": git_ref, "archived": archived })).collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if done.is_empty() {
                println!("no merged branches to archive");
            } else {
                for (repo, git_ref, archived) in &done {
                    println!("{repo}: {git_ref} -> {archived}");
                }
                println!("archived {} branch(es)", done.len());
            }
        }
        Cmd::Release { cmd: ReleaseCmd::Keygen { out } } => {
            let key = release::keygen(out)?;
            let (public, id) = release::public(&key);
            println!("wrote {} (keep it secret)\npublic key {public}\nkey id {id}", out.display());
        }
        Cmd::Release { cmd: ReleaseCmd::Pubkey { key } } => {
            let (public, id) = release::public(&release::load_key(key)?);
            println!("public key {public}\nkey id {id}");
        }
        Cmd::Release { cmd: ReleaseCmd::Verify { artifact, sig, pubkey, name, claim_repo, git_ref, environment, commit } } => {
            if repo_from_cli {
                bail!("release verify: -R/--repo is the client repo, not the repo claim; use --claim-repo");
            }
            let pinned = release::parse_public_key(&std::fs::read_to_string(pubkey).with_context(|| format!("reading public key {}", pubkey.display()))?)?;
            let sig_text = std::fs::read_to_string(sig).with_context(|| format!("reading {}", sig.display()))?;
            let bytes = std::fs::read(artifact).with_context(|| format!("reading {}", artifact.display()))?;
            let want = name.clone().unwrap_or_else(|| artifact.file_name().unwrap_or_default().to_string_lossy().to_string());
            let claims = release::verify(&pinned, &want, &bytes, &sig_text)?;
            let expected = release::ExpectedClaims {
                repo: claim_repo.as_deref(),
                git_ref: git_ref.as_deref(),
                environment: environment.as_deref(),
                commit: commit.as_deref(),
            };
            release::check_claims(&claims, &expected)?;
            for (claim, checked) in [("repo", expected.repo), ("ref", expected.git_ref), ("environment", expected.environment), ("commit", expected.commit)] {
                if checked.is_none() {
                    let value = match claims.get(claim) {
                        Some(serde_json::Value::String(s)) => s.clone(),
                        Some(v) => v.to_string(),
                        None => "missing".to_string(),
                    };
                    eprintln!("{claim}: {value} (not checked)");
                }
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&claims)?);
            } else {
                println!(
                    "verified {want}: sha256 {} from {} at {} (ref {}, run {} attempt {}, environment {}, workflow {})",
                    claims["sha256"].as_str().unwrap_or("?"),
                    claims["repo"].as_str().unwrap_or("?"),
                    claims["commit"].as_str().unwrap_or("?"),
                    claims["ref"].as_str().unwrap_or("?"),
                    claims["run_id"].as_u64().unwrap_or(0),
                    claims["run_attempt"].as_u64().unwrap_or(0),
                    claims["environment"].as_str().unwrap_or("?"),
                    claims["workflow"].as_str().unwrap_or("?"),
                );
            }
        }
        Cmd::Backup { cmd: BackupCmd::Fetch { into, name, logs, key_fingerprint, root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let b = backup::BackupConfig::load(&root)?.context("mf.toml has no [backup]")?;
            println!("{}", backup::fetch(&b, name.as_deref(), into, key_fingerprint.as_deref(), *logs, Some(root.config.as_path()), Some(root.dir.as_path()))?);
        }
        Cmd::Backup { cmd: BackupCmd::Verify { manifest, dir, key_fingerprint, backup, restore, packages_dir } } => {
            let dir = dir.clone().unwrap_or_else(|| manifest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new(".")).to_path_buf());
            if *restore {
                println!("{}", backup::verify_restore(manifest, &dir, key_fingerprint.as_deref(), backup.as_deref(), packages_dir.as_deref())?);
            } else {
                println!("{}", backup::verify_files(manifest, &dir, key_fingerprint.as_deref(), backup.as_deref())?);
            }
        }
        Cmd::Backup { cmd: BackupCmd::Unpack { file, dir } } => println!("{}", backup::unpack(file, dir)?),
        Cmd::Backup { cmd: BackupCmd::Chain { manifest, dir, key_fingerprint } } => {
            for name in backup::chain_names(manifest, dir.as_deref(), key_fingerprint.as_deref())? {
                println!("{name}");
            }
        }
        Cmd::Backup { cmd: BackupCmd::List { root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let b = backup::BackupConfig::load(&root)?.context("mf.toml has no [backup]")?;
            print!("{}", backup::list(&b)?);
        }
        Cmd::Backup { cmd: BackupCmd::Scrub { root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let b = backup::BackupConfig::load(&root)?.context("mf.toml has no [backup]")?;
            let report = scrub::attempt(&root, &b);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.text());
            }
            if !report.ok {
                bail!("scrub found {} failure(s)", report.failures.len());
            }
        }
        Cmd::Backup { cmd: BackupCmd::Status { root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let b = backup::BackupConfig::load(&root)?.context("mf.toml has no [backup]")?;
            let st = scrub::status(&root, &b)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                print!("{}", st.text());
            }
        }
        Cmd::Mirror { cmd: MirrorCmd::Push { root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let entries = mirror::MirrorEntry::load(&root)?;
            let entries: Vec<_> = entries.into_iter().filter(|e| cli.repo.as_deref().is_none_or(|r| e.repo == r)).collect();
            if entries.is_empty() {
                bail!("no matching [mirror] configured");
            }
            let outcomes = match crate::store::try_with_file_lock(&root.dir.join(mirror::LOCK_FILE), || {
                Ok(entries.iter().map(|e| mirror::run_once(&root, e)).collect::<Vec<_>>())
            })? {
                Some(v) => v,
                None => bail!("a mirror push is already running"),
            };
            let mut failed = 0;
            for res in outcomes {
                match res {
                    Ok(said) => println!("{said}"),
                    Err(err) => {
                        eprintln!("mf mirror: {err:#}");
                        failed += 1;
                    }
                }
            }
            if failed > 0 {
                bail!("{failed} mirror push(es) failed");
            }
        }
        Cmd::Mirror { cmd: MirrorCmd::Status { root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let entries = mirror::MirrorEntry::load(&root)?;
            let entries: Vec<_> = entries.into_iter().filter(|e| cli.repo.as_deref().is_none_or(|r| e.repo == r)).collect();
            let statuses = mirror::status(&root, &entries)?;
            // And main on GitHub (mf-eh3u.5): its last push.
            let github = ci_github::push_main::status(&root, cli.repo.as_deref())?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
            } else if statuses.is_empty() && github.is_empty() {
                println!("no [mirror] configured");
            } else {
                for st in &statuses {
                    print!("{}", st.text());
                }
                for g in &github {
                    print!("{g}");
                }
            }
        }
        Cmd::Lfs { cmd: LfsCmd::Gc { dry_run, root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let report = lfs::gc_pass(&root, *dry_run)?.context("mf.toml has no [lfs]")?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", report.text());
            }
        }
        Cmd::Lfs { cmd: LfsCmd::Status { root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let st = lfs::status_pass(&root)?.context("mf.toml has no [lfs]")?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                print!("{}", st.text());
            }
        }
        Cmd::Lfs { cmd: LfsCmd::Download { repo, oid, out, root, config } } => {
            let mut root = default_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let size = lfs::download_to(&root, repo, oid, out)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "repo": repo, "oid": oid, "size": size, "out": out }))?);
            } else {
                println!("{oid}: {size} bytes in {}", out.display());
            }
        }
        Cmd::Config { cmd: ConfigCmd::Example { kind } } => {
            print!(
                "{}",
                match kind.as_str() {
                    "host" => include_str!("../deploy/mf.toml.example"),
                    _ => include_str!("../deploy/wicket/program/mf.toml"),
                }
            );
        }
        Cmd::Config { cmd: ConfigCmd::Check { config } } => {
            config::serve::Serve::load(config)?;
            let mut root = config::Root::new(config.parent().unwrap_or(std::path::Path::new(".")));
            root.config = config.clone();
            ci_settings::Settings::load(&root)?;
            if let Some(b) = backup::BackupConfig::load(&root)?
                && let Some(problem) = backup::signing_key_problem(&b)
            {
                eprintln!("mf config check: warning: {problem}");
            }
            mirror::MirrorEntry::load(&root)?;
            lfs::LfsConfig::load(&root)?;
            maintenance::MaintenanceConfig::load(&root)?;
            orphans::OrphansConfig::load(&root)?;
            retention::RetentionConfig::load(&root)?;
            passkeys::WebConfig::load(&root)?;
            oidc::load(&root)?;
            // [release], in release.toml beside it or in it (both is refused).
            release::ReleaseConfig::load(&root)?;
            let repo_adapters = adapters::load(&root, &adapters::Catalog::mf())?;
            println!("{}: ok", config.display());
            for r in &repo_adapters {
                if !r.losses.is_empty() {
                    println!("  repo {}: loses {}", r.repo, r.losses.join(", "));
                }
            }
        }
        Cmd::Token { cmd: TokenCmd::Add { user, agent, repos, read_repos, expires, read_only, push, no_merge, root: None, .. } } => {
            let agent = agent.as_deref().context("over the API a token is an agent's: give --agent <name>")?;
            client()?.token_add(user.as_deref(), agent, repos, read_repos, expires.as_deref().unwrap_or("30d"), *read_only, push, *no_merge)?;
        }
        Cmd::Token { cmd: TokenCmd::List { root: None } } => client()?.token_list()?,
        Cmd::Token { cmd: TokenCmd::Revoke { id, root: None } } => client()?.token_revoke(id)?,
        Cmd::Token { cmd: TokenCmd::Add { user, role, agent, repos, read_repos, expires, read_only, push, no_merge, new_person, root: Some(root) } } => {
            if let Some(p) = push.iter().find(|p| !token_api::valid_push(p)) {
                bail!("--push {p:?}: a branch name, maybe ending in * (agent/*); never main");
            }
            let Some(role) = config::Role::parse(role) else { bail!("role must be owner, agent or reader") };
            let user = user.as_deref().context("--user is required with --root")?;
            let root = default_root(Some(root.clone()))?;
            // --user names a person mf holds (mf-spl.7.3), unless --new-person makes one.
            match people::get(&store::open(&root.dir)?, user)? {
                Some(p) if p.state == "active" && p.handle == user => {}
                Some(p) if p.state == "active" => bail!("--user {user:?}: the person is {}", p.handle),
                Some(p) if p.state == "tombstone" => bail!("--user {user:?} is a name mf's records already hold (a former {}), not a person: choose another", p.seen_as.as_deref().unwrap_or("person")),
                Some(p) => bail!("--user {user:?} is {}", p.state),
                None if *new_person => {}
                None => bail!("--user {user:?} is not one of mf's people (mf person list --root): add --new-person to make them one"),
            }
            // A named agent's token expires by default; a person's doesn't.
            let default = if agent.is_some() { "30d" } else { "never" };
            let opts = config::NewToken {
                agent: agent.clone(),
                repos: (!repos.is_empty()).then(|| repos.clone()),
                read_repos: (!read_repos.is_empty()).then(|| read_repos.clone()),
                expires: config::parse_expiry(expires.as_deref().unwrap_or(default), chrono::Utc::now())?,
                read_only: *read_only,
                push: (!push.is_empty()).then(|| push.clone()),
                no_merge: *no_merge,
            };
            let token = root.add_token(user, role, &opts)?;
            let id = &config::hash_token(&token)[..12];
            let details = serde_json::json!({
                "token": id, "user": user, "role": role.to_string(), "agent": agent, "repos": opts.repos, "read_repos": opts.read_repos,
                "expires": opts.expires.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)), "read_only": opts.read_only,
                "push": opts.push, "no_merge": opts.no_merge,
            });
            audit::append_file(&root.audit_path(), &config::shell_actor(), "token_add", details)?;
            println!("{token}");
        }
        Cmd::Token { cmd: TokenCmd::List { root: Some(root) } } => {
            let root = default_root(Some(root.clone()))?;
            let users = root.users()?;
            let used = token_renewal::last_used(&store::open(&root.dir)?)?;
            let now = chrono::Utc::now();
            if cli.json {
                let v: Vec<_> = users
                    .tokens
                    .iter()
                    .map(|t| serde_json::json!({ "id": t.id(), "user": t.user, "role": t.role, "agent": t.agent, "repos": t.repos, "read_repos": t.read_repos, "created": t.created, "expires": t.expires, "expired": t.expired_at(now), "read_only": t.read_only, "push": t.push, "no_merge": t.no_merge, "last_used": token_renewal::shown(used.get(&t.sha256)) }))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                for t in &users.tokens {
                    let who = match &t.agent {
                        Some(a) => format!("{a} for {}", t.user),
                        None => t.user.clone(),
                    };
                    let repos = t.repos.as_ref().map(|r| r.join(",")).unwrap_or_else(|| "all repos".into());
                    let exp = match &t.expires {
                        None => "never expires".to_string(),
                        Some(e) if t.expired_at(now) => format!("EXPIRED {e}"),
                        Some(e) => format!("expires {e}"),
                    };
                    let ro = if t.read_only { ", read-only" } else { "" };
                    let repos = match &t.read_repos { Some(r) => format!("{repos} (reads also {})", r.join(",")), None => repos };
                    let push = t.push.as_ref().map(|p| format!(", pushes {}", p.join(","))).unwrap_or_default();
                    let nm = if t.no_merge { ", no merge" } else { "" };
                    let last = token_renewal::shown(used.get(&t.sha256)).map_or_else(|| "never used".to_string(), |u| format!("last used {u}"));
                    println!("{} {who} ({}) {repos}{ro}{push}{nm}, {exp}, {last}", t.id(), t.role);
                }
            }
        }
        Cmd::Token { cmd: TokenCmd::Revoke { id, root: Some(root) } } => {
            let root = default_root(Some(root.clone()))?;
            let gone = root.revoke_token(id)?;
            let details = serde_json::json!({ "token": gone.id(), "user": gone.user, "role": gone.role.to_string(), "agent": gone.agent });
            audit::append_file(&root.audit_path(), &config::shell_actor(), "token_revoke", details)?;
            println!("revoked {} ({} {})", gone.id(), gone.user, gone.role);
        }
        Cmd::Person { cmd: PersonCmd::List { root } } => {
            let root = default_root(root.clone())?;
            let v = people::list_json(&store::open(&root.dir)?)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                for p in v.as_array().into_iter().flatten() {
                    let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
                    let what = match (s("state").as_str(), p["admin"] == true) {
                        ("tombstone", _) => format!("tombstone (a former {} in the records)", s("seen_as")),
                        (state, true) => format!("{state}, admin"),
                        (state, false) => state.to_string(),
                    };
                    println!("{} {what}", s("handle"));
                }
            }
        }
        Cmd::Identity { cmd: IdentityCmd::Add { actor, provider, subject } } => client()?.identity_add(actor, provider, subject)?,
        Cmd::Identity { cmd: IdentityCmd::List { actor } } => client()?.identity_list(actor.as_deref())?,
        Cmd::Identity { cmd: IdentityCmd::Remove { actor, provider } } => client()?.identity_remove(actor, provider)?,
        Cmd::Grant { cmd: GrantCmd::Add { principal, role, push, expires } } => client()?.grant_add(&repo()?, principal, role, push, expires.as_deref())?,
        Cmd::Grant { cmd: GrantCmd::List } => client()?.grant_list(&repo()?)?,
        Cmd::Grant { cmd: GrantCmd::Rm { principal } } => client()?.grant_rm(&repo()?, principal)?,
        Cmd::Repo { cmd: RepoCmd::List } => client()?.repo_list()?,
        Cmd::Repo { cmd: RepoCmd::Create { name } } => client()?.repo_create(name)?,
        Cmd::Repo { cmd: RepoCmd::Import { name, from, branches } } => client()?.repo_import(name, from, branches)?,
        Cmd::Status { branch } => client()?.status(&repo()?, branch)?,
        Cmd::Outcome { target, since } => client()?.outcome(&repo()?, target.as_deref(), since.as_deref())?,
        Cmd::Audit { cmd: AuditCmd::Show { tail } } => client()?.audit_show(&repo()?, *tail)?,
        Cmd::Audit { cmd: AuditCmd::Verify { git_dir, file, expect } } => {
            let c = match (git_dir, file) {
                (Some(d), _) => audit::verify_repo(d, expect.as_deref())?,
                (None, Some(f)) => audit::verify_lines(&std::fs::read_to_string(f)?, expect.as_deref())?,
                (None, None) => bail!("give --git-dir <clone> or --file <log>; mf audit show asks the server"),
            };
            println!("audit log verifies: {} line(s), head {}\nkeep the head; --expect {} checks no line before it changed", c.lines, c.head, &c.head[..16]);
        }
        Cmd::Audit { cmd: AuditCmd::HistoryRewrite { root, repo_name, old_main, new_main, map_package, map_version, map_file, map_sha256, archive } } => {
            let root = default_root(root.clone())?;
            let w = audit_map::Rewrite { repo_name, old_main, new_main, package: map_package, version: map_version, file: map_file, sha256: map_sha256.as_deref(), archive };
            let line = audit_map::record(&root, &w)?;
            println!("recorded: {line}\nreaders now translate {repo_name}'s older audit lines through {map_package} {map_version}; mf audit verify still checks the raw lines");
        }
        Cmd::Tag { cmd: TagCmd::List } => client()?.tag_list(&repo()?)?,
        Cmd::Tag { cmd: TagCmd::Create { name, rev, message } } => client()?.tag_create(&repo()?, name, rev.as_deref(), message.as_deref())?,
        Cmd::Commit { rev, since } => client()?.commit(&repo()?, rev, since.as_deref())?,
        Cmd::License => {
            print!("{}", include_str!("../LICENSE"));
            println!();
            print!("{}", include_str!("../THIRD-PARTY-NOTICES.md"));
        }
        Cmd::Update { version } => {
            let repo = cli.repo.clone().or_else(client::repo_from_origin).unwrap_or_else(|| "microforge".to_string());
            client()?.update(&repo, version.as_deref())?
        }
        Cmd::Package { cmd: PackageCmd::List { package } } => client()?.package_list(&repo()?, package.as_deref())?,
        Cmd::Package { cmd: PackageCmd::Show { package, version } } => client()?.package_show(&repo()?, package, version)?,
        Cmd::Package { cmd: PackageCmd::Upload { package, version, files } } => {
            client()?.package_upload(&repo()?, package, version, files)?
        }
        Cmd::Package { cmd: PackageCmd::Download { package, version, file, output } } => {
            client()?.package_download(&repo()?, package, version, file, output.as_deref())?
        }
        Cmd::Package { cmd: PackageCmd::Delete { package, version } } => client()?.package_delete(&repo()?, package, version)?,
        Cmd::Package { cmd: PackageCmd::Pin { package, version } } => client()?.package_pin(&repo()?, package, version, true)?,
        Cmd::Package { cmd: PackageCmd::Unpin { package, version } } => client()?.package_pin(&repo()?, package, version, false)?,
        Cmd::Package { cmd: PackageCmd::Pins } => client()?.package_pins(&repo()?)?,
        Cmd::Ci { cmd: CiCmd::Status { branch } } => client()?.ci_status(&repo()?, branch)?,
        Cmd::Ci { cmd: CiCmd::Wait { branch, timeout } } => {
            let passed = client()?.ci_wait(&repo()?, branch, Duration::from_secs(*timeout))?;
            return Ok(if passed { 0 } else { 1 });
        }
        Cmd::Ci { cmd: CiCmd::Run { branch, first } } => client()?.ci_run(&repo()?, branch, *first)?,
        Cmd::Ci { cmd: CiCmd::Drain { off, status, in_turn, wait, except, lease, why } } => {
            if *lease == Some(0) {
                bail!("--for needs a positive number of seconds");
            }
            let c = client()?;
            // In a CI job (a deploy's), its own run goes through the drain it turns on (mf-ivaz).
            let except = except.clone().or_else(|| std::env::var("MF_SHA").ok().filter(|s| !s.is_empty()).and_then(|sha| repo().ok().map(|r| format!("{r}@{sha}"))));
            let except = &except;
            let lets_through = (!*off && !*status && !*in_turn).then_some(except.as_deref()).flatten();
            let mut v = if *status { c.ci_drain_state()? } else { c.ci_drain_why(!*off, *in_turn, *lease, lets_through, why.as_deref())? };
            let mine = |r: &serde_json::Value| except.as_deref().is_some_and(|e| e.split_once('@').is_some_and(|(repo, sha)| r["repo"] == repo && r["sha"] == sha));
            let busy = |v: &serde_json::Value| v["running"].as_array().is_some_and(|r| r.iter().any(|x| !mine(x))) || v["before_turn"].as_u64().unwrap_or(0) > 0;
            if let Some(secs) = wait {
                let until = std::time::Instant::now() + Duration::from_secs(*secs);
                while busy(&v) {
                    if std::time::Instant::now() >= until {
                        eprintln!("mf: still running after {secs}s: {}", v["running"]);
                        return Ok(2);
                    }
                    std::thread::sleep(Duration::from_secs(5));
                    // A turn is a lease (mf-ils): waiting in turn asks for it again each time, so
                    // it lapses if this waiter dies. A failed ask is tried again, not fatal.
                    v = match if *in_turn { c.ci_drain(true, true, None) } else { c.ci_drain_state() } {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("mf: asking about the drain: {e:#}; trying again");
                            continue;
                        }
                    };
                }
            }
            let n = v["running"].as_array().map_or(0, Vec::len);
            let state = match (v["draining"] == true, v["turn"].as_i64()) {
                (true, _) => {
                    // Until when and why (mf-vkss), as the queue page says them, after the words
                    // scripts look for.
                    let until = v["until"].as_i64().and_then(|u| chrono::DateTime::from_timestamp(u, 0)).map(|t| format!(" until {}", t.format("%H:%M UTC"))).unwrap_or_default();
                    let why = v["why"].as_str().map(|w| format!(" ({w})")).unwrap_or_default();
                    format!("draining: no new runs start{until}{why}")
                }
                (false, Some(_)) => format!("draining in turn: {} queued commit(s) still run first, later ones wait", v["before_turn"].as_u64().unwrap_or(0)),
                (false, None) => "not draining".to_string(),
            };
            println!("{state}; {n} run(s) still going");
        }
        Cmd::Ci { cmd: CiCmd::Artifact { run, path, job, output } } => client()?.ci_artifact(&repo()?, *run, job.as_deref(), path.as_deref(), output.as_deref())?,
        Cmd::Ci { cmd: CiCmd::Annotations { branch } } => client()?.ci_annotations(&repo()?, branch)?,
        Cmd::Ci { cmd: CiCmd::Summary { run, job } } => client()?.ci_summary(&repo()?, *run, job.as_deref())?,
        Cmd::Ci { cmd: CiCmd::Tests } => client()?.ci_tests(&repo()?)?,
        Cmd::Ci { cmd: CiCmd::Quarantine { test, classname, file, line, message } } => client()?.ci_quarantine(&repo()?, classname.as_deref(), test, file.as_deref(), *line, message.as_deref())?,
        Cmd::Ci { cmd: CiCmd::Unquarantine { test, classname } } => client()?.ci_unquarantine(&repo()?, classname.as_deref(), test)?,
        Cmd::Ci { cmd: CiCmd::GithubBox { request, out } } => ci_github::github_box_main(request, out)?,
        Cmd::Ci { cmd: CiCmd::GithubRequest { git_dir, sha, branch, job, run, dir, config } } => {
            let mut root = ci_github::root_for_repo(git_dir)?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            ci_github::github_request_main(git_dir, &root, sha, branch, job, *run, dir)?
        }
        Cmd::Ci { cmd: CiCmd::Log { run, job, tail } } => client()?.ci_log(&repo()?, *run, job.as_deref(), *tail)?,
        Cmd::Approve { targets, no_queue } => {
            let c = client()?;
            let r = repo()?;
            c.each(&r, targets, "approve", |b| if *no_queue { c.approve_with(&r, b, true) } else { c.approve(&r, b) })?
        }
        Cmd::Merge { targets, queue: true, first, force, when_green } => {
            let c = client()?;
            let r = repo()?;
            let branches = c.resolve(&r, targets)?;
            if *when_green {
                c.merge_queue_when_green(&r, &branches)?
            } else {
                c.merge_queue(&r, &branches, *first, *force)?
            }
        }
        Cmd::Merge { targets, queue: false, .. } => {
            let c = client()?;
            let r = repo()?;
            c.each(&r, targets, "merge", |b| c.merge(&r, b))?
        }
        Cmd::Queue { cmd: Some(QueueCmd::Pause { message }), .. } => client()?.queue_pause(&repo()?, message)?,
        Cmd::Queue { cmd: Some(QueueCmd::Release { message, rerun }), .. } => client()?.queue_release(&repo()?, message, *rerun)?,
        Cmd::Queue { cmd: Some(QueueCmd::Resume), .. } => client()?.queue_resume(&repo()?)?,
        Cmd::Queue { all, by_state, needs_review, cmd: None } => {
            // This clone's repo (or -R's) unless --all: without --all, the merge queue plus this
            // token's own branches; --all is every repo's whole board, computed on request (mf-cv9).
            let one = if *all { None } else { cli.repo.clone().or_else(client::repo_from_origin) };
            client()?.queue(one.as_deref(), *by_state, *all, *needs_review)?
        }
        Cmd::Runner { profile, ssh, ssh_port, ssh_key, known_hosts, local, workdir, once, start_cmd, stop_cmd, idle_stop } => {
            let exec = match (ssh, local) {
                (Some(t), false) => runner::Exec::Ssh { target: t.clone(), port: *ssh_port, key: ssh_key.clone(), known_hosts: known_hosts.clone() },
                (None, true) => runner::Exec::Local,
                _ => bail!("say where jobs run: --ssh user@host, or --local"),
            };
            let machine = runner::Machine { start: start_cmd.clone(), stop: stop_cmd.clone(), idle_stop: std::time::Duration::from_secs(*idle_stop) };
            runner::Runner { client: client()?, profile: profile.clone(), exec, workdir: workdir.clone(), once: *once, machine }.run()?;
        }
        Cmd::Passkey { cmd: PasskeyCmd::Enrol } => client()?.passkey_enrol()?,
        Cmd::Passkey { cmd: PasskeyCmd::List } => client()?.passkey_list()?,
        Cmd::Passkey { cmd: PasskeyCmd::Revoke { id } } => client()?.passkey_revoke(id)?,
        Cmd::Passkey { cmd: PasskeyCmd::Approve { action, wait } } => {
            if !client()?.passkey_approve(action, *wait)? {
                return Ok(1);
            }
        }
        Cmd::Setup { check, remove } => {
            let mode = if *remove { setup::Mode::Remove } else if *check { setup::Mode::Check } else { setup::Mode::Apply };
            // The agent this token acts as names whose issues are whose (BEADS_ACTOR).
            let agent = if mode == setup::Mode::Remove {
                None
            } else {
                let who = client()?.whoami_json().context("asking the forge who this token is (mf setup needs MF_TOKEN or MF_TOKEN_FILE)")?;
                who["agent"].as_str().map(str::to_string)
            };
            let r = setup::run(&setup::want(agent)?, mode)?;
            for l in &r.lines {
                println!("{l}");
            }
            if !r.ok {
                return Ok(1);
            }
        }
        Cmd::Prime { ready } => client()?.prime(&repo()?, *ready)?,
        Cmd::Own { branch, message } => {
            let c = client()?;
            let r = repo()?;
            c.own(&r, branch, message)?
        }
        Cmd::Whoami => client()?.whoami()?,
        Cmd::Wait { branch, timeout } => {
            let happened = client()?.wait(&repo()?, branch, Duration::from_secs(*timeout))?;
            return Ok(if happened { 0 } else { 2 });
        }
        Cmd::Watch { branch, all } => client()?.watch(&repo()?, branch.as_deref(), *all)?,
        Cmd::Review { cmd: ReviewCmd::Approve { branch, message, no_queue } } => {
            client()?.review_with(&repo()?, branch, "approve", message.clone(), *no_queue)?
        }
        Cmd::Review { cmd: ReviewCmd::Changes { branch, message, file } } => {
            client()?.review(&repo()?, branch, "changes", Some(text_of(message, file)?))?
        }
        Cmd::Review { cmd: ReviewCmd::Show { branch } } => client()?.review_show(&repo()?, branch)?,
        Cmd::Review { cmd: ReviewCmd::Draft { branch, off } } => client()?.review_draft(&repo()?, branch, !off)?,
        Cmd::Review { cmd: ReviewCmd::Request { branch, message, file, replaces } } => {
            let note = if message.is_none() && file.is_none() { None } else { Some(text_of(message, file)?) };
            client()?.request_review(&repo()?, branch, note, replaces.clone())?
        }
        Cmd::Review { cmd: ReviewCmd::Comment { branch, at, message, file } } => {
            let body = text_of(message, file)?;
            let mut v = serde_json::json!({ "ref": branch, "act": "open", "body": body });
            if let Some(at) = at {
                // `path:line`, `path:first-last`, or just `path` for the whole file (mf-1l2.4):
                // an LFS object's page has no pointer lines to point at.
                let lines = at.rsplit_once(':').filter(|(_, l)| {
                    let (a, b) = l.split_once('-').unwrap_or((l, l));
                    a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok()
                });
                let (path, lines) = lines.map_or((at.as_str(), None), |(p, l)| (p, Some(l)));
                v["path"] = path.into();
                if let Some(lines) = lines {
                    let (a, b) = lines.split_once('-').unwrap_or((lines, lines));
                    let num = |s: &str| s.parse::<u32>().map_err(|_| anyhow::anyhow!("{at}: lines are numbers"));
                    v["from"] = num(a)?.into();
                    v["to"] = num(b)?.into();
                }
            }
            client()?.review_thread(&repo()?, v)?
        }
        Cmd::Review { cmd: ReviewCmd::Reply { branch, thread, message, file } } => {
            client()?.review_thread(&repo()?, serde_json::json!({ "ref": branch, "act": "reply", "thread": thread, "body": text_of(message, file)? }))?
        }
        Cmd::Review { cmd: ReviewCmd::Addressed { branch, thread, commit, message } } => {
            client()?.review_thread(&repo()?, serde_json::json!({ "ref": branch, "act": "addressed", "thread": thread, "commit": commit, "body": message }))?
        }
        Cmd::Review { cmd: ReviewCmd::Resolve { branch, thread, message } } => {
            client()?.review_thread(&repo()?, serde_json::json!({ "ref": branch, "act": "resolve", "thread": thread, "body": message }))?
        }
        Cmd::Review { cmd: ReviewCmd::Dismiss { branch, thread, message } } => {
            client()?.review_thread(&repo()?, serde_json::json!({ "ref": branch, "act": "dismiss", "thread": thread, "body": message }))?
        }
        Cmd::Review { cmd: ReviewCmd::Reopen { branch, thread, message } } => {
            client()?.review_thread(&repo()?, serde_json::json!({ "ref": branch, "act": "reopen", "thread": thread, "body": message }))?
        }
        Cmd::Review { cmd: ReviewCmd::Threads { branch, open } } => client()?.review_threads(&repo()?, branch, *open)?,
        Cmd::Hook { cmd: HookCmd::Update { refname, old, new } } => return Ok(hook_commands::run_update(refname, old, new)),
        Cmd::Hook { cmd: HookCmd::PreReceive } => return Ok(hook_commands::run_pre_receive()),
        Cmd::Hook { cmd: HookCmd::PostReceive } => hook_commands::run_post_receive()?,
        Cmd::Hook { cmd: HookCmd::Install { path } } => hooks::install(path)?,
        Cmd::GitCredential { action, token_file } => {
            // git sends key=value lines; drain them so it never blocks writing.
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new())?;
            if action == "get" {
                let token = match std::env::var("MF_TOKEN") {
                    Ok(t) if !t.is_empty() => t,
                    _ => {
                        let f = token_file.as_ref().context("set MF_TOKEN or pass --token-file")?;
                        std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?
                    }
                };
                println!("username=mf\npassword={}", token.trim());
            }
        }
    }
    Ok(0)
}
