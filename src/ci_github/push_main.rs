//! Main on GitHub as on mf (mf-eh3u.5). A repo whose main [`SETTING`] says `push_main = true`
//! has its main pushed to the setting's GitHub repo after it moves: from the same GitHub box, zone
//! and token as its test jobs (mf's own box has no token and reaches no GitHub), handed a bundle of
//! all of main, as `<sha>:refs/heads/main`: a plain fast-forward, never a force, never another ref.
//! What isn't a fast-forward GitHub's git refuses, and its words are the error.
//!
//! One loop ([`spawn`]) compares main with the last commit pushed, in mf.db's meta: so several
//! merges in a row are one push of main as it then is, a failure is tried again [`RETRY`] later,
//! and a restart loses nothing. When GitHub stays behind past [`BEHIND`], the repo's main_watchers
//! hear it once, and once again when it has caught up. `mf mirror status` shows the last push.

use super::*;
use crate::config::Root;

/// Between tries after a failure.
pub const RETRY: i64 = 5 * 60;
/// Behind this long, the watchers are told.
pub const BEHIND: i64 = 15 * 60;
/// The loop's tick: main moved at most this long ago when its push starts.
const TICK: Duration = Duration::from_secs(60);
/// A box's time to push main.
const PUSH_TIME: Duration = Duration::from_secs(15 * 60);

/// What mf remembers of a repo's main on GitHub (mf.db meta `github-main:<repo>`).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The GitHub repo, `owner/name`.
    #[serde(default)]
    pub github: String,
    /// The last commit pushed there as main, and when (unix seconds).
    pub pushed: Option<String>,
    pub pushed_at: Option<i64>,
    /// Failed tries in a row, the last one's words, and when the next try is due.
    #[serde(default)]
    pub failures: u64,
    pub error: Option<String>,
    #[serde(default)]
    pub next_try: i64,
    /// Since when GitHub's main is behind mf's, and whether the watchers were told.
    pub behind_since: Option<i64>,
    #[serde(default)]
    pub told: bool,
}

fn key(repo: &str) -> String {
    format!("github-main:{repo}")
}

pub fn load(c: &Connection, repo: &str) -> Result<State> {
    Ok(match crate::store::meta_get(c, &key(repo))? {
        Some(t) => serde_json::from_str(&t).with_context(|| format!("mf.db meta {}", key(repo)))?,
        None => State::default(),
    })
}

fn save(c: &Connection, repo: &str, st: &State) -> Result<()> {
    crate::store::meta_set(c, &key(repo), Some(&serde_json::to_string(st)?))
}

fn clock(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0).map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_else(|| t.to_string())
}

impl State {
    /// One line for `mf mirror status`.
    pub fn text(&self, repo: &str) -> String {
        let mut out = format!("{repo} -> GitHub {} (main, after each move)\n", self.github);
        match (&self.pushed, self.pushed_at) {
            (Some(sha), Some(at)) => out.push_str(&format!("  main pushed {} at {}\n", &sha[..12.min(sha.len())], clock(at))),
            _ => out.push_str("  main never pushed yet\n"),
        }
        if let Some(since) = self.behind_since {
            out.push_str(&format!("  behind since {}", clock(since)));
            if let Some(e) = &self.error {
                if self.failures == 0 {
                    out.push_str(&format!(": {e}"));
                } else {
                    out.push_str(&format!(" ({} failure(s) in a row): {e}", self.failures));
                }
            }
            out.push('\n');
        }
        out
    }
}

