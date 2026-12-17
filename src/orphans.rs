//! The nightly orphans report (mf-qqn): per repo, the issues that commits on main name and that are
//! still open (`bd orphans`' question), posted as a comment on one standing bead per repo titled
//! "Open issues named by commits on main". The report creates that bead if it is missing, lists
//! only issues whose Beads status isn't closed, and runs nightly from mf serve (`[orphans]` in
//! mf.toml), not only when someone asks.

use crate::config::Root;
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// The standing bead's title, exactly as created.
const BEAD_TITLE: &str = "Open issues named by commits on main";

/// When the nightly report last ran, in mf.db's meta table (seconds since the epoch).
const LAST: &str = "orphans_last";

/// `[orphans]` in mf.toml. Every field is required.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrphansConfig {
    /// How often each repo's report is posted.
    pub every_hours: u64,
}

impl OrphansConfig {
    pub fn load(root: &Root) -> Result<Option<OrphansConfig>> {
        match crate::config::serve::optional_section(&root.config, "orphans")? {
            None => Ok(None),
            Some(v) => {
                let c: OrphansConfig = v.try_into().with_context(|| format!("{}: [orphans]", root.config.display()))?;
                if c.every_hours == 0 {
                    bail!("{}: [orphans] every_hours must be at least 1", root.config.display());
                }
                Ok(Some(c))
            }
        }
    }
}

/// Posts the report on every repo now: what it did, for the log and `mf orphans`.
pub fn run_once(root: &Root) -> Result<String> {
    let c = crate::store::open(&root.dir)?;
    let rd = std::fs::read_dir(root.repos_dir()).with_context(|| format!("reading {}", root.repos_dir().display()))?;
    let mut repos: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "git") && !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
    repos.sort();
    let mut reported = vec![];
    let mut failed = vec![];
    for r in repos {
        let name = r.file_stem().unwrap().to_string_lossy().to_string();
        match report_repo(root, &c, &name, &r) {
            Ok(n) => reported.push(format!("{name} ({n} open)")),
            Err(e) => failed.push(format!("{name} ({e:#})")),
        }
    }
    if !failed.is_empty() {
        bail!("failed: {}", failed.join("; "));
    }
    Ok(format!("reported {} repo(s): {}", reported.len(), reported.join(", ")))
}

/// Whether a report is due at `now` (seconds since the epoch), and records that it ran.
fn run_if_due_at(root: &Root, c: &OrphansConfig, now: u64) -> Result<Option<String>> {
    let db = crate::store::open(&root.dir)?;
    if let Some(last) = crate::store::meta_get(&db, LAST)?.and_then(|v| v.parse::<u64>().ok())
        && now.saturating_sub(last) < c.every_hours * 3600
    {
        return Ok(None);
    }
    // The night counts even if a repo's Beads can't be reached, so a failed attempt isn't retried
    // every five minutes until it is.
    crate::store::meta_set(&db, LAST, Some(&now.to_string()))?;
    run_once(root).map(Some)
}

/// mf serve's nightly report loop: checks every five minutes whether `every_hours` have passed
/// since the last one (so a deploy's restart doesn't post another report), and only as leader.
pub fn spawn(root: Root, c: OrphansConfig) {
    std::thread::spawn(move || loop {
        crate::serve_lock::as_leader(|| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
            match run_if_due_at(&root, &c, now) {
                Ok(Some(s)) => eprintln!("mf orphans: {s}"),
                Ok(None) => {}
                Err(e) => eprintln!("mf orphans: {e:#}"),
            }
        });
        std::thread::sleep(Duration::from_secs(300));
    });
}

