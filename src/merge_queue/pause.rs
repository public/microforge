//! An owner's pause of one repo's merge queue (mf-zy1d, 2026-12-22: main went red in CI job
//! checkouts, and the queue bisected and dropped innocent branches ahead of the fix). While a
//! repo is paused its queue takes no step: no new candidates, spools, drops or merges. A run
//! already going finishes, and the queue acts on its verdict once resumed. `mf merge --queue`
//! still takes entries. Kept in mf.db (`queue_paused`), so a restart stays paused.

use super::*;

/// Who paused a repo's queue, why, and when (RFC 3339).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Paused {
    pub repo: String,
    pub by: String,
    pub why: String,
    pub at: String,
}

impl Paused {
    /// What `mf queue` and the page say of it.
    pub fn said(&self) -> String {
        format!("paused by {}: {}", self.by, self.why)
    }
}

/// The repo's pause, if its queue is paused. An unreadable mf.db reads as not paused: the
/// pause is an owner's convenience, not a lock the queue's safety rests on.
pub fn paused(root: &Root, repo: &str) -> Option<Paused> {
    let c = db_root(root).ok()?;
    c.query_row("SELECT repo, by, why, at FROM queue_paused WHERE repo = ?1", [repo], |r| Ok(Paused { repo: r.get(0)?, by: r.get(1)?, why: r.get(2)?, at: r.get(3)? }))
        .optional()
        .ok()
        .flatten()
}

fn owner_only(p: &Principal, repo: &str, what: &str) -> Result<()> {
    if p.role != Role::Owner || !p.may_use(repo) {
        bail!("only an owner may {what} {repo}'s merge queue");
    }
    Ok(())
}

/// Pauses `repo`'s queue with `why`, audited. Pausing a paused queue replaces its reason. Takes
/// the step's lock, so no step is halfway through when it returns.
pub fn pause(forge: &Forge, p: &Principal, repo: &str, why: &str) -> Result<Paused> {
    owner_only(p, repo, "pause")?;
    let why = why.trim();
    if why.is_empty() {
        bail!("say why the queue is paused (-m)");
    }
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let _g = FILE.lock().unwrap();
    let paused = Paused { repo: repo.to_string(), by: p.actor(), why: why.to_string(), at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true) };
    db(forge)?.execute(
        "INSERT INTO queue_paused (repo, by, why, at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(repo) DO UPDATE SET by = excluded.by, why = excluded.why, at = excluded.at",
        rusqlite::params![paused.repo, paused.by, paused.why, paused.at],
    )?;
    forge.audit(&r, p, "merge_queue_pause", json!({ "why": paused.why }));
    crate::base::mark_queue_dirty(&forge.root.dir, repo);
    Ok(paused)
}

