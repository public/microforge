//! A repo's test jobs on GitHub-hosted runners (mf-200p). A repo opts in with main's
//! [`SETTING`] file (the GitHub repo, the jobs, the branches kept home). For such a
//! job mf pushes one commit without parents to a throwaway branch of that repo: exactly the tested
//! commit's tree (no history: ours holds a blob over GitHub's 100 MB, and unmerged history stays
//! private), with `.github/` replaced by main's wrapper workflow and the job's script beside it.
//! GitHub runs it; mf finds the run by the commit it pushed, reads its conclusion and report, deletes
//! the branch, and judges the job as any other. Whatever goes wrong on GitHub's side (no answer, a
//! refused push, no run, no runner, a cancelled run) sends the job home, to its own profile: one
//! verdict, from one place. A failure on GitHub is a verdict.
//!
//! Never there, whatever the config says: a job that publishes (a release, its signing), scheduled
//! runs; and nothing of the profile's env goes (only MF_SHA, MF_REF, MF_JOB, MF_BASE). Main's runs
//! go as any branch's do: the setting's `jobs` decides alone (Alex), so main's build and deploy
//! jobs, not in it, stay home.
//!
//! Trust: the wrapper is main's [`WRAPPER`], under `.mf/workflows/` and so human-only; a branch's
//! own `.github/` never goes. The job's steps are the commit's own, as on our nodes. mf accepts
//! only a push run of [`WORKFLOW_PATH`] whose head is the commit mf pushed on mf's branch. The
//! server's [`REPOS_FILE`] beside mf.toml must name exactly the repo's GitHub repo too; without
//! it nothing goes to GitHub and the job runs here.

use crate::queue_inputs::Queue;
use crate::ci::Outcome;
use crate::config::Root;
use crate::workflow::PlannedJob;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The wrapper workflow, read from main: `.mf/workflows/` is human-only, and mf's own planner reads
/// only that directory's files, not this subdirectory's.
pub const WRAPPER: &str = ".mf/workflows/github/mf.yml";
/// Where the wrapper goes in the pushed tree: the only workflow there.
pub const WORKFLOW_PATH: &str = ".github/workflows/mf.yml";
/// The job's files in the pushed tree: `job.json` (what it is) and `run.sh` (its script).
pub const JOB_DIR: &str = ".mf-github";
/// GitHub refuses a blob over 100 MiB: a tree with one stays home.
pub const BLOB_MAX: u64 = 100 << 20;
/// The most of GitHub's log kept: its last 8 MiB.
pub const LOG_MAX: usize = 8 << 20;
/// A commit message line that keeps its branch home (a security fix): `mf: home`.
pub const HOME_MARK: &str = "mf: home";

/// The setting's own file on main, never a branch's. Not in `.mf/config.toml`: an mf from before
/// mf-200p reads a config with a key it doesn't know as broken, and a rollback to one would then
/// lose the repo's whole config; this file it never reads, so it only runs every job at home.
pub const SETTING: &str = ".mf/github.toml";

/// The server's list of the GitHub repositories mf may use, beside mf.toml as release.toml is:
/// `[repos]` with each mf repo mapped to its GitHub `owner/name`. Read at every use, so a change
/// counts without a restart.
pub const REPOS_FILE: &str = "github.toml";

fn github_owner_ok(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) && s != "." && s != ".."
}

fn github_repo_ok(s: &str) -> bool {
    matches!(s.split_once('/'), Some((o, n)) if github_owner_ok(o) && github_owner_ok(n))
}

/// `[repos]` of [`REPOS_FILE`]: each mf repo to the one GitHub repo it may use.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GithubRepos {
    repos: BTreeMap<String, String>,
}

impl GithubRepos {
    /// The server's list: None without the file, Err when it is unreadable, malformed or names one
    /// GitHub repo for two mf repos (compared case-insensitively).
    pub fn load(root: &Root) -> Result<Option<GithubRepos>> {
        let file = root.config.with_file_name(REPOS_FILE);
        match std::fs::read_to_string(&file) {
            Ok(text) => Self::parse(&text).with_context(|| format!("parsing {}", file.display())).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
        }
    }

    pub fn parse(text: &str) -> Result<GithubRepos> {
        let mut doc: toml::Table = toml::from_str(text).context("parsing github.toml")?;
        if let Some(k) = doc.keys().find(|k| *k != "repos") {
            bail!("unknown table or key [{k}] (only [repos])");
        }
        let value = doc.remove("repos").context("no [repos]")?;
        let toml::Value::Table(table) = value else { bail!("[repos] must be a table") };
        let mut repos = BTreeMap::new();
        let mut by_github: BTreeMap<String, (String, String)> = BTreeMap::new();
        for (name, value) in table {
            crate::config::valid_repo_name(&name).with_context(|| format!("[repos] key {name:?}"))?;
            let toml::Value::String(github) = value else { bail!("[repos] {name}: the GitHub repo must be a string owner/name") };
            if !github_repo_ok(&github) {
                bail!("[repos] {name}: GitHub repo {github:?} must be owner/name");
            }
            if let Some((prev_name, prev_github)) = by_github.insert(github.to_ascii_lowercase(), (name.clone(), github.clone())) {
                bail!("[repos]: {prev_name} and {name} both name GitHub repo {prev_github} (and {github}, case-insensitive)");
            }
            repos.insert(name, github);
        }
        Ok(GithubRepos { repos })
    }

    pub fn get(&self, repo_name: &str) -> Option<&str> {
        self.repos.get(repo_name).map(String::as_str)
    }

    /// Each mf repo and its GitHub repo, by mf repo name.
    pub fn pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.repos.iter().map(|(n, g)| (n.as_str(), g.as_str()))
    }
}

/// The last denial logged per data root and repo, so mf's own log says it once per repo and reason.
static DENIED: std::sync::OnceLock<std::sync::Mutex<BTreeMap<String, String>>> = std::sync::OnceLock::new();

fn denial_key(root: &Root, repo_name: &str) -> String {
    format!("{}\0{repo_name}", root.config.display())
}

fn log_denied(root: &Root, repo_name: &str, why: &str) {
    let mut denied = DENIED.get_or_init(|| std::sync::Mutex::new(BTreeMap::new())).lock().unwrap_or_else(|e| e.into_inner());
    let key = denial_key(root, repo_name);
    if denied.get(&key).map(String::as_str) == Some(why) {
        return;
    }
    eprintln!("mf: {repo_name}: GitHub not used: {why}");
    denied.insert(key, why.to_string());
}

fn clear_denied(root: &Root, repo_name: &str) {
    if let Some(denied) = DENIED.get() {
        denied.lock().unwrap_or_else(|e| e.into_inner()).remove(&denial_key(root, repo_name));
    }
}

/// A repo's setting and the server's list, checked together: only [`Allowed::check`] makes one,
/// and every GitHub request, zone and box demands one.
mod allowed {
    use super::*;

    #[derive(Debug)]
    pub(crate) struct Allowed {
        setting: Setting,
    }

    impl Allowed {
        /// Before using a mapping, durably rule out falling back to the pre-reset history.
        /// Facts and status still call the read-only `check`.
        pub(crate) fn activate(root: &Root, repo_name: &str, repo: &Path) -> std::result::Result<Option<Allowed>, String> {
            let setting = Self::check(root, repo_name, repo)?;
            if setting.is_some() {
                crate::archived_repo::reset::disarm(root, repo_name).map_err(|e| format!("cannot activate its GitHub mapping: {e:#}"))?;
            }
            Ok(setting)
        }

        pub(crate) fn check(root: &Root, repo_name: &str, repo: &Path) -> std::result::Result<Option<Allowed>, String> {
            let setting = match Setting::load(repo) {
                Ok(Some(s)) => s,
                Ok(None) => return Ok(None),
                Err(e) => {
                    let why = format!("its GitHub setting is unreadable: {e:#}");
                    log_denied(root, repo_name, &why);
                    return Err(why);
                }
            };
            if let Err(e) = setting.check() {
                let why = format!("{e:#}");
                log_denied(root, repo_name, &why);
                return Err(why);
            }
            let repos = match GithubRepos::load(root) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    let why = format!("{REPOS_FILE} is missing beside mf.toml");
                    log_denied(root, repo_name, &why);
                    return Err(why);
                }
                Err(e) => {
                    let why = format!("{REPOS_FILE} is unreadable: {e:#}");
                    log_denied(root, repo_name, &why);
                    return Err(why);
                }
            };
            match repos.get(repo_name) {
                None => {
                    let why = format!("{repo_name} is not listed in {REPOS_FILE}");
                    log_denied(root, repo_name, &why);
                    Err(why)
                }
                Some(gh) if gh != setting.repo => {
                    let why = format!("{REPOS_FILE} lists {gh} for {repo_name}, not {}", setting.repo);
                    log_denied(root, repo_name, &why);
                    Err(why)
                }
                Some(_) => {
                    clear_denied(root, repo_name);
                    Ok(Some(Allowed { setting }))
                }
            }
        }
    }

    impl std::ops::Deref for Allowed {
        type Target = Setting;
        fn deref(&self) -> &Setting {
            &self.setting
        }
    }
}

pub(crate) use allowed::Allowed;

/// The repo's GitHub setting, main's [`SETTING`].
#[derive(Debug, Default, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    /// The GitHub repo, `owner/name`.
    pub repo: String,
    /// The jobs that go there: `<workflow file stem>/<job id>`.
    #[serde(default)]
    pub jobs: Vec<String>,
    /// Branches (names under refs/heads/, `*` any run of characters) never pushed there.
    #[serde(default)]
    pub home: Vec<String>,
    /// Paths of the tree never pushed there (a file over GitHub's limit, say): each a path, all
    /// under it, `*` any run of characters. The job's log names what was left out.
    #[serde(default)]
    pub leave_out: Vec<String>,
    /// Who the pushed commits are by (author and committer), from main's config only, so a
    /// branch can't put another's address in public. Without them: microforge <mf@localhost>.
    #[serde(default)]
    pub author_name: Option<String>,
    #[serde(default)]
    pub author_email: Option<String>,
    /// Main goes there too, after it moves (mf-eh3u.5): a plain fast-forward of
    /// refs/heads/main, never a force, never another ref ([`push_main`]).
    #[serde(default)]
    pub push_main: bool,
}

impl Setting {
    /// Main's setting: None without the file.
    pub fn load(repo: &Path) -> Result<Option<Setting>> {
        match crate::git::read_blob(repo, &format!("{}:{SETTING}", crate::base::MAIN))? {
            None => Ok(None),
            Some(t) => Ok(Some(toml::from_str(&t).with_context(|| format!("{SETTING} on main"))?)),
        }
    }

    pub fn check(&self) -> Result<()> {
        if !github_repo_ok(&self.repo) {
            bail!("{SETTING}: repo must be owner/name, not {:?}", self.repo);
        }
        let plain = |s: &str| !s.trim().is_empty() && s.len() <= 200 && !s.chars().any(|c| c.is_control() || "<>\n".contains(c));
        match (&self.author_name, &self.author_email) {
            (None, None) => Ok(()),
            (Some(n), Some(e)) if plain(n) && plain(e) && e.contains('@') => Ok(()),
            _ => bail!("{SETTING}: author_name and author_email go together: a name, and an address"),
        }
    }
}

/// A workflow run as GitHub reports it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GhRun {
    pub id: u64,
    pub head_sha: String,
    pub head_branch: Option<String>,
    pub path: String,
    pub event: String,
    pub status: String,
    pub conclusion: Option<String>,
    #[serde(default)]
    pub html_url: String,
    /// 1, and more once a run is run again (by a person: mf can't).
    #[serde(default)]
    pub run_attempt: u64,
}

/// What mf asks of GitHub: a small interface, faked in the tests.
pub trait Github: Send + Sync {
    /// Pushes `commit` of the bare repo `repo` to the branch `branch`.
    fn push(&self, repo: &Path, commit: &str, branch: &str) -> Result<()>;
    /// The push runs of `branch` whose head is `sha`.
    fn runs(&self, branch: &str, sha: &str) -> Result<Vec<GhRun>>;
    fn run(&self, id: u64, limit: Duration) -> Result<GhRun>;
    /// What the run did, as text for the job's log: its jobs and their steps, and the check
    /// runs' annotations (the failed tests). A later version may add the raw logs here; whatever
    /// this gives, or fails to, never changes the verdict.
    fn report(&self, run: &GhRun) -> Result<String>;
    /// GitHub's list of run `id`'s artifacts called `name`, within `limit`.
    fn artifacts(&self, id: u64, name: &str, limit: Duration) -> Result<serde_json::Value>;
    /// The zip of artifact `id`, the whole download within `limit`.
    fn artifact_zip(&self, id: u64, limit: Duration) -> Result<Box<dyn Read>>;
    /// Deletes the branch (a git push: GitHub's API is read-only to mf). Gone already is fine.
    fn delete(&self, branch: &str) -> Result<()>;
    /// The branches under `prefix`.
    fn branches(&self, prefix: &str) -> Result<Vec<String>>;
}

