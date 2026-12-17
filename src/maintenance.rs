//! Repo upkeep (mf-abr). git's own auto gc keeps unreachable objects for two weeks
//! (gc.pruneExpire), and CI notes, rewritten agent branches and the merge queue's rebases make
//! them faster than that, so every push's auto gc warned "too many unreachable loose objects"
//! and did little. mf's repos are inside its data root (in a box, its kept volume), so nobody
//! else can prune them: `[maintenance]` in mf.toml has mf serve run `git gc --prune` on each repo
//! on a schedule and clear gc.log. Without the table, mf does none.
//!
//! Pushes and CI checkouts can go on meanwhile: git's gc is safe beside them, a checkout clones
//! with --no-local (copying objects), and only objects unreachable for `prune_days` go.

use crate::config::Root;
use anyhow::{Context, Result, bail};
use std::time::Duration;

/// `[maintenance]` in mf.toml. Every field is required.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceConfig {
    /// How often each repo is gc'd.
    pub every_hours: u64,
    /// Unreachable objects older than this go (0: all of them).
    pub prune_days: u64,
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
                Ok(Some(c))
            }
        }
    }
}

/// gc every repo once: what it did, for the log.
pub fn run_once(root: &Root, c: &MaintenanceConfig) -> Result<String> {
    let prune = if c.prune_days == 0 { "now".to_string() } else { format!("{}.days.ago", c.prune_days) };
    let mut done = vec![];
    let mut failed = vec![];
    let rd = std::fs::read_dir(root.repos_dir()).with_context(|| format!("reading {}", root.repos_dir().display()))?;
    let mut repos: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "git") && !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
    repos.sort();
    for r in repos {
        let name = r.file_stem().unwrap().to_string_lossy().to_string();
        let out = std::process::Command::new("git").arg("--git-dir").arg(&r).args(["gc", "--quiet", &format!("--prune={prune}")]).output()?;
        if out.status.success() {
            // gc.log makes every later auto gc stop and repeat its warning until it's gone.
            let _ = std::fs::remove_file(r.join("gc.log"));
            done.push(name);
        } else {
            failed.push(format!("{name} ({})", String::from_utf8_lossy(&out.stderr).trim()));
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
        let out = run_once(&root, &MaintenanceConfig { every_hours: 24, prune_days: 0 }).unwrap();
        assert!(out.contains("gc'd 1 repo"), "{out}");
        assert!(!repo.join("gc.log").exists());
        let gone = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(["cat-file", "-e", &blob]).status().unwrap();
        assert!(!gone.success(), "the unreachable object is pruned");
    }
}
