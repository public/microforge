//! Repo upkeep (mf-abr). git's own auto gc keeps unreachable objects for two weeks
//! (gc.pruneExpire), and CI notes, rewritten agent branches and the merge queue's rebases make
//! them faster than that, so every push's auto gc warned "too many unreachable loose objects"
//! and did little. mf's repos are inside its data root (in a box, its kept volume), so nobody
//! else can prune them: `[maintenance]` in mf.toml has mf serve run `git gc --prune` on each repo
//! on a schedule and clear gc.log. Without the table, mf does none.
//!
//! Pushes and CI checkouts can go on meanwhile: git's gc is safe beside them, a checkout clones
//! with --no-local (copying objects), and only objects unreachable for `prune_hours` go (mf-0m7k:
//! days were too long; see PRUNE_HOURS_DEFAULT).

use crate::config::Root;
use anyhow::{Context, Result, bail};
use std::time::Duration;

/// Unreachable objects younger than this stay when mf.toml names no prune age (mf-0m7k): days were
/// too long (a day's merge-tree checks, queue rebuilds and rewritten notes left ~58k loose objects
/// in wicket.git, past git's 6,700 auto-gc limit), and anything a running step still uses is either
/// reachable (candidates and in-flight merges hold refs) or written within its run, well under this.
pub const PRUNE_HOURS_DEFAULT: u64 = 3;

/// `[maintenance]` in mf.toml: `every_hours`, and at most one of `prune_hours` (default
/// PRUNE_HOURS_DEFAULT) and `prune_days` (the older form).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceConfig {
    /// How often each repo is gc'd.
    pub every_hours: u64,
    /// Unreachable objects older than this many hours go (at least 1).
    #[serde(default)]
    pub prune_hours: Option<u64>,
    /// Unreachable objects older than this many days go (at least 1 in mf.toml; 0, all of them,
    /// only from code: tests).
    #[serde(default)]
    pub prune_days: Option<u64>,
}

impl MaintenanceConfig {
    pub fn load(root: &Root) -> Result<Option<MaintenanceConfig>> {
        match crate::config::serve::optional_section(&root.config, "maintenance")? {
            None => Ok(None),
            Some(v) => {
                let c: MaintenanceConfig = v.try_into().with_context(|| format!("{}: [maintenance]", root.config.display()))?;
                if c.every_hours == 0 {
                    bail!("{}: [maintenance] every_hours must be at least 1", root.config.display());
                }
                if c.prune_hours.is_some() && c.prune_days.is_some() {
                    bail!("{}: [maintenance] has prune_hours and prune_days: give one", root.config.display());
                }
                // A pass sets gc.pruneExpire to its age, so every auto gc after a push prunes at it:
                // at 0 that took a queue step's merge-tree/commit-tree objects, or an audit
                // append's, before their ref was set (mf-0m7k review).
                if c.prune_hours == Some(0) || c.prune_days == Some(0) {
                    bail!("{}: [maintenance] prune_hours and prune_days must be at least 1: a running step's new objects aren't referenced yet", root.config.display());
                }
                Ok(Some(c))
            }
        }
    }

    /// git's expiry for unreachable objects (`--prune=`, `gc.pruneExpire`).
    pub fn prune_expire(&self) -> String {
        match (self.prune_hours, self.prune_days) {
            (_, Some(0)) => "now".to_string(),
            (None, Some(d)) => format!("{d}.days.ago"),
            (h, _) => format!("{}.hours.ago", h.unwrap_or(PRUNE_HOURS_DEFAULT)),
        }
    }
}

/// Loose objects in a repo, as `git count-objects -v` counts them.
fn loose_objects(repo: &std::path::Path) -> Option<u64> {
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["count-objects", "-v"]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.strip_prefix("count: ")?.trim().parse().ok())
}