/// One repo: scan commits on main, keep the ids whose issue in this repo's Beads isn't closed,
/// create the standing bead if it is missing, and comment the list on it.
fn report_repo(root: &Root, db: &Connection, repo: &str, path: &Path) -> Result<usize> {
    let commits = main_commits(path)?;
    // Newest first from git log, so the first commit naming an issue is its latest.
    let mut latest: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (sha, subject, message) in commits {
        for id in named_issues(&message) {
            latest.entry(id).or_insert_with(|| (sha.chars().take(7).collect(), subject.clone()));
        }
    }
    let mut open = vec![];
    for (id, (sha, subject)) in latest {
        let Some(v) = crate::issues::try_issue(root, repo, &id)? else { continue };
        let status = v["status"].as_str().unwrap_or("open");
        if status == "closed" {
            continue;
        }
        let title = v["title"].as_str().unwrap_or("").to_string();
        open.push((id, title, status.to_string(), sha, subject));
    }
    let today = chrono::Utc::now().format("%Y-%m-%d");
    let mut text = format!("## Open issues named by commits on main ({today}): {} open\n\n", open.len());
    if open.is_empty() {
        text.push_str("No issue named by a commit on main is still open.\n");
    } else {
        for (id, title, status, sha, subject) in &open {
            text.push_str(&format!("- `{id}` — {title} ({status}) — latest commit `{sha}`: {subject}\n"));
        }
    }
    let idle = idle_branches(root, db, repo, path)?;
    text.push_str(&format!("\n## Unmerged branches idle over 14 days: {}\n\n", idle.len()));
    if idle.is_empty() {
        text.push_str("No unmerged branch has been idle over 14 days.\n");
    } else {
        for (branch, head, owner, days) in &idle {
            text.push_str(&format!("- `{branch}` — owner `{owner}` — idle {days} days (head `{head}`)\n"));
        }
    }
    let key = format!("orphans_bead:{repo}");
    let standing = match crate::store::meta_get(db, &key)? {
        Some(id) => crate::issues::try_issue(root, repo, &id)?.map(|_| id),
        None => None,
    };
    let bead = match standing {
        Some(id) => id,
        None => {
            let id = crate::issues::create_issue(
                root,
                repo,
                serde_json::json!({
                    "title": BEAD_TITLE,
                    "issue_type": "task",
                    "priority": 3,
                    "external_ref": "microforge:orphans",
                    "actor": "microforge",
                    "description": "A nightly report from microforge (mf-qqn): each night it comments here with the issues that commits on main name and that are still open. It creates this bead if it is missing; closing it does not stop the report.",
                }),
            )?;
            crate::store::meta_set(db, &key, Some(&id))?;
            id
        }
    };
    crate::issues::comment(root, repo, &bead, text).with_context(|| format!("commenting on {repo}'s {bead}"))?;
    Ok(open.len())
}

