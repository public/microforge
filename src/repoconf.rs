//! A repo's own settings for mf: `.mf/config.toml`, read from `main`'s tree,
//! so a branch can't change how mf treats it. Every field is optional; a repo
//! without the file gets the defaults.
//!
//! ```toml
//! # Branches mf leaves alone: no CI on a push, not in the queue. `*` matches
//! # any run of characters, nothing else is special.
//! ignore_branches = ["__dolt_*", "archive/*"]
//! # Who hears when main goes red, and when it's green again (actors with a linked identity).
//! main_watchers = ["reviewer"]
//! # Whose verdict counts as a reviewer's (not woken by requests: the developer spawns the reviewer).
//! reviewers = ["reviewer"]
//! # Where an issue id in a branch name links: a template with {issue} (mf-gs3).
//! issue_url = "https://beads.example/microforge/{issue}"
//! # What a red main asks of the suspect commits' authors and of the watchers; mf's own wording
//! # when left out ({issue}, {deadline} and {suspects} are filled in).
//! # red_main_author_actions = "If it's yours: claim {issue} and fix or revert it by {deadline}."
//! # red_main_watcher_actions = "If no one claims {issue} by {deadline}, revert {suspects}."
//! # Who the merge queue's squashed commits are by (mf-d9bo): author and committer, with everyone
//! # else in one `Co-authored-by` block at the end of the message.
//! # commit_author = "Name <address>"
//! # What titles the merge queue's squashed commit (mf-9r2u): "last" (the default, its last commit's
//! # subject) or "first" (the first commit the branch really brings).
//! # squash_title = "first"
//! # Whether a test failing on main is quarantined automatically (default true). False turns
//! # automatic quarantine off and ignores automatic marks already made; owner marks still count.
//! # auto_quarantine = false
//! ```

use crate::git;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::Path;

pub const PATH: &str = ".mf/config.toml";

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    #[serde(default)]
    pub ignore_branches: Vec<String>,
    /// A job failing on main files a bug on the repo's Beads, or comments on the open one
    /// (mf-pvx.7). Main's file only, as every setting here.
    #[serde(default)]
    pub file_main_failures: bool,
    /// Actors told when main's CI goes red, and green again (Alex, 2026-12-06: wicket's main
    /// failed for seven hours and nobody was told). Whoever queued the merge that made a red main
    /// commit is told too, every time.
    #[serde(default)]
    pub main_watchers: Vec<String>,
    /// Actors whose verdict is a reviewer's (mf-a2w): it counts for the gate, the auto-queue on
    /// approve and the branch's recorded reviewer session. They are not woken by a request: a
    /// branch's own reviewer, spawned by its developer, hears later requests (mf-dlf.8).
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// Concurrent automatic reviewers for this repo. Unset or zero means off.
    #[allow(dead_code)] // Used when the automatic-review dispatcher is wired in.
    #[serde(default)]
    pub auto_reviewer_count: Option<u32>,
    /// Main's list of paths whose changes require a human visual review instead.
    #[allow(dead_code)] // Used when the automatic-review dispatcher is wired in.
    #[serde(default)]
    pub auto_reviewer_page_globs: Vec<String>,
    /// Where an issue id parsed from a branch name links (mf-gs3): a template with `{issue}`,
    /// e.g. `https://beads.example/microforge/{issue}`. mf knows nothing more of the tracker.
    #[serde(default)]
    pub issue_url: Option<String>,
    /// What a red main's message asks of each commit's author and of the watchers (Alex,
    /// 2026-12-06: the owner fixes or reverts at the front of the queue, no review first). mf's
    /// own wording when unset; {issue}, {deadline} and {suspects} are filled in.
    #[serde(default)]
    pub red_main_author_actions: Option<String>,
    #[serde(default)]
    pub red_main_watcher_actions: Option<String>,
    /// How long the merge queue waits, before a batch's run starts, for more branches to join it
    /// (mf-49m, Alex 2026-12-13): one run for what arrives together instead of a run started and
    /// then overtaken. Stretched for a due `--when-green` branch when set (mf-wbi.5). 0 (the
    /// default) starts at once; --first never waits.
    #[serde(default)]
    pub batch_linger_s: u64,
    /// How long, after a batch's run fails, the merge queue waits for one of its branches' authors
    /// to own the failure (mf own) before it searches for the branch that broke it (mf-26o). Each
    /// author hears of the failure at once either way. 0 (the default) searches at once.
    #[serde(default)]
    pub claim_wait_s: u64,
    /// How often the merge queue runs again a candidate whose run keeps erroring on infrastructure
    /// (its box never started, died twice, no room), after its first three tries 1, 3 and 9 min
    /// apart (mf-gdya). Never dropped or searched for that. Unset: 900 (15 min).
    #[serde(default)]
    pub infra_retry_s: Option<u64>,
    /// `[merge_queue]` (mf-olrp), read raw so one bad value defaults only itself and can be
    /// reported without stopping the queue: pass_chance, remember, min_batch, max_batch.
    #[serde(default)]
    pub merge_queue: Option<toml::Value>,
    /// `Name <address>` (mf-d9bo): who a squashed merge-queue commit is by, author and committer.
    /// Unset or not in that form: the queue's commits are as they were.
    #[serde(default)]
    pub commit_author: Option<String>,
    /// Which commit's subject titles a squashed merge-queue commit (mf-9r2u): `"first"` or
    /// `"last"` (the default). An unknown value is read as `"last"` and named by the CI check.
    #[serde(default)]
    pub squash_title: Option<String>,
    /// Whether a test failing on main is quarantined automatically (default true, mf-txke). False
    /// turns automatic quarantine off and ignores automatic marks already made; owner marks still
    /// count. An unknown value is read as true and named by the CI check.
    #[serde(default)]
    pub auto_quarantine: Option<bool>,
}

