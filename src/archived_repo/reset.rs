//! `mf repo reset-once` (mf-heqb): replaces one repository by a fresh one holding only the history
//! of one agreed commit, on a server nobody has a shell on. A switch file shipped with the server
//! asks for it; `mf-start` runs this before `mf serve`, so nothing else is using the data root.
//!
//! The old repository is not deleted: it moves to `<data root>/archive/<repo>-old.git`, read only,
//! and `action = "back"` returns it. The new one gets what the agreed commit reaches as its main,
//! that commit's CI note and an audit log of its own. The rows mf.db holds about the old branches
//! and commits are deleted; grants, tokens and packages stay.
//!
//! Every check is made before anything changes (see [`preflight`]). It does something at most once
//! per version of the file. A run that was killed, or failed after the two repositories had changed
//! places, is finished or undone at the next start ([`recover`]).

#[path = "reset_db.rs"]
mod db;

use self::db::{Identity, Phase, Record};
use super::once::{agreed_list, list_of, report_line};
use super::{NOT_KEPT, check, git_text, marker};
use crate::base::{CI_NOTES, CiNote, MAIN};
use crate::config::Root;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// What the last run did, in the data root.
const STATE: &str = "reset-once.json";

#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    #[default]
    Reset,
    Back,
}

/// The switch file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Switch {
    action: Action,
    /// The repository to replace.
    repo: String,
    /// The repository whose audit log gets the result.
    report: String,
    /// For a reset: the registered archive holding what `repo` has now.
    archive: Option<String>,
    /// For a reset: the commit main is at now.
    old: Option<String>,
    /// For a reset: the commit the new main is at, and its only root.
    tip: Option<String>,
    root: Option<String>,
    /// For a reset: `old`, if its CI result is to count for `tip`, which holds the same files but
    /// whose own run needn't have passed (checks that compare with main find no merge base there).
    ci_from: Option<String>,
    /// For a reset: claimed runner jobs (`remote_jobs` ids) whose run ended long ago, which the
    /// idle check passes over. Each must be `repo`'s, claimed, and silent past [`DEAD_AFTER`].
    #[serde(default)]
    dead_jobs: Vec<i64>,
}

/// How long, at the least, a job named in `dead_jobs` has given no sign of life.
const DEAD_AFTER: i64 = 24 * 3600;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct State {
    /// sha256 of the switch file this is about.
    file: String,
    action: Action,
    repo: String,
    report: String,
    old: String,
    tip: String,
    /// running, unfinished (the repositories have changed places), done or failed.
    result: String,
    step: String,
    /// The commits the history guard refuses, as read before the swap.
    frontier: usize,
    /// The durable intent this attempt belongs to, when it got as far as a move.
    #[serde(default)]
    intent: Option<String>,
    /// Whether the audit log has the result.
    reported: bool,
}

impl State {
    fn save(&self, root: &Root) -> Result<()> {
        let tmp = root.dir.join(format!("{STATE}.tmp"));
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        std::io::Write::write_all(&mut f, serde_json::to_string(self)?.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, root.dir.join(STATE)).context("keeping the result")?;
        sync_dir(&root.dir)
    }

    /// Saves that the run is at `step`, before it starts it.
    fn at(&mut self, root: &Root, step: &str) -> Result<()> {
        (self.step, self.reported) = (step.into(), false);
        self.save(root)
    }

    fn open(&self) -> bool {
        self.result == "running" || self.result == "unfinished"
    }

    fn live(&self, root: &Root) -> Result<PathBuf> {
        root.repo_path(&self.repo)
    }

    /// Where the old repository is kept.
    fn kept(&self, root: &Root) -> PathBuf {
        root.dir.join("archive").join(format!("{}-old.git", self.repo))
    }
}

