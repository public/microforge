//! Identify page changes using the exclusion globs on main. Fail closed on unreadable diffs.

use anyhow::{Context, Result};
use std::path::Path;

/// Use the GitHub path's fail-closed commit-marker check, and keep explicitly named home branches
/// off automated review too. The marker's contents are not copied into the resulting task.
pub(super) fn kept_home(repo: &Path, git_ref: &str, main: &str, head: &str) -> Option<String> {
    let branch = git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref);
    if branch.contains("home") {
        return Some("branch is kept home".into());
    }
    crate::ci_github::commits_kept_home(repo, head, Some(main))
}

/// `*` stays in one segment; `**` may cross a slash. Dynamic programming avoids the exponential
/// work of recursively trying every split when a hostile branch supplies a long path.
fn glob_match(pattern: &str, path: &str) -> bool {
    let p = pattern.as_bytes();
    let n = path.as_bytes();
    let mut prior = vec![false; n.len() + 1];
    prior[0] = true;
    let mut i = 0;
    while i < p.len() {
        let mut next = vec![false; n.len() + 1];
        if p[i] == b'*' {
            let recursive = p.get(i + 1) == Some(&b'*');
            if recursive { i += 1; }
            next[0] = prior[0];
            for j in 1..=n.len() {
                next[j] = prior[j] || (next[j - 1] && (recursive || n[j - 1] != b'/'));
            }
        } else {
            for j in 1..=n.len() {
                next[j] = prior[j - 1] && p[i] == n[j - 1];
            }
        }
        prior = next;
        i += 1;
    }
    prior[n.len()]
}

/// A branch changes a page if either side of a rename matches. Diffing with no rename detection
/// sees a rename as a deletion and addition; using the merge base excludes unrelated main changes.
pub(super) fn page_change(repo: &Path, main: &str, head: &str, globs: &[String]) -> Result<Option<String>> {
    if globs.is_empty() {
        return Ok(None);
    }
    let base = crate::git::merge_base(repo, main, head)?.context("no merge base with main")?;
    for path in crate::git::changed_path_bytes(repo, &base, head)? {
        let path = std::str::from_utf8(&path).context("a changed path is not UTF-8")?;
        if globs.iter().any(|g| glob_match(g, path)) {
            return Ok(Some(path.to_owned()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_stay_in_segments_unless_doubled() {
        assert!(glob_match("assets/*.css", "assets/main.css"));
        assert!(!glob_match("assets/*.css", "assets/nested/main.css"));
        assert!(glob_match("assets/**", "assets/nested/main.css"));
        assert!(!glob_match("assets/**/x", "assets/a/b/y"));
        assert!(!glob_match(&"*a".repeat(200), &"a".repeat(199)));
    }

    #[test]
    fn security_marker_and_unreadable_commits_stay_home() {
        let f = crate::testfx::fx();
        let ordinary = f.commit_file("agent/ordinary", Some("main"), "a.txt", "hello\n");
        assert!(kept_home(&f.bare, "refs/heads/agent/ordinary", "refs/heads/main", &ordinary).is_none());
        assert!(kept_home(&f.bare, "refs/heads/agent/home-fix", "refs/heads/main", &ordinary).is_some());
        f.git(&["commit", "-q", "--allow-empty", "-m", "fix\n\nmf: home"]);
        let marked = f.publish("agent/ordinary");
        assert!(kept_home(&f.bare, "refs/heads/agent/ordinary", "refs/heads/main", &marked).is_some());
        assert!(kept_home(&f.bare, "refs/heads/agent/ordinary", "refs/heads/main", "bad-head").is_some());
    }

    #[test]
    fn either_side_of_a_rename_is_a_page_change() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), "assets/screen.css", "visual\n");
        f.git(&["checkout", "-q", "-B", "agent/x", "main"]);
        f.git(&["mv", "assets/screen.css", "elsewhere.css"]);
        f.git(&["commit", "-q", "-m", "move away"]);
        let head = f.publish("agent/x");
        let pages = vec!["assets/**".to_string()];
        assert_eq!(page_change(&f.bare, "refs/heads/main", &head, &pages).unwrap().as_deref(), Some("assets/screen.css"));
        assert_eq!(page_change(&f.bare, "refs/heads/main", &head, &[]).unwrap(), None);
        assert!(page_change(&f.bare, "refs/heads/main", "bad-head", &pages).is_err());

        f.git(&["checkout", "-q", "-B", "agent/y", "main"]);
        f.git(&["mv", "assets/screen.css", "other.css"]);
        f.git(&["commit", "-q", "-m", "move away"]);
        f.git(&["mv", "other.css", "assets/new.css"]);
        f.git(&["commit", "-q", "-m", "move back as another page"]);
        let head = f.publish("agent/y");
        let target_only = vec!["assets/new.css".to_string()];
        assert_eq!(page_change(&f.bare, "refs/heads/main", &head, &target_only).unwrap().as_deref(), Some("assets/new.css"));
    }
}