/// The keys `RepoConfig` knows: another key is ignored at load (an older or newer mf's file), and
/// refused by the CI check.
const KNOWN_KEYS: [&str; 16] = [
    "ignore_branches", "file_main_failures", "main_watchers", "reviewers", "auto_reviewer_count", "auto_reviewer_page_globs", "issue_url", "red_main_author_actions", "red_main_watcher_actions", "batch_linger_s", "claim_wait_s", "infra_retry_s", "merge_queue", "commit_author", "squash_title", "auto_quarantine",
];

/// Which commit's subject titles a squashed merge-queue commit (mf-9r2u).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SquashTitle {
    First,
    #[default]
    Last,
}

/// The merge queue's batch-size settings (mf-olrp): the largest batch that passes with
/// probability `pass_chance`, over an exponentially weighted history of `remember` branches.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct MergeQueueSettings {
    pub pass_chance: f64,
    pub remember: u64,
    pub min_batch: usize,
    pub max_batch: usize,
}

impl Default for MergeQueueSettings {
    fn default() -> Self {
        MergeQueueSettings { pass_chance: 0.5, remember: 30, min_batch: 1, max_batch: 32 }
    }
}

impl RepoConfig {
    /// `main`'s `.mf/config.toml`, or the defaults when main or the file is absent.
    pub fn load(repo: &Path) -> Result<RepoConfig> {
        Self::load_at(repo, crate::base::MAIN)
    }

    pub(crate) fn load_at(repo: &Path, main: &str) -> Result<RepoConfig> {
        match git::read_blob(repo, &format!("{main}:{PATH}"))? {
            None => Ok(RepoConfig::default()),
            Some(s) => Self::parse(&s),
        }
    }

    /// As `load`, but what this mf can't use is left out and named: unknown keys, an unusable
    /// `commit_author`, an unknown `squash_title`. For callers that fall back to defaults; one that
    /// refuses on an error uses `load`.
    pub fn load_noted(repo: &Path) -> Result<(RepoConfig, Vec<String>)> {
        match git::read_blob(repo, &format!("{}:{PATH}", crate::base::MAIN))? {
            None => Ok((RepoConfig::default(), vec![])),
            Some(s) => Self::parse_lenient(&s),
        }
    }