/// One look at `repo`: when main has moved past the last push and a try is due, `push` it (the
/// GitHub box, in mf); then the watchers are `tell`(kind, summary, details) once it is behind past
/// [`BEHIND`], and once it has caught up. Nothing at all without `push_main` on main.
pub fn tick(root: &Root, repo: &str, now: i64, push: &dyn Fn(&Path, &Allowed, &str) -> std::result::Result<(), String>, tell: &dyn Fn(&str, &str, serde_json::Value)) -> Result<()> {
    let dir = root.repo_path(repo)?;
    let s = match Setting::load(&dir) {
        Ok(Some(s)) => s,
        Ok(None) => return Ok(()),
        Err(e) => {
            let why = format!("its GitHub setting is unreadable: {e:#}");
            log_denied(root, repo, &why);
            return Ok(());
        }
    };
    if !s.push_main {
        return Ok(());
    }
    let Ok(main) = git_out(&dir, &["rev-parse", "--verify", &format!("{}^{{commit}}", crate::base::MAIN)]) else { return Ok(()) };
    let main = String::from_utf8_lossy(&main).trim().to_string();
    let c = crate::store::open(&root.dir)?;
    let mut st = load(&c, repo)?;
    if !s.repo.is_empty() {
        st.github.clone_from(&s.repo);
    }
    let allowed = match Allowed::activate(root, repo, &dir) {
        Ok(Some(a)) => Some(a),
        Ok(None) => return Ok(()),
        Err(why) => {
            if st.pushed.as_deref() != Some(main.as_str()) {
                st.behind_since.get_or_insert(now);
                (st.failures, st.error, st.next_try) = (0, Some(why), 0);
            }
            None
        }
    };
    if let Some(s) = &allowed {
        st.github.clone_from(&s.repo);
        if st.pushed.as_deref() != Some(main.as_str()) {
            st.behind_since.get_or_insert(now);
            if now >= st.next_try {
                match push(&dir, s, &main) {
                    Ok(()) => {
                        (st.pushed, st.pushed_at, st.failures, st.error, st.next_try) = (Some(main.clone()), Some(now), 0, None, 0);
                        eprintln!("mf: {repo}: main {} pushed to GitHub {}", &main[..12], s.repo);
                    }
                    Err(why) => {
                        eprintln!("mf: {repo}: pushing main {} to GitHub {}: {why}", &main[..12], s.repo);
                        (st.failures, st.error, st.next_try) = (st.failures + 1, Some(why), now + RETRY);
                    }
                }
            }
        }
    }
    let github = st.github.clone();
    let details = |st: &State| serde_json::json!({ "github": github, "sha": main, "pushed": st.pushed, "since": st.behind_since.map(clock), "error": st.error });
    if st.pushed.as_deref() == Some(main.as_str()) {
        if st.told {
            tell("github_main_caught_up", &format!("GitHub's main ({github}) has caught up with mf's: {}", &main[..12]), details(&st));
        }
        (st.behind_since, st.told) = (None, false);
    } else if let Some(since) = st.behind_since
        && now - since > BEHIND
        && !st.told
    {
        let why = st.error.as_deref().map(|e| format!(": {e}")).unwrap_or_default();
        tell("github_main_behind", &format!("GitHub's main ({github}) is behind mf's since {}{why}", clock(since)), details(&st));
        st.told = true;
    }
    save(&c, repo, &st)
}

/// The box's request: all of main, under BUNDLE_REF, and `sha` to push as main.
pub fn write_request(repo: &Path, s: &Allowed, sha: &str, dir: &Path) -> Result<BoxRequest> {
    std::fs::create_dir_all(dir)?;
    let bundle = "main.bundle";
    write_bundle(repo, sha, &dir.join(bundle)).context("writing main's bundle")?;
    let req = BoxRequest { repo: s.repo.clone(), branch: "main".into(), commit: sha.into(), bundle: bundle.into(), timeout_s: PUSH_TIME.as_secs(), sweep_prefix: None, live: vec![], delete: vec![], main: true, pickup: false, known_run: None };
    req.check()?;
    std::fs::write(dir.join("req.json"), format!("{:#}\n", serde_json::to_value(&req)?))?;
    Ok(req)
}

/// The box's word on `req`: pushed, or why not.
pub fn read_result(path: &Path, req: &BoxRequest) -> std::result::Result<(), String> {
    let f = std::fs::File::open(path).map_err(|e| format!("no result from the GitHub box: {e}"))?;
    let mut text = String::new();
    f.take(RESULT_MAX + 1).read_to_string(&mut text).map_err(|e| format!("its result is unreadable: {e}"))?;
    let r: BoxResult = serde_json::from_str(&text).map_err(|e| format!("its result is malformed: {e}"))?;
    match (r.commit == req.commit && r.branch == req.branch, r.conclusion.as_str()) {
        (false, _) => Err(format!("its result is of another commit or branch ({} on {})", r.commit, r.branch)),
        (true, "pushed") => Ok(()),
        (true, _) => Err(r.why.unwrap_or_else(|| "the GitHub box pushed nothing".into()).chars().take(500).collect()),
    }
}