/// Unmerged branches (not on main) whose head commit has been idle for more than 14 days, with
/// their owners (the same owner rule the wake notices use: latest review requester, then the
/// branch's issue assignee, then the last pusher).
fn idle_branches(root: &Root, db: &Connection, repo: &str, path: &Path) -> Result<Vec<(String, String, String, i64)>> {
    let Some(main) = crate::git::resolve(path, crate::base::MAIN)? else { return Ok(vec![]) };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let cutoff = now - 14 * 24 * 3600;
    let mut out = vec![];
    for (full, head, author, committer) in crate::git::unmerged_branch_activity(path, &main)? {
        let dates: Vec<i64> = [author, committer].into_iter().filter(|d| *d > 0).collect();
        let Some(&at) = dates.iter().min() else { continue };
        if at >= cutoff {
            continue;
        }
        let issue = crate::base::issue_of(&full);
        let owner = crate::wake::owner_of(root, db, repo, &full, issue.as_deref()).unwrap_or_else(|| "unknown".into());
        let branch = full.strip_prefix("refs/heads/").unwrap_or(&full).to_string();
        out.push((branch, head, owner, (now - at) / (24 * 3600)));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Commits reachable from `refs/heads/main` (newest first): (full sha, subject, full message).
fn main_commits(repo: &Path) -> Result<Vec<(String, String, String)>> {
    let out = std::process::Command::new("git").arg("--git-dir").arg(repo).args(["log", "--format=%H%x1f%s%x1f%B%x1e", "refs/heads/main"]).output().with_context(|| format!("git log in {}", repo.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        // A repo with no main yet has no commits to report on.
        if err.contains("unknown revision") || err.contains("does not have any commits yet") || err.contains("bad revision") || err.contains("ambiguous argument") {
            return Ok(vec![]);
        }
        bail!("git log refs/heads/main in {}: {}", repo.display(), err.trim());
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let mut commits = vec![];
    for rec in s.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.trim().is_empty() {
            continue;
        }
        let mut p = rec.splitn(3, '\x1f');
        let sha = p.next().unwrap_or("").trim().to_string();
        let subject = p.next().unwrap_or("").trim().to_string();
        let message = p.next().unwrap_or("").to_string();
        if !sha.is_empty() {
            commits.push((sha, subject, message));
        }
    }
    Ok(commits)
}

fn word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// Beads issue ids named in `text`: `<prefix>-<hash>` with optional `.N` children (mf-1l2.8),
/// bounded by non-word characters and no trailing `-` (so a branch like `agent/mf-55v-split`
/// isn't read as `mf-55v`). Words that look like ids (`utf-8`, `non-zero`) are returned too;
/// the caller checks each against the repo's Beads, where they aren't issues.
pub(crate) fn named_issues(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_lowercase() {
            i += 1;
            continue;
        }
        if i > 0 && word_char(b[i - 1]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && (b[i].is_ascii_lowercase() || b[i].is_ascii_digit()) {
            i += 1;
        }
        if i >= b.len() || b[i] != b'-' {
            continue;
        }
        i += 1;
        let hash = i;
        while i < b.len() && (b[i].is_ascii_lowercase() || b[i].is_ascii_digit()) {
            i += 1;
        }
        if i == hash {
            continue;
        }
        loop {
            let save = i;
            if i < b.len() && b[i] == b'.' {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 1 {
                    i = j;
                    continue;
                }
            }
            i = save;
            break;
        }
        // A trailing '.' can end a sentence; a '.' naming a child (mf-1.foo) rejects the token.
        let broken = match b.get(i) {
            None => true,
            Some(&b'.') => b.get(i + 1).is_none_or(|n| !n.is_ascii_alphanumeric()),
            Some(&c) => !word_char(c),
        };
        if !broken {
            continue;
        }
        out.push(text[start..i].to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git").current_dir(dir).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    #[derive(Default)]
    struct FakeState {
        /// id -> (title, status)
        issues: HashMap<String, (String, String)>,
        creates: Vec<serde_json::Value>,
        comments: Vec<(String, serde_json::Value)>,
        next: usize,
    }

    struct FakeBd {
        url: String,
        state: Arc<Mutex<FakeState>>,
    }

    fn fake_bd(issues: &[(&str, &str, &str)]) -> FakeBd {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let state = Arc::new(Mutex::new(FakeState::default()));
        {
            let mut st = state.lock().unwrap();
            for (id, title, status) in issues {
                st.issues.insert(id.to_string(), (title.to_string(), status.to_string()));
            }
        }
        let ss = state.clone();
        std::thread::spawn(move || {
            for mut r in server.incoming_requests() {
                let method = r.method().as_str().to_string();
                let path = r.url().to_string();
                let mut body = String::new();
                let _ = r.as_reader().read_to_string(&mut body);
                let body: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                let (code, answer) = {
                    let mut st = ss.lock().unwrap();
                    match (method.as_str(), path.as_str()) {
                        ("GET", p) if p.starts_with("/v0/beads/issues/") => {
                            let id = p.trim_start_matches("/v0/beads/issues/");
                            match st.issues.get(id) {
                                Some((title, status)) => (200, serde_json::json!({ "id": id, "title": title, "status": status })),
                                None => (404, serde_json::json!({ "error": "not found" })),
                            }
                        }
                        ("POST", "/v0/beads/issues") => {
                            st.next += 1;
                            let id = format!("orphans-bead-{}", st.next);
                            let title = body["title"].as_str().unwrap_or("").to_string();
                            st.issues.insert(id.clone(), (title, "open".to_string()));
                            st.creates.push(body.clone());
                            (200, serde_json::json!({ "id": id }))
                        }
                        ("POST", p) if p.starts_with("/v0/beads/issues/") && p.ends_with("/comments") => {
                            let id = p.trim_start_matches("/v0/beads/issues/").trim_end_matches("/comments").to_string();
                            st.comments.push((id, body.clone()));
                            (200, serde_json::json!({}))
                        }
                        _ => (404, serde_json::json!({ "error": "no route" })),
                    }
                };
                let a = answer.to_string();
                let response = tiny_http::Response::from_string(a).with_status_code(code).with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
                let _ = r.respond(response);
            }
        });
        FakeBd { url, state }
    }

    fn repo_with_main(d: &Path, root: &Root, name: &str, on_main: &[&str], on_side: &[&str]) {
        let repo = root.repos_dir().join(format!("{name}.git"));
        sh(d, &["init", "-q", "--bare", repo.to_str().unwrap()]);
        let work = d.join(format!("work-{name}"));
        std::fs::create_dir_all(&work).unwrap();
        sh(&work, &["init", "-q", "-b", "main"]);
        for (n, m) in on_main.iter().enumerate() {
            std::fs::write(work.join(format!("f{n}")), m).unwrap();
            sh(&work, &["add", "-A"]);
            sh(&work, &["commit", "-q", "-m", m]);
        }
        if !on_side.is_empty() {
            sh(&work, &["checkout", "-q", "-b", "side"]);
            for (n, m) in on_side.iter().enumerate() {
                std::fs::write(work.join(format!("s{n}")), m).unwrap();
                sh(&work, &["add", "-A"]);
                sh(&work, &["commit", "-q", "-m", m]);
            }
            sh(&work, &["checkout", "-q", "main"]);
        }
        sh(&work, &["push", "-q", repo.to_str().unwrap(), "main:refs/heads/main"]);
    }

    fn write_config(root: &Root, bd_url: &str) {
        std::fs::write(&root.config, format!("[beads]\nurl = \"{bd_url}\"\n")).unwrap();
    }

    #[test]
    fn named_issues_reads_ids_and_skips_branch_names_and_longer_tokens() {
        assert_eq!(named_issues("fix: a thing (mf-1l2.8)"), vec!["mf-1l2.8"]);
        assert_eq!(named_issues("agent/mf-55v-split-client and mf-2-more"), Vec::<String>::new());
        assert_eq!(named_issues("see mf-p2p, mf-8sr.4."), vec!["mf-p2p", "mf-8sr.4"]);
    }

    #[test]
    fn the_report_lists_only_open_issues_named_by_main_commits_on_one_standing_bead() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let bd = fake_bd(&[("mf-1", "One thing", "open"), ("mf-2", "Two thing", "in_progress"), ("mf-3", "Three thing", "closed"), ("mf-4", "Only on a side branch", "open")]);
        write_config(&root, &bd.url);
        repo_with_main(
            d.path(),
            &root,
            "r",
            &[
                "fix: first (mf-1)",
                "feat: second (mf-2)",
                "fix: third (mf-3)",
                "chore: non-zero utf-8 words, no issue here (mf-not-there)",
            ],
            &["side work (mf-4)"],
        );
        let out = run_once(&root).unwrap();
        assert!(out.contains("r (2 open)"), "{out}");
        {
            let st = bd.state.lock().unwrap();
            assert_eq!(st.creates.len(), 1, "{:?}", st.creates);
            assert_eq!(st.creates[0]["title"], BEAD_TITLE);
            assert_eq!(st.creates[0]["external_ref"], "microforge:orphans");
            assert_eq!(st.comments.len(), 1, "{:?}", st.comments);
            assert_eq!(st.comments[0].0, "orphans-bead-1");
            assert_eq!(st.comments[0].1["author"], "microforge");
            let text = st.comments[0].1["text"].as_str().unwrap();
            assert!(text.contains("`mf-1` — One thing (open)") && text.contains("`mf-2` — Two thing (in_progress)"), "{text}");
            assert!(text.contains("latest commit") && text.contains("fix: first (mf-1)"), "{text}");
            assert!(!text.contains("mf-3") && !text.contains("mf-4") && !text.contains("utf-8") && !text.contains("non-zero") && !text.contains("mf-not-there"), "closed, off-main and non-issues are left out:\n{text}");
        }
        // A second night: the same standing bead, no new one, and a closed issue drops off the list.
        bd.state.lock().unwrap().issues.get_mut("mf-1").unwrap().1 = "closed".into();
        let out = run_once(&root).unwrap();
        assert!(out.contains("r (1 open)"), "{out}");
        {
            let st = bd.state.lock().unwrap();
            assert_eq!((st.creates.len(), st.comments.len()), (1, 2), "{:?}", st.comments);
            let text = st.comments[1].1["text"].as_str().unwrap();
            assert!(text.contains("`mf-2`") && !text.contains("`mf-1`"), "{text}");
        }
        // If the standing bead is gone from Beads, the next report makes a new one and comments there.
        bd.state.lock().unwrap().issues.remove("orphans-bead-1");
        run_once(&root).unwrap();
        {
            let st = bd.state.lock().unwrap();
            assert_eq!((st.creates.len(), st.comments.len()), (2, 3), "{:?}", st.comments);
            assert_eq!(st.comments[2].0, "orphans-bead-2");
        }
    }


    #[test]
    fn the_report_lists_idle_unmerged_branches_with_their_owners_but_not_fresh_or_archived_ones() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let bd = fake_bd(&[]);
        write_config(&root, &bd.url);
        repo_with_main(d.path(), &root, "r", &["initial commit"], &[]);
        let repo = root.repos_dir().join("r.git");
        let work = d.path().join("work-r");
        // A branch whose head commit was authored and committed 30 days ago, last pushed by dev1.
        sh(&work, &["checkout", "-q", "-b", "agent/mf-55v-old"]);
        std::fs::write(work.join("old"), "old").unwrap();
        sh(&work, &["add", "-A"]);
        let old = std::process::Command::new("git").current_dir(&work).args(["commit", "-q", "-m", "old work (mf-55v)"]).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z").env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z").status().unwrap();
        assert!(old.success());
        sh(&work, &["push", "-q", repo.to_str().unwrap(), "agent/mf-55v-old:refs/heads/agent/mf-55v-old"]);
        // A fresh unmerged branch is not idle; an archived merged branch is not in refs/heads.
        sh(&work, &["checkout", "-q", "-b", "agent/mf-66v-fresh", "main"]);
        std::fs::write(work.join("fresh"), "fresh").unwrap();
        sh(&work, &["add", "-A"]);
        sh(&work, &["commit", "-q", "-m", "fresh work (mf-66v)"]);
        sh(&work, &["push", "-q", repo.to_str().unwrap(), "agent/mf-66v-fresh:refs/heads/agent/mf-66v-fresh"]);
        let head = sh(&work, &["rev-parse", "agent/mf-66v-fresh"]);
        sh(&repo, &["update-ref", &format!("refs/mf/merged/agent/mf-77v-archived/{}", &head[..12]), &head]);
        {
            let c = crate::store::open(&root.dir).unwrap();
            crate::store::set_branch_owner(&c, "r", "refs/heads/agent/mf-55v-old", "dev1").unwrap();
        }
        let out = run_once(&root).unwrap();
        assert!(out.contains("r (0 open)"), "{out}");
        let st = bd.state.lock().unwrap();
        let text = st.comments[0].1["text"].as_str().unwrap();
        assert!(text.contains("`agent/mf-55v-old` — owner `dev1` — idle"), "{text}");
        assert!(!text.contains("agent/mf-66v-fresh"), "a fresh branch is not idle:\n{text}");
        assert!(!text.contains("mf-77v-archived"), "archived branches are not live:\n{text}");
    }

    #[test]
    fn a_repo_with_no_main_reports_nothing_open_and_the_schedule_is_once_a_day() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let bd = fake_bd(&[]);
        write_config(&root, &bd.url);
        let repo = root.repos_dir().join("empty.git");
        sh(d.path(), &["init", "-q", "--bare", repo.to_str().unwrap()]);
        let c = OrphansConfig { every_hours: 24 };
        let day = 24 * 3600;
        let first = run_if_due_at(&root, &c, 10 * day).unwrap().expect("due on a fresh root");
        assert!(first.contains("empty (0 open)"), "{first}");
        assert!(bd.state.lock().unwrap().comments[0].1["text"].as_str().unwrap().contains("0 open"));
        assert!(run_if_due_at(&root, &c, 10 * day + 3600).unwrap().is_none(), "not again within a day");
        {
            let st = bd.state.lock().unwrap();
            assert_eq!((st.creates.len(), st.comments.len()), (1, 1));
        }
        assert!(run_if_due_at(&root, &c, 11 * day).unwrap().is_some(), "due again after 24 hours");
        {
            let st = bd.state.lock().unwrap();
            assert_eq!((st.creates.len(), st.comments.len()), (1, 2));
        }
    }

    #[test]
    fn the_orphans_config_is_checked() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        std::fs::write(&root.config, "[orphans]\nevery_hours = 0\n").unwrap();
        assert!(OrphansConfig::load(&root).is_err());
        std::fs::write(&root.config, "[orphans]\nevery_hours = 24\n").unwrap();
        assert_eq!(OrphansConfig::load(&root).unwrap().unwrap().every_hours, 24);
        std::fs::write(&root.config, "[orphans]\nevery_hours = 24\nother = 1\n").unwrap();
        assert!(OrphansConfig::load(&root).is_err());
    }
}