    /// As `parse`, but a key this mf doesn't know is left out and named in the notes, so an
    /// older mf (a rollback) keeps the settings it does know (`reviewers`).
    pub fn parse_lenient(s: &str) -> Result<(RepoConfig, Vec<String>)> {
        let mut t: toml::Table = toml::from_str(s).with_context(|| format!("{PATH} on main"))?;
        let unknown: Vec<String> = t.keys().filter(|k| !KNOWN_KEYS.contains(&k.as_str())).cloned().collect();
        for k in &unknown {
            t.remove(k);
        }
        // A wrong type for this one key falls back to its default instead of failing the whole
        // file; the rest of the config still counts. The strict check still refuses it.
        let bad_title = match t.get("squash_title") {
            Some(v) if !v.is_str() => {
                let said = v.to_string();
                t.remove("squash_title");
                Some(said)
            }
            _ => None,
        };
        let bad_auto_quarantine = match t.get("auto_quarantine") {
            Some(v) if !v.is_bool() => {
                let said = v.to_string();
                t.remove("auto_quarantine");
                Some(said)
            }
            _ => None,
        };
        let c: RepoConfig = toml::Value::Table(t).try_into().with_context(|| format!("{PATH} on main"))?;
        let mut notes: Vec<String> = unknown.iter().map(|k| format!("ignoring the unknown key {k:?}")).collect();
        if let Some(v) = bad_title {
            notes.push(format!("squash_title {v} must be \"first\" or \"last\": using \"last\""));
        }
        if let Some(v) = bad_auto_quarantine {
            notes.push(format!("auto_quarantine {v} must be true or false: using true"));
        }
        if let Some(v) = &c.commit_author
            && crate::credit::parse_identity(v).is_none()
        {
            notes.push(format!("commit_author {v:?} is not \"Name <address>\": ignored"));
        }
        if let Some(v) = &c.squash_title
            && !matches!(v.as_str(), "first" | "last")
        {
            notes.push(format!("squash_title {v:?} must be \"first\" or \"last\": using \"last\""));
        }
        Ok((c, notes))
    }

    /// `commit_author` when it is a good `Name <address>`.
    pub fn commit_author(&self) -> Option<(String, String)> {
        self.commit_author.as_deref().and_then(crate::credit::parse_identity)
    }

    /// Which commit's subject titles a squash: `"first"` or `"last"` (the default). An unknown
    /// value reads as the default.
    pub fn squash_title(&self) -> SquashTitle {
        match self.squash_title.as_deref() {
            Some("first") => SquashTitle::First,
            _ => SquashTitle::Last,
        }
    }

    /// Whether automatic quarantine is on (the default): a test failing on main gets a mark.
    pub fn auto_quarantine(&self) -> bool {
        self.auto_quarantine.unwrap_or(true)
    }

    /// `load`, but a broken config logs once per distinct error and falls back to the defaults
    /// instead of failing the queue view, warmer or gate: a bad `.mf/config.toml` must not make
    /// the repo unusable (mf-b38.3 review).
    pub fn load_or_default(repo: &Path) -> RepoConfig {
        use std::sync::{Mutex, OnceLock};
        static LOGGED: OnceLock<Mutex<std::collections::HashMap<std::path::PathBuf, String>>> = OnceLock::new();
        match Self::load_noted(repo) {
            Ok((c, notes)) => {
                if notes.is_empty() {
                    if let Some(all) = LOGGED.get() {
                        all.lock().unwrap_or_else(|e| e.into_inner()).remove(repo);
                    }
                } else {
                    let msg = notes.join("; ");
                    let mut all = LOGGED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
                    if all.get(repo).map(String::as_str) != Some(msg.as_str()) {
                        eprintln!("mf: {}: reading {}: {msg}", repo.display(), PATH);
                        all.insert(repo.to_path_buf(), msg);
                    }
                }
                c
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let mut all = LOGGED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
                if all.get(repo).map(String::as_str) != Some(msg.as_str()) {
                    eprintln!("mf: {}: reading {}: {msg}; using the defaults", repo.display(), PATH);
                    all.insert(repo.to_path_buf(), msg);
                }
                RepoConfig::default()
            }
        }
    }

    pub fn parse(s: &str) -> Result<RepoConfig> {
        toml::from_str(s).with_context(|| format!("{PATH} on main"))
    }

