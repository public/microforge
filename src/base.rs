//! The small pieces every module shares: the error type, the CI and review
//! notes' shape, branch-to-issue naming, and the timestamps written into them.
//! They live below forge.rs so a module that only needs these does not depend
//! on the forge itself (mf-2gc).

use crate::config::{Role, Root};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

pub const CI_NOTES: &str = "refs/notes/ci";
/// GitHub Actions runs mf did not start (mf-wtcx): a list per commit, evidence only, never
/// `CI_NOTES`.
pub const GITHUB_CI_NOTES: &str = "refs/notes/ci-github";
pub const REVIEW_NOTES: &str = "refs/notes/review";
pub const MAIN: &str = "refs/heads/main";

/// The CI result for one commit. Written only by the CI worker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CiNote {
    /// queued | running | pass | fail | error
    pub status: String,
    pub run: u64,
    pub sha: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub started: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<u64>,
    /// Time before its first job box ran, and from then to its end (mf-og6): waiting is the
    /// queue, room for a fetch box, the fetch box itself and room for the job box; running is
    /// the job box's own time. `duration_s` stays for older readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waited_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub log: String,
    /// Who pushed the commit (or asked for the run), and for whom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    /// One entry per workflow job, in the order they run.
    #[serde(default)]
    pub jobs: Vec<JobResult>,
    /// The workflows whose schedules fired this run (`on: schedule`); empty for any other run. A
    /// restart plans the run it takes over with them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scheduled: Vec<String>,
    /// The CI worker running it (mf-chb.3): only it, or recovery after it's gone, ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    /// Why a run that didn't pass didn't (mf-pg06.7): decided once, where the run ends, and kept
    /// in mf.db's `run_causes` beside it (a rerun of the commit overwrites the note).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<RunCause>,
}

/// A run's one cause for not passing (mf-pg06.7): `crate::ci_causes` decides it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunCause {
    /// fail | flaky | infra | conflict | superseded | unknown
    pub cause: String,
    /// For infra, what the infrastructure did (setup, box-died, never-started, start-timeout,
    /// no-room, error); for a fail, the failing job's own kind (failed, timeout, box-ended).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// For infra, what it was short of or where: its node, else its runner profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

impl CiNote {
    /// How many test warnings its passed jobs carry (mf-wqy.1).
    pub fn warning_count(&self) -> usize {
        self.jobs.iter().filter(|j| j.status == "pass").map(|j| j.warnings.len()).sum()
    }
}

/// What mf knows of a job on GitHub (mf-91te). Every field may be unknown.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct JobGithub {
    /// "waiting" (for GitHub's machine), "running" or "done". Absent when mf doesn't know, and on
    /// a job that ended with no verdict of GitHub's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// GitHub's run, built from the allowed repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Why it ran at mf's after all, in one line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
}

/// One job of a commit's CI run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobResult {
    /// `<workflow>/<job>`
    pub job: String,
    pub runs_on: String,
    /// queued | running | pass | fail | error | skipped
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<u64>,
    /// Waiting from its start to its job box fetching its payload, and running from there to its
    /// end (mf-og6). Never one total: `duration_s` stays for older readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waited_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The run whose log this job's is in, when it isn't the note's run: a
    /// job that passed in an earlier run of the commit and was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    /// This job's attempt at this commit, 1 the first time (mf-22u: a signed release's claims).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// Each step's outcome, in order (mf-pvx.4): from the markers the job's script logs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<StepResult>,
    /// When its box (or process) started running, after any wait for room: `started` to this is
    /// waiting, this to its end is running (Alex, 2026-12-06: never one total).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub box_started: Option<String>,
    /// Set when this job failed on mf's own setup, not on anything of the job's: packing its
    /// payload, writing its files or taking a fetched archive's copy (mf-cgr). Its summary starts
    /// "mf:", and the merge queue reads this to test a candidate again rather than drop it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mf_setup: Option<bool>,
    /// Set when this job errored for the infrastructure's sake (mf-gdya review): "not-started",
    /// its box never started (its spawn failed, it couldn't reach the job feed, exit 97, or it
    /// never fetched its payload), so none of the branch's code ran; or "died-twice", its box and
    /// its retry ended without a status after the job had started, which the branch may have
    /// caused itself. Any other error is the job's own. The merge queue reads it: a not-started
    /// candidate is run again for as long as it errors, a died-twice one only a few times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infra: Option<String>,
    /// Flaky tests that passed only on a retry (mf-wqy.1): the job still passes, and these warn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<JobWarning>,
    /// While it runs (mf-h97j): what its marked log lines said failed so far, and its progress.
    /// Gone at its end, when its annotations say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveJob>,
    /// Where and how it ran, so CI speed can be measured (mf-ern9), each from its end: the node
    /// its job box ran on (none for a job run here, not in a box); its warm directory, "hit" when
    /// a base with files was mounted and "cold" when it asked for one and started without;
    /// the seconds its JUnit reports say its tests took; and the rest of its running time
    /// (`ran_s` less that), which is compiling, linting and setup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm: Option<String>,
    /// Set for a job mf sent, or meant to send, to GitHub (mf-91te).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<JobGithub>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_s: Option<u64>,
    /// How it ended when it didn't pass, structured (mf-g2eq, mf-pg06.7), so no reader matches its
    /// summary's words: the job's own (failed, timeout, box-ended) or the infrastructure's (setup,
    /// box-died, never-started, start-timeout, no-room, error). See `crate::ci_causes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// Whether the definition this job ran by lets it fail (continue-on-error). Kept with the
    /// result, so a later run that carries it over judges it the same. None in an older mf's
    /// note and for a skipped job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continue_on_error: Option<bool>,
}