/// gc every repo once: what it did, for the log. Each repo's pass is in its audit log too
/// (`maintenance`, mf-0m7k): mf serve's stderr goes nowhere in a box, and the deployed pass could
/// not be seen to run.
pub fn run_once(root: &Root, c: &MaintenanceConfig) -> Result<String> {
    let prune = c.prune_expire();
    let mf = crate::config::Principal { user: "mf".into(), role: crate::config::Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    let mut done = vec![];
    let mut failed = vec![];
    let rd = std::fs::read_dir(root.repos_dir()).with_context(|| format!("reading {}", root.repos_dir().display()))?;
    let mut repos: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "git") && !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
    repos.sort();
    for r in repos {
        let name = r.file_stem().unwrap().to_string_lossy().to_string();
        // gc.log makes every later auto gc stop and repeat its warning until it's gone: cleared
        // on every pass, whatever this gc does.
        let _ = std::fs::remove_file(r.join("gc.log"));
        // Auto gc between passes prunes at the same age, not git's two weeks; never "now" (only a
        // config built in code has it), which would race every running step.
        // The marker says the value is mf's, so mf serve without [maintenance] takes it back
        // (mf-8qo6) and never an expiry someone set by hand.
        if prune != "now" {
            let _ = git_config(&r, &["gc.pruneExpire", &prune]);
            let _ = git_config(&r, &[OURS, &prune]);
        }
        let before = loose_objects(&r);
        let out = std::process::Command::new("git").arg("--git-dir").arg(&r).args(["gc", "--quiet", &format!("--prune={prune}")]).output()?;
        let _ = std::fs::remove_file(r.join("gc.log"));
        // Its packs changed under its open readers: the next read opens new ones (mf-mobl).
        crate::git_reads::forget(&r);
        let after = loose_objects(&r);
        let error = (!out.status.success()).then(|| String::from_utf8_lossy(&out.stderr).trim().to_string());
        let said = serde_json::json!({ "prune": prune, "loose_before": before, "loose_after": after, "ok": error.is_none(), "error": error });
        if let Err(e) = crate::audit::append(&r, &mf, "maintenance", said) {
            eprintln!("mf maintenance: {name}: auditing its pass: {e:#}");
        }
        match error {
            None => done.push(name),
            Some(e) => failed.push(format!("{name} ({e})")),
        }
    }
    // The same clock runs LFS's GC (mf-1l2.6): an unreferenced object past [lfs] gc_grace_days
    // leaves the store and cache here, once per maintenance pass. Without [lfs] it does nothing.
    let lfs = match crate::lfs::gc_pass(root, false) {
        Ok(r) => r,
        Err(e) => {
            failed.push(format!("lfs gc ({e:#})"));
            None
        }
    };
    // After a list pass that finished completely, the second-way check runs inside mf serve and
    // writes its result beside the list; it switches nothing on (mf-757z).
    if let Some(r) = &lfs
        && r.list_only
    {
        match crate::lfs::gc_check(root) {
            Ok(c) => eprintln!("mf lfs gc: check: {}", c.result_line()),
            Err(e) => eprintln!("mf lfs gc: check failed: {e:#}"),
        }
    }
    // The one-time archive pass runs with maintenance too (mf-dlf.6): only branches mf's audit
    // already records as merged, and only while they still point at the landed head.
    let archived = match crate::archive::archive_recorded(root) {
        Ok(v) => v.len(),
        Err(e) => {
            failed.push(format!("archive ({e:#})"));
            0
        }
    };
    if !failed.is_empty() {
        bail!("gc'd {}; failed: {}", done.join(", "), failed.join("; "));
    }
    let mut said = format!("gc'd {} repo(s), pruning objects unreachable since {prune}", done.len());
    if let Some(r) = lfs {
        said.push_str(&format!("; lfs: {}", r.summary()));
    }
    if archived > 0 {
        said.push_str(&format!("; archived {archived} merged branch(es)"));
    }
    Ok(said)
}

/// The repo config key a pass sets beside `gc.pruneExpire`, holding the same value: the expiry is
/// mf's own while the two agree.
const OURS: &str = "mf.maintenance.pruneExpire";