    /// The `[merge_queue]` settings in force, and each distinct problem found in them. A bad
    /// value gets its default; unknown keys are reported and ignored. Never fails the queue.
    pub fn merge_queue_settings(&self) -> (MergeQueueSettings, Vec<String>) {
        let mut out = MergeQueueSettings::default();
        let mut problems = vec![];
        let Some(v) = &self.merge_queue else { return (out, problems) };
        let Some(t) = v.as_table() else {
            problems.push("merge_queue must be a table".to_string());
            return (out, problems);
        };
        // Bounds that keep the weights and sizes meaningful (an enormous remember makes
        // (remember-1)/remember round to 1 in f64, so nothing ever decays).
        const REMEMBER_MAX: i64 = 1_000_000;
        const BATCH_MAX: i64 = 10_000;
        let mut min_ok = true;
        for (k, v) in t {
            match k.as_str() {
                "pass_chance" => match v.as_float() {
                    Some(x) if x.is_finite() && x > 0.0 && x < 1.0 => out.pass_chance = x,
                    _ => problems.push("merge_queue.pass_chance must be in (0,1)".to_string()),
                },
                "remember" => match v.as_integer() {
                    Some(n) if (5..=REMEMBER_MAX).contains(&n) => out.remember = n as u64,
                    _ => problems.push(format!("merge_queue.remember must be between 5 and {REMEMBER_MAX}")),
                },
                "min_batch" => match v.as_integer() {
                    Some(n) if (1..=BATCH_MAX).contains(&n) => out.min_batch = n as usize,
                    _ => {
                        min_ok = false;
                        problems.push(format!("merge_queue.min_batch must be between 1 and {BATCH_MAX}"));
                    }
                },
                "max_batch" => match v.as_integer() {
                    Some(n) if (1..=BATCH_MAX).contains(&n) => out.max_batch = n as usize,
                    _ => problems.push(format!("merge_queue.max_batch must be between 1 and {BATCH_MAX}")),
                },
                other => problems.push(format!("merge_queue has unknown key {other:?}")),
            }
        }
        if min_ok && out.max_batch < out.min_batch {
            problems.push("merge_queue.max_batch must be at least min_batch".to_string());
            out.max_batch = MergeQueueSettings::default().max_batch.max(out.min_batch);
        }
        (out, problems)
    }

    /// Strict check (CI's unit test over the repo's own `.mf/config.toml`): a config with any
    /// problem is refused.
    #[allow(dead_code)]
    pub fn check(s: &str) -> Result<()> {
        let c = Self::parse(s)?;
        if let Some(v) = &c.commit_author
            && crate::credit::parse_identity(v).is_none()
        {
            bail!("commit_author {v:?} must be \"Name <address>\"");
        }
        if let Some(v) = &c.squash_title
            && !matches!(v.as_str(), "first" | "last")
        {
            bail!("squash_title {v:?} must be \"first\" or \"last\"");
        }
        let (_, problems) = c.merge_queue_settings();
        if !problems.is_empty() {
            bail!("{}", problems.join("; "));
        }
        Ok(())
    }

    /// Whether mf leaves this branch alone: `branch` is the name under refs/heads/.
    pub fn ignores(&self, branch: &str) -> bool {
        self.ignore_branches.iter().any(|p| glob(p, branch))
    }

    /// The issue's page, when the repo names where its issues live (mf-gs3).
    pub fn issue_link(&self, issue: &str) -> Option<String> {
        self.issue_url.as_ref().map(|t| t.replace("{issue}", issue))
    }
}

/// Notices settings live in their own file on main, not in `.mf/config.toml`: that struct denies
/// unknown fields, so an older mf on rollback would treat a new key as a broken config and drop
/// all of it; an older mf that never reads this file keeps sending notices as before.
pub const NOTICES_PATH: &str = ".mf/notices.toml";

#[derive(Debug, Default, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Notices {
    /// Do not wake a hibernated agent with a `merged` notice (only merged notices; reviews,
    /// conflicts, queue drops and failures always go through).
    pub quiet_merged_hibernated: bool,
}

impl Notices {
    pub fn load(repo: &Path) -> Result<Option<Notices>> {
        match git::read_blob(repo, &format!("{}:{NOTICES_PATH}", crate::base::MAIN))? {
            None => Ok(None),
            Some(s) => toml::from_str(&s).with_context(|| format!("{NOTICES_PATH} on main")).map(Some),
        }
    }

    /// Whether `merged` notices for this repo skip hibernated agents. Absent, unreadable or invalid
    /// means off, logged once per distinct problem, like `RepoConfig::load_or_default`.
    pub fn quiet_merged_hibernated(repo: &Path) -> bool {
        use std::sync::{Mutex, OnceLock};
        static NOTICES_LOGGED: OnceLock<Mutex<std::collections::HashMap<std::path::PathBuf, String>>> = OnceLock::new();
        let log = |msg: String| {
            let mut all = NOTICES_LOGGED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
            if all.get(repo).map(String::as_str) != Some(msg.as_str()) {
                eprintln!("mf: {}: reading {}: {msg}; using the defaults", repo.display(), NOTICES_PATH);
                all.insert(repo.to_path_buf(), msg);
            }
        };
        match Self::load(repo) {
            Ok(Some(n)) => {
                if let Some(all) = NOTICES_LOGGED.get() {
                    all.lock().unwrap_or_else(|e| e.into_inner()).remove(repo);
                }
                n.quiet_merged_hibernated
            }
            Ok(None) => {
                log("the file is absent".to_string());
                false
            }
            Err(e) => {
                log(format!("{e:#}"));
                false
            }
        }
    }
}