impl JobResult {
    /// Nothing watches this job any more (a restart, or its run ended without it): what was last
    /// heard of it waiting or running on GitHub is no longer known (mf-91te).
    pub fn cut_off(&mut self) {
        if let Some(g) = &mut self.github
            && g.state.as_deref() != Some("done")
        {
            g.state = None;
        }
    }

    /// What GitHub has of it, unless it runs at mf's.
    pub fn on_github(&self) -> Option<&JobGithub> {
        self.github.as_ref().filter(|g| g.home.is_none())
    }
}

/// A running job's report so far, from its marked log lines (mf-h97j).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveJob {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<LiveTest>,
    /// Its error annotations' titles (or messages) so far.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_n: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_total: Option<u64>,
    /// What it said it waits for (the `waiting` mark, mf-pg06.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<LiveWait>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveWait {
    /// Unix seconds.
    pub until: i64,
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveTest {
    pub test: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

/// A warning on a passed job (mf-wqy.1): a test that passed only after a retry, with how many
/// times it has done that in this repo over time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobWarning {
    /// "flaky" for a test passed only on retry, "quarantined" for a failing quarantined test.
    pub kind: String,
    pub test: String,
    /// The test's JUnit classname (nextest's binary/crate), when its report has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// Failed attempts before it passed in this run.
    pub retries: u64,
    /// How many CI runs this test has passed only on retry in this repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

/// One step of a job: its name, pass | fail | skipped, and how long it took.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StepResult {
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<u64>,
}

/// One review of one commit. A commit's note holds a list of these.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Review {
    /// approve | changes (owners), or request (anyone: "ready for review")
    pub verdict: String,
    /// Who acted: a person, or a named agent.
    pub actor: String,
    pub role: Role,
    /// The person an agent acted for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    pub sha: String,
    pub at: String,
    /// Markdown, typically numbered points citing file:line. On a request, the author's summary
    /// of the submission (what was tested, what not, the evidence it fails without the fix): what
    /// the reviewer reads before the diff (mf-nqs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comments: Option<String>,
    /// On a request: the branch whose last reviewed commit this one continues (`mf review request
    /// --replaces <branch>`), so a reviewer diffs from there (mf-nqs). A full ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    /// Set only on a verdict carried to a rebased head: the commit whose verdict it was
    /// (mf-wbi.6 review). Never stored on the original review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<String>,
}