fn git_config(repo: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).arg("config").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// mf serve with no `[maintenance]` (mf-8qo6): the `gc.pruneExpire` a pass left in each repo goes,
/// so git's auto gc keeps unreachable objects its own two weeks again, as docs/how-to/repo-upkeep.md says. Only a
/// value the pass marked as its own, and still unchanged, is unset. Returns the repos cleared.
pub fn clear_own_prune_expire(root: &Root) -> Result<Vec<String>> {
    let rd = match std::fs::read_dir(root.repos_dir()) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("reading {}", root.repos_dir().display())),
    };
    let mut repos: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "git") && !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
    repos.sort();
    let mut cleared = vec![];
    for r in repos {
        let Some(ours) = git_config(&r, &["--get", OURS]) else { continue };
        if git_config(&r, &["--get", "gc.pruneExpire"]).as_deref() == Some(ours.as_str()) {
            if git_config(&r, &["--unset-all", "gc.pruneExpire"]).is_none() {
                bail!("{}: unsetting gc.pruneExpire", r.display());
            }
            cleared.push(r.file_stem().unwrap().to_string_lossy().to_string());
        }
        // Changed by hand since: it stays, and so is no longer mf's.
        let _ = git_config(&r, &["--unset-all", OURS]);
    }
    Ok(cleared)
}

/// mf serve's start: its `[maintenance]`, or with none, the expiry an earlier one left in each repo
/// goes with it (mf-8qo6), said on stderr.
pub fn at_serve_start(root: &Root) -> Result<Option<MaintenanceConfig>> {
    let c = MaintenanceConfig::load(root)?;
    if c.is_none() {
        match clear_own_prune_expire(root) {
            Ok(v) if !v.is_empty() => eprintln!("mf serve: no [maintenance]: unset the gc.pruneExpire it had set in {}", v.join(", ")),
            Ok(_) => {}
            Err(e) => eprintln!("mf serve: no [maintenance]: {e:#}"),
        }
    }
    Ok(c)
}