fn load(root: &Root) -> Result<Option<State>> {
    let path = root.dir.join(STATE);
    match std::fs::read_to_string(&path) {
        Ok(t) => Ok(Some(serde_json::from_str(&t).with_context(|| format!("{} doesn't parse", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Runs what the switch file `file` asks, after finishing what an earlier run left. With neither,
/// does nothing.
pub fn run(root: &Root, file: &Path) -> Result<()> {
    let timing = crate::serve_lock::timing();
    crate::serve_lock::acquire(&root.dir, timing)?.while_held(timing, || locked(root, Some(file)))
}

/// Called under the heartbeating serve lock, before touching any repo or starting workers.
pub fn on_start(root: &Root, file: Option<&Path>) -> Result<()> {
    let result = locked(root, file);
    // A file may be refused cleanly (e.g. an unmet preflight). Only serve if it left no
    // unresolved journal and the currently served side still has the right protection.
    if let Err(e) = &result {
        eprintln!("mf reset-once: {e:#}");
    }
    if load(root)?.is_some_and(|s| s.open() || !s.reported) {
        result.context("repository reset needs recovery before serving")?;
        bail!("repository reset needs recovery before serving");
    }
    let records = db::records(&root.dir)?;
    for r in &records {
        match r.phase {
            Phase::Forward | Phase::Back => bail!("{}: repository reset needs recovery before serving", r.repo),
            Phase::Reset => require_frontier(root, &r.repo, &r.what.frontier)?,
            Phase::Returned => (),
        }
    }
    if records.iter().any(|r| r.armed)
        && let Some(github) = crate::ci_github::GithubRepos::load(root)?
    {
        for r in records.iter().filter(|r| r.armed && github.get(&r.repo).is_some()) {
            db::disarm(&root.dir, &r.repo)?;
        }
    }
    Ok(())
}

/// Direct and queued merges both call here just before moving main. GitHub uses this before
/// serving jobs or importing runs with a mapping, including one changed since startup.
pub fn disarm(root: &Root, repo: &str) -> Result<()> {
    db::disarm(&root.dir, repo)
}

fn locked(root: &Root, file: Option<&Path>) -> Result<()> {
    let mut last = load(root)?;
    recover_before_switch(root, &mut last)?;
    let text = match file.map(std::fs::read_to_string).transpose() {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("reading the reset switch"),
    };
    let sha = text.as_ref().map(|t| hex::encode(Sha256::digest(t.as_bytes())));
    let (Some(text), Some(sha)) = (text, sha) else { return Ok(()) };
    if let Some(s) = last.as_ref().filter(|s| s.file == sha) {
        if s.result != "done" {
            bail!("it {} at step {}", s.result, s.step);
        }
        return Ok(());
    }
    let switch: Switch = toml::from_str(&text).context("the switch file doesn't parse")?;
    root.repo_path(&switch.repo)?;
    root.repo_path(&switch.report)?;
    if switch.report == switch.repo || Some(&switch.report) == switch.archive.as_ref() {
        bail!("report is a repository of its own, not the one replaced or its archive");
    }
    let mut state = State {
        file: sha,
        action: switch.action,
        repo: switch.repo.clone(),
        report: switch.report.clone(),
        old: switch.old.clone().unwrap_or_default(),
        tip: switch.tip.clone().unwrap_or_default(),
        result: "running".into(),
        ..State::default()
    };
    // A "started" line goes into the audit log first: a run that can't say what it does does nothing.
    report_line(root, &state.report, "reset_once", said(&State { result: "started".into(), step: "start".into(), ..state.clone() }))?;
    if let Err(e) = attempt(root, &switch, &mut state) {
        eprintln!("mf reset-once: step {}: {e:#}", state.step);
        // An unresolved move is not a refusal: only the next recovery may make it safe.
        if let Some(r) = matching_record(root, &state)?
            && matches!((state.action, r.phase), (Action::Reset, Phase::Forward | Phase::Reset) | (Action::Back, Phase::Back | Phase::Returned))
        {
            return Err(e).context("repository reset needs recovery");
        }
        state.result = "failed".into();
    }
    finish(root, &mut state)?;
    if state.result != "done" {
        bail!("it {} at step {}", state.result, state.step);
    }
    Ok(())
}

fn said(s: &State) -> serde_json::Value {
    serde_json::json!({ "action": s.action, "repo": s.repo, "result": s.result, "step": s.step, "old": s.old, "tip": s.tip, "frontier": s.frontier })
}

/// Saves the result and writes it into the report repository's audit log.
fn finish(root: &Root, state: &mut State) -> Result<()> {
    state.save(root)?;
    report_line(root, &state.report, "reset_once", said(state))?;
    state.reported = true;
    state.save(root)?;
    println!("reset-once: {} at step {}", state.result, state.step);
    Ok(())
}

fn attempt(root: &Root, s: &Switch, state: &mut State) -> Result<()> {
    remove_scratch(root, &state.repo)?;
    match s.action {
        Action::Reset => reset(root, s, state),
        Action::Back => back(root, state),
    }
}

fn reset(root: &Root, s: &Switch, state: &mut State) -> Result<()> {
    let r = prepare_forward(root, s, state)?;
    apply(root, state, &r)
}

fn prepare_forward(root: &Root, s: &Switch, state: &mut State) -> Result<Record> {
    let (note, frontier) = preflight(root, s, state)?;
    state.at(root, "build")?;
    let live = state.live(root)?;
    let tmp = tempfile::Builder::new().prefix(&scratch_prefix(&state.repo)).tempdir_in(root.repos_dir())?;
    let new = tmp.path().join("new.git");
    build(&new, &live, &state.tip, &note)?;
    std::fs::write(new.join(REPLACEMENT), &state.file)?;
    sync_tree(&new)?;
    let what = Identity {
        id: state.file.clone(), old: state.old.clone(), tip: state.tip.clone(),
        old_refs: digest_refs(&live)?, report: state.report.clone(), frontier,
    };
    let record = Record { repo: state.repo.clone(), what, phase: Phase::Forward, armed: false };
    std::fs::create_dir_all(root.dir.join("archive"))?;
    sync_dir(&root.dir)?;
    state.intent = Some(record.what.id.clone());
    state.at(root, "swap")?;
    rename_repo(&new, &staged(root, &record))?;
    db::init(&root.dir)?;
    db::forward(&root.dir, &record.repo, &record.what)?;
    Ok(record)
}

/// Everything that has to hold before a reset changes anything. Returns the CI note of the commit
/// the new main will be at.
fn preflight(root: &Root, s: &Switch, state: &mut State) -> Result<(String, Vec<String>)> {
    let (Some(archive), Some(old), Some(tip), Some(new_root)) = (&s.archive, &s.old, &s.tip, &s.root) else {
        bail!("a reset needs archive, old, tip and root");
    };
    state.at(root, "repo")?;
    for id in [old, tip, new_root] {
        if !(id.len() == 40 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) {
            bail!("old, tip and root are full commit ids");
        }
    }
    let live = state.live(root)?;
    if !live.is_dir() || marker(&root.dir, &s.repo)?.is_some() {
        bail!("{:?} is not a repository that can be replaced", s.repo);
    }
    if state.kept(root).symlink_metadata().is_ok() {
        bail!("{} is there already", state.kept(root).display());
    }

    state.at(root, "main")?;
    if git_text(&live, &["rev-parse", "--verify", MAIN])?.trim() != old {
        bail!("main is not at the old commit named");
    }

    state.at(root, "target")?;
    let roots = git_text(&live, &["rev-list", "--max-parents=0", tip, "--"]).context("the new commit is not in the repository")?;
    if roots.lines().collect::<Vec<_>>() != [new_root.as_str()] {
        bail!("the new commit does not have the root named, and only it");
    }
    let tree = |c: &str| git_text(&live, &["rev-parse", "--verify", &format!("{c}^{{tree}}")]);
    if tree(tip)? != tree(old)? {
        bail!("the new commit's files are not main's");
    }

    state.at(root, "ci")?;
    let (note, prepared) = passed(&live, old, tip, s.ci_from.as_deref())?;

    state.at(root, "archive")?;
    let now = archived_as_it_is(root, &live, archive)?;

    state.at(root, "idle")?;
    idle(root, &s.repo, &s.dead_jobs)?;
    state.at(root, "github")?;
    require_not_listed(root, &s.repo)?;

    state.at(root, "frontier")?;
    let frontier = guard_covers(root, &s.repo, &live, &now, new_root, &prepared)?;
    state.frontier = frontier.len();
    Ok((note, frontier))
}

/// The CI note the new main gets, and the prepared branch: the run of `tip` passed there and it is
/// still its head. With `ci_from` (only `old`, which has `tip`'s files) the run of `tip` only has
/// to have ended, and `old`'s passing result counts for it, saying so.
fn passed(repo: &Path, old: &str, tip: &str, ci_from: Option<&str>) -> Result<(String, String)> {
    if ci_from.is_some_and(|c| c != old) {
        bail!("ci_from can only name the old main");
    }
    let read = |sha: &str, which: &str| -> Result<(String, CiNote)> {
        let text = crate::git::note_show(repo, CI_NOTES, sha)?.with_context(|| format!("CI has not run on the {which} commit"))?;
        let run = serde_json::from_str::<CiNote>(&text).context("its CI note doesn't parse")?;
        if run.sha != sha {
            bail!("the CI note of the {which} commit is for another");
        }
        Ok((text, run))
    };
    let (mut note, run) = read(tip, "new")?;
    match ci_from {
        None if run.status != "pass" => bail!("CI has not passed on the new commit"),
        None => {}
        Some(_) if !matches!(run.status.as_str(), "pass" | "fail" | "error") => bail!("CI has not ended on the new commit"),
        Some(_) => {}
    }
    let branch = run.git_ref;
    if branch == MAIN || !branch.starts_with("refs/heads/") || git_text(repo, &["rev-parse", "--verify", &branch])?.trim() != tip {
        bail!("the CI run is not on a prepared branch at the new commit");
    }
    if ci_from.is_some() {
        let (_, mut own) = read(old, "old")?;
        if own.status != "pass" {
            bail!("CI has not passed on the old commit");
        }
        own.sha = tip.to_string();
        own.git_ref = MAIN.to_string();
        own.summary = Some(format!("passed as the old main {}, the same tree (the run on this commit ended {})", &old[..12], run.status));
        note = serde_json::to_string(&own)?;
    }
    Ok((note, branch))
}

/// `live`'s refs, once the registered `archive` holds just these (its audit log may be shorter).
fn archived_as_it_is(root: &Root, live: &Path, archive: &str) -> Result<String> {
    let path = root.repo_path(archive)?;
    match check(root)?.remove(archive) {
        Some(Ok(_)) => {}
        Some(Err(e)) => return Err(e.context("the archive is not as registered")),
        None => bail!("no archive {archive:?} is registered"),
    }
    let (archived, now) = (list_of(&path)?, kept_refs(live)?);
    let audit = archived.lines().find_map(|l| l.strip_suffix(crate::audit::AUDIT_REF)).context("the archive has no audit log")?.trim_end();
    if agreed_list(live, &now, audit)?.lines().ne(archived.lines()) {
        bail!("the repository has changed since the archive was made");
    }
    // Matching ref names and ids alone doesn't prove the registered copy can be restored.
    git_text(&path, &["fsck", "--full", "--no-dangling", "--no-progress"]).context("checking the archived repository's objects")?;
    Ok(now)
}

/// The guard must name exactly the roots of the old history. Only the prepared branch identified
/// by CI is left out; an old ref reaching the replacement root is not evidence of a new history.
fn guard_covers(root: &Root, repo: &str, live: &Path, refs: &str, new_root: &str, prepared: &str) -> Result<Vec<String>> {
    let frontier = crate::push_guard::frontier(root, repo).map_err(anyhow::Error::msg)?.commits;
    if frontier.iter().any(|f| f == new_root) {
        bail!("the history guard would refuse the new history");
    }
    let tips: String = refs.lines().filter_map(|l| l.split_once(' ')).filter(|(_, name)| *name != prepared && is_code(name)).map(|(id, _)| format!("{id}\n")).collect();
    let out = crate::hooks::git_with_input(live, &["rev-list", "--max-parents=0", "--stdin"], &tips).map_err(anyhow::Error::msg)?;
    if !out.status.success() {
        bail!("git rev-list: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let roots = String::from_utf8(out.stdout).context("reading the history's roots")?;
    let roots: std::collections::BTreeSet<_> = roots.lines().collect();
    if roots.contains(new_root) {
        bail!("the replacement root is in the old history");
    }
    let listed: std::collections::BTreeSet<_> = frontier.iter().map(String::as_str).collect();
    if listed != roots {
        bail!("the history guard's list lacks {} old root(s) and has {} extra root(s)", roots.difference(&listed).count(), listed.difference(&roots).count());
    }
    Ok(frontier)
}

/// [`list_of`] without mf's scratch refs, which no archive holds.
fn kept_refs(repo: &Path) -> Result<String> {
    Ok(list_of(repo)?.lines().filter(|l| !l.split_once(' ').is_some_and(|(_, n)| NOT_KEPT.iter().any(|p| n.starts_with(p)))).map(|l| format!("{l}\n")).collect())
}

/// Whether a ref holds the project's history, as against mf's records and Beads' database.
fn is_code(name: &str) -> bool {
    !["refs/notes/", "refs/mf/audit", "refs/mf/reviews", "refs/dolt/", "refs/heads/__dolt_remote_info__"].iter().any(|p| name.starts_with(p))
}

/// Nothing of `repo` is queued, waiting for CI or running, apart from the `dead` runner jobs.
fn idle(root: &Root, repo: &str, dead: &[i64]) -> Result<()> {
    let c = crate::store::open(&root.dir)?;
    for id in dead {
        passed_over(&c, repo, *id, chrono::Utc::now().timestamp()).with_context(|| format!("job {id} in dead_jobs"))?;
    }
    let listed = dead.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    let unlisted = format!(" AND state IN ('queued', 'claimed') AND id NOT IN ({listed})");
    for (table, and) in [
        ("spool", ""),
        ("spawn_boxes", ""),
        ("remote_jobs", unlisted.as_str()),
        ("merge_queue", " AND state IN ('queued', 'rebased')"),
        ("when_green", ""),
    ] {
        if !db::table_exists(&c, table)? {
            continue;
        }
        let n: i64 = c.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE repo = ?1{and}"), [repo], |r| r.get(0))?;
        if n > 0 {
            bail!("{n} row(s) in {table}: CI or the merge queue is not done");
        }
    }
    Ok(())
}

/// Says which job the idle check passes over, once it is sure nothing runs it: it is `repo`'s,
/// claimed, and its runner has been silent for longer than [`DEAD_AFTER`] and than the job may run.
fn passed_over(c: &rusqlite::Connection, repo: &str, id: i64, now: i64) -> Result<()> {
    if !db::table_exists(c, "remote_jobs")? {
        bail!("there is no such job");
    }
    let job = crate::store::remote_get(c, id)?.context("there is no such job")?;
    if job.repo != repo {
        bail!("it is another repository's");
    }
    if job.state != "claimed" {
        bail!("it is {}, not claimed", job.state);
    }
    // A runner's fetch sets `started` and no beat, so the latest of the three counts.
    let started = crate::store::remote_started(c, id)?;
    let seen = [job.beat, job.claimed_at, started].into_iter().flatten().max().context("when its runner last answered is not known")?;
    if now.saturating_sub(seen) <= DEAD_AFTER.max(job.timeout_s) {
        bail!("its runner answered too recently to call it dead");
    }
    eprintln!("mf reset-once: passing over dead job {id}: run {} job {}, claimed by {}, last heard of {}", job.run, job.job, job.claimed_by.as_deref().unwrap_or("?"), chrono::DateTime::from_timestamp(seen, 0).map_or_else(|| seen.to_string(), |t| t.to_rfc3339()));
    Ok(())
}

/// A new repository at `new` with `tip` of `old` as its main, its CI note, and nothing else.
fn build(new: &Path, old: &Path, tip: &str, note: &str) -> Result<()> {
    crate::git::init_bare(new)?;
    crate::review::migrate(new)?;
    crate::git::fetch_refs(new, old.to_str().context("the repository's path is not UTF-8")?, &[format!("{tip}:{MAIN}")], &["file".into()])?;
    // git follows tags into what it fetched; only main is wanted.
    let refs = list_of(new)?;
    for name in refs.lines().filter_map(|l| l.split_once(' ')).map(|(_, n)| n).filter(|n| n.starts_with("refs/tags/")) {
        git_text(new, &["update-ref", "-d", name])?;
    }
    git_text(new, &["fsck", "--full", "--no-dangling", "--no-progress"]).context("checking the new repository")?;
    crate::git::note_write(new, CI_NOTES, tip, note)?;
    crate::hooks::install(new)
}

const REPLACEMENT: &str = "mf-reset-id";

fn digest_refs(repo: &Path) -> Result<String> {
    Ok(hex::encode(Sha256::digest(list_of(repo)?.as_bytes())))
}

fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)?.sync_all().with_context(|| format!("syncing {}", dir.display()))
}

fn sync_tree(dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_tree(&entry.path())?;
        } else if entry.file_type()?.is_file() {
            std::fs::File::open(entry.path())?.sync_all()?;
        }
    }
    sync_dir(dir)
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => bail!("{} is not a repository directory", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
    }
}

fn rename_repo(from: &Path, to: &Path) -> Result<()> {
    if present(to)? {
        bail!("{} is already there", to.display());
    }
    std::fs::rename(from, to).with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
    sync_dir(from.parent().context("rename source has no parent")?)?;
    sync_dir(to.parent().context("rename destination has no parent")?)
}

fn staged(root: &Root, r: &Record) -> PathBuf {
    root.dir.join("archive").join(format!(".{}-staged.{}.git", r.repo, r.what.id))
}

fn aside(root: &Root, r: &Record) -> PathBuf {
    root.dir.join("archive").join(format!("{}-new.{}.git", r.repo, r.what.id))
}

fn require_not_listed(root: &Root, repo: &str) -> Result<()> {
    if crate::ci_github::GithubRepos::load(root)?.is_some_and(|g| g.get(repo).is_some()) {
        bail!("{repo:?} is listed in github.toml");
    }
    Ok(())
}

fn require_frontier(root: &Root, repo: &str, want: &[String]) -> Result<()> {
    let mut got = crate::push_guard::frontier(root, repo).map_err(anyhow::Error::msg)?.commits;
    got.sort();
    let mut want = want.to_vec();
    want.sort();
    if got != want {
        bail!("{repo}: the guarded roots must agree with the recorded repository transition");
    }
    Ok(())
}

fn matching_record(root: &Root, state: &State) -> Result<Option<Record>> {
    Ok(db::records(&root.dir)?.into_iter().find(|r| r.repo == state.repo && Some(&r.what.id) == state.intent.as_ref()))
}

/// Start a rollback only for a particular successful, still armed reset, while its new main
/// hasn't moved. Once its intent is durable, it is recovered like any other rename transaction.
fn back(root: &Root, state: &mut State) -> Result<()> {
    let r = prepare_back(root, state)?;
    apply(root, state, &r)
}

fn prepare_back(root: &Root, state: &mut State) -> Result<Record> {
    state.at(root, "repo")?;
    let mut record = db::records(&root.dir)?.into_iter().find(|r| r.repo == state.repo).context("no reset of this repository to undo")?;
    if record.phase != Phase::Reset || !record.armed {
        bail!("this reset is not armed for rollback");
    }
    state.at(root, "github")?;
    require_not_listed(root, &state.repo)?;
    state.at(root, "idle")?;
    idle(root, &state.repo, &[])?;
    state.at(root, "frontier")?;
    require_frontier(root, &state.repo, &[])?;
    state.at(root, "main")?;
    let layout = layout(root, state, &record, &aside(root, &record))?;
    if layout != (Side::New, Side::Old, Side::Missing) {
        bail!("main or the kept repository is not the one this reset recorded");
    }
    state.at(root, "rows")?;
    db::check_back(&root.dir, &record)?;
    state.old.clone_from(&record.what.old);
    state.tip.clone_from(&record.what.tip);
    state.intent = Some(record.what.id.clone());
    state.at(root, "swap")?;
    db::back(&root.dir, &record)?;
    record.phase = Phase::Back;
    Ok(record)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Side {
    Missing,
    Old,
    New,
}

fn identify(path: &Path, what: &Identity) -> Result<Side> {
    if !present(path)? {
        return Ok(Side::Missing);
    }
    let main = git_text(path, &["rev-parse", "--verify", MAIN])?;
    if main.trim() == what.old && digest_refs(path)? == what.old_refs {
        return Ok(Side::Old);
    }
    if main.trim() == what.tip && std::fs::read_to_string(path.join(REPLACEMENT)).is_ok_and(|s| s == what.id) {
        return Ok(Side::New);
    }
    bail!("{} is not either repository in the recorded reset", path.display())
}

fn layout(root: &Root, state: &State, r: &Record, extra: &Path) -> Result<(Side, Side, Side)> {
    Ok((identify(&state.live(root)?, &r.what)?, identify(&state.kept(root), &r.what)?, identify(extra, &r.what)?))
}

fn place_forward(root: &Root, state: &State, r: &Record) -> Result<()> {
    use Side::{Missing, New, Old};
    require_frontier(root, &r.repo, &r.what.frontier)?;
    let (live, kept, new) = (state.live(root)?, state.kept(root), staged(root, r));
    match (r.phase, layout(root, state, r, &new)?) {
        (Phase::Forward, (Old, Missing, New)) => {
            rename_repo(&live, &kept)?;
            rename_repo(&new, &live)?;
        }
        (Phase::Forward, (Missing, Old, New)) => rename_repo(&new, &live)?,
        (Phase::Forward | Phase::Reset, (New, Old, Missing)) => (),
        _ => bail!("repository layout contradicts the recorded forward reset"),
    }
    set_writable(&kept, false).context("making the old repository read only")?;
    if layout(root, state, r, &new)? != (New, Old, Missing) {
        bail!("forward reset did not reach its recorded layout");
    }
    Ok(())
}

fn place_back(root: &Root, state: &State, r: &Record) -> Result<()> {
    use Side::{Missing, New, Old};
    require_frontier(root, &r.repo, &[])?;
    let (live, kept, new) = (state.live(root)?, state.kept(root), aside(root, r));
    match (r.phase, layout(root, state, r, &new)?) {
        (Phase::Back, (New, Old, Missing)) => {
            rename_repo(&live, &new)?;
            set_writable(&kept, true)?;
            rename_repo(&kept, &live)?;
        }
        (Phase::Back, (Missing, Old, New)) => {
            set_writable(&kept, true)?;
            rename_repo(&kept, &live)?;
        }
        (Phase::Back | Phase::Returned, (Old, Missing, New)) => (),
        _ => bail!("repository layout contradicts the recorded rollback"),
    }
    set_writable(&live, true)?;
    crate::hooks::install(&live)?;
    if layout(root, state, r, &new)? != (Old, Missing, New) {
        bail!("rollback did not reach its recorded layout");
    }
    Ok(())
}

/// Every move and recovery uses the same permitted layouts; only a specific durable intent can
/// turn an intermediate layout into a verification of its final layout and the DB transaction.
fn apply(root: &Root, state: &mut State, r: &Record) -> Result<()> {
    require_not_listed(root, &r.repo)?;
    match state.action {
        Action::Reset => place_forward(root, state, r)?,
        Action::Back => place_back(root, state, r)?,
    }
    let live = state.live(root)?;
    // Recovery can see the final layout after rename returned, before either parent sync.
    // Make the placement durable before committing the matching database phase.
    sync_dir(live.parent().context("live repository has no parent")?)?;
    sync_dir(&root.dir.join("archive"))?;
    // A git reader opened by preflight or a previous test must not keep the moved repository.
    crate::git_reads::forget(&live);
    state.at(root, "rows")?;
    if matches!(r.phase, Phase::Forward | Phase::Back) {
        db::finish(&root.dir, r)?;
    }
    if state.action == Action::Reset {
        state.at(root, "audit")?;
        let log = format!("{}:{}", crate::audit::AUDIT_REF, crate::audit::FILE);
        if !git_text(&live, &["cat-file", "blob", &log]).is_ok_and(|t| t.contains("history_reset")) {
            let said = serde_json::json!({ "reset": r.what.id, "old_main": state.old, "new_main": state.tip, "kept": format!("archive/{}-old.git", state.repo), "frontier": state.frontier });
            report_line(root, &state.repo, "history_reset", said)?;
        }
    }
    state.result = "done".into();
    Ok(())
}

fn recover_before_switch(root: &Root, last: &mut Option<State>) -> Result<()> {
    let records = db::records(&root.dir)?;
    for r in records.iter().filter(|r| matches!(r.phase, Phase::Forward | Phase::Back)) {
        if !last.as_ref().is_some_and(|s| {
            s.open() && s.repo == r.repo && s.intent.as_ref() == Some(&r.what.id)
                && matches!((s.action, r.phase), (Action::Reset, Phase::Forward) | (Action::Back, Phase::Back))
        }) {
            bail!("{}: reset journal and pending result disagree", r.repo);
        }
    }
    let Some(state) = last.as_mut().filter(|s| s.open() || !s.reported) else { return Ok(()) };
    if state.open() {
        if let Some(r) = records.iter().find(|r| r.repo == state.repo && Some(&r.what.id) == state.intent.as_ref())
            && matches!((state.action, r.phase), (Action::Reset, Phase::Forward | Phase::Reset) | (Action::Back, Phase::Back | Phase::Returned))
        {
            if state.old != r.what.old || state.tip != r.what.tip || (state.action == Action::Reset && state.report != r.what.report) {
                bail!("reset status disagrees with the recorded repository identities");
            }
            apply(root, state, r)?;
        } else {
            // No rename intent committed: no live paths or repository rows were changed.
            state.result = "failed".into();
        }
    }
    finish(root, state)
}

fn scratch_prefix(repo: &str) -> String {
    format!(".reset-{repo}-")
}

/// Removes the half-made repository a killed run left.
fn remove_scratch(root: &Root, repo: &str) -> Result<()> {
    let prefix = scratch_prefix(repo);
    for e in std::fs::read_dir(root.repos_dir())?.flatten() {
        if e.file_name().to_str().is_some_and(|n| n.starts_with(&prefix)) {
            std::fs::remove_dir_all(e.path()).with_context(|| format!("removing {}", e.path().display()))?;
        }
    }
    Ok(())
}

/// `chmod -R a-w`, or `u+w`. Symlinks are left alone.
fn set_writable(path: &Path, writable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = path.symlink_metadata().with_context(|| format!("finding {}", path.display()))?;
    if meta.is_symlink() {
        return Ok(());
    }
    let mode = meta.permissions().mode() & 0o7777;
    let want = if writable { mode | 0o200 } else { mode & !0o222 };
    if want != mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(want)).with_context(|| format!("changing {}", path.display()))?;
    }
    if meta.is_dir() {
        for e in std::fs::read_dir(path)? {
            set_writable(&e?.path(), writable)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "reset_tests.rs"]
mod tests;
