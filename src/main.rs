mod adapters;
mod approvals;
mod archive;
mod archived_repo;
mod audit;
mod audit_map;
mod backup;
mod base;
mod beads;
mod change_requests;
mod ci;
mod caller;
mod clock;
mod ci_line;
mod ci_causes;
mod ci_nodes;
mod ci_prune;
mod ci_publish;
mod ci_workers;
mod ci_attempts;
mod ci_drain;
mod ci_evidence;
mod ci_github;
mod ci_github_status;
mod ci_results;
mod ci_settings;
#[allow(dead_code)] // mf-8v23: integrated after the durable attempt state is in place.
mod auto_review;
mod ci_spawn;
mod ci_worker;
mod client;
mod clone_gate;
mod config;
mod credit;
mod diff;
mod forge;
mod git;
mod hooks;
mod hook_commands;
mod push_guard;
mod push_pending;
mod queue_inputs;
mod grants;
mod identity_api;
mod http;
mod lfs;
mod issues;
mod logstream;
mod marks;
mod reserved_names;
mod watch;
mod changes;
mod git_reads;
mod fetch_settings;
mod wake;
mod memory_log;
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
    /// Make a release signing key
    ///
    /// Creates an Ed25519 key in PKCS#8 PEM format at --out (mode 0600; must not exist), and
    /// prints its public key and id. Set the file as [release] key_file in mf.toml or release.toml
    /// beside it, with [release] environment (e.g. mf-ci).
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Print a signing key's public key and id
    ///
    /// Prints the public key in base64url and the id (the first 16 hex digits of its sha256).
    Pubkey {
        #[arg(long)]
        key: PathBuf,
    },
    /// Verify a signed release artifact
    ///
    /// Checks an artifact's `.sig` file against a pinned public key, and checks the claims
    /// given with --claim-repo, --ref, --environment and --commit. Each omitted claim is listed
    /// on stderr as not checked.
    Verify {
        /// The artifact file (e.g. mf).
        artifact: PathBuf,
        /// Its .sig file.
        sig: PathBuf,
        /// The pinned public key: PEM SubjectPublicKeyInfo or base64url raw.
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
    /// Back up the data root now
    ///
    /// Makes one backup to the configured S3-compatible store, as the server does on its
    /// schedule.
    Now {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Download a backup for a restore
    ///
    /// Downloads the manifests, the chain's tarballs, the restore kit and package files from the
    /// S3-compatible store. With --logs, also downloads the current CI logs last.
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
    /// Verify a backup's signature and files
    ///
    /// Checks the manifest's signature and every file it lists, by size and sha256.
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
    /// Unpack a backup tarball into a directory
    ///
    /// Handles zstd, gzip or plain tarballs; zstd is decompressed in-process.
    Unpack { file: PathBuf, dir: PathBuf },
    /// List a backup's chain of files
    ///
    /// Lists oldest first: the weekly full backup, then each daily increment up to this manifest.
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
    /// List backups in the store
    ///
    /// Shows each tarball's name, size and time, and the package files' count and size.
    List {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Check the newest backup and sample stored objects
    ///
    /// Verifies the newest backup's signed manifest and files and a random sample of LFS objects.
    /// Goes on with a scrub that was cut off, if there is one.
    Scrub {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Show the backup schedule and last results
    ///
    /// Reports the schedule, the last upload, a backup that is running or failed, and the last
    /// scrub's result. Asks the server, which answers an owner's own token and whoever `[wake]
    /// backup_readers` in its mf.toml names; with --root, reads that data root.
    Status {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum MirrorCmd {
    /// Push configured mirrors now
    ///
    /// Pushes every configured mirror, or the repo named by -R, and records the results.
    Push {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Show mirror schedules and last results
    ///
    /// Shows each configured mirror's schedule, last attempt, last success and last failure.
    Status {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum LfsCmd {
    /// Remove unreferenced LFS objects
    ///
    /// Removes objects no ref reaches after `[lfs] gc_grace_days`; with `gc = "list"` in
    /// `[lfs]` it lists what would go and saves the list, deleting nothing; with --dry-run, lists
    /// what would go to stdout and records nothing.
    Gc {
        /// List what would go and why; delete nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Check the saved GC list against the repositories' refs
    ///
    /// Reads the complete list a `[lfs] gc = "list"` pass saved, scans every ref and all history of
    /// every repo by a second way (git only), and prints the result, writing it to lfs/gc-check.txt.
    GcCheck {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Show LFS cache and store usage
    ///
    /// Shows the cache's size against its cap, the store's object count and bytes, and the last
    /// GC pass.
    Status {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Write one stored LFS object to a file
    ///
    /// Reads the object from the cache or the store, as a restore check.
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
    /// Print a complete sample mf.toml
    ///
    /// Prints a starting config: `host` puts CI in bubblewrap on this machine; `box` is for mf
    /// inside a wicket box (wicket's sandbox), with CI in child boxes.
    Example {
        #[arg(long = "for", value_parser = ["host", "box"])]
        kind: String,
    },
    /// Check a config file
    ///
    /// Checks every field the server needs, and reports anything it does not know.
    Check {
        #[arg(long, env = "MF_CONFIG")]
        config: PathBuf,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server
    ///
    /// Runs git over HTTP, the API and the CI worker with the data root and settings in mf.toml.
    /// Use --listen to override the HTTP address, or --tls-listen with --tls-cert and --tls-key
    /// for HTTPS.
    ///
    /// Example: mf serve --root ~/.microforge --listen 127.0.0.1:8470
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
        /// Optional one-time repository reset switch, applied before serving.
        #[arg(long)]
        reset_once: Option<PathBuf>,
    },
    /// Manage release signing keys
    ///
    /// Makes a CI release signing key, prints a key's public key and id, or verifies a signed
    /// build against a pinned public key.
    Release {
        #[command(subcommand)]
        cmd: ReleaseCmd,
    },
    /// Back up and restore the server's data
    ///
    /// Backs up the data root to the configured S3-compatible store, downloads a backup for
    /// restore, verifies backups and lists what the store holds.
    Backup {
        #[command(subcommand)]
        cmd: BackupCmd,
    },
    /// Mirror repositories to external git remotes
    ///
    /// Pushes selected refs of repositories to external git remotes on a schedule.
    Mirror {
        #[command(subcommand)]
        cmd: MirrorCmd,
    },
    /// Post open issues from main's commits to the issue tracker
    ///
    /// Scans commits on main for issue references and posts the open ones to the issue tracker
    /// now. Runs on the server's machine.
    Orphans {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Archive, restore or list branches
    ///
    /// `mf archive <branch> -m "<why>"` archives a branch by hand, and `mf archive --restore
    /// <branch>[@<sha12>]` restores one exactly. `mf archive --in-main` lists branches whose
    /// content is already in main, with `--yes` to archive the checked list; `--replaced` lists
    /// branches whose issue landed under another name. With no branch and no options on the
    /// server's machine, the one-time pass archives branches the audit says landed under
    /// refs/mf/merged/, leaving unmerged ones and branches pushed to since alone.
    ///
    /// Example: mf archive agent/demo-1 -m "old work"
    Archive {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        #[arg(long, env = "MF_CONFIG")]
        config: Option<PathBuf>,
        /// Branches to archive by hand.
        #[arg(value_name = "BRANCH")]
        branches: Vec<String>,
        /// Why the branch is archived (plain text, at most 500 characters).
        #[arg(short = 'm', long = "message")]
        message: Option<String>,
        /// Restore <branch>[@<sha12>] exactly from refs/mf/archived/.
        #[arg(long, value_name = "BRANCH[@SHA12]")]
        restore: Option<String>,
        /// List branches whose content is already in main.
        #[arg(long = "in-main")]
        in_main: bool,
        /// With --in-main: archive the listed branches after checking each again at its head;
        /// skips any branch whose head moved or is no longer listed.
        #[arg(long)]
        yes: bool,
        /// List branches whose issue landed under another branch name (list only).
        #[arg(long)]
        replaced: bool,
    },
    /// Manage Git LFS objects and storage
    ///
    /// Removes unreferenced objects, reports cache and store usage, and writes one object to a
    /// file.
    Lfs {
        #[command(subcommand)]
        cmd: LfsCmd,
    },
    /// Inspect the server's database
    ///
    /// Tools for the server's own database on the server's machine.
    Db {
        #[command(subcommand)]
        cmd: DbCmd,
    },
    /// Print or check server configuration
    ///
    /// Prints a sample mf.toml or checks a config file.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Make, list or revoke access tokens
    ///
    /// With --root, acts directly on the server's data. Without --root, uses the server API for
    /// your own person. A token may mint only tokens no wider than itself.
    ///
    /// Example: mf token add --root ~/.microforge --user me --new-person --role owner
    ///
    /// Example: mf token add --agent builder --repos demo --push 'agent/*' --no-merge --expires 7d
    ///
    /// Example: mf token list
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// List people known to the server
    ///
    /// People, admins and retired names that no new person may take. Runs on the server's
    /// machine.
    Person {
        #[command(subcommand)]
        cmd: PersonCmd,
    },
    /// Manage identity links for notifications
    ///
    /// Links a principal (an agent or person) to its identity with a provider, so mf can notify
    /// the branch's owner. One link per provider.
    Identity {
        #[command(subcommand)]
        cmd: IdentityCmd,
    },
    /// Manage repository grants
    ///
    /// A grant gives a principal a role on a repository: read, write, maintain or admin. Owners
    /// and the repo's admins may manage grants.
    Grant {
        #[command(subcommand)]
        cmd: GrantCmd,
    },
    /// List, create or import repositories
    ///
    /// Example: mf repo create demo
    ///
    /// Example: mf repo list
    Repo {
        #[command(subcommand)]
        cmd: RepoCmd,
    },
    /// Show a branch's status
    ///
    /// Shows what the gate says about a branch: review, CI, queue and merge state.
    ///
    /// Example: mf status agent/demo-1
    Status { branch: String },
    /// Show a branch or issue's outcome history
    ///
    /// Shows every head and CI run, review request and verdict, queue entry and drop, the merge,
    /// a red main it caused and its revert or fix. Reads refs and the database, so it still
    /// answers after a branch is gone. With --since and no target, lists issue branches merged
    /// since then.
    ///
    /// Example: mf outcome agent/demo-1
    Outcome {
        /// A branch, or an issue id (every branch of it). Omit with --since for the batch.
        target: Option<String>,
        /// An RFC 3339 time or YYYY-MM-DD: only branches merged since then.
        #[arg(long)]
        since: Option<String>,
    },
    /// Show a commit's full id and relation to main
    ///
    /// Shows whether the commit is on main and how far behind the head; with --since, whether it
    /// descends from that commit.
    ///
    /// Example: mf commit main
    Commit {
        rev: String,
        #[arg(long)]
        since: Option<String>,
    },
    /// Print the license and third-party notices
    ///
    /// Prints microforge's MIT licence and the third-party notices for the released binary.
    License,
    /// Replace this mf client with a newer build
    ///
    /// Replaces the running mf binary with the newest mf-main build (or --version's). Checks the
    /// package's sha256 and verifies its mf.sig against the pinned release key, requiring its
    /// claims to name repository microforge, ref refs/heads/main, CI environment mf-ci and commit
    /// equal to the version. A version without mf.sig is refused; --allow-unsigned installs it
    /// anyway, checking only its sha256 and saying it is unsigned. A signature that is present and
    /// wrong is always refused. Writes over the running binary when possible, otherwise into
    /// $MF_BIN_DIR (default /workspace/bin).
    Update {
        /// A specific build version (usually the main commit id) instead of the newest.
        #[arg(long)]
        version: Option<String>,
        /// Install this build even if it has no mf.sig (only its sha256 is checked).
        #[arg(long)]
        allow_unsigned: bool,
    },
    /// Read or verify the audit log
    ///
    /// The audit log records every verdict, merge, tag, package and repository change in a
    /// hash chain.
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },
    /// List or create tags
    ///
    /// Protected tags are never moved, deleted or reused; `mf tag create` or a push makes one,
    /// both only with a person's own owner token (and admin on the repository when grants
    /// exist). Unprotected tags can be pushed, moved and deleted.
    Tag {
        #[command(subcommand)]
        cmd: TagCmd,
    },
    /// List, publish or download build packages
    ///
    /// Files published by version: needs the maintain role to publish or delete; any token
    /// reads.
    Package {
        #[command(subcommand)]
        cmd: PackageCmd,
    },
    /// Run and inspect CI
    ///
    /// Shows CI results and logs, waits for runs, triggers or drains CI, and manages artifacts,
    /// annotations, summaries and flaky tests.
    ///
    /// Example: mf ci status agent/demo-1-first
    ///
    /// Example: mf ci wait agent/demo-1-first --timeout 300
    ///
    /// Example: mf ci log 1
    Ci {
        #[command(subcommand)]
        cmd: CiCmd,
    },
    /// Show the merge queue and your branches
    ///
    /// Shows the merge queue and your own branches in this repository, or in all repositories
    /// with --all. With --needs-review, shows only branches a reviewer should look at now.
    ///
    /// Example: mf queue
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
    /// Show what a session needs first
    ///
    /// Shows the repository's rules from .mf/prime.md on main, your claimed issues with their
    /// branches, CI and review, then ready issues.
    ///
    /// Example: mf prime
    Prime {
        /// How many ready issues to show.
        #[arg(long, default_value_t = 5)]
        ready: usize,
    },
    /// Own a failed merge queue batch for your branch
    ///
    /// When mf says a batch with your branch failed and the failure is your branch's, say so. mf
    /// drops it with your reason and retests the rest without it.
    ///
    /// Example: mf own agent/demo-1 -m "the test failure is mine"
    Own {
        branch: String,
        /// Why the failure is this branch's.
        #[arg(short = 'm', long)]
        message: String,
    },
    /// Withdraw one branch from the merge queue or cancel its pending --when-green request
    ///
    /// Example: mf unqueue agent/demo-1 -m "not ready to land"
    Unqueue {
        branch: String,
        /// Why the branch should not land now.
        #[arg(short = 'm', long)]
        message: String,
    },
    /// Show the person and role your token acts as
    ///
    /// Shows the token's user, agent name, role, grants and limits.
    ///
    /// Example: mf whoami
    Whoami,
    /// Manage passkeys for approvals
    ///
    /// Passkeys approve human-only actions. Enrol one in your browser, list or revoke yours, or
    /// ask yourself to approve an action.
    ///
    /// Example: mf passkey list
    Passkey {
        #[command(subcommand)]
        cmd: PasskeyCmd,
    },
    /// Run CI jobs outside the sandbox
    ///
    /// Runs a runner profile's jobs over SSH on another machine or in a directory on this one.
    /// Needs a runner token: an agent token named runner.<profile> limited to the profile's
    /// repos.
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
        /// A shell command that starts the machine jobs run on, run before a job when it isn't
        /// up; with --ssh, the runner then waits for ssh to answer.
        #[arg(long)]
        start_cmd: Option<String>,
        /// A shell command that stops that machine once no job came for --idle-stop seconds.
        #[arg(long)]
        stop_cmd: Option<String>,
        #[arg(long, default_value_t = 900)]
        idle_stop: u64,
    },
    /// Prepare this clone for an agent session
    ///
    /// Sets up git's credential helper, issue tracker configuration, session hooks that run mf
    /// prime, and the agent skill. Safe to repeat. With --check, only reports what is missing;
    /// with --remove, undoes what mf setup set.
    ///
    /// Example: mf setup
    Setup {
        /// Only report what's in place; exit 1 if anything is missing.
        #[arg(long, conflicts_with = "remove")]
        check: bool,
        /// Undo what mf setup set.
        #[arg(long)]
        remove: bool,
    },
    /// Wait for CI, review, merge or branch changes
    ///
    /// Blocks until CI finishes, a review lands, the branch merges or moves, or the timeout
    /// passes.
    ///
    /// Example: mf wait agent/demo-1 --timeout 300
    Wait {
        branch: String,
        /// Seconds to wait (default 4 hours).
        #[arg(long, default_value_t = 14400)]
        timeout: u64,
    },
    /// Stream events for branches
    ///
    /// Streams one line per event on branches (CI ended, review, queued, queue place changed,
    /// dropped, merged, needs rebase) over one long-lived connection. Without flags, watches
    /// the branches you pushed; reconnects resume from the last event id.
    ///
    /// Example: mf watch --branch agent/demo-1
    Watch {
        /// Watch this branch only.
        #[arg(long, conflicts_with = "all")]
        branch: Option<String>,
        /// Watch every branch in the repo (coordinator, reviewer).
        #[arg(long)]
        all: bool,
    },
    /// Approve a branch's head commit
    ///
    /// Same as mf review approve. Each target may be a branch, an issue id or an epic id, as for
    /// merge.
    ///
    /// Example: mf approve agent/demo-1
    Approve {
        #[arg(required = true)]
        targets: Vec<String>,
        /// Don't record a --when-green queue request (in a repo with reviewers).
        #[arg(long)]
        no_queue: bool,
    },
    /// Review branches and comment on changes
    ///
    /// Records review verdicts and comments, requests review, manages drafts, and opens and
    /// answers review threads.
    ///
    /// Example: mf review threads agent/demo-1
    Review {
        #[command(subcommand)]
        cmd: ReviewCmd,
    },
    /// Merge branches into main
    ///
    /// Fast-forwards main to a branch if the gate allows it, or puts branches in the merge queue
    /// with --queue. Each target may be a branch, an issue id or an epic id (every open branch
    /// for it, ancestors first). A batch stops at the first branch that cannot merge.
    ///
    /// Example: mf merge agent/demo-1
    Merge {
        #[arg(required = true)]
        targets: Vec<String>,
        /// Put them in the merge queue instead: mf squashes each onto main in turn (one commit,
        /// keeping every commit's message), reruns its CI, and fast-forwards when green.
        #[arg(long)]
        queue: bool,
        /// With --queue: to the front of the queue, behind only a branch already in its CI.
        #[arg(long, requires = "queue")]
        first: bool,
        /// With --queue: queue it even though its own CI hasn't passed on its head. Without it, a
        /// branch joins the queue only once its own CI passed, so a batch fails only on a clash.
        #[arg(long, requires = "queue")]
        force: bool,
        /// With --queue: record it now and queue it the moment its own CI passes on this head. mf
        /// tells you (and the request lapses) if that CI fails or the head moves.
        #[arg(long, requires = "queue", conflicts_with = "force")]
        when_green: bool,
    },
    /// Git credential helper for mf
    ///
    /// Answers git's `get` request with your token, so no token goes in a URL. Configure it with
    /// `git config --global credential.http://HOST:PORT.helper '!mf git-credential --token-file
    /// ~/.config/microforge/token'`.
    #[command(name = "git-credential")]
    GitCredential {
        /// get | store | erase (only get answers)
        action: String,
        /// Read the token from this file when MF_TOKEN is not set.
        #[arg(long)]
        token_file: Option<PathBuf>,
    },
    /// Git hooks installed into repositories
    ///
    /// Installed into each repository; not run by hand.
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        cmd: HookCmd,
    },
}
#[derive(Subcommand)]
enum DbCmd {
    /// Write a consistent snapshot of the server's database
    ///
    /// Writes a consistent copy of mf.db to OUT, which must not exist, while the server runs.
    Snapshot {
        out: PathBuf,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum GrantCmd {
    /// Give a principal a role on the repository
    ///
    /// Gives a principal (an agent name or a person) a role on the repo named by -R: read
    /// (fetch), write (push allowed branches, run CI, request review), maintain (approve, merge,
    /// queue) or admin (grants, settings). A repeat replaces the principal's grant.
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
    /// List the repository's grants
    List,
    /// Remove a principal's grant
    Rm { principal: String },
}

#[derive(Subcommand)]
enum PersonCmd {
    /// List every person and retired name
    ///
    /// Lists people, admins and retired names that no new person may take. Runs on the server's
    /// machine.
    List {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum IdentityCmd {
    /// Link a principal to an identity at a provider
    ///
    /// Links a principal (agent or person) to its identity at a provider; one per provider, so
    /// a new one replaces it. Needs a person's own owner token.
    Add { actor: String, provider: String, subject: String },
    /// List identity links
    ///
    /// Lists every link, or one principal's.
    List { actor: Option<String> },
    /// Remove an identity link
    ///
    /// Unlinks a principal at a provider. Needs a person's own owner token.
    Remove { actor: String, provider: String },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Create a token
    ///
    /// Prints the token once; only its hash is stored. With --root or MF_ROOT, runs on that data
    /// root for any person. Without --root, uses the server API to mint an agent token for your
    /// own person, no wider than the token you use.
    Add {
        /// The person. Required with --root; over the API, yours (and may be left out).
        #[arg(long)]
        user: Option<String>,
        /// What the token gives: owner (admin on its repos, and owner-only acts), agent
        /// (maintain on its repos; the default) or reader (read-only). Owner and reader are only
        /// with --root or MF_ROOT (on the server's machine); over the API use --read-only for a
        /// read-only token.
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
        /// fetch, the read API, never a push, review, queue or CI run there.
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
        /// agent/*), never others. Without it, any branch but main.
        #[arg(long = "push", value_delimiter = ',')]
        push: Vec<String>,
        /// A developer's token: it pushes, runs CI, asks for review, opens, replies to or marks
        /// addressed review threads and owns its own branch's queue failure; never settles a
        /// thread, merges, approves, queues, tags, publishes, mints or administers.
        #[arg(long)]
        no_merge: bool,
        /// Only with --root or MF_ROOT: --user is a new person, made now. Without this flag,
        /// --user must already be one of mf's people (mf person list), over the API too, so a
        /// typo makes no one.
        #[arg(long)]
        new_person: bool,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
    /// List tokens
    ///
    /// Shows each token's id, person, role, agent, repos and expiry, never secrets. With --root,
    /// every token on the server; otherwise your person's tokens.
    List {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
    /// Revoke a token by id
    ///
    /// Revokes a token by its id: at least 8 hex digits, from mf token list. Over the API (no
    /// --root), needs a token that writes, not with a --no-merge or read-only token: a person's own
    /// owner token may revoke any of their tokens, another token only itself and the tokens it
    /// minted. With --root, removes it from the server's data.
    Revoke {
        id: String,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum RepoCmd {
    /// List repositories
    ///
    /// Lists the repositories this token may use or read.
    List,
    /// Create an empty repository
    ///
    /// Example: mf repo create demo
    Create { name: String },
    /// Import an existing project once
    ///
    /// Imports main, all tags and any --branch branches (owner). The source is read by the
    /// server: a path on its machine or a URL it can fetch.
    Import {
        name: String,
        #[arg(long)]
        from: String,
        /// Also import this branch (repeatable).
        #[arg(long = "branch")]
        branches: Vec<String>,
    },
    /// Register an offline snapshot as an archived repository
    ///
    /// Copies every ref of a bare repository on this machine, with the objects they reach, into a
    /// new repository that nothing may change again and only the people and agents named here may
    /// read. Runs on the server's machine. There is no command that undoes it.
    ///
    /// Example: mf repo register-archive demo-2024 --root /srv/mf --from demo.git --refs demo.refs --owner person:sam --reader agent:demo-reader
    RegisterArchive {
        name: String,
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        /// The snapshot: a bare repository.
        #[arg(long)]
        from: PathBuf,
        /// The refs it must have, all of them and no others, as `git for-each-ref
        /// --format='%(objectname) %(refname)'` prints them.
        #[arg(long)]
        refs: PathBuf,
        /// Whose it is: person:<handle>. Reads it too.
        #[arg(long)]
        owner: String,
        /// Who else may read it: person:<handle> or agent:<name> (repeatable).
        #[arg(long = "reader")]
        readers: Vec<String>,
    },
    /// Register the archive a switch file asks for, once
    #[command(hide = true)]
    RegisterOnce {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        /// The switch file; without one, nothing is registered.
        #[arg(long)]
        file: PathBuf,
    },
    /// Replace one repository's history as a switch file asks, once
    #[command(hide = true)]
    ResetOnce {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
        /// The server's config file.
        #[arg(long)]
        config: PathBuf,
        /// The switch file; without one, only an unfinished run is completed.
        #[arg(long)]
        file: PathBuf,
    },
    /// Check that every archived repository is as it was registered
    ///
    /// Each must have both its marks, the same, and exactly the refs they name. Prints a line for
    /// each that has, `<name> <owner> <number of refs>`, and fails naming each that has not.
    /// Changes nothing. Runs on the server's machine, or on a restored data root.
    CheckArchives {
        #[arg(long, env = "MF_ROOT")]
        root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ReviewCmd {
    /// Approve the branch's head commit
    ///
    /// Needs the maintain role, not with a --no-merge or read-only token.
    ///
    /// Example: mf review approve agent/demo-1 -m "Looks good"
    Approve {
        branch: String,
        /// Optional note.
        #[arg(short, long)]
        message: Option<String>,
        /// Don't record a --when-green queue request (in a repo with reviewers).
        #[arg(long)]
        no_queue: bool,
        /// The commit you reviewed, by its full id: refused if the branch's head is another.
        #[arg(long)]
        commit: Option<String>,
    },
    /// Request changes on the branch's head commit
    ///
    /// Needs the maintain role, not with a --no-merge or read-only token. Comments come from -m,
    /// -F or stdin.
    ///
    /// Example: mf review changes agent/demo-1 -m "Please fix the test"
    Changes {
        branch: String,
        #[arg(short, long)]
        message: Option<String>,
        /// Read comments from a file ("-" for stdin).
        #[arg(short = 'F', long)]
        file: Option<PathBuf>,
        /// The commit you reviewed, by its full id: refused if the branch's head is another.
        #[arg(long)]
        commit: Option<String>,
    },
    /// Show the newest review and its comments
    ///
    /// Example: mf review show agent/demo-1
    Show { branch: String },
    /// Mark the branch's head as a draft
    ///
    /// A draft is work in progress, so a green head does not ask the repo's reviewers by itself.
    /// --off clears the draft. A push starts a new head undrafted, and mf review request ends
    /// the draft too.
    ///
    /// Example: mf review draft agent/demo-1
    Draft {
        branch: String,
        #[arg(long)]
        off: bool,
    },
    /// Ask reviewers to look at the branch
    ///
    /// Says the branch head is ready for review, whatever its CI. A note (-m or -F) is the
    /// submission summary the reviewer reads: what was tested, what was not, and the evidence it
    /// fails without the fix. --replaces names the branch this one continues, so the reviewer
    /// diffs from the last commit reviewed there.
    ///
    /// Example: mf review request agent/demo-1 -m "Ready for review"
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
        /// I have my own reviewer; don't start mf's automatic reviewer for this head.
        #[arg(long)]
        own_reviewer: bool,
    },
    /// Open a review thread
    ///
    /// Opens a thread on lines of a file (path:line or path:first-last), or on the whole branch
    /// with no location. Text comes from -m, -F or stdin.
    ///
    /// Example: mf review comment agent/demo-1 test.sh:1 -m "Please fix this line"
    Comment {
        branch: String,
        /// path:line or path:first-last, in the branch's head commit.
        at: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
        #[arg(short = 'F', long)]
        file: Option<PathBuf>,
    },
    /// Reply to a review thread
    ///
    /// Example: mf review reply agent/demo-1 r1 -m "Fixed"
    Reply {
        branch: String,
        thread: String,
        #[arg(short, long)]
        message: Option<String>,
        #[arg(short = 'F', long)]
        file: Option<PathBuf>,
    },
    /// Mark a review thread addressed
    ///
    /// Says the thread is addressed by the branch's head or by the commit named with --in.
    ///
    /// Example: mf review addressed agent/demo-1 r1 -m "Done"
    Addressed {
        branch: String,
        thread: String,
        #[arg(long = "in")]
        commit: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Resolve a review thread
    ///
    /// Needs the maintain role, not with a --no-merge or read-only token: its opener or an owner
    /// may resolve it.
    ///
    /// Example: mf review resolve agent/demo-1 r1 -m "Done"
    Resolve {
        branch: String,
        thread: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Dismiss a review thread with a reason
    ///
    /// Needs the maintain role, not with a --no-merge or read-only token: its opener or an owner
    /// may dismiss it.
    ///
    /// Example: mf review dismiss agent/demo-1 r1 -m "No longer needed"
    Dismiss {
        branch: String,
        thread: String,
        #[arg(short, long)]
        message: String,
    },
    /// Reopen a review thread
    ///
    /// Needs the maintain role, not with a --no-merge or read-only token: its opener or an owner
    /// may reopen a resolved, dismissed or addressed thread.
    ///
    /// Example: mf review reopen agent/demo-1 r1 -m "Still an issue"
    Reopen {
        branch: String,
        thread: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// List the branch's review threads
    ///
    /// Shows each thread's location, state and comments.
    ///
    /// Example: mf review threads agent/demo-1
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
    /// Show CI status for a branch
    ///
    /// Shows the CI result for the branch's head commit.
    ///
    /// Example: mf ci status agent/demo-1
    Status { branch: String },
    /// Wait for CI to finish
    ///
    /// Blocks until CI finishes; exits 0 only on pass.
    ///
    /// Example: mf ci wait agent/demo-1 --timeout 300
    Wait {
        branch: String,
        /// Seconds to wait.
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
    },
    /// Run CI on a branch's head
    ///
    /// Runs CI on a branch that never had it (an imported branch), or reruns it. Jobs that passed
    /// are kept.
    ///
    /// Example: mf ci run agent/demo-1
    Run {
        branch: String,
        /// Ahead of everything waiting for a CI slot, across repos. Audited.
        #[arg(long)]
        first: bool,
    },
    /// Pause or inspect new CI runs
    ///
    /// Starts no new run (queued ones wait) and shows what still runs. --for SECONDS leases the
    /// drain, ask again to renew; it clears itself and CI goes on when it runs out. --in-turn
    /// takes a turn in the queue instead, so what is queued now still runs first and only later
    /// commits wait. --off resumes, --status only reports, and --wait blocks until nothing runs
    /// or waits before the turn (exit 2 if something does after that many seconds). A restarted
    /// server starts undrained.
    ///
    /// Example: mf ci drain --status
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
        /// drain lets it through, jobs and all. In a CI job ($MF_SHA set) it defaults to the job's
        /// own run.
        #[arg(long, conflicts_with_all = ["off", "status"])]
        except: Option<String>,
        /// Keep the drain on for this many seconds unless renewed; when it runs out mf clears it
        /// and CI goes on (for a deploy that renews it while it waits).
        #[arg(long = "for", value_name = "SECONDS", conflicts_with_all = ["off", "status", "in_turn", "wait"])]
        lease: Option<u64>,
        /// Why CI is drained, in a few words ("deploying"): the queue page says it with who and
        /// until when. A renewal without it keeps the last one.
        #[arg(long, conflicts_with_all = ["off", "status", "in_turn"])]
        why: Option<String>,
    },
    /// Read finished GitHub Actions runs in a sandbox of their own (internal)
    #[command(name = "github-import-box", hide = true)]
    GithubImportBox {
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Run a GitHub job in its own sandbox
    ///
    /// Pushes the request's commit to GitHub, waits for its run, prints its report, deletes the
    /// branch and writes the result. Internal helper run by mf in its own sandbox.
    #[command(name = "github-box", hide = true)]
    GithubBox {
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Prepare a GitHub job request
    ///
    /// Builds the bundle and request file for a GitHub job from a bare repo's commit, or explains
    /// why it stays local. Internal helper.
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
    /// Print a run's log
    ///
    /// Prints every job's log, or one job's with --job <workflow>/<job>.
    ///
    /// Example: mf ci log 1
    Log {
        run: u64,
        #[arg(long)]
        job: Option<String>,
        #[arg(long)]
        tail: Option<usize>,
    },
    /// List or download a run's artifacts
    ///
    /// Lists every artifact in the run's $MF_OUT/artifacts/, or fetches one by its path.
    ///
    /// Example: mf ci artifact 1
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
    /// Show a branch's CI annotations
    ///
    /// Shows annotations from $MF_OUT/annotations.jsonl, grouped by job.
    ///
    /// Example: mf ci annotations agent/demo-1
    Annotations { branch: String },
    /// Show a run's job summaries
    ///
    /// Shows Markdown summaries from $MF_OUT/summary.md: one job's with --job <workflow>/<job>,
    /// otherwise each job's under a header.
    ///
    /// Example: mf ci summary 1
    Summary {
        run: u64,
        #[arg(long)]
        job: Option<String>,
    },
    /// List quarantined and flaky tests
    ///
    /// Shows the repo's quarantined and flaky tests and since when.
    ///
    /// Example: mf ci tests
    Tests,
    /// Quarantine a test
    ///
    /// Marks a test quarantined (owner): it warns instead of failing main and batches until it
    /// passes on main again.
    ///
    /// Example: mf ci quarantine sample_test -m "flaky on main"
    Quarantine {
        test: String,
        /// The test's JUnit classname (nextest's binary/crate), when it has one.
        #[arg(long)]
        classname: Option<String>,
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        line: Option<u64>,
        /// Why it is quarantined (kept with it).
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Lift a test's quarantine
    ///
    /// Owners only.
    ///
    /// Example: mf ci unquarantine sample_test
    Unquarantine {
        test: String,
        /// The test's JUnit classname (nextest's binary/crate), when it has one.
        #[arg(long)]
        classname: Option<String>,
    },
}

#[derive(Subcommand)]
enum AuditCmd {
    /// Show the repository's audit log
    ///
    /// Shows the log from the server and whether it verifies.
    Show {
        /// Only the last N lines.
        #[arg(long)]
        tail: Option<usize>,
    },
    /// Verify an audit log offline
    ///
    /// Checks a repo's refs/mf/audit in a local clone or bare repo, or a log file such as the
    /// server's token log.
    Verify {
        #[arg(long, conflicts_with = "file")]
        git_dir: Option<PathBuf>,
        #[arg(long)]
        file: Option<PathBuf>,
        /// A head an earlier check printed: the log must still hold that line, which also guards
        /// its last line against an edit.
        #[arg(long)]
        expect: Option<String>,
    },
    /// Record a history rewrite in the audit log
    ///
    /// Runs on the server machine after a history rewrite: appends the repo's history_rewrite
    /// line naming the commit map package that readers use to translate old ids. Writes
    /// refs/mf/audit without touching mf.db, so it is safe while the server runs; run it with the
    /// server stopped.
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
    /// List tags in version order
    ///
    /// Shows every tag with the commit it names.
    List,
    /// Tag a commit on main
    ///
    /// Needs the maintain role for an unprotected tag, not with a --no-merge or read-only token:
    /// `mf tag create v0.1.0 [<commit|main>] -m "..."`. With no commit, an unprotected tag uses
    /// main's head. A protected tag needs a person's own owner token (and admin on the repository
    /// when grants exist), defaults to the newest commit on main whose signed builds were
    /// published, and releases the commit's signed builds under its name.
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
    /// List packages or a package's versions
    ///
    /// Lists the repo's packages, or one package's versions newest first.
    List { package: Option<String> },
    /// Show one package version and its files
    ///
    /// Shows the version's files with size and sha256.
    Show { package: String, version: String },
    /// Upload files to a package version
    ///
    /// Needs the maintain role, not with a --no-merge or read-only token. Files never change once
    /// uploaded.
    Upload {
        package: String,
        version: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Download a package file
    ///
    /// Checks the file against its sha256.
    Download {
        package: String,
        version: String,
        file: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Delete a package version
    ///
    /// Needs the maintain role, not with a --no-merge or read-only token. A pinned version is
    /// refused until unpinned.
    Delete { package: String, version: String },
    /// Keep a package version from retention
    ///
    /// For example, keep the build an installation runs.
    Pin { package: String, version: String },
    /// Let retention expire a package version again
    Unpin { package: String, version: String },
    /// List pinned package versions
    Pins,
}

/// An owner's pause of a repo's merge queue.
#[derive(Subcommand)]
enum QueueCmd {
    /// Pause the repository's merge queue
    ///
    /// Owners only: no new candidates, runs, drops or merges until resumed. A run already going
    /// finishes; mf merge --queue still takes branches.
    ///
    /// Example: mf queue pause -m "maintenance"
    Pause {
        /// Why, shown in mf queue and on the queue page.
        #[arg(short = 'm', long)]
        message: String,
    },
    /// Resume the repository's merge queue
    ///
    /// Owners only.
    ///
    /// Example: mf queue resume
    Resume,
    /// Release the queue's hold on a failed main
    ///
    /// Owners only: the held batch runs again, or with --rerun main alone runs once more and its
    /// verdict decides. Recorded with who and why.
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
    /// Make a one-time link to enrol a passkey
    ///
    /// Prints a link valid for 10 minutes to make a passkey in your browser. Needs a person's own
    /// owner token.
    Enrol,
    /// List your passkeys
    ///
    /// Example: mf passkey list
    List,
    /// Remove one of your passkeys
    ///
    /// Needs a person's own owner token.
    Revoke { id: String },
    /// Ask yourself to approve an action with a passkey
    ///
    /// Prints the approval link for an action; with --wait, blocks for the approval and exits 0
    /// only if approved. Needs a token that writes, not with a --no-merge or read-only token.
    Approve {
        action: String,
        /// Seconds to wait for the approval (exit 0 only if approved).
        #[arg(long)]
        wait: Option<u64>,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    /// Check a push before accepting it
    ///
    /// Checks old history and blobs over the size limit for the whole push.
    PreReceive,
    /// Update a ref after the push checks
    ///
    /// Updates one branch ref after pre-receive checks pass.
    Update { refname: String, old: String, new: String },
    /// Record a push and start CI
    ///
    /// Records the push and starts CI after the push is accepted.
    PostReceive,
    /// Install mf's git hooks into a repository
    ///
    /// (Re)installs mf's hooks into a bare repository, for example after a restore.
    Install { path: PathBuf },
}


/// Top-level command groups in the order a stranger needs them.
const HELP_GROUPS: &[(&str, &[&str])] = &[
    ("Start here", &["serve", "token", "repo", "setup", "whoami", "passkey", "git-credential", "help"]),
    ("Daily work", &["status", "commit", "outcome", "prime", "ci", "queue", "wait", "watch"]),
    ("Review and merge", &["review", "approve", "merge", "unqueue", "own", "archive"]),
    ("Server", &["identity", "grant", "runner", "tag", "package"]),
    ("On the server's machine", &["config", "backup", "mirror", "lfs", "db", "person"]),
    ("Upkeep", &["update", "audit"]),
    ("Rare and one-time", &["release", "orphans", "license"]),
];

/// Hide the values of environment defaults in help, so a machine's address does not leak into it.
fn hide_env_values(cmd: clap::Command) -> clap::Command {
    let mut cmd = cmd.mut_args(|a| if a.get_env().is_some() { a.hide_env_values(true) } else { a });
    for name in cmd.get_subcommands().map(|c| c.get_name().to_string()).collect::<Vec<_>>() {
        cmd = cmd.mut_subcommand(&name, hide_env_values);
    }
    cmd
}

/// Root help keeps the grouped command list between usage and the compact options.
const ROOT_HELP_TEMPLATE: &str = "{before-help}{about-with-newline}\n{usage-heading} {usage}{after-help}\n\nOptions:\n{options}\n";
/// A subcommand's help puts its details before usage and keeps each flag on one line.
const SUB_HELP_TEMPLATE: &str = "{before-help}{about}{after-help}\n\n{usage-heading} {usage}\n\n{all-args}\n";

/// The clap command with the root help list grouped as [`HELP_GROUPS`] says.
fn cli_command() -> clap::Command {
    let cmd = hide_env_values(Cli::command());
    let grouped = grouped_help(&cmd);
    let mut cmd = compact_help(cmd).after_help(grouped).help_template(ROOT_HELP_TEMPLATE);
    cmd.build();
    cmd
}

/// Move each subcommand's long text into its `after_help`, so clap's long-help layout (a blank
/// line after every flag) is not triggered, and give it [`SUB_HELP_TEMPLATE`].
fn compact_help(cmd: clap::Command) -> clap::Command {
    let names: Vec<String> = cmd.get_subcommands().map(|c| c.get_name().to_string()).collect();
    let mut cmd = cmd;
    for name in names {
        cmd = cmd.mut_subcommand(&name, |c| {
            let mut after = c.get_after_help().map(|s| s.to_string()).unwrap_or_default();
            if let Some(long) = c.get_long_about().map(|s| s.to_string()) {
                let details = match long.split_once("\n\n") {
                    Some((_, rest)) => rest.trim(),
                    None => long.trim(),
                };
                if !details.is_empty() {
                    after = if after.is_empty() { details.to_string() } else { format!("{details}\n\n{after}") };
                }
            }
            let c = c.long_about(None::<&'static str>);
            let c = if after.is_empty() { c } else { c.after_help(after) };
            compact_help(c.next_line_help(false).term_width(120).help_template(SUB_HELP_TEMPLATE))
        });
    }
    cmd
}

/// The hand-written grouped command list, using each command's one-line description from clap.
fn grouped_help(cmd: &clap::Command) -> String {
    let width = HELP_GROUPS.iter().flat_map(|(_, names)| names.iter()).map(|n| n.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (i, (heading, names)) in HELP_GROUPS.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(heading);
        out.push_str(":\n");
        for name in *names {
            let about = if *name == "help" {
                "Show help for a command".to_string()
            } else {
                cmd.get_subcommands()
                    .find(|c| c.get_name() == *name)
                    .and_then(|c| c.get_about())
                    .map(|s| s.to_string())
                    .unwrap_or_default()
            };
            out.push_str(&format!("  {name:<width$}  {about}\n"));
        }
    }
    out.trim_end_matches('\n').to_string()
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

/// The data root of a command that opens it directly, from --root or MF_ROOT: refused while another
/// box or machine serves it, as `mf db snapshot` is (mf-b3xx). Use default_root only for `serve`
/// and `reset-once`, which take the lock themselves.
fn command_root(root: Option<PathBuf>) -> Result<config::Root> {
    let root = default_root(root)?;
    serve_lock::refuse_outside_reader(&root.dir, serve_lock::timing())?;
    Ok(root)
}

fn main() {
    let matches = cli_command().get_matches();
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
        Cmd::Serve { root, config, listen, tls_listen, tls_cert, tls_key, reset_once } => {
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
            archived_repo::reset::on_start(&root, reset_once.as_deref())?;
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
                match &b.at {
                    Some(at) => eprintln!("mf serve: backing up daily at {at} UTC to {} (bucket {}), scrubbing weekly", b.s3.endpoint, b.s3.bucket),
                    None => eprintln!("mf serve: backing up every {}h to {} (bucket {}), scrubbing weekly", b.every_hours, b.s3.endpoint, b.s3.bucket),
                }
                backup::spawn(root.clone(), b.clone());
                scrub::spawn(root.clone(), b);
            }
            let mirrors = mirror::MirrorEntry::load(&root)?;
            if !mirrors.is_empty() {
                eprintln!("mf serve: mirroring {} repo(s) to {} external remote(s)", mirrors.iter().map(|m| m.repo.as_str()).collect::<std::collections::BTreeSet<_>>().len(), mirrors.len());
                mirror::spawn(root.clone(), mirrors);
            }
            clock::at_serve_start(&root);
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
            let timeouts = file.timeouts();
            let mut forge = forge::Forge::new(root);
            forge.limits = file.limits();
            forge.upload_wait = timeouts.io;
            let forge = Arc::new(forge);
            // One bound on the git it serves, over HTTP and through the job feed (mf-odon).
            ci_spawn::share_gate(&forge.clones);
            match retention::RetentionConfig::load(&forge.root)? {
                Some(r) => {
                    eprintln!("mf serve: expiring CI logs after {} day(s) and all but the newest {} version(s) of each package (and pinned ones)", r.log_days, r.versions);
                    retention::spawn(forge.clone(), r);
                }
                None => eprintln!("mf serve: no [retention]: nothing is expired, so logs and packages grow"),
            }
            let _reviewers = match auto_review::start(forge.clone()) {
                Ok(reviewers) => reviewers,
                Err(e) => {
                    eprintln!("mf serve: could not start the automatic reviewer; serving without it: {e:#}");
                    None
                }
            };
            // Main-to-GitHub jobs also read box endings, so start after the reviewer consumer.
            ci_github::push_main::spawn(forge.root.clone());
            // GitHub Actions runs mf did not start, kept as evidence (mf-wtcx).
            ci_github::import::spawn(forge.root.clone());
            ci_workers::spawn_worker(forge.clone(), ci.jobs);
            crate::ci_evidence::spawn_backfill(forge.clone());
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
            server::serve(forge, &listen, tls, timeouts)?;
        }
        Cmd::Db { cmd: DbCmd::Snapshot { out, root } } => {
            let root = command_root(root.clone())?;
            store::snapshot(&root.dir, out)?;
        }
        Cmd::Backup { cmd: BackupCmd::Now { root, config } } => {
            let mut root = command_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let b = backup::BackupConfig::load(&root)?.context("mf.toml has no [backup]")?;
            println!("{}", backup::run_once(&root, &b)?);
        }
        Cmd::Orphans { root, config } => {
            let mut root = command_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            println!("{}", orphans::run_once(&root)?);
        }
        Cmd::Archive { root, config, branches, message, restore, in_main, yes, replaced } => {
            let host_pass = branches.is_empty() && message.is_none() && restore.is_none() && !in_main && !replaced;
            if host_pass {
                if *yes {
                    bail!("--yes needs --in-main");
                }
                let mut root = command_root(root.clone())?;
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
            } else if let Some(spec) = restore {
                if !branches.is_empty() || message.is_some() || *in_main || *yes || *replaced {
                    bail!("--restore takes only a branch[@sha12] and no other archive option");
                }
                let r = repo()?;
                client()?.archive_restore(&r, spec)?;
            } else if *in_main {
                if !branches.is_empty() || message.is_some() || *replaced {
                    bail!("--in-main takes no branch name and no -m");
                }
                client()?.archive_in_main(cli.repo.as_deref(), *yes)?;
            } else if *replaced {
                if !branches.is_empty() || message.is_some() || *yes || *in_main {
                    bail!("--replaced is a list only: no branches, no --yes, no -m");
                }
                client()?.archive_replaced(cli.repo.as_deref())?;
            } else {
                if *yes {
                    bail!("--yes needs --in-main");
                }
                if branches.is_empty() {
                    bail!("give a branch to archive, or use --restore, --in-main or --replaced");
                }
                let why = message.as_deref().context("archiving a branch needs a reason (-m)")?;
                let r = repo()?;
                let c = client()?;
                let mut failed = 0;
                for b in branches {
                    if let Err(e) = c.archive(&r, b, why) {
                        eprintln!("mf: {}: {e:#}", b);
                        failed += 1;
                    }
                }
                if failed > 0 {
                    bail!("{failed} branch(es) were not archived");
                }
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
            let mut root = command_root(root.clone())?;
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
            let mut root = command_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let b = backup::BackupConfig::load(&root)?.context("mf.toml has no [backup]")?;
            print!("{}", backup::list(&b)?);
        }
        Cmd::Backup { cmd: BackupCmd::Scrub { root, config } } => {
            let mut root = command_root(root.clone())?;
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
        Cmd::Backup { cmd: BackupCmd::Status { root: None, config: None } } => client()?.backup_status()?,
        Cmd::Backup { cmd: BackupCmd::Status { root, config } } => {
            let mut root = command_root(root.clone())?;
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
            let mut root = command_root(root.clone())?;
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
            let mut root = command_root(root.clone())?;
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
            let mut root = command_root(root.clone())?;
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
        Cmd::Lfs { cmd: LfsCmd::GcCheck { root, config } } => {
            let mut root = command_root(root.clone())?;
            if let Some(c) = config {
                root.config = c.clone();
            }
            let report = lfs::gc_check(&root)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.text());
            }
            if !report.clean() {
                anyhow::bail!("{}; the saved LFS GC list is no ground for deleting", report.result_line());
            }
        }
        Cmd::Lfs { cmd: LfsCmd::Status { root, config } } => {
            let mut root = command_root(root.clone())?;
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
            let mut root = command_root(root.clone())?;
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
            scrub::backup_readers(&root)?;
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
        Cmd::Token { cmd: TokenCmd::Add { user, role, agent, repos, read_repos, expires, read_only, push, no_merge, new_person, root: None } } => {
            if role.as_str() != "agent" {
                if role.as_str() == "reader" {
                    bail!("--role reader needs --root (on the server's machine); over the API use --read-only");
                }
                bail!("--role {role} needs --root (on the server's machine); over the API a token is an agent's");
            }
            if *new_person {
                bail!("--new-person needs --root (on the server's machine)");
            }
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
            let root = command_root(Some(root.clone()))?;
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
            let root = command_root(Some(root.clone()))?;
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
            let root = command_root(Some(root.clone()))?;
            let gone = root.revoke_token(id)?;
            let details = serde_json::json!({ "token": gone.id(), "user": gone.user, "role": gone.role.to_string(), "agent": gone.agent });
            audit::append_file(&root.audit_path(), &config::shell_actor(), "token_revoke", details)?;
            println!("revoked {} ({} {})", gone.id(), gone.user, gone.role);
        }
        Cmd::Person { cmd: PersonCmd::List { root } } => {
            let root = command_root(root.clone())?;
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
        Cmd::Repo { cmd: RepoCmd::RegisterArchive { name, root, from, refs, owner, readers } } => {
            let root = command_root(root.clone())?;
            let m = archived_repo::register(&root, &archived_repo::Register { name, from, refs, owner, readers })?;
            println!("{name} is an archived repository: read only, for {}{}\nits refs' sha256: {}", m.owner, m.readers.iter().map(|r| format!(", {r}")).collect::<String>(), m.refs_sha256);
        }
        Cmd::Repo { cmd: RepoCmd::RegisterOnce { root, file } } => archived_repo::once::run(&command_root(root.clone())?, file)?,
        Cmd::Repo { cmd: RepoCmd::ResetOnce { root, config, file } } => {
            // Not command_root: at a restart the stopped server's lock is still fresh and from another
            // box, and `run` waits for it by taking the lock before it opens anything.
            let mut root = default_root(root.clone())?;
            root.config = config.clone();
            archived_repo::reset::run(&root, file)?
        }
        Cmd::Repo { cmd: RepoCmd::CheckArchives { root } } => {
            let mut bad = 0;
            for (name, found) in archived_repo::check(&command_root(root.clone())?)? {
                match found {
                    Ok((m, refs)) => println!("{name} {} {refs}", m.owner),
                    Err(e) => {
                        eprintln!("{name}: {e:#}");
                        bad += 1;
                    }
                }
            }
            if bad > 0 {
                bail!("{bad} archived repositories are not as registered");
            }
        }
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
            let root = command_root(root.clone())?;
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
        Cmd::Update { version, allow_unsigned } => {
            let repo = cli.repo.clone().or_else(client::repo_from_origin).unwrap_or_else(|| "microforge".to_string());
            client()?.update(&repo, version.as_deref(), *allow_unsigned)?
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
        Cmd::Ci { cmd: CiCmd::GithubImportBox { request, out } } => ci_github::import_poll::import_box_main(request, out)?,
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
        Cmd::Unqueue { branch, message } => client()?.unqueue(&repo()?, branch, message)?,
        Cmd::Whoami => client()?.whoami()?,
        Cmd::Wait { branch, timeout } => {
            let happened = client()?.wait(&repo()?, branch, Duration::from_secs(*timeout))?;
            return Ok(if happened { 0 } else { 2 });
        }
        Cmd::Watch { branch, all } => client()?.watch(&repo()?, branch.as_deref(), *all)?,
        Cmd::Review { cmd: ReviewCmd::Approve { branch, message, no_queue, commit } } => {
            client()?.review(&repo()?, branch, "approve", message.clone(), *no_queue, commit.as_deref())?
        }
        Cmd::Review { cmd: ReviewCmd::Changes { branch, message, file, commit } } => {
            client()?.review(&repo()?, branch, "changes", Some(text_of(message, file)?), false, commit.as_deref())?
        }
        Cmd::Review { cmd: ReviewCmd::Show { branch } } => client()?.review_show(&repo()?, branch)?,
        Cmd::Review { cmd: ReviewCmd::Draft { branch, off } } => client()?.review_draft(&repo()?, branch, !off)?,
        Cmd::Review { cmd: ReviewCmd::Request { branch, message, file, replaces, own_reviewer } } => {
            let note = if message.is_none() && file.is_none() { None } else { Some(text_of(message, file)?) };
            client()?.request_review(&repo()?, branch, note, replaces.clone(), *own_reviewer)?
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

#[cfg(test)]
mod cli_tests {
    use super::*;

    fn walk_help(cmd: &clap::Command, path: &str, out: &mut Vec<(String, String)>) {
        let mut c = cmd.clone();
        out.push((path.to_string(), c.render_long_help().to_string()));
        for sub in cmd.get_subcommands() {
            if sub.get_name() == "help" {
                continue;
            }
            let name = if path.is_empty() { sub.get_name().to_string() } else { format!("{path} {}", sub.get_name()) };
            walk_help(sub, &name, out);
        }
    }

    #[test]
    fn help_groups_list_every_visible_command_once() {
        let mut cmd = cli_command();
        cmd.build();
        let mut listed: Vec<String> = HELP_GROUPS.iter().flat_map(|(_, names)| names.iter().map(|n| n.to_string())).collect();
        let total = listed.len();
        listed.sort();
        listed.dedup();
        assert_eq!(listed.len(), total, "a command is listed in two groups");
        let mut visible: Vec<String> = cmd.get_subcommands().filter(|c| !c.is_hide_set()).map(|c| c.get_name().to_string()).collect();
        visible.sort();
        assert_eq!(listed, visible, "HELP_GROUPS must list every visible command, and only those");
    }

    #[test]
    fn every_help_text_is_plain_and_has_no_private_names() {
        let cmd = cli_command();
        let mut helps = vec![];
        walk_help(&cmd, "", &mut helps);
        // Every command and subcommand has a one-line description, except clap's own help command.
        fn check_abouts(cmd: &clap::Command, path: &str) {
            if !path.is_empty() && cmd.get_name() != "help" {
                let about = cmd.get_about().map(|s| s.to_string()).unwrap_or_default();
                assert!(!about.is_empty(), "{path} has no description");
                assert!(!about.contains('\n'), "{path}'s description is not one line");
            }
            for sub in cmd.get_subcommands() {
                if sub.get_name() == "help" {
                    continue;
                }
                let p = if path.is_empty() { sub.get_name().to_string() } else { format!("{path} {}", sub.get_name()) };
                check_abouts(sub, &p);
            }
        }
        check_abouts(&cmd, "");
        let forbidden = ["wicket", "spiffe", "beads", "bead", "home1", "dev1", "fpdev1", "alex", "claude", "ovh", "mf-", "egress"];
        // A command that is only about a word may say it, and only that command.
        let allowed: &[(&str, &[&str])] = &[("config example", &["wicket"]), ("update", &["mf-main", "mf-ci"]), ("release keygen", &["mf-ci"])];
        for (path, help) in &helps {
            let mut lower = help.to_lowercase();
            for word in allowed.iter().filter(|(p, _)| p == path).flat_map(|(_, words)| words.iter()) {
                lower = lower.replace(word, "");
            }
            for word in forbidden {
                assert!(!lower.contains(word), "{path} --help mentions {word:?}:\n{help}");
            }
        }
        // Daily commands and their subcommands show one runnable example.
        let daily_top = ["status", "commit", "outcome", "prime", "ci", "queue", "wait", "watch", "review", "approve", "merge", "own"];
        let with_children = ["ci", "queue", "review"];
        let mut daily: Vec<String> = daily_top.iter().map(|s| s.to_string()).collect();
        for parent in with_children {
            for sub in cmd.get_subcommands().find(|c| c.get_name() == parent).unwrap().get_subcommands() {
                if !sub.is_hide_set() && sub.get_name() != "help" && !(parent == "queue" && sub.get_name() == "release") {
                    daily.push(format!("{parent} {}", sub.get_name()));
                }
            }
        }
        for path in daily {
            let (_, help) = helps.iter().find(|(p, _)| p == &path).unwrap_or_else(|| panic!("missing help for {path}"));
            assert!(help.contains("Example: mf "), "{path} --help has no example:\n{help}");
        }
        // The command groups that end in subcommands give one to three examples each.
        for path in ["token", "repo", "ci"] {
            let (_, help) = helps.iter().find(|(p, _)| p.as_str() == path).unwrap_or_else(|| panic!("missing help for {path}"));
            let examples = help.lines().filter(|l| l.starts_with("Example: mf ")).count();
            assert!((1..=3).contains(&examples), "{path} --help has {examples} examples:\n{help}");
            assert!(!help.lines().any(|l| l.matches("Example: mf ").count() > 1), "{path} --help runs examples together:\n{help}");
        }
    }
}