/// The push itself: a GitHub box, as a job's (`send`).
pub fn push_in_box(r: &crate::ci_spawn::SpawnRunner, work: &Path, repo: &Path, s: &Allowed, sha: &str) -> std::result::Result<(), String> {
    use crate::ci_spawn::{Child, Ended, Feed, Nodes};
    if let Some(why) = off(&s.repo) {
        return Err(format!("GitHub is off for this mf: {why}"));
    }
    let live = format!("main:{}", s.repo);
    {
        let mut l = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if l.len() >= r.github_boxes {
            return Err(format!("{} GitHub boxes are running already ([ci.spawn] github_boxes)", r.github_boxes));
        }
        l.insert(live.clone());
    }
    let res = (|| {
        let tmp = std::fs::create_dir_all(work).and_then(|_| tempfile::Builder::new().prefix("mf-github-main-").tempdir_in(work)).map_err(|e| format!("making its box's directory: {e}"))?;
        let dir = tmp.path().join("box");
        let req = write_request(repo, s, sha, &dir).map_err(|e| format!("writing its request: {e:#}"))?;
        write_payload(&dir, &req).map_err(|e| format!("writing its box's payload: {e:#}"))?;
        let zone = box_zone(s);
        let child = Child { name: BOX_NAME, image: None, memory: BOX_MEMORY, cpus: 1, reach: &[], job_box: false, nodes: Nodes::default(), git: None, memory_reserve: Some(BOX_MEMORY_RESERVE_MB), cpus_reserve: Some(BOX_CPUS_RESERVE), warm: &[], zone: Some(&zone) };
        let (result, log) = (tmp.path().join("result.json"), tmp.path().join("box.log"));
        let end = Feed::shared(r.feed_port).and_then(|f| {
            f.offer_to_children(&r.gateway)?;
            crate::ci_spawn::run_bounded(r, f, &child, &dir, &log, PUSH_TIME + BOX_EXTRA, Some(&result), None, ROOM_WAIT)
        });
        match end {
            Err(e) => {
                let t = format!("{e:#}");
                if let Some(why) = lasting(&t) {
                    set_off(&s.repo, &why);
                }
                Err(format!("its GitHub box didn't run: {t}"))
            }
            Ok(b) => match b.ended {
                Ended::Exited(0) => read_result(&result, &req),
                Ended::Exited(n) => Err(format!("its GitHub box exited {n}")),
                Ended::Box(why) => Err(format!("its GitHub box ended: {why}")),
                Ended::TimedOut => Err("its GitHub box ran past its time".into()),
            },
        }
    })();
    LIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(&live);
    res
}

/// mf serve's loop: every [`TICK`], each repo, on the leader only.
pub fn spawn(root: Root) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(TICK);
            crate::serve_lock::as_leader(|| {
                let Ok(rd) = std::fs::read_dir(root.repos_dir()) else { return };
                let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".git").map(String::from)).collect();
                names.sort();
                for repo in crate::archived_repo::leave_out(&root.dir, names) {
                    let push = |dir: &Path, s: &Allowed, sha: &str| match crate::ci_settings::Settings::load(&root) {
                        Ok(cs) => match &cs.sandbox {
                            crate::ci_settings::Sandbox::Spawn(r) => push_in_box(r, &root.work_dir(), dir, s, sha),
                            _ => Err("mf's CI sandbox isn't \"spawn\": the GitHub box needs one".into()),
                        },
                        Err(e) => Err(format!("mf.toml's [ci]: {e:#}")),
                    };
                    let tell = |kind: &str, summary: &str, d: serde_json::Value| crate::wake::tell_watchers(&root, &repo, kind, summary, d);
                    if let Err(e) = tick(&root, &repo, chrono::Utc::now().timestamp(), &push, &tell) {
                        eprintln!("mf: {repo}: main on GitHub: {e:#}");
                    }
                }
            });
        }
    });
}