/// How long mf waits for each thing before the job goes home.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// For GitHub to show the run of a pushed commit.
    pub find: Duration,
    /// For the run to start (a runner to take it).
    pub queued: Duration,
    /// For GitHub to answer at all, once it stopped.
    pub quiet: Duration,
    /// Between polls.
    pub poll: Duration,
    /// Past the job's own timeout before mf ends the run as timed out.
    pub grace: Duration,
}

pub const PATIENCE: Patience = Patience {
    find: Duration::from_secs(5 * 60),
    queued: Duration::from_secs(15 * 60),
    quiet: Duration::from_secs(10 * 60),
    poll: Duration::from_secs(15),
    grace: Duration::from_secs(5 * 60),
};

/// What a job on GitHub came to.
#[derive(Debug)]
#[cfg(test)]
pub enum Ran {
    /// Not there, or GitHub gave no verdict: the job runs at home, as if GitHub weren't.
    Home(String),
    /// GitHub's verdict; its log is in the job's log.
    Done(Outcome),
    /// Its run was stopped meanwhile.
    Stopped,
}

/// A job as the GitHub path sees it.
pub struct Ask<'a> {
    /// The bare repo.
    pub repo: &'a Path,
    pub repo_name: &'a str,
    pub sha: &'a str,
    pub git_ref: &'a str,
    pub candidate: Option<&'a str>,
    pub main: Option<&'a str>,
    pub run: u64,
    pub attempt: u32,
    /// The original spool entry, retained across restart requeues; never inherited by a new run request.
    pub lineage: Option<i64>,
    pub scheduled: bool,
    pub job: &'a PlannedJob,
    pub timeout: Duration,
    /// mf's data root (mf.db).
    pub db_root: &'a Path,
    /// For a candidate: what it was built from, and its repo's merge queue.
    pub queue: &'a Queue,
}

/// Why a job may never go to GitHub, whatever the config says.
pub fn never_there(a: &Ask) -> Option<String> {
    if !a.git_ref.starts_with("refs/heads/") {
        return Some(format!("{} is not a branch", a.git_ref));
    }
    if a.job.publish.is_some() {
        return Some("it publishes".into());
    }
    if a.scheduled {
        return Some("a scheduled run".into());
    }
    if a.candidate.is_some_and(|c| !crate::ci_spawn::queue_candidate(c)) {
        return Some("an unknown candidate ref".into());
    }
    None
}