/// `*` matches any run of characters (`/` included); everything else literally.
fn glob(pattern: &str, s: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == s;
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

#[cfg(test)]
mod tests {
    #[test]
    fn automatic_review_is_disabled_unless_main_sets_a_count() {
        let absent = super::RepoConfig::parse("").unwrap();
        assert_eq!(absent.auto_reviewer_count, None);
        assert!(absent.auto_reviewer_page_globs.is_empty());
        let enabled = super::RepoConfig::parse("auto_reviewer_count = 1\nauto_reviewer_page_globs = ['assets/**', 'src/web.rs']\n").unwrap();
        assert_eq!(enabled.auto_reviewer_count, Some(1));
        assert_eq!(enabled.auto_reviewer_page_globs, ["assets/**", "src/web.rs"]);
        assert!(super::RepoConfig::parse("auto_reviewer_count = -1").is_err());
    }

    use super::*;

    #[test]
    fn globs() {
        assert!(glob("__dolt_*", "__dolt_remote_info__"));
        assert!(glob("archive/*", "archive/2025/x"));
        assert!(glob("*-wip", "agent/mf-1-wip"));
        assert!(glob("a*b*c", "a-x-b-y-c"));
        assert!(glob("exact", "exact"));
        assert!(!glob("exact", "exactly"));
        assert!(!glob("__dolt_*", "agent/__dolt_x"));
        assert!(!glob("a*b*c", "a-c-b"));
        assert!(!glob("ab*ba", "aba"), "the two ends may not overlap");
    }

    #[test]
    fn config() {
        let c = RepoConfig::parse("ignore_branches = [\"__dolt_*\"]\n").unwrap();
        assert!(c.ignores("__dolt_remote_info__") && !c.ignores("agent/mf-1-x"));
        assert!(!RepoConfig::default().ignores("anything"));
        assert!(RepoConfig::parse("ignore = []").is_err(), "a misspelt key is an error");
        let c = RepoConfig::parse("issue_url = \"https://beads.example/microforge/{issue}\"\n").unwrap();
        assert_eq!(c.issue_link("mf-7b2").as_deref(), Some("https://beads.example/microforge/mf-7b2"));
        assert_eq!(RepoConfig::default().issue_link("mf-7b2"), None);
    }

    #[test]
    fn known_keys_are_exactly_the_structs_fields() {
        // serde's unknown-field error lists the struct's fields: a key added to one and not the other fails here.
        let e = RepoConfig::parse("zz_unknown = 1").unwrap_err();
        let msg = format!("{e:#}");
        let list = msg.split("expected one of ").nth(1).unwrap_or_else(|| panic!("no field list in {msg}"));
        let mut fields: Vec<&str> = list.split('`').skip(1).step_by(2).collect();
        let mut known: Vec<&str> = KNOWN_KEYS.to_vec();
        fields.sort();
        known.sort();
        assert_eq!(fields, known);
    }

    #[test]
    fn an_unknown_key_is_ignored_at_load_but_refused_by_the_check_and_commit_author_is_read() {
        let s = "reviewers = [\"rev\"]\nfuture_key = 1\ncommit_author = \"Alex <a@x.org>\"\n";
        let (c, notes) = RepoConfig::parse_lenient(s).unwrap();
        assert_eq!(c.reviewers, ["rev"], "the known keys stand");
        assert_eq!(c.commit_author(), Some(("Alex".into(), "a@x.org".into())));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(RepoConfig::check(s).is_err() && RepoConfig::parse(s).is_err());
        assert!(RepoConfig::parse_lenient("reviewers = [").is_err(), "a broken file is still broken");
        let (c, notes) = RepoConfig::parse_lenient("commit_author = \"nobody\"\n").unwrap();
        assert_eq!((c.commit_author(), notes.len()), (None, 1));
        assert!(RepoConfig::check("commit_author = \"nobody\"\n").is_err());
        assert!(RepoConfig::check("commit_author = \"A B <a@b.c>\"\n").is_ok());
        let (c, notes) = RepoConfig::parse_lenient("commit_author = \"A <a@b.c\\n>\"\n").unwrap();
        assert_eq!((c.commit_author(), notes.len()), (None, 1), "a control character in the address");
    }

    #[test]
    fn squash_title_takes_first_or_last_and_refuses_an_unknown_value() {
        assert_eq!(RepoConfig::default().squash_title(), SquashTitle::Last);
        let (c, notes) = RepoConfig::parse_lenient("squash_title = \"first\"\n").unwrap();
        assert!(notes.is_empty(), "a known key with a valid value notes nothing: {notes:?}");
        assert_eq!(c.squash_title(), SquashTitle::First);
        let (c, notes) = RepoConfig::parse_lenient("squash_title = \"last\"\n").unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(c.squash_title(), SquashTitle::Last);
        let (c, _) = RepoConfig::parse_lenient("").unwrap();
        assert_eq!(c.squash_title(), SquashTitle::Last);
        assert!(RepoConfig::check("squash_title = \"first\"\n").is_ok());
        assert!(RepoConfig::check("squash_title = \"last\"\n").is_ok());
        assert!(RepoConfig::check("squash_title = \"first\"\ncommit_author = \"Alex <a@x.org>\"\n").is_ok());
        let (c, notes) = RepoConfig::parse_lenient("squash_title = \"newest\"\n").unwrap();
        assert_eq!(c.squash_title(), SquashTitle::Last, "an unknown value reads as the default");
        assert_eq!(notes.len(), 1, "one note, so one log line: {notes:?}");
        assert!(notes[0].contains("squash_title") && notes[0].contains("\"newest\"") && notes[0].contains("\"last\""), "{notes:?}");
        assert!(RepoConfig::check("squash_title = \"newest\"\n").is_err());
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), PATH, "squash_title = \"newest\"\n");
        assert_eq!(RepoConfig::load_or_default(&f.bare).squash_title(), SquashTitle::Last);
        assert_eq!(RepoConfig::load_or_default(&f.bare).squash_title(), SquashTitle::Last);
    }

    #[test]
    fn squash_title_wrong_type_falls_back_to_last_and_keeps_the_rest_of_the_config() {
        let s = "reviewers = [\"rev\"]\nbatch_linger_s = 7\ncommit_author = \"Alex <a@x.org>\"\nsquash_title = 1\nmerge_queue = { min_batch = 2, max_batch = 5 }\n";
        let (c, notes) = RepoConfig::parse_lenient(s).unwrap();
        assert_eq!(c.reviewers, ["rev"], "the rest of the file stands");
        assert_eq!(c.batch_linger_s, 7);
        assert_eq!(c.commit_author(), Some(("Alex".into(), "a@x.org".into())));
        let (m, problems) = c.merge_queue_settings();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((m.min_batch, m.max_batch), (2, 5));
        assert_eq!(c.squash_title(), SquashTitle::Last);
        assert_eq!(notes.len(), 1, "one note, so one log line: {notes:?}");
        assert!(notes[0].contains("squash_title") && notes[0].contains("last"), "{notes:?}");
        assert!(RepoConfig::check(s).is_err(), "the strict check refuses the wrong type");
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), PATH, s);
        let c = RepoConfig::load_or_default(&f.bare);
        assert_eq!(c.reviewers, ["rev"], "load_or_default keeps the other settings");
        assert_eq!(c.commit_author(), Some(("Alex".into(), "a@x.org".into())));
        assert_eq!(c.batch_linger_s, 7);
        assert_eq!(c.squash_title(), SquashTitle::Last);
    }

    #[test]
    fn merge_queue_settings_are_checked_one_key_at_a_time() {
        let c = RepoConfig::parse("[merge_queue]\npass_chance = 0.75\nremember = 20\nmin_batch = 2\nmax_batch = 12\n").unwrap();
        let (s, p) = c.merge_queue_settings();
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(s, MergeQueueSettings { pass_chance: 0.75, remember: 20, min_batch: 2, max_batch: 12 });
        // Each bad key gets its own default; the rest stand. Unknown keys are reported.
        let c = RepoConfig::parse("[merge_queue]\npass_chance = 1.0\nremember = 4\nmin_batch = 10\nmax_batch = 3\nextra = true\n").unwrap();
        let (s, p) = c.merge_queue_settings();
        assert_eq!(s, MergeQueueSettings { pass_chance: 0.5, remember: 30, min_batch: 10, max_batch: 32 }, "bad keys default, valid min_batch stands");
        assert_eq!(p.len(), 4, "{p:?}");
        assert!(p.iter().any(|x| x.contains("pass_chance")) && p.iter().any(|x| x.contains("remember")) && p.iter().any(|x| x.contains("max_batch")) && p.iter().any(|x| x.contains("extra")), "{p:?}");
        assert!(RepoConfig::check("[merge_queue]\nremember = 4\n").is_err());
        assert!(RepoConfig::check("[merge_queue]\nmin_batch = 4\nmax_batch = 8\n").is_ok());
        // Absurd values are refused and defaulted like any other bad setting.
        let c = RepoConfig::parse("[merge_queue]\nremember = 9007199254740992\nmin_batch = 9000000000\nmax_batch = 9000000000\n").unwrap();
        let (s, p) = c.merge_queue_settings();
        assert_eq!(s, MergeQueueSettings::default(), "{s:?}");
        assert_eq!(p.len(), 3, "{p:?}");
        assert!(p.iter().all(|x| x.contains("remember") || x.contains("min_batch") || x.contains("max_batch")), "{p:?}");
        assert!(RepoConfig::check("[merge_queue]\nremember = 9007199254740992\n").is_err());
    }

    #[test]
    fn auto_quarantine_defaults_on_and_an_unknown_value_falls_back_to_on() {
        assert!(RepoConfig::default().auto_quarantine());
        let (c, notes) = RepoConfig::parse_lenient("").unwrap();
        assert!(c.auto_quarantine() && notes.is_empty(), "{notes:?}");
        let (c, notes) = RepoConfig::parse_lenient("auto_quarantine = true\n").unwrap();
        assert!(c.auto_quarantine() && notes.is_empty(), "{notes:?}");
        let (c, notes) = RepoConfig::parse_lenient("auto_quarantine = false\n").unwrap();
        assert!(!c.auto_quarantine() && notes.is_empty(), "{notes:?}");
        assert!(RepoConfig::check("auto_quarantine = false\n").is_ok());
        for bad in ["auto_quarantine = \"sometimes\"\n", "auto_quarantine = 1\n"] {
            let s = format!("reviewers = [\"rev\"]\n{bad}");
            let (c, notes) = RepoConfig::parse_lenient(&s).unwrap();
            assert!(c.auto_quarantine(), "an unknown value reads as the default (on)");
            assert_eq!(c.reviewers, ["rev"], "the rest of the config still counts");
            assert_eq!(notes.len(), 1, "one note, so one log line: {notes:?}");
            assert!(notes[0].contains("auto_quarantine") && notes[0].contains("true"), "{notes:?}");
            assert!(RepoConfig::check(&s).is_err(), "the strict check refuses it");
            assert!(RepoConfig::parse(&s).is_err(), "strict parse refuses it");
        }
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), PATH, "auto_quarantine = false\n");
        assert!(!RepoConfig::load_or_default(&f.bare).auto_quarantine());
    }

    #[test]
    fn microforges_own_config_passes_the_strict_check() {
        // CI runs this test on every branch: a bad .mf/config.toml fails the branch that brings it.
        RepoConfig::check(include_str!("../.mf/config.toml")).unwrap();
    }
    #[test]
    fn notices_are_read_from_their_own_file_and_default_off() {
        let f = crate::testfx::fx();
        assert!(!Notices::quiet_merged_hibernated(&f.bare), "absent is off");
        f.commit_file("main", Some("main"), NOTICES_PATH, "quiet_merged_hibernated = true\n");
        assert!(Notices::quiet_merged_hibernated(&f.bare));
        f.commit_file("main", Some("main"), NOTICES_PATH, "quiet_merged_hibernated = false\n");
        assert!(!Notices::quiet_merged_hibernated(&f.bare));
        f.commit_file("main", Some("main"), NOTICES_PATH, "quiet_merged_hibernated = 5\n");
        assert!(!Notices::quiet_merged_hibernated(&f.bare), "invalid is off");
        f.commit_file("main", Some("main"), NOTICES_PATH, "unknown_key = true\n");
        assert!(!Notices::quiet_merged_hibernated(&f.bare), "unknown keys are invalid");
    }
}