#[derive(Debug)]
pub enum Error {
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    /// The gate said no; the body explains why.
    Refused(Value),
    /// Retention expired it, and the body says what replaced it (mf-3em2): 410.
    Gone(Value),
    /// Over a size cap ([serve] max_push_mib): 413.
    TooLarge(String),
    /// Over a count or rate cap ([serve] max_tokens, mints_per_hour): 429.
    TooMany(String),
    /// A cached read that has no copy yet and whose build did not finish in time: 503.
    Unavailable(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error::Internal(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Internal(e.into())
    }
}

/// The message a person reads: the reason without mf's own error kind around it, for a command's
/// line or a log.
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::BadRequest(m) | Error::Forbidden(m) | Error::NotFound(m) | Error::TooLarge(m) | Error::TooMany(m) | Error::Unavailable(m) => f.write_str(m),
            Error::Gone(v) => f.write_str(v.get("error").and_then(Value::as_str).unwrap_or("gone")),
            Error::Refused(v) => f.write_str(v.get("error").and_then(Value::as_str).unwrap_or("refused")),
            Error::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A human approval: some owner's latest verdict on `sha` is approve, and no owner's latest
/// verdict on it asks for changes.
pub fn approved(reviews: &[Review], sha: &str) -> bool {
    let mut latest: Vec<&Review> = vec![];
    for r in reviews.iter().filter(|r| matches!(r.verdict.as_str(), "approve" | "changes") && r.sha == sha) {
        latest.retain(|x| x.actor != r.actor);
        latest.push(r);
    }
    latest.iter().any(|r| r.verdict == "approve") && !latest.iter().any(|r| r.verdict == "changes")
}

/// The epic an issue belongs to: its id up to the first `.` (mf-7b2.13's is mf-7b2), or
/// none for a top-level issue (mf-grr.1).
pub fn epic_of(issue: &str) -> Option<String> {
    issue.split_once('.').map(|(e, _)| e.to_string())
}

/// The Beads issue an agent branch works on: `agent/<issue>-<slug>`, where an
/// issue id is `<prefix>-<id>` with optional `.N` child suffixes
/// (`agent/mf-8xx.1-review-verdicts` -> `mf-8xx.1`). None for other branches.
pub fn issue_of(full_ref: &str) -> Option<String> {
    let rest = full_ref.strip_prefix("refs/heads/agent/")?;
    let (prefix, after) = rest.split_once('-')?;
    let starts_alpha = prefix.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    if !starts_alpha || !prefix.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
        return None;
    }
    let id: String = after.chars().take_while(|c| *c != '-').collect();
    let mut parts = id.split('.');
    let hash = parts.next()?;
    let hash_ok = !hash.is_empty() && hash.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let children_ok = parts.all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    (hash_ok && children_ok).then(|| format!("{prefix}-{id}"))
}

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Where a repo's "its queue answer is out of date" flag lives. A file, not only a static: a push
/// arrives in the `mf hook post-receive` process, whose memory this server's does not share.
pub(crate) fn queue_dirty_marker(root: &std::path::Path, repo: &str) -> PathBuf {
    root.join("queue-dirty").join(repo)
}

/// The whole-board cache's own dirty mark, beside the merge queue view's (mf-cv9): a write marks
/// both, and each build takes only its own, so one cache consuming a mark never hides a write from
/// the other.
pub(crate) fn queue_board_dirty_marker(root: &std::path::Path, repo: &str) -> PathBuf {
    root.join("queue-dirty").join(format!("{repo}.board"))
}

/// Says a repo's cached queue answers are out of date (mf-g5o). Cheap enough for every write path.
pub fn mark_queue_dirty(root: &std::path::Path, repo: &str) {
    // Its waiters look again (mf-i3lj): every write path that changes what a status says calls this.
    crate::changes::bump(repo);
    for p in [queue_dirty_marker(root, repo), queue_board_dirty_marker(root, repo)] {
        if let Some(dir) = p.parent()
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            eprintln!("mf queue: marking {repo} dirty: creating {}: {e}", dir.display());
        }
        if let Err(e) = std::fs::write(&p, b"") {
            eprintln!("mf queue: marking {repo} dirty: writing {}: {e}", p.display());
        }
    }
}

/// A repo by name under a data root, as every module that works on one checks it.
pub fn repo(root: &Root, name: &str) -> Result<PathBuf> {
    let p = root.repo_path(name).map_err(|e| Error::BadRequest(e.to_string()))?;
    if !p.is_dir() {
        return Err(Error::NotFound(format!("no repo named {name:?}")));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    /// mf-2gc review: the shared modules below forge must not reach back into it. Their
    /// non-test code is read from disk, so moving a forge import back fails here.
    #[test]
    fn shared_modules_do_not_depend_on_forge() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for file in ["audit.rs", "policy.rs", "repoconf.rs", "diff.rs", "client.rs", "client/queue.rs", "client/reviews.rs", "ci_spawn.rs", "passkeys.rs", "issues.rs", "wake.rs", "orphans.rs", "change_requests.rs", "review.rs", "outcome.rs", "packages.rs", "lfs.rs", "hooks.rs", "ci_worker.rs", "clone_gate.rs"] {
            let src = std::fs::read_to_string(root.join(file)).unwrap();
            let live = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(&src);
            let needle = concat!("crate::", "forge");
            assert!(!live.contains(needle), "{file} (non-test code) still reaches into forge");
        }
        let forge = std::fs::read_to_string(root.join("forge.rs")).unwrap();
        assert!(!forge.contains(concat!("crate::", "testfx")), "forge.rs reaches into the test fixture (mf-b38.5)");
    }
}