/// `*` matches any run of characters; everything else literally.
pub(crate) fn glob(p: &str, s: &str) -> bool {
    let parts: Vec<&str> = p.split('*').collect();
    if parts.len() == 1 {
        return p == s;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !s.starts_with(first) || s.len() < first.len() + last.len() || !s.ends_with(last) {
        return false;
    }
    let mut rest = &s[first.len()..s.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--git-dir").arg(repo);
    c
}

fn git_out(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let o = git(repo).args(args).stderr(Stdio::piped()).output().context("running git")?;
    if !o.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(o.stdout)
}

/// Why this branch, or this candidate, stays home: its name, a commit saying `mf: home`, or, for
/// a candidate, the same of what went into it (`queue_inputs::kept_home`). Unreadable is home.
pub fn kept_home(a: &Ask, s: &Allowed) -> Option<String> {
    let branch = a.git_ref.strip_prefix("refs/heads/").unwrap_or(a.git_ref);
    if let Some(p) = s.home.iter().find(|p| glob(p, branch)) {
        return Some(format!("branch {branch} is kept home ({p})"));
    }
    if a.candidate.is_some()
        && let Some(why) = crate::queue_inputs::kept_home(a.repo, a.main, &s.home, a.queue)
    {
        return Some(why);
    }
    commits_kept_home(a.repo, a.sha, a.main)
}

/// The same fail-closed commit marker check for every consumer that keeps security work home.
pub(crate) fn commits_kept_home(repo: &Path, sha: &str, main: Option<&str>) -> Option<String> {
    let range = match main {
        Some(m) => format!("{m}..{sha}"),
        None => sha.to_string(),
    };
    match git_out(repo, &["log", "--format=%B%x00", &range]) {
        Ok(out) => {
            if String::from_utf8_lossy(&out).lines().any(|l| l.trim() == HOME_MARK) {
                return Some(format!("a commit says {HOME_MARK:?}"));
            }
        }
        Err(e) => return Some(format!("its commits are unreadable: {e:#}")),
    }
    None
}

/// A file of the tree as it goes to GitHub: `mode type sha`, its size (a blob's), its path.
#[derive(Debug, Clone)]
pub struct File {
    pub meta: String,
    pub size: Option<u64>,
    pub path: String,
}

/// Whether `path` is one `leave_out` names: the path itself or anything under it, `*` any run of
/// characters.
fn left_out(leave_out: &[String], path: &str) -> bool {
    leave_out.iter().any(|p| glob(p, path) || path.strip_prefix(p.trim_end_matches('/')).is_some_and(|r| r.starts_with('/')))
}

/// The commit's files as they go to GitHub, and those left out: the setting's `leave_out` (a
/// file GitHub refuses, say), and `.github/` and JOB_DIR, which mf's own replace.
pub fn files(repo: &Path, sha: &str, leave_out: &[String]) -> Result<(Vec<File>, Vec<File>)> {
    let out = git_out(repo, &["ls-tree", "-r", "-l", "-z", sha])?;
    let (mut kept, mut gone) = (vec![], vec![]);
    for e in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        // A name that isn't UTF-8 would go as another name, and two could become one (rev-github):
        // its job runs here.
        let e = std::str::from_utf8(e).map_err(|_| anyhow::anyhow!("a path in it isn't UTF-8: {:?}", String::from_utf8_lossy(e)))?;
        let Some((meta, path)) = e.split_once('\t') else { bail!("git ls-tree: {e:?}") };
        let f: Vec<&str> = meta.split_whitespace().collect();
        if f.len() != 4 {
            bail!("git ls-tree: {e:?}");
        }
        let file = File { meta: f[..3].join(" "), size: f[3].parse().ok(), path: path.to_string() };
        let mine = [".github", JOB_DIR].iter().any(|d| path.strip_prefix(d).is_some_and(|r| r.starts_with('/')));
        if mine {
            continue;
        }
        if left_out(leave_out, path) { gone.push(file) } else { kept.push(file) }
    }
    Ok((kept, gone))
}

/// The first blob over BLOB_MAX of `files`, as (path, size).
pub fn too_big(files: &[File]) -> Option<(String, u64)> {
    files.iter().find(|f| f.meta.split(' ').nth(1) == Some("blob") && f.size.is_some_and(|n| n > BLOB_MAX)).map(|f| (f.path.clone(), f.size.unwrap_or(0)))
}

/// The job's env on GitHub: only these, never the profile's. All of it is public: MF_REF is the
/// throwaway branch, not the tested one (a branch's name may say what it fixes, or whose it is).
pub fn job_env(a: &Ask, branch: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("MF_SHA".into(), a.sha.into());
    env.insert("MF_REF".into(), format!("refs/heads/{branch}"));
    env.insert("MF_JOB".into(), a.job.id.clone());
    if a.candidate.is_some_and(|c| crate::ci_spawn::queue_candidate(c) && crate::ci::candidate_is(a.repo, c, a.sha)) {
        env.insert("MF_QUEUE_CANDIDATE".into(), "1".into());
    }
    if let Some(m) = a.main {
        env.insert("MF_BASE".into(), m.into());
    }
    env
}

fn hash_blob(repo: &Path, bytes: &[u8]) -> Result<String> {
    let mut ch = git(repo).args(["hash-object", "-w", "--stdin"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running git hash-object")?;
    ch.stdin.take().context("git's stdin")?.write_all(bytes)?;
    let o = ch.wait_with_output()?;
    if !o.status.success() {
        bail!("git hash-object: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// A tree of `files` (and `extra`, `mode type sha` and path), built in a scratch index.
fn write_tree(repo: &Path, files: &[File], extra: &[(String, String)]) -> Result<String> {
    let dir = tempfile::tempdir()?;
    let index = dir.path().join("index");
    let mut input = Vec::new();
    for (meta, path) in files.iter().map(|f| (&f.meta, &f.path)).chain(extra.iter().map(|(m, p)| (m, p))) {
        input.extend_from_slice(format!("{meta}\t{path}").as_bytes());
        input.push(0);
    }
    let mut ch = git(repo).args(["update-index", "-z", "--index-info"]).env("GIT_INDEX_FILE", &index).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("running git update-index")?;
    ch.stdin.take().context("git's stdin")?.write_all(&input)?;
    let o = ch.wait_with_output()?;
    if !o.status.success() {
        bail!("git update-index: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    let o = git(repo).arg("write-tree").env("GIT_INDEX_FILE", &index).output().context("running git write-tree")?;
    if !o.status.success() {
        bail!("git write-tree: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The commit mf pushes: `sha`'s tree with `.github/` replaced by the wrapper, and the job's
/// files in JOB_DIR; no parents. Everything in it is public, so nothing names the tested branch,
/// its commits' messages or authors: its author is microforge, its date 1970, its message the
/// repo, run, job and sha.
pub fn make_commit(a: &Ask, files: &[File], wrapper: &str, nonce: &str, by: (&str, &str)) -> Result<String> {
    let repo = a.repo;
    let wf = hash_blob(repo, wrapper.as_bytes())?;
    let env = job_env(a, &branch_name(a, nonce));
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let mut script = String::new();
    for (k, v) in &env {
        script.push_str(&format!("export {k}={}\n", q(v)));
    }
    let body = crate::workflow::script(a.job);
    // The script's own `#!` line and `set` come first; the env right after.
    let (head, rest) = body.split_once("set -eo pipefail\n").unwrap_or(("", &body));
    let run_sh = format!("{head}set -eo pipefail\n{script}{rest}");
    let job_json = serde_json::json!({
        "repo": a.repo_name, "sha": a.sha, "run": a.run,
        "job": a.job.id, "attempt": a.attempt, "nonce": nonce, "env": env,
    });
    let jb = hash_blob(repo, format!("{job_json:#}\n").as_bytes())?;
    let rb = hash_blob(repo, run_sh.as_bytes())?;
    let tree = write_tree(
        repo,
        files,
        &[
            (format!("100644 blob {wf}"), WORKFLOW_PATH.into()),
            (format!("100644 blob {jb}"), format!("{JOB_DIR}/job.json")),
            (format!("100755 blob {rb}"), format!("{JOB_DIR}/run.sh")),
        ],
    )?;
    let msg = format!("mf: {} run {} job {} of {}\n", a.repo_name, a.run, a.job.id, a.sha);
    let o = git(repo)
        .args(["commit-tree", &tree, "-m", &msg])
        .env("GIT_AUTHOR_NAME", by.0)
        .env("GIT_AUTHOR_EMAIL", by.1)
        .env("GIT_COMMITTER_NAME", by.0)
        .env("GIT_COMMITTER_EMAIL", by.1)
        .env("GIT_AUTHOR_DATE", "@0 +0000")
        .env("GIT_COMMITTER_DATE", "@0 +0000")
        .output()
        .context("running git commit-tree")?;
    if !o.status.success() {
        bail!("git commit-tree: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The throwaway branch: `mf/<repo>/<run>/<job>-<attempt>-<nonce>`.
pub fn branch_name(a: &Ask, nonce: &str) -> String {
    let slug: String = a.job.id.chars().map(|c| if c.is_ascii_alphanumeric() || "-_/".contains(c) { c } else { '-' }).collect();
    format!("{}{}/{slug}-{}-{nonce}", prefix(a.repo_name), a.run, a.attempt)
}

/// Every throwaway branch of `repo_name` is under this.
pub fn prefix(repo_name: &str) -> String {
    format!("mf/{repo_name}/")
}

/// Whether `r` is the run of the commit mf pushed to `branch`, of the wrapper: nothing else is.
pub fn is_ours(r: &GhRun, branch: &str, commit: &str) -> bool {
    r.event == "push" && r.head_sha == commit && r.head_branch.as_deref() == Some(branch) && r.path == WORKFLOW_PATH
}

/// GitHub's log as one of mf's: timestamps and terminal escapes gone, control characters dropped,
/// at most LOG_MAX (its end).
pub fn clean_log(raw: &[u8]) -> String {
    let (raw, cut) = if raw.len() > LOG_MAX { (&raw[raw.len() - LOG_MAX..], raw.len()) } else { (raw, 0) };
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    if cut > 0 {
        out.push_str(&format!("microforge: GitHub's log was {cut} bytes: only its last {LOG_MAX} are kept\n"));
    }
    for line in text.split('\n') {
        // `2026-12-24T10:00:00.1234567Z text`: GitHub's own stamp on every line.
        let line = match line.split_once(' ') {
            Some((t, rest)) if t.len() >= 20 && t.ends_with('Z') && t.as_bytes()[4] == b'-' && t.as_bytes()[10] == b'T' => rest,
            _ => line,
        };
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                // ESC [ ... final byte (a CSI sequence), else just the ESC.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for d in chars.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                }
                continue;
            }
            if c == '\t' || !c.is_control() {
                out.push(c);
            }
        }
        out.push('\n');
    }
    if out.ends_with("\n\n") {
        out.pop();
    }
    out
}

// --- mf.db: what each job on GitHub is at, so a restarted mf picks its run up again ---

/// A job's row: its branch, the commit pushed, GitHub's run, and where it is.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub branch: String,
    pub commit: String,
    pub run_id: Option<u64>,
    /// pushing | pushed | home | done | stopped; terminal_left (GitHub ended, delete still due),
    /// swept, adopted (another row waits for its run now).
    pub state: String,
    pub pushed_at: i64,
    pub started_at: Option<i64>,
    /// done: "pass", "fail" or "timeout".
    pub result: Option<String>,
    pub why: Option<String>,
}

pub fn db(root: &Path) -> Result<Connection> {
    let c = crate::store::open(root)?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS github_jobs (
            repo       TEXT NOT NULL,
            run        INTEGER NOT NULL,
            job        TEXT NOT NULL,
            attempt    INTEGER NOT NULL,
            sha        TEXT NOT NULL,
            branch     TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            run_id     INTEGER,
            state      TEXT NOT NULL,
            pushed_at  INTEGER NOT NULL,
            started_at INTEGER,
            result     TEXT,
            why        TEXT,
            PRIMARY KEY (repo, run, job, attempt)
         );",
    )?;
    // Rows written before these were recorded cannot be matched to a restart or destination.
    for col in ["git_ref TEXT", "github_repo TEXT", "lineage INTEGER"] {
        match c.execute_batch(&format!("ALTER TABLE github_jobs ADD COLUMN {col}")) {
            Err(e) if !e.to_string().contains("duplicate column name") => return Err(e.into()),
            _ => {}
        }
    }
    Ok(c)
}

fn key(a: &Ask) -> (String, i64, String, i64) {
    (a.repo_name.to_string(), a.run as i64, a.job.id.clone(), a.attempt as i64)
}

#[cfg(test)]
pub fn row(c: &Connection, a: &Ask) -> Result<Option<Row>> {
    let (r, n, j, t) = key(a);
    Ok(c.query_row(
        "SELECT branch, commit_sha, run_id, state, pushed_at, started_at, result, why FROM github_jobs WHERE repo = ?1 AND run = ?2 AND job = ?3 AND attempt = ?4 AND sha = ?5",
        rusqlite::params![r, n, j, t, a.sha],
        |x| Ok(Row { branch: x.get(0)?, commit: x.get(1)?, run_id: x.get::<_, Option<i64>>(2)?.map(|v| v as u64), state: x.get(3)?, pushed_at: x.get(4)?, started_at: x.get(5)?, result: x.get(6)?, why: x.get(7)? }),
    )
    .optional()?)
}

pub fn put(c: &Connection, a: &Ask, r: &Row, github: &str) -> Result<()> {
    let (repo, n, j, t) = key(a);
    c.execute(
        "INSERT OR REPLACE INTO github_jobs (repo, run, job, attempt, sha, branch, commit_sha, run_id, state, pushed_at, started_at, result, why, git_ref, github_repo, lineage) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        rusqlite::params![repo, n, j, t, a.sha, r.branch, r.commit, r.run_id.map(|v| v as i64), r.state, r.pushed_at, r.started_at, r.result, r.why, a.git_ref, github, a.lineage],
    )?;
    Ok(())
}

/// The branches of jobs still going (pushing or pushed): the sweep leaves them.
#[cfg(test)]
fn live_branches(c: &Connection, repo_name: &str) -> Result<Vec<String>> {
    let mut st = c.prepare("SELECT branch FROM github_jobs WHERE repo = ?1 AND state IN ('pushing', 'pushed')")?;
    let v = st.query_map([repo_name], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(v)
}

/// Deletes the throwaway branches of `repo_name` no job of this mf still has (left by a crash, or
/// a delete that failed). Returns how many it deleted.
#[cfg(test)]
pub fn sweep(gh: &dyn Github, c: &Connection, repo_name: &str) -> Result<usize> {
    let live = live_branches(c, repo_name)?;
    let mut n = 0;
    for b in gh.branches(&prefix(repo_name))? {
        if !live.contains(&b) && gh.delete(&b).is_ok() {
            n += 1;
        }
    }
    Ok(n)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn say(log: &Path, text: &str) {
    if let Err(e) = crate::ci_worker::append_log(log, text.as_bytes()) {
        eprintln!("mf ci: writing {}: {e:#}", log.display());
    }
}

/// mf's side, before anything leaves it (mf-200p): whether the job stays home (Err, why), and
/// otherwise its throwaway branch and the commit built for it, in `a.repo`. `say` is the job's log.
pub fn prepare(a: &Ask, setting: &Allowed, say: &dyn Fn(&str)) -> std::result::Result<(String, String), String> {
    if let Some(why) = kept_home(a, setting) {
        return Err(why);
    }
    let (kept, gone) = files(a.repo, a.sha, &setting.leave_out).map_err(|e| format!("reading its tree: {e:#}"))?;
    if let Some((path, n)) = too_big(&kept) {
        return Err(format!("{path} is {n} bytes, over GitHub's {BLOB_MAX}"));
    }
    if !gone.is_empty() {
        // The verdict is the tested commit's: say what of it GitHub never had.
        let mut t = format!("microforge: left out of the tree on GitHub (leave_out), though {} has them:\n", &a.sha[..12.min(a.sha.len())]);
        for f in &gone {
            t.push_str(&format!("  {}{}\n", f.path, f.size.map(|n| format!(" ({n} bytes)")).unwrap_or_default()));
        }
        say(&t);
    }
    let wrapper = match crate::git::read_blob(a.repo, &format!("{}:{WRAPPER}", crate::base::MAIN)) {
        Ok(Some(w)) => w,
        Ok(None) => return Err(format!("main has no {WRAPPER}")),
        Err(e) => return Err(format!("reading main's {WRAPPER}: {e:#}")),
    };
    let nonce = hex::encode(rand::random::<[u8; 4]>());
    let by = match (&setting.author_name, &setting.author_email) {
        (Some(n), Some(e)) => (n.as_str(), e.as_str()),
        _ => ("microforge", "mf@localhost"),
    };
    let commit = make_commit(a, &kept, &wrapper, &nonce, by).map_err(|e| format!("making its commit: {e:#}"))?;
    Ok((branch_name(a, &nonce), commit))
}

/// The box's logic run in mf's own process, for the tests only: mf itself never reaches GitHub,
/// its GitHub box does (`try_job`). `stop`: whether its run was stopped meanwhile.
#[cfg(test)]
pub fn run_job(gh: &dyn Github, a: &Ask, log: &Path, stop: &dyn Fn() -> bool, p: Patience) -> Ran {
    let root = Root::new(a.db_root);
    let setting = match Allowed::check(&root, a.repo_name, a.repo) {
        Ok(Some(s)) => s,
        Ok(None) => return Ran::Home("the repo sends nothing to GitHub".into()),
        Err(why) => {
            say(log, &format!("microforge: runs here, not on GitHub: {why}\n"));
            return Ran::Home(why);
        }
    };
    if !setting.jobs.iter().any(|j| j == &a.job.id) {
        return Ran::Home("not one of the repo's GitHub jobs".into());
    }
    // Only for a job its repo asks to send: say why it runs here.
    let home = |why: String| {
        say(log, &format!("microforge: runs here, not on GitHub: {why}\n"));
        Ran::Home(why)
    };
    if let Err(e) = setting.check() {
        return home(format!("{e:#}"));
    }
    if let Some(why) = never_there(a) {
        return home(why);
    }
    let c = match db(a.db_root) {
        Ok(c) => c,
        Err(e) => return home(format!("mf.db: {e:#}")),
    };
    let mut r = match row(&c, a) {
        Ok(Some(r)) => r,
        Ok(None) => match prepare(a, &setting, &|t| say(log, t)) {
            Ok((branch, commit)) => Row { branch, commit, run_id: None, state: "pushing".into(), pushed_at: now(), started_at: None, result: None, why: None },
            Err(why) => return home(why),
        },
        Err(e) => return home(format!("mf.db: {e:#}")),
    };
    match r.state.as_str() {
        "home" => return home(r.why.clone().unwrap_or_else(|| "it went home before".into())),
        "stopped" => return Ran::Stopped,
        "done" => return Ran::Done(r.result.as_deref().and_then(Verdict::from_word).unwrap_or(Verdict::Fail).outcome()),
        _ => {}
    }
    let save = |r: &Row| {
        if let Err(e) = put(&c, a, r, &setting.repo) {
            eprintln!("mf ci: {}: job {}: recording its GitHub run: {e:#}", a.repo_name, a.job.id);
        }
    };
    match drive(gh, a.repo, &mut r, &setting.repo, a.timeout, p, &|t| say(log, t), stop, &save) {
        Drove::Home(why) => home(why),
        Drove::Done(v) => Ran::Done(v.outcome()),
        Drove::Stopped => Ran::Stopped,
    }
}

/// GitHub's verdict on a run of mf's commit, the job's: pass, fail or timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    Timeout,
}

impl Verdict {
    pub fn word(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "fail",
            Verdict::Timeout => "timeout",
        }
    }

    pub fn from_word(w: &str) -> Option<Verdict> {
        [Verdict::Pass, Verdict::Fail, Verdict::Timeout].into_iter().find(|v| v.word() == w)
    }

    pub fn outcome(self) -> Outcome {
        match self {
            Verdict::Pass => Outcome::Exited(0),
            Verdict::Fail => Outcome::Exited(1),
            Verdict::Timeout => Outcome::TimedOut,
        }
    }
}

/// Whether the run has ended, and as what: None while it hasn't; Some(Ok) its verdict; Some(Err)
/// an end that is no verdict (cancelled, skipped: the job goes home). One function, so that a
/// webhook's "run completed" can be judged as the poll judges it.
pub fn verdict(x: &GhRun) -> Option<std::result::Result<Verdict, String>> {
    if x.status != "completed" {
        return None;
    }
    Some(match x.conclusion.as_deref() {
        Some("success") => Ok(Verdict::Pass),
        Some("failure") => Ok(Verdict::Fail),
        Some("timed_out") => Ok(Verdict::Timeout),
        other => Err(format!("its run ended {}", other.unwrap_or("with no conclusion"))),
    })
}

/// How driving a run on GitHub ended.
#[derive(Debug)]
pub enum Drove {
    Home(String),
    Done(Verdict),
    Stopped,
}

/// Pushes `r.commit` (of the bare repo `repo`) to `r.branch` unless it's pushed already, waits for
/// its run, writes its report with `say`, and deletes the branch. `save` records each step of `r`.
/// Shared by mf (in-process) and the GitHub box (`mf ci github-box`).
#[allow(clippy::too_many_arguments)]
pub fn drive(gh: &dyn Github, repo: &Path, r: &mut Row, gh_repo: &str, timeout: Duration, p: Patience, say: &dyn Fn(&str), stop: &dyn Fn() -> bool, save: &dyn Fn(&Row)) -> Drove {
    // A failed waiter (including a failed push whose remote answer may have been lost) does
    // not prove the GitHub run ended. Only a matching completed run authorizes deletion.
    let end_home = |r: &mut Row, why: String| {
        r.state = "home".into();
        r.why = Some(why.clone());
        save(r);
        say(&format!("microforge: GitHub gave no verdict ({why}): the job runs here\n"));
        Drove::Home(why)
    };
    if r.state == "pushing" {
        save(r);
        say(&format!("microforge: pushing to GitHub {gh_repo} branch {} (commit {})\n", r.branch, r.commit));
        if let Err(e) = gh.push(repo, &r.commit, &r.branch) {
            return end_home(r, format!("the push failed: {e:#}"));
        }
        r.state = "pushed".into();
        r.pushed_at = now();
        save(r);
    } else {
        say(&format!("microforge: picking up GitHub branch {} again\n", r.branch));
    }
    let mut failing: Option<Instant> = None;
    // A failing call: fine until GitHub has been quiet for `p.quiet`.
    let failed = |failing: &mut Option<Instant>, e: anyhow::Error| -> Option<String> {
        let since = *failing.get_or_insert_with(Instant::now);
        if since.elapsed() >= p.quiet { Some(format!("GitHub didn't answer for {}s: {e:#}", p.quiet.as_secs())) } else { None }
    };
    loop {
        if stop() {
            r.state = "stopped".into();
            save(r);
            return Drove::Stopped;
        }
        let waited = (now() - r.pushed_at).max(0) as u64;
        let seen = match r.run_id {
            None => match gh.runs(&r.branch, &r.commit) {
                Ok(v) => {
                    failing = None;
                    let mut ours = v.into_iter().filter(|x| is_ours(x, &r.branch, &r.commit));
                    let found = ours.next();
                    if ours.next().is_some() {
                        return end_home(r, "more than one GitHub run matches mf's push".into());
                    }
                    match found {
                        Some(x) => {
                            r.run_id = Some(x.id);
                            save(r);
                            say(&format!("microforge: GitHub run {}\n", if x.html_url.is_empty() { x.id.to_string() } else { x.html_url.clone() }));
                            Some(x)
                        }
                        None if waited >= p.find.as_secs() => return end_home(r, format!("no run of it on GitHub after {waited}s")),
                        None => None,
                    }
                }
                Err(e) => match failed(&mut failing, e) {
                    Some(why) => return end_home(r, why),
                    None => None,
                },
            },
            Some(id) => match gh.run(id, Duration::from_secs(60)) {
                Ok(x) if x.id != id || !is_ours(&x, &r.branch, &r.commit) => return end_home(r, format!("GitHub's run {id} is not of mf's commit")),
                Ok(x) => {
                    failing = None;
                    Some(x)
                }
                Err(e) => match failed(&mut failing, e) {
                    Some(why) => return end_home(r, why),
                    None => None,
                },
            },
        };
        if let Some(x) = seen {
            match verdict(&x) {
                Some(Err(why)) => {
                    delete_completed_branch(gh, &r.branch, say);
                    return end_home(r, why);
                }
                Some(Ok(v)) => {
                    say(&format!("microforge: ran on GitHub ({gh_repo}), {}: {}\n", v.word(), run_link(&x)));
                    // The verdict is the run's conclusion: its report is for people, and a report
                    // GitHub won't give leaves the verdict as it is.
                    match report_with_retries(gh, &x, p) {
                        Ok(text) => say(&clean_log(text.as_bytes())),
                        Err(e) => say(&format!("microforge: GitHub's report of the run is unreadable ({e:#}); see {}\n", run_link(&x))),
                    }
                    delete_completed_branch(gh, &r.branch, say);
                    r.state = "done".into();
                    r.result = Some(v.word().into());
                    save(r);
                    return Drove::Done(v);
                }
                None if x.status == "in_progress" => {
                    crate::ci_spawn::box_started_now();
                    let t = *r.started_at.get_or_insert_with(now);
                    save(r);
                    if (now() - t).max(0) as u64 > (timeout + p.grace).as_secs() {
                        r.state = "done".into();
                        r.result = Some("timeout".into());
                        save(r);
                        say(&format!("microforge: its GitHub run went past the job's time; mf no longer waits for it: {}\n", run_link(&x)));
                        return Drove::Done(Verdict::Timeout);
                    }
                }
                // queued, waiting, requested, pending: no runner has it yet.
                None if r.started_at.is_none() && waited >= p.queued.as_secs() => return end_home(r, format!("no GitHub runner took it in {waited}s")),
                None => {}
            }
        }
        std::thread::sleep(p.poll);
    }
}

fn delete_completed_branch(gh: &dyn Github, branch: &str, say: &dyn Fn(&str)) {
    if let Err(e) = gh.delete(branch) {
        say(&format!("microforge: could not delete GitHub branch {branch}: {e:#}\n"));
    }
}

/// The ref the bundle mf hands the GitHub box holds its commit under.
pub const BUNDLE_REF: &str = "refs/mf-github/commit";
/// The most of a box's result.json mf reads: past it, the job goes home.
pub const RESULT_MAX: u64 = 64 << 10;
/// The request's own limit, for the box.
const REQUEST_MAX: u64 = 1 << 20;

/// What mf hands the GitHub box (`req.json`, beside the bundle). The box checks all of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BoxRequest {
    /// The GitHub repo, `owner/name`.
    pub repo: String,
    /// The throwaway branch, `mf/...`.
    pub branch: String,
    /// The commit to push: no parents, in the bundle under BUNDLE_REF.
    pub commit: String,
    /// The bundle's file, relative to the request's directory; none for a `pickup`.
    pub bundle: String,
    /// The job's own time.
    pub timeout_s: u64,
    /// mf's throwaway branches of this repo are under this; the box deletes those of them that
    /// are neither its own nor `live` (left by a crash).
    #[serde(default)]
    pub sweep_prefix: Option<String>,
    #[serde(default)]
    pub live: Vec<String>,
    /// Branches a box of an earlier mf left (mf restarted under it): deleted before the push.
    /// mf's own boxes are given these, never a prefix to sweep, which would race a box beside it.
    #[serde(default)]
    pub delete: Vec<String>,
    /// A push of main (mf-eh3u.5) instead of a job: `branch` is "main", `commit` main's head with
    /// all its history in the bundle, pushed without force; no run, no deletes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub main: bool,
    /// `commit` was sent to `branch` by a box of an earlier mf (mf-64mb): push nothing, wait for
    /// that run, and delete the branch after it as ever.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pickup: bool,
    /// On pickup, the already-observed GitHub run, if mf learned it before restarting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_run: Option<u64>,
}

/// What the box hands back (`result.json`): data to mf, which takes a verdict from it only for
/// the commit and branch it gave.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BoxResult {
    pub commit: String,
    pub branch: String,
    pub run_id: Option<u64>,
    /// pass, fail, timeout; or home (no verdict: `why`).
    pub conclusion: String,
    #[serde(default)]
    pub why: Option<String>,
    /// The branches the box deleted, its own and leftovers, as GitHub took each delete: mf marks
    /// those only (rev-github), and the others stay for the next box to delete.
    #[serde(default)]
    pub deleted: Vec<String>,
    /// A matching GitHub run was observed completed, even when the delete failed.
    #[serde(default)]
    pub terminal: bool,
    /// What came of the run's `$MF_OUT` artifact (mf-x4dd): none if the run had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out: Option<OutSaid>,
}

/// A Github that records the branches it deleted (`github_box`'s, for its result).
struct Deleting<'a> {
    gh: &'a dyn Github,
    deleted: std::sync::Mutex<Vec<String>>,
    own: &'a str,
    terminal: std::sync::atomic::AtomicBool,
}

impl Github for Deleting<'_> {
    fn push(&self, repo: &Path, commit: &str, branch: &str) -> Result<()> {
        self.gh.push(repo, commit, branch)
    }
    fn runs(&self, branch: &str, sha: &str) -> Result<Vec<GhRun>> {
        self.gh.runs(branch, sha)
    }
    fn run(&self, id: u64, limit: Duration) -> Result<GhRun> {
        self.gh.run(id, limit)
    }
    fn report(&self, run: &GhRun) -> Result<String> {
        self.gh.report(run)
    }
    fn artifacts(&self, id: u64, name: &str, limit: Duration) -> Result<serde_json::Value> {
        self.gh.artifacts(id, name, limit)
    }
    fn artifact_zip(&self, id: u64, limit: Duration) -> Result<Box<dyn Read>> {
        self.gh.artifact_zip(id, limit)
    }
    fn delete(&self, branch: &str) -> Result<()> {
        // drive() is the only caller for the box's own branch, and only after completion.
        if branch == self.own {
            self.terminal.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.gh.delete(branch)?;
        let mut d = self.deleted.lock().unwrap_or_else(|e| e.into_inner());
        if !d.iter().any(|b| b == branch) {
            d.push(branch.to_string());
        }
        Ok(())
    }
    fn branches(&self, prefix: &str) -> Result<Vec<String>> {
        self.gh.branches(prefix)
    }
}

fn branch_ok(b: &str) -> bool {
    b.starts_with("mf/") && b.len() <= 200 && !b.contains("..") && !b.ends_with('/') && !b.contains("//") && b.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

/// A full commit id, sha1's or sha256's, in lowercase.
fn sha_ok(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// The object format of a full commit id (`sha_ok`): the GitHub box's repos take it, as git
/// neither fetches nor pushes between two formats.
fn object_format(id: &str) -> &'static str {
    if id.len() == 64 { "sha256" } else { "sha1" }
}

/// `git init --bare` in `format`.
fn init_bare(repo: &Path, format: &str) -> Result<()> {
    let o = Command::new("git").args(["init", "--quiet", "--bare", &format!("--object-format={format}")]).arg(repo).output().context("running git init")?;
    if !o.status.success() {
        bail!("git init: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(())
}

/// What mf says when GitHub refuses main as no fast-forward, before git's own words (only the first
/// 500 characters of a box's why are kept).
pub(crate) const MAINS_PARTED: &str = "GitHub's main has commits that mf's main lacks, so nothing was pushed (mf never forces). Bring them into mf's main through an agent/ branch and review, or have the GitHub repository's owner reset its main to a commit of mf's main.";

impl BoxRequest {
    pub fn check(&self) -> Result<()> {
        Setting { repo: self.repo.clone(), ..Default::default() }.check()?;
        if !sha_ok(&self.commit) {
            bail!("commit {:?} is not a sha", self.commit);
        }
        self.check_source()?;
        if self.timeout_s == 0 || self.timeout_s > 24 * 3600 {
            bail!("timeout_s {} is out of range", self.timeout_s);
        }
        if self.main {
            if self.branch != "main" || self.sweep_prefix.is_some() || !self.live.is_empty() || !self.delete.is_empty() {
                bail!("a push of main pushes main alone, and deletes nothing");
            }
            return Ok(());
        }
        if !branch_ok(&self.branch) {
            bail!("branch {:?} is not one of mf's", self.branch);
        }
        if let Some(px) = &self.sweep_prefix {
            if !(branch_ok(px.trim_end_matches('/')) && px.ends_with('/') && px.matches('/').count() >= 2) {
                bail!("sweep_prefix {px:?} is not one of mf's");
            }
            if !self.branch.starts_with(px.as_str()) {
                bail!("branch {} is not under sweep_prefix {px}", self.branch);
            }
        }
        if self.delete.len() > 100 {
            bail!("{} branches to delete: at most 100", self.delete.len());
        }
        if let Some(b) = self.delete.iter().find(|b| !branch_ok(b) || **b == self.branch) {
            bail!("branch to delete {b:?} is not a leftover of mf's");
        }
        Ok(())
    }

    fn check_source(&self) -> Result<()> {
        if self.known_run.is_some_and(|id| !self.pickup || id == 0) {
            bail!("only a pickup can name an existing run");
        }
        if self.pickup {
            if self.main || !self.bundle.is_empty() || self.sweep_prefix.is_some() {
                bail!("a pickup waits for one job's run: no push of main, no bundle, no sweep");
            }
        } else if self.bundle.is_empty() || self.bundle.contains('/') || self.bundle.starts_with('.') {
            bail!("bundle {:?} must be a file beside the request", self.bundle);
        }
        Ok(())
    }
}

/// mf's side of the box (mf-200p): decides as `prepare` does and, for a job that goes, writes
/// the bundle and `req.json` into `dir`. Err(why) inside: it stays home.
pub fn write_request(a: &Ask, setting: &Allowed, live: &[String], dir: &Path, say: &dyn Fn(&str)) -> Result<std::result::Result<BoxRequest, String>> {
    write_request_with(a, setting, Some(live), &[], dir, say)
}

/// The bundle of `commit` alone, under BUNDLE_REF, at `to`. A bundle needs a ref, and one in mf's
/// own repo would be one ref for every job preparing at once (rev-github: two jobs' bundles swapped)
/// and seen by its clients: so the ref is in a repo of this bundle's own, which borrows `repo`'s
/// objects (alternates) and goes with it.
fn write_bundle(repo: &Path, commit: &str, to: &Path) -> Result<()> {
    let objects = std::fs::canonicalize(repo.join("objects")).with_context(|| format!("{}: its objects", repo.display()))?;
    let tmp = tempfile::Builder::new().prefix("mf-github-bundle-").tempdir()?;
    let own = tmp.path().join("repo.git");
    let format = git_out(repo, &["rev-parse", "--show-object-format"])?;
    init_bare(&own, String::from_utf8_lossy(&format).trim())?;
    std::fs::write(own.join("objects/info/alternates"), format!("{}\n", objects.display()))?;
    git_out(&own, &["update-ref", BUNDLE_REF, commit])?;
    git_out(&own, &["bundle", "create", "--quiet", &to.to_string_lossy(), BUNDLE_REF])?;
    Ok(())
}

/// `write_request`: `sweep`, the live branches of a prefix sweep (a trial's), or None for none;
/// `delete`, the leftovers the box deletes.
pub fn write_request_with(a: &Ask, setting: &Allowed, sweep: Option<&[String]>, delete: &[String], dir: &Path, say: &dyn Fn(&str)) -> Result<std::result::Result<BoxRequest, String>> {
    if let Err(e) = setting.check() {
        return Ok(Err(format!("{e:#}")));
    }
    if let Some(why) = never_there(a) {
        return Ok(Err(why));
    }
    let (branch, commit) = match prepare(a, setting, say) {
        Ok(x) => x,
        Err(why) => return Ok(Err(why)),
    };
    std::fs::create_dir_all(dir)?;
    let bundle = "commit.bundle";
    write_bundle(a.repo, &commit, &dir.join(bundle)).context("writing its bundle")?;
    let req = BoxRequest {
        repo: setting.repo.clone(),
        branch,
        commit,
        bundle: bundle.into(),
        timeout_s: a.timeout.as_secs().max(1),
        sweep_prefix: sweep.map(|_| prefix(a.repo_name)),
        live: sweep.unwrap_or_default().to_vec(),
        delete: delete.to_vec(),
        main: false,
        pickup: false,
        known_run: None,
    };
    save_request(&req, dir)?;
    Ok(Ok(req))
}

/// Checks `req` and writes it as `dir`'s req.json.
fn save_request(req: &BoxRequest, dir: &Path) -> Result<()> {
    req.check()?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(".req.json");
    std::fs::write(&tmp, format!("{:#}\n", serde_json::to_value(req)?))?;
    std::fs::rename(&tmp, dir.join("req.json"))?;
    Ok(())
}

/// The box's result as mf takes it: a verdict only from a small, well-formed result of the commit
/// and branch mf gave; anything else is Err(why), and the job goes home.
#[cfg(test)]
pub fn read_result(path: &Path, req: &BoxRequest) -> std::result::Result<Verdict, String> {
    read_box_result(path, req)?.verdict
}

/// What mf takes from a box's result.
#[derive(Debug)]
pub struct BoxRead {
    /// Its verdict, or why none.
    pub verdict: std::result::Result<Verdict, String>,
    pub run_id: Option<u64>,
    pub terminal: bool,
    /// The branches it deleted.
    pub deleted: Vec<String>,
    pub out: Option<OutSaid>,
}

/// The box's result of `req`. Err: no result of this request, so nothing is known deleted.
pub fn read_box_result(path: &Path, req: &BoxRequest) -> std::result::Result<BoxRead, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("no result from the GitHub box: {e}"))?;
    let mut text = String::new();
    f.take(RESULT_MAX + 1).read_to_string(&mut text).map_err(|e| format!("its result is unreadable: {e}"))?;
    if text.len() as u64 > RESULT_MAX {
        return Err(format!("its result is over {RESULT_MAX} bytes"));
    }
    let r: BoxResult = serde_json::from_str(&text).map_err(|e| format!("its result is malformed: {e}"))?;
    if r.commit != req.commit || r.branch != req.branch {
        return Err(format!("its result is of another commit or branch ({} on {})", r.commit, r.branch));
    }
    if let (Some(expected), Some(actual)) = (req.known_run, r.run_id)
        && expected != actual
    {
        return Err("its result is of another GitHub run".into());
    }
    let v = match Verdict::from_word(&r.conclusion) {
        Some(v) if r.run_id.is_some() && (r.terminal || matches!(v, Verdict::Timeout)) => Ok(v),
        Some(_) => Err("its result does not establish GitHub's verdict".into()),
        None if r.conclusion == "home" => Err(r.why.unwrap_or_else(|| "GitHub gave no verdict".into()).chars().take(500).collect()),
        None => Err(format!("its result's conclusion {:?} is none of mf's", r.conclusion.chars().take(40).collect::<String>())),
    };
    Ok(BoxRead { verdict: v, run_id: r.run_id, terminal: r.terminal && r.run_id.is_some(), deleted: r.deleted, out: r.out })
}

/// The GitHub box's program (`mf ci github-box`): reads `req`, pushes its commit, waits for the
/// run, prints the report (the job's log) on stdout, deletes the branch, sweeps the leftovers, and
/// writes `out`. Its own errors (a bad request or bundle) are Err, and write no result.
pub fn github_box(gh: &dyn Github, req_path: &Path, out: &Path, p: Patience) -> Result<BoxResult> {
    let began = Instant::now();
    let mut text = String::new();
    std::fs::File::open(req_path).with_context(|| format!("reading {}", req_path.display()))?.take(REQUEST_MAX).read_to_string(&mut text)?;
    let req: BoxRequest = serde_json::from_str(&text).context("the request")?;
    req.check()?;
    let dir = req_path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("r.git");
    init_bare(&repo, object_format(&req.commit))?;
    if !req.pickup {
        let bundle = dir.join(&req.bundle);
        git_out(&repo, &["fetch", "--quiet", "--no-tags", "--no-auto-maintenance", &bundle.to_string_lossy(), &format!("{BUNDLE_REF}:{BUNDLE_REF}")]).context("reading the bundle")?;
        let got = String::from_utf8_lossy(&git_out(&repo, &["rev-parse", BUNDLE_REF])?).trim().to_string();
        if got != req.commit {
            bail!("the bundle holds {got}, not {}", req.commit);
        }
    }
    if req.main {
        // mf-eh3u.5: `<sha>:refs/heads/main`, no `+`, no --force: git refuses what isn't a
        // fast-forward, and its words are the why, after mf's plain ones for that.
        let (conclusion, why) = match gh.push(&repo, &req.commit, "main") {
            Ok(()) => ("pushed".to_string(), None),
            Err(e) => {
                let e = format!("{e:#}");
                let parted = e.contains("(non-fast-forward)") || e.contains("(fetch first)");
                ("home".to_string(), Some(if parted { format!("{MAINS_PARTED} git said: {e}") } else { e }))
            }
        };
        let res = BoxResult { commit: req.commit.clone(), branch: req.branch.clone(), run_id: None, conclusion, why, deleted: vec![], terminal: false, out: None };
        write_result(out, &res)?;
        return Ok(res);
    }
    // Only a commit without history ever leaves (mf-200p): checked here too. A pickup sends none.
    if !req.pickup {
        let head = git_out(&repo, &["cat-file", "commit", &req.commit])?;
        if String::from_utf8_lossy(&head).lines().take_while(|l| !l.is_empty()).any(|l| l.starts_with("parent ")) {
            bail!("commit {} has parents: mf pushes none", req.commit);
        }
    }
    let say = |t: &str| {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(t.as_bytes());
        let _ = o.flush();
    };
    let gh = &Deleting { gh, deleted: Default::default(), own: &req.branch, terminal: Default::default() };
    for b in &req.delete {
        if let Err(e) = gh.delete(b) {
            eprintln!("mf ci github-box: deleting leftover branch {b}: {e:#}");
        }
    }
    let mut r = Row { branch: req.branch.clone(), commit: req.commit.clone(), run_id: req.known_run, state: if req.pickup { "pushed" } else { "pushing" }.into(), pushed_at: now(), started_at: None, result: None, why: None };
    let d = drive(gh, &repo, &mut r, &req.repo, Duration::from_secs(req.timeout_s), p, &say, &|| false, &|_| {});
    if let Some(px) = &req.sweep_prefix {
        match gh.branches(px) {
            Ok(bs) => {
                for b in bs.iter().filter(|b| **b != req.branch && !req.live.contains(b) && b.starts_with(px.as_str())) {
                    if let Err(e) = gh.delete(b) {
                        eprintln!("mf ci github-box: deleting leftover branch {b}: {e:#}");
                    }
                }
            }
            Err(e) => eprintln!("mf ci github-box: listing leftover branches: {e:#}"),
        }
    }
    let (conclusion, why) = match d {
        Drove::Done(v) => (v.word().to_string(), None),
        Drove::Home(why) => ("home".to_string(), Some(why)),
        Drove::Stopped => ("home".to_string(), Some("stopped".into())),
    };
    let deleted = std::mem::take(&mut *gh.deleted.lock().unwrap_or_else(|e| e.into_inner()));
    // The verdict is fixed by now; what the job left in $MF_OUT comes after it (mf-x4dd).
    let kept = match (conclusion.as_str(), r.run_id) {
        ("home", _) | (_, None) => None,
        (_, Some(id)) => {
            let spare = (Duration::from_secs(req.timeout_s) + BOX_EXTRA).saturating_sub(began.elapsed() + artifact::AFTER_FETCH);
            artifact::fetch(gh, id, dir, spare.min(artifact::FETCH_LIMIT), p.poll, &say)
        }
    };
    let terminal = gh.terminal.load(std::sync::atomic::Ordering::Relaxed);
    let res = BoxResult { commit: req.commit.clone(), branch: req.branch.clone(), run_id: r.run_id, conclusion, why, deleted, terminal, out: kept };
    write_result(out, &res)?;
    Ok(res)
}

fn write_result(out: &Path, res: &BoxResult) -> Result<()> {
    let t = out.with_extension("json.part");
    std::fs::write(&t, format!("{:#}\n", serde_json::to_value(res)?)).with_context(|| format!("writing {}", t.display()))?;
    std::fs::rename(&t, out).with_context(|| format!("writing {}", out.display()))?;
    Ok(())
}

/// `mf ci github-box`: the real GitHub, of the request's repo.
pub fn github_box_main(req_path: &Path, out: &Path) -> Result<()> {
    let mut text = String::new();
    std::fs::File::open(req_path).with_context(|| format!("reading {}", req_path.display()))?.take(REQUEST_MAX).read_to_string(&mut text)?;
    let req: BoxRequest = serde_json::from_str(&text).context("the request")?;
    req.check()?;
    #[cfg(test)]
    if let Some(f) = FAKE.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        let r = github_box(f.as_ref(), req_path, out, TEST_PATIENCE)?;
        eprintln!("mf ci github-box: {}", r.conclusion);
        return Ok(());
    }
    let gh = Http::new(&req.repo, object_format(&req.commit))?;
    let jobs = |id| gh.jobs(id);
    let feed = std::env::var("MF_FEED").ok();
    let post = |body: &serde_json::Value| progress::post(feed.as_deref(), body);
    let r = github_box(&progress::Reporting::new(&gh, &req.repo, progress::ASK_AGAIN, &jobs, &post), req_path, out, PATIENCE)?;
    eprintln!("mf ci github-box: {}{}", r.conclusion, r.why.map(|w| format!(": {w}")).unwrap_or_default());
    Ok(())
}

/// The data root a bare repo under `repos/` belongs to (whose mf.toml is beside github.toml).
pub fn root_for_repo(repo: &Path) -> Result<Root> {
    let abs = std::fs::canonicalize(repo)?;
    let root = abs.parent().and_then(Path::parent).with_context(|| format!("{}: not under a data root's repos/", repo.display()))?;
    Ok(Root::new(root))
}

/// `mf ci github-request` (by hand, for a trial): mf's side for job `job_id` of `sha`, tested
/// as branch `branch` of the bare repo `repo`, into `dir`.
pub fn github_request_main(repo: &Path, root: &Root, sha: &str, branch: &str, job_id: &str, run: u64, dir: &Path) -> Result<()> {
    crate::serve_lock::refuse_outside_reader(&root.dir, crate::serve_lock::timing())?;
    // The repo's name in its branches: `x.git` or `x/.git` is x.
    let abs = std::fs::canonicalize(repo)?;
    let base = if abs.file_name().is_some_and(|n| n == ".git") { abs.parent().unwrap_or(&abs) } else { &abs };
    let name: String = base.file_name().map(|n| n.to_string_lossy().trim_end_matches(".git").chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect()).filter(|n: &String| !n.is_empty() && !n.starts_with('.')).unwrap_or_else(|| "repo".into());
    let setting = match Allowed::activate(root, &name, repo) {
        Ok(Some(s)) => s,
        Ok(None) => bail!("main has no {SETTING}"),
        Err(why) => bail!("it stays home: {why}"),
    };
    if !setting.jobs.iter().any(|j| j == job_id) {
        bail!("{job_id} is not one of {SETTING}'s jobs");
    }
    let sha = String::from_utf8_lossy(&git_out(repo, &["rev-parse", "--verify", &format!("{sha}^{{commit}}")])?).trim().to_string();
    let main = git_out(repo, &["rev-parse", "--verify", crate::base::MAIN]).ok().map(|o| String::from_utf8_lossy(&o).trim().to_string());
    let files = crate::ci::workflow_files(repo, &sha)?;
    let jobs = crate::workflow::plan(&files, branch.trim_start_matches("refs/heads/"))?;
    let job = jobs.iter().find(|j| j.id == job_id).with_context(|| format!("{sha} plans no job {job_id} for {branch}"))?;
    let git_ref = format!("refs/heads/{}", branch.trim_start_matches("refs/heads/"));
    let a = Ask {
        repo,
        repo_name: &name,
        sha: &sha,
        git_ref: &git_ref,
        candidate: None,
        main: main.as_deref(),
        run,
        attempt: 1,
        lineage: None,
        scheduled: false,
        job,
        timeout: Duration::from_secs(job.timeout_minutes.unwrap_or(60) * 60),
        db_root: repo,
        queue: &Queue::default(),
    };
    match write_request(&a, &setting, &[], dir, &|t| print!("{t}"))? {
        Ok(req) => {
            println!("{}: branch {} commit {}", dir.join("req.json").display(), req.branch, req.commit);
            Ok(())
        }
        Err(why) => bail!("it stays home: {why}"),
    }
}

/// The run's page, or its id when GitHub gave none.
pub fn run_link(x: &GhRun) -> String {
    if x.html_url.is_empty() { format!("GitHub run {}", x.id) } else { x.html_url.clone() }
}

/// The run's report, asked again while GitHub stays quiet for less than `p.quiet`.
fn report_with_retries(gh: &dyn Github, x: &GhRun, p: Patience) -> Result<String> {
    let t0 = Instant::now();
    loop {
        match gh.report(x) {
            Ok(t) => return Ok(t),
            Err(e) if t0.elapsed() >= p.quiet => return Err(e),
            Err(_) => std::thread::sleep(p.poll),
        }
    }
}

fn secs_between(a: &serde_json::Value, b: &serde_json::Value) -> Option<i64> {
    let t = |v: &serde_json::Value| v.as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok());
    Some((t(b)? - t(a)?).num_seconds().max(0))
}

/// The report's text from GitHub's answers: `jobs` (GET /actions/runs/{id}/jobs) and each check
/// run's annotations by its id.
pub fn report_text(run: &GhRun, jobs: &serde_json::Value, annotations: &dyn Fn(u64) -> Result<serde_json::Value>) -> String {
    let word = |v: &serde_json::Value| v["conclusion"].as_str().or(v["status"].as_str()).unwrap_or("?").to_string();
    let mut out = format!("::: GitHub run {} ({}): {}\n", run.id, run.conclusion.as_deref().unwrap_or(&run.status), run_link(run));
    for j in jobs["jobs"].as_array().into_iter().flatten() {
        out.push_str(&format!("::: GitHub job {}: {}\n", j["name"].as_str().unwrap_or("?"), word(j)));
        for st in j["steps"].as_array().into_iter().flatten() {
            let secs = secs_between(&st["started_at"], &st["completed_at"]).map(|n| format!(" after {n}s")).unwrap_or_default();
            out.push_str(&format!("  step {}: {}: {}{secs}\n", st["number"].as_u64().unwrap_or(0), st["name"].as_str().unwrap_or("?"), word(st)));
        }
        // The check run's id is the last part of its URL.
        let check = j["check_run_url"].as_str().and_then(|u| u.rsplit('/').next()).and_then(|i| i.parse::<u64>().ok());
        if let Some(cid) = check {
            match annotations(cid) {
                Ok(v) => {
                    for an in v.as_array().into_iter().flatten() {
                        let at = match (an["path"].as_str(), an["start_line"].as_u64()) {
                            (Some(p), Some(l)) if !p.is_empty() => format!("{p}:{l}: "),
                            _ => String::new(),
                        };
                        let title = an["title"].as_str().filter(|t| !t.is_empty()).map(|t| format!("{t}: ")).unwrap_or_default();
                        out.push_str(&format!("  {}: {at}{title}{}\n", an["annotation_level"].as_str().unwrap_or("notice"), an["message"].as_str().unwrap_or("").trim_end()));
                    }
                }
                Err(e) => out.push_str(&format!("  (its annotations are unreadable: {e:#})\n")),
            }
        }
    }
    out
}

// --- the real GitHub ---

/// GitHub over HTTPS: its API, and git for pushes. Credentials are wicket's to add on the way
/// out; mf holds none. `MF_GITHUB_API` and `MF_GITHUB_GIT` move it (default api.github.com and
/// github.com), `MF_GITHUB_CA_FILE` pins its roots.
pub struct Http {
    api: String,
    git: String,
    repo: String,
    ca: Option<PathBuf>,
    agent: ureq::Agent,
    /// The object format of the repo it pushes (`object_format`), for `delete`'s scratch repo.
    format: &'static str,
}

impl Http {
    pub fn new(repo: &str, format: &'static str) -> Result<Http> {
        let api = std::env::var("MF_GITHUB_API").unwrap_or_else(|_| "https://api.github.com".into()).trim_end_matches('/').to_string();
        let git = std::env::var("MF_GITHUB_GIT").unwrap_or_else(|_| "https://github.com".into()).trim_end_matches('/').to_string();
        let ca = std::env::var_os("MF_GITHUB_CA_FILE").map(PathBuf::from);
        let local = ["http://127.0.0.1", "http://localhost"].iter().any(|l| api.starts_with(l));
        let mut b = ureq::AgentBuilder::new().timeout(Duration::from_secs(60)).try_proxy_from_env(!local).redirects(3);
        if let Some(ca) = &ca {
            use rustls::pki_types::{CertificateDer, pem::PemObject};
            let mut roots = rustls::RootCertStore::empty();
            for c in CertificateDer::pem_file_iter(ca).with_context(|| format!("reading {}", ca.display()))? {
                roots.add(c?)?;
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let tls = rustls::ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?.with_root_certificates(roots).with_no_client_auth();
            b = b.tls_config(Arc::new(tls));
        }
        Ok(Http { api, git, repo: repo.into(), ca, agent: b.build(), format })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/repos/{}{path}", self.api, self.repo)
    }

    fn req(&self, method: &str, url: &str) -> ureq::Request {
        self.agent.request(method, url).set("Accept", "application/vnd.github+json").set("X-GitHub-Api-Version", "2022-11-28").set("User-Agent", "microforge")
    }

    fn get(&self, path: &str) -> Result<serde_json::Value> {
        self.get_limited(path, Duration::from_secs(60))
    }

    /// Run `id`'s jobs as GitHub lists them (mf-91te).
    fn jobs(&self, id: u64) -> Result<serde_json::Value> {
        self.get_limited(&format!("/actions/runs/{id}/jobs?per_page=2"), Duration::from_secs(15))
    }

    fn get_limited(&self, path: &str, limit: Duration) -> Result<serde_json::Value> {
        let url = self.url(path);
        let r = self.req("GET", &url).timeout(limit).call().map_err(|e| http_error(&url, e))?;
        r.into_json().with_context(|| format!("GET {url}: not JSON"))
    }

    fn remote(&self) -> String {
        format!("{}/{}.git", self.git, self.repo)
    }

    fn git_cmd(&self) -> Command {
        let mut c = Command::new("git");
        c.env("GIT_TERMINAL_PROMPT", "0");
        if let Some(ca) = &self.ca {
            c.arg("-c").arg(format!("http.sslCAInfo={}", ca.display()));
        }
        c
    }
}

fn http_error(url: &str, e: ureq::Error) -> anyhow::Error {
    match e {
        ureq::Error::Status(code, r) => {
            let mut body = String::new();
            let _ = r.into_reader().take(2048).read_to_string(&mut body);
            anyhow::anyhow!("{url}: HTTP {code}: {}", body.trim())
        }
        e => anyhow::anyhow!("{url}: {e}"),
    }
}

/// Runs `c`, killing it after `limit`.
fn run_bounded(mut c: Command, limit: Duration) -> Result<()> {
    let mut ch = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("running git")?;
    let t0 = Instant::now();
    loop {
        if let Some(s) = ch.try_wait()? {
            let mut err = String::new();
            if let Some(mut e) = ch.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            if !s.success() {
                bail!("git: {}", err.trim());
            }
            return Ok(());
        }
        if t0.elapsed() > limit {
            let _ = ch.kill();
            let _ = ch.wait();
            bail!("git: no end after {}s", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

impl Github for Http {
    fn push(&self, repo: &Path, commit: &str, branch: &str) -> Result<()> {
        let mut c = self.git_cmd();
        c.arg("--git-dir").arg(repo).args(["push", "--quiet", "--no-verify", &self.remote(), &format!("{commit}:refs/heads/{branch}")]);
        run_bounded(c, Duration::from_secs(15 * 60))
    }

    fn runs(&self, branch: &str, sha: &str) -> Result<Vec<GhRun>> {
        let q = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
        let v = self.get(&format!("/actions/runs?event=push&branch={}&head_sha={}&per_page=20", q(branch), q(sha)))?;
        serde_json::from_value(v["workflow_runs"].clone()).context("GitHub's workflow_runs")
    }

    fn run(&self, id: u64, limit: Duration) -> Result<GhRun> {
        serde_json::from_value(self.get_limited(&format!("/actions/runs/{id}"), limit)?).context("GitHub's run")
    }

    fn report(&self, run: &GhRun) -> Result<String> {
        let jobs = self.get(&format!("/actions/runs/{}/jobs?per_page=50", run.id))?;
        let mut text = report_text(run, &jobs, &|cid| self.get(&format!("/check-runs/{cid}/annotations?per_page=50")));
        // Each job's own log, after the report: GitHub answers with a redirect to a short-lived
        // URL on its log host. A log it won't give is said, and that's all.
        for j in jobs["jobs"].as_array().into_iter().flatten() {
            let Some(id) = j["id"].as_u64() else { continue };
            let name = j["name"].as_str().unwrap_or("?");
            match self.job_log(id) {
                Ok(raw) => {
                    text.push_str(&format!("::: GitHub job {name}: its log\n"));
                    text.push_str(&clean_log(&raw));
                }
                Err(e) => text.push_str(&format!("::: GitHub job {name}: no log ({e:#})\n")),
            }
        }
        Ok(text)
    }

    fn artifacts(&self, id: u64, name: &str, limit: Duration) -> Result<serde_json::Value> {
        self.get_limited(&format!("/actions/runs/{id}/artifacts?name={name}&per_page=10"), limit)
    }

    fn artifact_zip(&self, id: u64, limit: Duration) -> Result<Box<dyn Read>> {
        // GitHub answers with a redirect to a short-lived signed URL on its storage host: an
        // error names that host and never the URL's query, which signs it.
        let url = self.url(&format!("/actions/artifacts/{id}/zip"));
        let r = self.req("GET", &url).timeout(limit).call().map_err(|e| match e {
            ureq::Error::Status(code, r) => anyhow::anyhow!("{url}: HTTP {code} from {}", r.get_url().split('?').next().unwrap_or_default()),
            ureq::Error::Transport(t) => {
                let host = t.url().and_then(|u| u.host_str()).unwrap_or("?").to_string();
                anyhow::anyhow!("{url}: {} from {host}", t.kind())
            }
        })?;
        Ok(Box::new(r.into_reader()))
    }

    fn delete(&self, branch: &str) -> Result<()> {
        // git pushes only from a repo, whatever it pushes: an empty one (the box has no other,
        // and mf's own cwd is none).
        let scratch = tempfile::tempdir()?;
        init_bare(scratch.path(), self.format)?;
        let mut c = self.git_cmd();
        c.arg("--git-dir").arg(scratch.path()).args(["push", "--quiet", "--no-verify", &self.remote(), &format!(":refs/heads/{branch}")]);
        match run_bounded(c, Duration::from_secs(120)) {
            Ok(()) => Ok(()),
            // Gone already (a sweep, or a retry after a lost answer).
            Err(e) if format!("{e:#}").contains("remote ref does not exist") => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn branches(&self, prefix: &str) -> Result<Vec<String>> {
        // Through the API: GitHub's git answers mf only to push (receive-pack), never to fetch.
        let mut out = vec![];
        for page in 1..=50 {
            let v = self.get(&format!("/git/matching-refs/heads/{prefix}?per_page=100&page={page}"))?;
            let refs = v.as_array().context("GitHub's matching-refs: not a list")?;
            out.extend(refs.iter().filter_map(|r| r["ref"].as_str()?.strip_prefix("refs/heads/").map(str::to_string)).filter(|b| b.starts_with(prefix)));
            if refs.len() < 100 {
                break;
            }
        }
        Ok(out)
    }
}

impl Http {
    /// A job's log, at most 4 LOG_MAX of it.
    fn job_log(&self, id: u64) -> Result<Vec<u8>> {
        let url = self.url(&format!("/actions/jobs/{id}/logs"));
        let r = self.req("GET", &url).call().map_err(|e| http_error(&url, e))?;
        let mut out = vec![];
        r.into_reader().take(4 * LOG_MAX as u64).read_to_end(&mut out)?;
        Ok(out)
    }
}

#[cfg(test)]
pub(crate) static FAKE: std::sync::Mutex<Option<Arc<dyn Github>>> = std::sync::Mutex::new(None);

/// Why GitHub is off for this mf, and since when (mf-200p): wicket refused its box (mf's zone has
/// no GitHub reach or token yet, as after a deploy before they are added by hand), or mf has no
/// spawn sandbox. Every job then runs here at once, with no box asked for, and one line in mf's
/// log says so; after OFF_FOR one job asks again.
/// By GitHub repo: mf's zone may reach one repo's and not another's.
static OFF: std::sync::Mutex<BTreeMap<String, (String, Instant)>> = std::sync::Mutex::new(BTreeMap::new());
/// How long GitHub stays off once its box was refused.
const OFF_FOR: Duration = Duration::from_secs(3600);
/// The branches of the GitHub boxes this mf has running: no leftover list names them.
static LIVE: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
/// How long a GitHub box may wait for room: past it, the job runs here.
const ROOM_WAIT: Duration = if cfg!(test) { Duration::from_secs(5) } else { Duration::from_secs(600) };
/// The box's time beyond the job's: the push, GitHub's queue, the report.
const BOX_EXTRA: Duration = Duration::from_secs(30 * 60);
/// What the GitHub box is: it only pushes, waits and reads, in mf's own image.
pub const BOX_NAME: &str = "mf-github";
const BOX_MEMORY: &str = "512m";
/// What its node reserves for it: it mostly sleeps, so it never waits for room a job box needs.
/// The limit (BOX_MEMORY) is for packing and pushing.
const BOX_MEMORY_RESERVE_MB: u64 = 128;
const BOX_CPUS_RESERVE: f64 = 0.05;
/// `[ci.spawn] github_boxes` by default.
pub const BOXES_AT_ONCE: usize = 6;

/// The tests' stand-in for `mf ci github-box` in the box (a test binary has no such command):
/// the line run.sh runs, from the request.
#[cfg(test)]
pub(crate) static BOX_COMMAND: std::sync::Mutex<Option<BoxCommand>> = std::sync::Mutex::new(None);
#[cfg(test)]
pub(crate) type BoxCommand = fn(&BoxRequest) -> String;

/// Why GitHub is off for `repo` (the GitHub one), while it is.
fn off(repo: &str) -> Option<String> {
    let mut o = OFF.lock().unwrap_or_else(|e| e.into_inner());
    match o.get(repo) {
        Some((why, at)) if at.elapsed() < OFF_FOR => Some(why.clone()),
        Some(_) => {
            o.remove(repo);
            None
        }
        None => None,
    }
}

/// Turns GitHub off for `repo` for OFF_FOR, saying so in mf's log once.
fn set_off(repo: &str, why: &str) {
    let mut o = OFF.lock().unwrap_or_else(|e| e.into_inner());
    if !o.contains_key(repo) {
        eprintln!("mf ci: GitHub runners are off for {repo} on this mf, its jobs run here (asked again in {} min): {why}", OFF_FOR.as_secs() / 60);
    }
    o.insert(repo.to_string(), (why.to_string(), Instant::now()));
}

#[cfg(test)]
pub(crate) fn reset_off() {
    OFF.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Whether a spawn's error is wicket refusing the GitHub box's zone (beyond mf's own, or a token it
/// may not lend), not a gateway that failed to answer.
fn refused(e: &str) -> bool {
    let l = e.to_ascii_lowercase();
    l.contains("gateway spawn: ") && !l.contains("gateway spawn: http ") && ["exceed", "not within", "beyond", "escalat", "forbid", "not allowed", "inject", "credential", "secret", "policy"].iter().any(|w| l.contains(w))
}

/// Whether a spawn's error means GitHub's box can't run now, for a while (Some(why)): wicket
/// refused its zone, or every node refuses it for a reason that lasts (its CA, a label). None for
/// a box that only waited for room, or a gateway that failed to answer: GitHub stays on, as full
/// nodes are just when it is wanted.
fn lasting(e: &str) -> Option<String> {
    let short = || e.replace('\n', " ").chars().take(500).collect::<String>();
    if crate::ci_line::words::lasting_everywhere(e) {
        return Some(format!("no node may take its box: {}", crate::ci_line::words::refusal(e, None)));
    }
    if crate::ci_spawn::no_room(e) {
        return None;
    }
    refused(e).then(short)
}

/// The GitHub box's zone beyond its limits (mf-200p): GitHub's git and API for the setting's repo
/// alone, the job logs' storage, and the token wicket adds on the way. Only this box's zone has
/// any of it: mf's own box never reaches GitHub, and no job box does (a test checks).
pub fn box_zone(s: &Allowed) -> serde_json::Value {
    let repo = &s.repo;
    serde_json::json!({
        "reach": [
            { "host": "github.com", "methods": ["GET"], "paths": [format!("/{repo}.git/info/refs")] },
            { "host": "github.com", "methods": ["POST"], "paths": [format!("/{repo}.git/git-receive-pack")], "allow_dangerous": true },
            { "host": "api.github.com", "methods": ["GET"], "paths": [format!("/repos/{repo}/**")] },
            { "host": "*.blob.core.windows.net", "methods": ["GET"] },
        ],
        "inject": [
            { "host": "github.com", "header": "Authorization", "format": "Basic {basic:x-access-token}", "secret": GITHUB_SECRET, "paths": [format!("/{repo}.git/info/refs"), format!("/{repo}.git/git-receive-pack")] },
            { "host": "api.github.com", "header": "Authorization", "format": "Bearer {secret}", "secret": GITHUB_SECRET, "paths": [format!("/repos/{repo}/**")] },
        ],
    })
}

/// The token's secret in wicket (Contents write and Actions read, of the setting's repo only).
pub const GITHUB_SECRET: &str = "github-write-pat";

/// Only branches whose exact GitHub run was seen completed and whose delete failed.
fn leftovers(c: &Connection, repo_name: &str, github: &str) -> Result<Vec<String>> {
    let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let mut st = c.prepare("SELECT DISTINCT branch FROM github_jobs WHERE repo = ?1 AND github_repo = ?2 AND state = 'terminal_left' ORDER BY pushed_at LIMIT 100")?;
    let v = st.query_map([repo_name, github], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(v.into_iter().filter(|b| !live.contains(b) && branch_ok(b)).collect())
}

/// A branch a box of this mf has, from before its row is written until after its last.
struct Live(String);

impl Drop for Live {
    fn drop(&mut self) {
        LIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// A job an earlier mf sent to GitHub and didn't see the end of.
struct Orphan {
    run: i64,
    attempt: i64,
    branch: String,
    commit: String,
    run_id: Option<u64>,
    pushed_at: i64,
    live: Live,
}

struct Completed {
    run: u64,
    run_id: u64,
    verdict: Option<Verdict>,
}

enum Recovery {
    New,
    Wait(Orphan),
    Completed(Completed),
}

/// A restart continues the same spooled request (or the very same run and attempt if unspooled).
/// Repo, ref and SHA alone do not establish lineage: an ordinary rerun gets its own dispatch.
fn recovery(c: &Connection, a: &Ask, github: &str) -> Result<Recovery> {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let old = c.query_row(
        "SELECT run, attempt, branch, commit_sha, run_id, pushed_at, state, result, github_repo FROM github_jobs
         WHERE repo = ?1 AND job = ?2 AND sha = ?3 AND git_ref = ?4 AND github_repo IS NOT NULL
           AND (lineage = ?5 OR (?5 IS NULL AND lineage IS NULL AND run = ?6 AND attempt = ?7))
           AND state IN ('pushing','pushed','done','home','terminal_left','swept')
         ORDER BY run DESC, attempt DESC LIMIT 1",
        rusqlite::params![a.repo_name, a.job.id, a.sha, a.git_ref, a.lineage, a.run as i64, a.attempt],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<i64>>(4)?.and_then(|id| u64::try_from(id).ok()).filter(|&id| id != 0), r.get::<_, i64>(5)?, r.get::<_, String>(6)?, r.get::<_, Option<String>>(7)?, r.get::<_, String>(8)?)),
    ).optional()?;
    let Some((run, attempt, branch, commit, run_id, pushed_at, state, result, destination)) = old else { return Ok(Recovery::New) };
    anyhow::ensure!(destination == github, "this interrupted job used a different GitHub repository");
    anyhow::ensure!(branch_ok(&branch) && sha_ok(&commit), "the recorded GitHub branch or commit is invalid");
    if !matches!(state.as_str(), "pushing" | "pushed") {
        let run_id = run_id.filter(|&id| id != 0).context("the recorded completed job has no GitHub run id")?;
        return Ok(Recovery::Completed(Completed { run: run as u64, run_id, verdict: result.as_deref().and_then(Verdict::from_word) }));
    }
    anyhow::ensure!(live.insert(branch.clone()), "another box is already waiting for this GitHub branch");
    Ok(Recovery::Wait(Orphan { run, attempt, live: Live(branch.clone()), branch, commit, run_id, pushed_at }))
}

fn swept(c: &Connection, repo_name: &str, github: &str, branches: &[String]) {
    for b in branches {
        if let Err(e) = c.execute("UPDATE github_jobs SET state = 'swept' WHERE repo = ?1 AND branch = ?2 AND github_repo = ?3 AND state = 'terminal_left'", rusqlite::params![repo_name, b, github]) {
            eprintln!("mf ci: {repo_name}: recording leftover branch {b} as deleted: {e:#}");
        }
    }
}

/// run.sh's worst-case upload budget after mf's github-box process ends, covered by
/// artifact::AFTER_FETCH (mf-uz8b).
const OUT_SEND_TRIES: u64 = 3;
const OUT_SEND_LIMIT_S: u64 = 60;
const RESULT_SEND_TRIES: u64 = 6;
const RESULT_SEND_LIMIT_S: u64 = 30;
/// The relink budget at this call site (mf-uz8b): .mf-feed's own default is 60s, too long to
/// repeat after every failed upload.
pub(crate) const RELINK_LIMIT_S: u64 = 5;

/// The box's run.sh, and mf itself beside it: it runs the request, then sends its result back.
fn write_payload(dir: &Path, req: &BoxRequest) -> Result<()> {
    #[cfg(test)]
    let line = BOX_COMMAND.lock().unwrap_or_else(|e| e.into_inner()).map(|f| f(req));
    #[cfg(not(test))]
    let line: Option<String> = {
        let _ = req;
        None
    };
    let line = match line {
        Some(l) => l,
        None => {
            let me = std::env::current_exe().context("finding mf's own binary")?;
            std::fs::copy(&me, dir.join("mf")).with_context(|| format!("copying {}", me.display()))?;
            std::fs::set_permissions(dir.join("mf"), std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
            r#""$MF_BOX/mf" ci github-box --request "$MF_BOX/req.json" --out "$MF_BOX/result.json""#.to_string()
        }
    };
    let out_tries = (1..=OUT_SEND_TRIES).map(|i| i.to_string()).collect::<Vec<_>>().join(" ");
    let result_tries = (1..=RESULT_SEND_TRIES).map(|i| i.to_string()).collect::<Vec<_>>().join(" ");
    let script = format!(
        r#"set -u
# mf-200p: the GitHub box. Its TLS goes through wicket, whose CA its node gives it.
if [ -z "${{MF_GITHUB_CA_FILE:-}}" ]; then
  for f in "${{SSL_CERT_FILE:-}}" /wicket/ca/ca.pem; do
    if [ -n "$f" ] && [ -r "$f" ]; then export MF_GITHUB_CA_FILE="$f"; break; fi
  done
fi
{line}
c=$?
# The job's $MF_OUT, if it fetched one (mf-x4dd): to mf as a home box sends its own.
if [ -f "$MF_BOX/out.tar" ]; then
  for i in {out_tries}; do
    curl -sSf --max-time {out_max} --noproxy '*' -H 'Expect:' -T "$MF_BOX/out.tar" "$MF_FEED/out" >/dev/null && break
    echo "mf-ci: sending \$MF_OUT to mf failed" >&2
    if [ "$i" != "{out_last}" ]; then
      sleep "$i"
      MF_FEED=$(MF_FEED_TIMEOUT={relink_max} bash "$MF_BOX/.mf-feed" || echo "$MF_FEED")
    fi
  done
fi
# Its result to mf, a few tries, a link cut under it made again, bounded and not after the last try.
if [ -f "$MF_BOX/result.json" ]; then
  for i in {result_tries}; do
    curl -sSf --max-time {result_max} --noproxy '*' -H 'Expect:' -T "$MF_BOX/result.json" "$MF_FEED/result" >/dev/null && break
    if [ "$i" != "{result_last}" ]; then
      sleep "$i"
      MF_FEED=$(MF_FEED_TIMEOUT={relink_max} bash "$MF_BOX/.mf-feed" || echo "$MF_FEED")
    fi
  done
fi
exit "$c"
"#,
        out_tries = out_tries,
        out_max = OUT_SEND_LIMIT_S,
        out_last = OUT_SEND_TRIES,
        result_tries = result_tries,
        result_max = RESULT_SEND_LIMIT_S,
        result_last = RESULT_SEND_TRIES,
        relink_max = RELINK_LIMIT_S
    );
    std::fs::write(dir.join("run.sh"), script)?;
    Ok(())
}

/// What a job's run is told of it on GitHub (mf-91te).
pub(crate) enum Said {
    /// It goes there now.
    Sent,
    /// The GitHub box's report: `runs` once a GitHub machine has the job, `timed` when this mf saw
    /// the job from its start, so its own clock says how long it waited.
    There { runs: Option<bool>, link: Option<String>, timed: bool },
    /// GitHub's verdict is the job's.
    Done { link: Option<String> },
    /// It runs at mf's after all, and why.
    Home(String),
}

pub(crate) type Tell = std::sync::Arc<dyn Fn(Said) + Send + Sync>;

/// ci's one call (mf-200p): the job's outcome from GitHub, or None to run it here as before. The
/// GitHub work is a box of its own (`sandbox`'s spawn), never mf's process: mf decides and builds
/// the commit, the box pushes it, waits for its run, and hands back the verdict.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_job(ctx: &crate::ci::JobCtx, job: &PlannedJob, log: &Path, timeout: Duration, sandbox: Option<&crate::ci_spawn::SpawnRunner>, spool: Option<i64>, stop: &dyn Fn() -> bool, tell: &Tell) -> Option<Result<Outcome>> {
    // Cheap first: most repos and jobs never ask.
    let s = match Setting::load(ctx.repo) {
        Ok(Some(s)) => s,
        Ok(None) => return None,
        Err(e) => {
            let why = format!("its GitHub setting is unreadable: {e:#}");
            log_denied(&ctx.forge.root, ctx.repo_name, &why);
            say(log, &format!("microforge: runs here, not on GitHub: {why}\n"));
            return None;
        }
    };
    if !s.jobs.iter().any(|j| j == &job.id) {
        return None;
    }
    let s = match Allowed::activate(&ctx.forge.root, ctx.repo_name, ctx.repo) {
        Ok(Some(s)) => s,
        Ok(None) => return None,
        Err(why) => {
            say(log, &format!("microforge: runs here, not on GitHub: {why}\n"));
            tell(Said::Home(why.to_string()));
            return None;
        }
    };
    // The queue's own run is judged as its candidate (mf-ms8z). Without knowing which, only a run
    // that holds nothing beyond main goes.
    if ctx.candidate.is_none() && ctx.queue_run && ctx.git_ref != crate::base::MAIN && !main_alone(ctx.repo, ctx.sha, ctx.main) {
        say(log, "microforge: runs here, not on GitHub: which merge queue candidate this is isn't known\n");
        tell(Said::Home("its merge queue candidate is unknown".into()));
        return None;
    }
    // A queue mf can't read keeps a candidate home (rev-github), never reads as an empty one.
    let queue = match ctx.candidate {
        None => Queue::default(),
        Some(candidate) => match crate::queue_inputs::read(ctx.forge, ctx.repo, ctx.repo_name, candidate, ctx.sha) {
            Ok(q) => q,
            Err(e) => {
                say(log, &format!("microforge: runs here, not on GitHub: its merge queue is unreadable, so what it holds is unknown: {e:#}\n"));
                tell(Said::Home("its merge queue is unreadable".into()));
                return None;
            }
        },
    };
    let lineage = match spool.map(|id| crate::store::open(&ctx.forge.root.dir).and_then(|c| crate::store::spool_lineage(&c, id))).transpose() {
        Ok(lineage) => lineage,
        Err(e) => {
            say(log, &format!("microforge: runs here, not on GitHub: reading its restart lineage: {e:#}\n"));
            tell(Said::Home("mf couldn't read its restart lineage".into()));
            return None;
        }
    };
    let a = Ask {
        repo: ctx.repo,
        repo_name: ctx.repo_name,
        sha: ctx.sha,
        git_ref: ctx.git_ref,
        candidate: ctx.candidate,
        main: ctx.main,
        run: ctx.run,
        attempt: ctx.attempt,
        lineage,
        scheduled: ctx.scheduled,
        job,
        timeout,
        db_root: &ctx.forge.root.dir,
        queue: &queue,
    };
    send(&a, &s, log, sandbox, stop, ctx.work, tell)
}

/// Whether `sha` is main's own files on a commit of main, as the queue's run of main alone is.
fn main_alone(repo: &Path, sha: &str, main: Option<&str>) -> bool {
    let read = |rev: String| git_out(repo, &["rev-parse", "--verify", "--quiet", &rev]).ok();
    let (parent, tree, parents_tree) = (read(format!("{sha}^")), read(format!("{sha}^{{tree}}")), read(format!("{sha}^^{{tree}}")));
    tree.is_some() && tree == parents_tree && parent.zip(main).is_some_and(|(p, m)| crate::git::is_ancestor(repo, String::from_utf8_lossy(&p).trim(), m).unwrap_or(false))
}

/// What a job's box is asked to do, its branch held live.
struct Sent {
    req: BoxRequest,
    live: Live,
    /// The run and attempt of the row whose GitHub run it only waits for (mf-64mb).
    earlier: Option<(i64, i64)>,
    pushed_at: i64,
}

/// Writes the request into `dir`: to wait for `orphan`'s run, or else to send `a`'s job, at most
/// `boxes` of which are out at once. Err: why it runs here.
fn box_request(a: &Ask, s: &Allowed, orphan: Option<Orphan>, old: &[String], dir: &Path, log: &Path, boxes: usize) -> std::result::Result<Sent, String> {
    if let Some(o) = orphan {
        s.check().map_err(|e| format!("{e:#}"))?;
        if let Some(why) = never_there(a) {
            return Err(why);
        }
        let delete = old.iter().filter(|b| **b != o.branch).cloned().collect();
        let req = BoxRequest { repo: s.repo.clone(), branch: o.branch, commit: o.commit, bundle: String::new(), timeout_s: a.timeout.as_secs().max(1), sweep_prefix: None, live: vec![], delete, main: false, pickup: true, known_run: o.run_id };
        save_request(&req, dir).map_err(|e| format!("writing its request: {e:#}"))?;
        return Ok(Sent { req, live: o.live, earlier: Some((o.run, o.attempt)), pushed_at: o.pushed_at });
    }
    let req = write_request_with(a, s, None, old, dir, &|t| say(log, t)).map_err(|e| format!("writing its request: {e:#}"))??;
    // Live before its row: a box beside it never reads this branch as a leftover.
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    if live.len() >= boxes {
        return Err(format!("{boxes} GitHub boxes are running already ([ci.spawn] github_boxes)"));
    }
    live.insert(req.branch.clone());
    drop(live);
    let live = Live(req.branch.clone());
    Ok(Sent { req, live, earlier: None, pushed_at: now() })
}

/// The row of `run` and `attempt` is done with: `a`'s own waits for its GitHub run now.
fn adopted(c: &Connection, a: &Ask, run: i64, attempt: i64) {
    if (run, attempt) == (a.run as i64, a.attempt as i64) {
        return;
    }
    if let Err(e) = c.execute("UPDATE github_jobs SET state = 'adopted' WHERE repo = ?1 AND run = ?2 AND job = ?3 AND attempt = ?4", rusqlite::params![a.repo_name, run, a.job.id, attempt]) {
        eprintln!("mf ci: {}: job {}: recording that run {run}'s GitHub run is waited for: {e:#}", a.repo_name, a.job.id);
    }
}

fn receive_box(end: Result<crate::ci_spawn::BoxEnd>, result: &Path, req: &BoxRequest) -> std::result::Result<BoxRead, String> {
    use crate::ci_spawn::Ended;
    match end {
        Err(e) => {
            let t = format!("{e:#}");
            if let Some(why) = lasting(&t) {
                set_off(&req.repo, &why);
            }
            Err(format!("its GitHub box didn't run: {t}"))
        }
        Ok(b) => match b.ended {
            Ended::Exited(0) => read_box_result(result, req),
            Ended::Exited(n) => Err(format!("its GitHub box exited {n}")),
            Ended::Box(why) => Err(format!("its GitHub box ended: {why}")),
            Ended::TimedOut => Err("its GitHub box ran past its time".into()),
        },
    }
}

/// A waiter may report no verdict without ever observing remote completion. Only an explicit
/// terminal observation closes dispatch recovery, even if removal of the branch failed.
fn record_remote_end(row: &mut Row, read: &BoxRead) {
    row.run_id = read.run_id.or(row.run_id);
    if read.terminal {
        row.state = match (read.deleted.contains(&row.branch), read.verdict.is_ok()) {
            (true, true) => "done",
            (true, false) => "home",
            (false, _) => "terminal_left",
        }.into();
    }
}

/// `try_job`'s job, once it is one its repo sends: Some(its outcome), or None to run it here.
/// `work`: where its box's directory goes.
fn send(a: &Ask, s: &Allowed, log: &Path, sandbox: Option<&crate::ci_spawn::SpawnRunner>, stop: &dyn Fn() -> bool, work: &Path, tell: &Tell) -> Option<Result<Outcome>> {
    use crate::ci_spawn::{Child, Feed, Nodes, STOPPED};
    let home = |why: &str| {
        say(log, &format!("microforge: runs here, not on GitHub: {why}\n"));
        tell(Said::Home(why.to_string()));
        None
    };
    let link_of = |run: u64| format!("https://github.com/{}/actions/runs/{run}", s.repo);
    let (job, timeout) = (a.job, a.timeout);
    let c = match db(a.db_root) {
        Ok(c) => c,
        Err(e) => return home(&format!("mf.db: {e:#}")),
    };
    let orphan = match recovery(&c, a, &s.repo) {
        Ok(Recovery::New) => None,
        Ok(Recovery::Wait(o)) => Some(o),
        Ok(Recovery::Completed(result)) => return match result.verdict {
            Some(v) => {
                artifact::reuse_evidence(a, result.run, log);
                say(log, &format!("microforge: reusing GitHub run {}'s {} from interrupted mf run {}\n", result.run_id, v.word(), result.run));
                tell(Said::Done { link: Some(link_of(result.run_id)) });
                Some(Ok(v.outcome()))
            }
            None => home("the interrupted job's GitHub run ended without a verdict"),
        },
        Err(e) => return home(&format!("reading its GitHub recovery state: {e:#}")),
    };
    if let Some(why) = off(&s.repo) {
        return home(&format!("GitHub is off for this mf: {why}"));
    }
    let Some(r) = sandbox else {
        let why = "mf's CI sandbox isn't \"spawn\": the GitHub box needs one";
        set_off(&s.repo, why);
        return home(why);
    };
    let full = || LIVE.lock().unwrap_or_else(|e| e.into_inner()).len() >= r.github_boxes;
    if orphan.is_none() && full() {
        return home(&format!("{} GitHub boxes are running already ([ci.spawn] github_boxes)", r.github_boxes));
    }
    let old = leftovers(&c, a.repo_name, &s.repo).unwrap_or_else(|e| {
        eprintln!("mf ci: {}: reading leftover GitHub branches: {e:#}", a.repo_name);
        vec![]
    });
    let tmp = match std::fs::create_dir_all(work).and_then(|_| tempfile::Builder::new().prefix("mf-github-").tempdir_in(work)) {
        Ok(t) => t,
        Err(e) => return home(&format!("making its box's directory: {e}")),
    };
    let dir = tmp.path().join("box");
    let Sent { req, live: taken, earlier, pushed_at } = match box_request(a, s, orphan, &old, &dir, log, r.github_boxes) {
        Ok(x) => x,
        Err(why) => return home(&why),
    };
    if let Err(e) = write_payload(&dir, &req) {
        return home(&format!("writing its box's payload: {e:#}"));
    }
    let mut row = Row { branch: req.branch.clone(), commit: req.commit.clone(), run_id: req.known_run, state: if req.pickup { "pushed" } else { "pushing" }.into(), pushed_at, started_at: None, result: None, why: None };
    if let Err(e) = put(&c, a, &row, &s.repo) {
        return home(&format!("recording its GitHub dispatch before starting the box: {e:#}"));
    }
    match earlier {
        None => say(log, &format!("microforge: job {} goes to GitHub ({}) from a box of its own: branch {} commit {}\n", job.id, s.repo, req.branch, req.commit)),
        Some((run, attempt)) => {
            adopted(&c, a, run, attempt);
            say(log, &format!("microforge: mf stopped while job {} of run {run} was on GitHub ({}): waiting for that run, pushing nothing: branch {} commit {}\n", job.id, s.repo, req.branch, req.commit));
        }
    }
    tell(Said::Sent);
    // The GitHub box's own place in the line is not the job's.
    let elsewhere = crate::ci_line::elsewhere(a.repo_name, a.run, &job.id);
    let to = progress::sink(&c, a, s, &row, tell.clone(), !req.pickup);
    let zone = box_zone(s);
    let child = Child { name: BOX_NAME, image: None, memory: BOX_MEMORY, cpus: 1, reach: &[], job_box: false, nodes: Nodes::default(), git: None, memory_reserve: Some(BOX_MEMORY_RESERVE_MB), cpus_reserve: Some(BOX_CPUS_RESERVE), warm: &[], zone: Some(&zone) };
    let result = tmp.path().join("result.json");
    let out_tar = tmp.path().join(artifact::BOX_TAR);
    let end = Feed::shared(r.feed_port).and_then(|f| {
        f.offer_to_children(&r.gateway)?;
        crate::ci_spawn::with_progress(to, || crate::ci_spawn::run_bounded(r, f, &child, &dir, log, timeout + BOX_EXTRA, Some(&result), Some(&out_tar), ROOM_WAIT))
    });
    let got = match receive_box(end, &result, &req) {
        Ok(read) => {
            record_remote_end(&mut row, &read);
            let gone: Vec<String> = old.into_iter().filter(|b| read.deleted.contains(b)).collect();
            swept(&c, a.repo_name, &s.repo, &gone);
            // Keep evidence before publishing a completion that a restarted worker can reuse.
            if read.verdict.is_ok() {
                artifact::keep(log, &out_tar, read.out);
            }
            read.verdict
        }
        Err(why) => Err(why),
    };
    row.result = got.as_ref().ok().map(|v| v.word().to_string());
    row.why = got.as_ref().err().cloned();
    if let Err(e) = put(&c, a, &row, &s.repo) {
        eprintln!("mf ci: {}: job {}: recording its GitHub box's result: {e:#}", a.repo_name, job.id);
    }
    drop(taken);
    drop(elsewhere);
    match got {
        Ok(v) => {
            tell(Said::Done { link: row.run_id.map(link_of) });
            Some(Ok(v.outcome()))
        }
        Err(_) if stop() => Some(Err(anyhow::anyhow!("{STOPPED}"))),
        Err(why) => {
            eprintln!("mf ci: {}@{}: job {} runs here, not on GitHub: {why}", a.repo_name, &a.sha[..12.min(a.sha.len())], job.id);
            home(&why)
        }
    }
}

#[cfg(test)]
pub const TEST_PATIENCE: Patience = Patience { find: Duration::from_secs(2), queued: Duration::from_secs(2), quiet: Duration::from_millis(300), poll: Duration::from_millis(20), grace: Duration::from_secs(1) };

mod artifact;
use artifact::OutSaid;
pub mod push_main;
pub mod import;
pub mod import_poll;
mod progress;

#[cfg(test)]
mod tests;
