//! The core every front door calls: the HTTP API, and through it the CLI.
//! Business rules (who may do what, when main may move) live here and in
//! the push hook, nowhere else.

use crate::config::{Principal, Role, Root};
use crate::git;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;

pub const CI_NOTES: &str = "refs/notes/ci";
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub log: String,
}

/// One review of one commit. A commit's note holds a list of these.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Review {
    /// approve (the only verdict in the micro version)
    pub verdict: String,
    pub actor: String,
    pub role: Role,
    pub sha: String,
    pub at: String,
}

#[derive(Debug)]
pub enum Error {
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    /// The gate said no; the body explains why.
    Refused(Value),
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

pub type Result<T> = std::result::Result<T, Error>;

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub struct Forge {
    pub root: Root,
    /// Serialises the server's own writes (notes, main). Pushes are guarded
    /// by git's ref locking; this covers read-check-write sequences.
    write: Mutex<()>,
}

fn require_owner(p: &Principal, what: &str) -> Result<()> {
    if p.role != Role::Owner {
        return Err(Error::Forbidden(format!("only an owner may {what}")));
    }
    Ok(())
}

impl Forge {
    pub fn new(root: Root) -> Forge {
        Forge { root, write: Mutex::new(()) }
    }

    pub fn repo(&self, name: &str) -> Result<PathBuf> {
        let p = self.root.repo_path(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        if !p.is_dir() {
            return Err(Error::NotFound(format!("no repo named {name:?}")));
        }
        Ok(p)
    }

    pub fn repo_list(&self) -> Result<Vec<String>> {
        let mut names: Vec<String> = std::fs::read_dir(self.root.repos_dir())?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".git").map(str::to_string))
            .collect();
        names.sort();
        Ok(names)
    }

    pub fn repo_create(&self, p: &Principal, name: &str) -> Result<Value> {
        require_owner(p, "create repos")?;
        let path = self.root.repo_path(name).map_err(|e| Error::BadRequest(e.to_string()))?;
        if path.exists() {
            return Err(Error::BadRequest(format!("repo {name:?} already exists")));
        }
        git::init_bare(&path)?;
        crate::hooks::install(&path)?;
        Ok(json!({ "name": name, "created": true }))
    }

    fn head(&self, repo: &std::path::Path, branch: &str) -> Result<(String, String)> {
        let full = git::branch_ref(branch).map_err(|e| Error::BadRequest(e.to_string()))?;
        match git::resolve(repo, &full)? {
            Some(sha) => Ok((full, sha)),
            None => Err(Error::NotFound(format!("no branch {branch:?}"))),
        }
    }

    pub fn ci_note(&self, repo: &std::path::Path, sha: &str) -> Result<Option<CiNote>> {
        match git::note_show(repo, CI_NOTES, sha)? {
            None => Ok(None),
            Some(s) => Ok(Some(serde_json::from_str(&s).context("bad CI note")?)),
        }
    }

    pub fn reviews(&self, repo: &std::path::Path, sha: &str) -> Result<Vec<Review>> {
        match git::note_show(repo, REVIEW_NOTES, sha)? {
            None => Ok(vec![]),
            Some(s) => Ok(serde_json::from_str(&s).context("bad review note")?),
        }
    }

    pub fn write_ci_note(&self, repo: &std::path::Path, note: &CiNote) -> Result<()> {
        let _g = self.write.lock().unwrap();
        git::note_write(repo, CI_NOTES, &note.sha, &serde_json::to_string(note).unwrap())?;
        Ok(())
    }

    /// Everything the gate looks at for a branch, and whether it would pass.
    pub fn status(&self, repo_name: &str, branch: &str) -> Result<Value> {
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        let ci = self.ci_note(&repo, &sha)?;
        let reviews = self.reviews(&repo, &sha)?;
        let main = git::resolve(&repo, MAIN)?;
        let reasons = gate_reasons(&repo, &sha, ci.as_ref(), &reviews, main.as_deref())?;
        Ok(json!({
            "repo": repo_name,
            "ref": full,
            "sha": sha,
            "main": main,
            "ci": ci,
            "reviews": reviews,
            "approved": reviews.iter().any(counts_as_approval),
            "mergeable": reasons.is_empty(),
            "reasons": reasons,
        }))
    }

    pub fn approve(&self, p: &Principal, repo_name: &str, branch: &str) -> Result<Value> {
        require_owner(p, "approve")?;
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        let _g = self.write.lock().unwrap();
        let mut reviews = self.reviews(&repo, &sha)?;
        let review = Review {
            verdict: "approve".into(),
            actor: p.user.clone(),
            role: p.role,
            sha: sha.clone(),
            at: now(),
        };
        reviews.push(review.clone());
        git::note_write(&repo, REVIEW_NOTES, &sha, &serde_json::to_string(&reviews).unwrap())?;
        Ok(json!({ "repo": repo_name, "ref": full, "sha": sha, "review": review }))
    }

    /// Fast-forward main to the branch head, only if the gate passes.
    pub fn merge(&self, p: &Principal, repo_name: &str, branch: &str) -> Result<Value> {
        require_owner(p, "merge")?;
        let repo = self.repo(repo_name)?;
        let (full, sha) = self.head(&repo, branch)?;
        if full == MAIN {
            return Err(Error::BadRequest("cannot merge main into itself".into()));
        }
        let _g = self.write.lock().unwrap();
        let ci = self.ci_note(&repo, &sha)?;
        let reviews = self.reviews(&repo, &sha)?;
        let main = git::resolve(&repo, MAIN)?;
        let reasons = gate_reasons(&repo, &sha, ci.as_ref(), &reviews, main.as_deref())?;
        if !reasons.is_empty() {
            return Err(Error::Refused(json!({
                "error": "merge refused", "ref": full, "sha": sha, "reasons": reasons
            })));
        }
        let old = main.clone().unwrap_or_else(|| git::ZERO.to_string());
        git::update_ref(&repo, MAIN, &sha, &old, &format!("mf merge {full} by {}", p.user))?;
        Ok(json!({ "repo": repo_name, "ref": full, "merged": sha, "previous_main": main }))
    }

    pub fn log_path(&self, repo_name: &str, run: u64) -> Result<PathBuf> {
        self.repo(repo_name)?;
        Ok(self.root.logs_dir().join(repo_name).join(format!("{run}.log")))
    }
}

/// A human approval: an owner approving. Agents can never approve.
fn counts_as_approval(r: &Review) -> bool {
    r.verdict == "approve" && r.role == Role::Owner
}

/// Why main may not move to `sha`. Empty means it may.
fn gate_reasons(
    repo: &std::path::Path,
    sha: &str,
    ci: Option<&CiNote>,
    reviews: &[Review],
    main: Option<&str>,
) -> Result<Vec<String>> {
    let mut reasons = vec![];
    match ci {
        None => reasons.push("no CI result for this commit yet".to_string()),
        Some(n) if n.status == "pass" && n.sha == sha => {}
        Some(n) => reasons.push(format!("CI is {} (run {})", n.status, n.run)),
    }
    if !reviews.iter().any(|r| counts_as_approval(r) && r.sha == sha) {
        reasons.push("this commit has no owner approval".to_string());
    }
    if let Some(m) = main {
        if m == sha {
            reasons.push("main is already at this commit".to_string());
        } else if !git::is_ancestor(repo, m, sha)? {
            reasons.push("not a fast-forward: rebase onto main".to_string());
        }
    }
    Ok(reasons)
}