/// A repo's [`SETTING`] on main, as read now.
#[derive(Debug, Clone, PartialEq)]
pub enum Configured {
    /// No file.
    No,
    /// A file mf can't read: [`Facts::unused`] says why.
    Unreadable,
    /// The GitHub repo it names, the jobs that go there and whether main does. Not yet checked
    /// against the server's list ([`Facts::unused`]).
    Yes { github: String, jobs: Vec<String>, push_main: bool },
}

/// What mf knows of a repo's main on GitHub, from main and mf.db alone: reading it asks GitHub
/// nothing, starts nothing and writes nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct Facts {
    /// mf's repo.
    pub repo: String,
    pub setting: Configured,
    /// The last push recorded, and since when and why it is behind.
    pub main: State,
}

/// `repo`'s [`Facts`].
pub fn facts(root: &Root, c: &Connection, repo: &str) -> Result<Facts> {
    let setting = match root.repo_path(repo).ok().map(|d| Setting::load(&d)) {
        None | Some(Ok(None)) => Configured::No,
        Some(Ok(Some(s))) => Configured::Yes { github: s.repo, jobs: s.jobs, push_main: s.push_main },
        Some(Err(_)) => Configured::Unreadable,
    };
    Ok(Facts { repo: repo.into(), setting, main: load(c, repo)? })
}

impl Facts {
    /// Whether `mf mirror status` has a line for it: main goes to GitHub, or once did.
    pub fn listed(&self) -> bool {
        matches!(self.setting, Configured::Yes { push_main: true, .. }) || self.main.pushed.is_some()
    }

    /// Why mf may not use GitHub for this repo now ([`Allowed::check`]'s words, which it also
    /// logs once): None when it may, or has no setting.
    pub fn unused(&self, root: &Root) -> Option<String> {
        let dir = root.repo_path(&self.repo).ok()?;
        Allowed::check(root, &self.repo, &dir).err()
    }

    /// `mf mirror status`'s lines, `unused` being [`Facts::unused`].
    pub fn text(&self, unused: Option<&str>) -> String {
        let mut text = self.main.text(&self.repo);
        // Not said again when the push's error already says it.
        if let Some(why) = unused
            && (self.main.error.as_deref() != Some(why) || self.main.behind_since.is_none())
        {
            text.push_str(&format!("  GitHub not used: {why}\n"));
        }
        text
    }
}

/// The most jobs [`shown`] names, and the most of one name or reason.
const JOBS_SHOWN: usize = 100;
const TEXT_SHOWN: usize = 500;

/// What a reader is told in place of words mf doesn't know to be safe: mf's log has them.
const LOGGED: &str = "the server's log says why";

/// A reason or a push's error as anyone who reads the repo may see it, on one line. Only what is
/// known to hold nothing of the server's own (its paths, its nodes, other repos in [`REPOS_FILE`])
/// passes: mf's own fixed sentences, what is wrong with this repo's setting or list entry, and
/// git's line for a rejected ref. Anything else is [`LOGGED`].
fn for_readers(why: &str) -> String {
    let plain = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).take(TEXT_SHOWN).collect::<String>();
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let own = why.starts_with(&format!("{SETTING}: "))
        || why.starts_with(&format!("its GitHub setting is unreadable: {SETTING} on main"))
        || why.starts_with(&format!("{REPOS_FILE} lists "))
        || why.strip_suffix(&format!(" is not listed in {REPOS_FILE}")).is_some_and(|repo| crate::config::valid_repo_name(repo).is_ok())
        || why == format!("{REPOS_FILE} is missing beside mf.toml")
        || why == "the GitHub box pushed nothing"
        || why == "its GitHub box ran past its time"
        || why.strip_prefix("its GitHub box exited ").is_some_and(number)
        || why.strip_prefix("git: no end after ").and_then(|s| s.strip_suffix('s')).is_some_and(number);
    if own {
        return plain(why);
    }
    if why.ends_with("GitHub boxes are running already ([ci.spawn] github_boxes)") {
        return "all of mf's GitHub boxes are busy".into();
    }
    // Git's words may quote whatever answered it (`remote:`, `fatal:` lines): only its line for
    // the ref passes.
    let parted = why.starts_with(MAINS_PARTED);
    if parted || why.starts_with("git: ") {
        let said: Vec<&str> = why.lines().map(str::trim).filter(|l| l.starts_with("! [rejected]") || l.starts_with("! [remote rejected]")).collect();
        let said = if said.is_empty() { format!("git's push failed ({LOGGED})") } else { format!("git said: {}", said.join(" ")) };
        return plain(&if parted { format!("{MAINS_PARTED} {said}") } else { said });
    }
    for what in [
        &format!("{REPOS_FILE} is unreadable"),
        "its GitHub setting is unreadable",
        "GitHub is off for this mf",
        "its GitHub box didn't run",
        "its GitHub box ended",
        "mf.toml's [ci]",
        "making its box's directory",
        "writing its request",
        "writing its box's payload",
    ] {
        if why.strip_prefix(what).is_some_and(|rest| rest.starts_with(':')) {
            return format!("{what} ({LOGGED})");
        }
    }
    LOGGED.into()
}