/// mf serve's upkeep loop: ten minutes after start (out of a deploy's way), then every
/// `every_hours`.
pub fn spawn(root: Root, c: MaintenanceConfig) {
    std::thread::spawn(move || {
        let mut wait = Duration::from_secs(600);
        loop {
            std::thread::sleep(wait);
            crate::serve_lock::as_leader(|| match run_once(&root, &c) {
                Ok(s) => eprintln!("mf maintenance: {s}"),
                Err(e) => eprintln!("mf maintenance: {e:#}"),
            });
            wait = Duration::from_secs(c.every_hours * 3600);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &std::path::Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git").current_dir(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
            .output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    #[test]
    fn unreachable_objects_go_and_gc_log_is_cleared() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let repo = root.repos_dir().join("r.git");
        sh(d.path(), &["init", "-q", "--bare", repo.to_str().unwrap()]);
        // An object nothing refers to, and a gc.log left by an earlier auto gc.
        let blob = {
            let mut c = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(["hash-object", "-w", "--stdin"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
            use std::io::Write;
            c.stdin.take().unwrap().write_all(b"unreachable").unwrap();
            String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
        };
        std::fs::write(repo.join("gc.log"), "warning: There are too many unreachable loose objects").unwrap();
        let out = run_once(&root, &MaintenanceConfig { every_hours: 24, prune_hours: None, prune_days: Some(0) }).unwrap();
        assert!(out.contains("gc'd 1 repo"), "{out}");
        assert!(!repo.join("gc.log").exists());
        let gone = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(["cat-file", "-e", &blob]).status().unwrap();
        assert!(!gone.success(), "the unreachable object is pruned");
        let set = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(["config", "gc.pruneExpire"]).output().unwrap();
        assert!(!set.status.success(), "'now' is never left for auto gc: {}", String::from_utf8_lossy(&set.stdout));
    }

    fn blob(repo: &std::path::Path, text: &str) -> String {
        let mut c = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["hash-object", "-w", "--stdin"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        use std::io::Write;
        c.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
    }

    /// Sets a loose object's mtime `hours` back: git's prune expiry reads it.
    fn age(repo: &std::path::Path, oid: &str, hours: u64) {
        let p = repo.join("objects").join(&oid[..2]).join(&oid[2..]);
        let t = std::time::SystemTime::now() - Duration::from_secs(hours * 3600);
        std::fs::File::open(&p).unwrap().set_modified(t).unwrap();
    }

    fn exists(repo: &std::path::Path, oid: &str) -> bool {
        std::process::Command::new("git").arg("--git-dir").arg(repo).args(["cat-file", "-e", oid]).status().unwrap().success()
    }

    #[test]
    fn a_pass_prunes_unreachable_objects_past_hours_and_keeps_recent_or_reachable_ones_and_says_so() {
        // mf-0m7k: prune_days = 3 left a day's ~58k loose objects in wicket.git (gc.log came back).
        // An hour-scale expiry prunes those, and never what a running step may use: a recent
        // object no ref names yet, or anything a ref (a candidate, an in-flight merge) reaches.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let repo = root.repos_dir().join("r.git");
        sh(d.path(), &["init", "-q", "--bare", repo.to_str().unwrap()]);
        let old = blob(&repo, "unreachable for 5 hours");
        age(&repo, &old, 5);
        let recent = blob(&repo, "written by a step still running");
        let held = blob(&repo, "an old object a candidate's ref reaches");
        age(&repo, &held, 5);
        let tree = {
            let mut c = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(["mktree"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
            use std::io::Write;
            c.stdin.take().unwrap().write_all(format!("100644 blob {held}\tf\n").as_bytes()).unwrap();
            String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
        };
        let commit = sh(d.path(), &["--git-dir", repo.to_str().unwrap(), "commit-tree", &tree, "-m", "candidate"]);
        sh(d.path(), &["--git-dir", repo.to_str().unwrap(), "update-ref", "refs/mf/candidates/1", &commit]);
        std::fs::write(repo.join("gc.log"), "warning: There are too many unreachable loose objects").unwrap();

        let c = MaintenanceConfig { every_hours: 3, prune_hours: Some(2), prune_days: None };
        let out = run_once(&root, &c).unwrap();
        assert!(out.contains("2.hours.ago"), "{out}");
        assert!(!exists(&repo, &old), "an unreachable object older than 2 h is pruned");
        assert!(exists(&repo, &recent), "a recent unreachable object stays");
        assert!(exists(&repo, &held), "an old object a ref reaches stays");
        assert!(!repo.join("gc.log").exists(), "gc.log is cleared");
        assert_eq!(sh(d.path(), &["--git-dir", repo.to_str().unwrap(), "config", "gc.pruneExpire"]), "2.hours.ago", "auto gc between passes prunes at the same age");
        let (audit, _) = crate::audit::read(&repo).unwrap();
        let line = audit.lines().find(|l| l.contains("\"maintenance\"")).unwrap_or_else(|| panic!("the pass is in the audit log: {audit}"));
        assert!(line.contains("\"ok\":true") && line.contains("2.hours.ago") && line.contains("loose_before"), "{line}");
    }

    #[test]
    fn prune_age_is_hours_by_default_and_one_form_at_a_time() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        std::fs::write(&root.config, "[maintenance]\nevery_hours = 6\n").unwrap();
        assert_eq!(MaintenanceConfig::load(&root).unwrap().unwrap().prune_expire(), format!("{PRUNE_HOURS_DEFAULT}.hours.ago"));
        std::fs::write(&root.config, "[maintenance]\nevery_hours = 24\nprune_days = 3\n").unwrap();
        assert_eq!(MaintenanceConfig::load(&root).unwrap().unwrap().prune_expire(), "3.days.ago");
        std::fs::write(&root.config, "[maintenance]\nevery_hours = 6\nprune_hours = 2\nprune_days = 3\n").unwrap();
        assert!(MaintenanceConfig::load(&root).is_err(), "both forms");
        std::fs::write(&root.config, "[maintenance]\nevery_hours = 6\nprune_hours = 0\n").unwrap();
        assert!(MaintenanceConfig::load(&root).is_err(), "0 hours would prune a running step's objects");
        std::fs::write(&root.config, "[maintenance]\nevery_hours = 6\nprune_days = 0\n").unwrap();
        assert!(MaintenanceConfig::load(&root).is_err(), "nor 0 days, the older form's 'now'");
    }

    #[test]
    fn removing_maintenance_unsets_the_prune_expire_its_pass_set_at_the_next_start() {
        // mf-8qo6: a pass persists gc.pruneExpire; with [maintenance] gone it stayed, so auto gc
        // kept pruning at hours though docs/how-to/repo-upkeep.md says git keeps two weeks without the table.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let (ours, hand) = (root.repos_dir().join("ours.git"), root.repos_dir().join("hand.git"));
        for r in [&ours, &hand] {
            sh(d.path(), &["init", "-q", "--bare", r.to_str().unwrap()]);
        }
        let get = |r: &std::path::Path| git_config(r, &["--get", "gc.pruneExpire"]);
        std::fs::write(&root.config, "[maintenance]\nevery_hours = 3\nprune_hours = 2\n").unwrap();
        let c = at_serve_start(&root).unwrap().expect("[maintenance] is on");
        run_once(&root, &c).unwrap();
        assert_eq!(get(&ours).as_deref(), Some("2.hours.ago"));
        // Someone sets one repo's expiry by hand afterwards: it isn't mf's to take back.
        sh(d.path(), &["--git-dir", hand.to_str().unwrap(), "config", "gc.pruneExpire", "1.week.ago"]);
        // While the table is there, a start leaves the pass's expiry alone.
        assert!(at_serve_start(&root).unwrap().is_some());
        assert_eq!(get(&ours).as_deref(), Some("2.hours.ago"));

        std::fs::write(&root.config, "").unwrap();
        assert!(at_serve_start(&root).unwrap().is_none());
        assert_eq!(get(&ours), None, "the pass's expiry goes with [maintenance]");
        assert_eq!(get(&hand).as_deref(), Some("1.week.ago"), "one set by hand stays");
        assert_eq!(git_config(&ours, &["--get", OURS]), None, "and so does its marker");
        assert_eq!(git_config(&hand, &["--get", OURS]), None);
        // A start with nothing left to undo, or no repos dir at all, is quiet.
        assert!(clear_own_prune_expire(&root).unwrap().is_empty());
        assert!(clear_own_prune_expire(&Root::new(d.path().join("none"))).unwrap().is_empty());
    }

    #[test]
    fn gc_keeps_an_old_object_reachable_only_from_an_archived_ref() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let repo = root.repos_dir().join("r.git");
        sh(d.path(), &["init", "-q", "--bare", repo.to_str().unwrap()]);
        let archived = blob(&repo, "archived work that must survive gc");
        age(&repo, &archived, 5);
        let tree = {
            let mut c = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(["mktree"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
            use std::io::Write;
            c.stdin.take().unwrap().write_all(format!("100644 blob {archived}\tf\n").as_bytes()).unwrap();
            String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
        };
        let commit = sh(d.path(), &["--git-dir", repo.to_str().unwrap(), "commit-tree", &tree, "-m", "archived"]);
        sh(d.path(), &["--git-dir", repo.to_str().unwrap(), "update-ref", &format!("refs/mf/archived/agent/old/{}", &commit[..12]), &commit]);
        let c = MaintenanceConfig { every_hours: 3, prune_hours: Some(2), prune_days: None };
        run_once(&root, &c).unwrap();
        assert!(exists(&repo, &archived), "an archived ref keeps its commit, tree and blobs");
        assert!(exists(&repo, &commit));
    }

}