/// Resumes `repo`'s queue, audited: the next step goes on where it stood. Returns the pause it
/// ended, or None when it wasn't paused.
pub fn resume(forge: &Forge, p: &Principal, repo: &str) -> Result<Option<Paused>> {
    owner_only(p, repo, "resume")?;
    let r = forge.repo(repo).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let _g = FILE.lock().unwrap();
    let was = paused(&forge.root, repo);
    if was.is_some() {
        db(forge)?.execute("DELETE FROM queue_paused WHERE repo = ?1", [repo])?;
        forge.audit(&r, p, "merge_queue_resume", json!({ "paused": was }));
        crate::base::mark_queue_dirty(&forge.root.dir, repo);
    }
    Ok(was)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfx::fx;

    fn entry(f: &crate::testfx::Fx, branch: &str) -> Entry {
        load(&f.forge).unwrap().into_iter().filter(|e| e.git_ref == format!("refs/heads/{branch}")).max_by_key(|e| e.id).unwrap()
    }

    fn spooled(f: &crate::testfx::Fx, sha: &str) -> i64 {
        db(&f.forge).unwrap().query_row("SELECT COUNT(*) FROM spool WHERE sha = ?1 AND pushed_by = 'mf-queue'", [sha], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_paused_queue_takes_no_step_until_resumed_and_then_acts_on_the_run_that_finished_meanwhile() {
        let f = fx();
        f.commit("agent/p", Some("main"), "p1");
        f.commit("agent/p", None, "p2");
        add(&f.forge, &f.owner, "r", &["agent/p".to_string()], true).unwrap();
        let p = pause(&f.forge, &f.owner, "r", "main is red on mf-shve").unwrap();
        assert_eq!((p.by.as_str(), p.said().as_str()), ("alex", "paused by alex: main is red on mf-shve"));
        step(&f.forge).unwrap();
        let e = entry(&f, "agent/p");
        assert_eq!(e.state, "queued", "no candidate while paused: {e:?}");
        // mf merge --queue still takes branches while paused.
        f.commit("agent/q", Some("main"), "q1");
        add(&f.forge, &f.owner, "r", &["agent/q".to_string()], true).unwrap();
        assert_eq!(entry(&f, "agent/q").state, "queued");
        assert_eq!(resume(&f.forge, &f.owner, "r").unwrap().map(|p| p.why), Some("main is red on mf-shve".to_string()));
        assert!(paused(&f.forge.root, "r").is_none());
        step(&f.forge).unwrap();
        let e = entry(&f, "agent/p");
        assert_eq!(e.state, "rebased", "resumed, it builds its candidate: {e:?}");
        let top = entry(&f, "agent/q").sha.unwrap();
        assert_eq!(spooled(&f, &top), 1, "and runs the batch");
        // Paused with the run going: it finishes, and its pass merges only after the resume.
        pause(&f.forge, &f.owner, "r", "hold on").unwrap();
        f.note_on(&top, "refs/heads/agent/q", "pass", 7, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        assert_eq!(entry(&f, "agent/q").state, "rebased", "no merge while paused");
        resume(&f.forge, &f.owner, "r").unwrap();
        step(&f.forge).unwrap();
        assert_eq!((entry(&f, "agent/p").state.as_str(), entry(&f, "agent/q").state.as_str()), ("merged", "merged"));
    }

    #[test]
    fn only_an_owner_pauses_or_resumes_and_each_is_audited() {
        let f = fx();
        let dev = Principal { user: "dev1".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert!(pause(&f.forge, &dev, "r", "mine").unwrap_err().to_string().contains("only an owner"));
        assert!(pause(&f.forge, &f.owner, "r", "  ").is_err(), "a pause says why");
        pause(&f.forge, &f.owner, "r", "why").unwrap();
        assert!(resume(&f.forge, &dev, "r").is_err());
        assert!(paused(&f.forge.root, "r").is_some(), "still paused");
        resume(&f.forge, &f.owner, "r").unwrap();
        assert_eq!(resume(&f.forge, &f.owner, "r").unwrap(), None, "resuming a running queue is no error");
        let audit = f.forge.audit_show("r").unwrap().to_string();
        assert!(audit.contains("merge_queue_pause") && audit.contains("merge_queue_resume"), "{audit}");
    }

    #[test]
    fn mf_queue_and_the_queue_page_say_who_paused_it_and_why() {
        let f = fx();
        f.commit("agent/s", Some("main"), "s1");
        add(&f.forge, &f.owner, "r", &["agent/s".to_string()], true).unwrap();
        pause(&f.forge, &f.owner, "r", "main is red").unwrap();
        let q = f.forge.queue(Some("r")).unwrap();
        let row = q.as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/s").unwrap().clone();
        assert_eq!(row["merge_queue"]["paused"], "paused by alex: main is red", "{row}");
        let said = crate::client::queue::queue_by_issue(&q);
        assert!(said.contains("r:\n  merge queue paused by alex: main is red"), "{said}");
        assert!(said.contains("  merge queue: n=7 "), "the stats line comes too: {said}");
        assert!(said.contains("merge queue #1 (paused by alex: main is red)"), "{said}");
        let page = f.forge.merge_queue_known(Some("r")).unwrap();
        assert_eq!(page["paused"]["why"], "main is red", "{page}");
        resume(&f.forge, &f.owner, "r").unwrap();
        let q = f.forge.queue(Some("r")).unwrap();
        assert!(!crate::client::queue::queue_by_issue(&q).contains("paused"));
    }
}