/// `repo`'s connection to GitHub as the API gives it to whoever may read the repo (mf-uaa4.1).
/// `listed` is the GitHub repo the server's list names for it, whose Actions runs mf reads.
pub fn shown(root: &Root, c: &Connection, repo: &str, listed: Option<&str>) -> Result<serde_json::Value> {
    use serde_json::json;
    let f = facts(root, c, repo)?;
    let mut v = json!({});
    let (setting, github, pushes) = match &f.setting {
        Configured::No => ("none", None, false),
        Configured::Unreadable => ("unreadable", None, false),
        Configured::Yes { github, jobs, push_main } => {
            v["jobs"] = json!(jobs.iter().take(JOBS_SHOWN).map(|j| j.chars().filter(|c| !c.is_control()).take(TEXT_SHOWN).collect::<String>()).collect::<Vec<_>>());
            v["push_main"] = json!(push_main);
            ("set", Some(github.as_str()), *push_main)
        }
    };
    // "GitHub is off" is the running server's own memory, which `mf mirror status` hasn't.
    let reason = f.unused(root).or_else(|| github.and_then(off).map(|why| format!("GitHub is off for this mf: {why}")));
    let connected = setting == "set" && reason.is_none();
    v["setting"] = json!(setting);
    v["connected"] = json!(connected);
    if let Some(g) = github.filter(|g| github_repo_ok(g)) {
        v["github"] = json!(g);
        v["url"] = json!(format!("https://github.com/{g}"));
    }
    if let Some(g) = listed {
        v["reads"] = json!(g);
    }
    if let Some(why) = &reason {
        v["reason"] = json!(for_readers(why));
    }
    let st = &f.main;
    let mut main = json!({});
    if let (Some(sha), Some(at)) = (&st.pushed, st.pushed_at) {
        main["github"] = json!(st.github);
        main["sha"] = json!(sha);
        main["pushed_at"] = json!(iso(at));
    }
    // What the loop recorded about being behind stands only while it is meant to push.
    if (pushes || setting == "unreadable")
        && let Some(since) = st.behind_since
    {
        main["behind_since"] = json!(iso(since));
        if st.failures > 0 {
            main["failures"] = json!(st.failures);
        }
        if let Some(e) = &st.error {
            main["error"] = json!(for_readers(e));
        }
    }
    v["main"] = main;
    Ok(v)
}

fn iso(t: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(t, 0).map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// `mf mirror status`'s lines: each repo whose main goes to GitHub.
pub fn status(root: &Root, only: Option<&str>) -> Result<Vec<String>> {
    let c = crate::store::open(&root.dir)?;
    let Ok(rd) = std::fs::read_dir(root.repos_dir()) else { return Ok(vec![]) };
    let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".git").map(String::from)).filter(|n| only.is_none_or(|o| o == n)).collect();
    names.sort();
    let mut out = vec![];
    for n in names {
        let f = facts(root, &c, &n)?;
        if f.listed() {
            out.push(f.text(f.unused(root).as_deref()));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
