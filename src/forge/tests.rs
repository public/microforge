use super::*;
    #[test]
    fn queue_for_shows_the_merge_queue_and_only_the_askers_branches() {
        // mf-cv9: mf queue without --all shows the merge queue plus the branches owned by the
        // asker, and computes merge checks only for the owned branches.
        let f = crate::testfx::fx();
        for (branch, owner) in [("agent/a", "alice"), ("agent/b", "bob"), ("agent/q", "bob")] {
            f.commit(branch, Some("main"), branch.rsplit('/').next().unwrap());
            let sha = crate::git::resolve(&f.bare, &format!("refs/heads/{branch}")).unwrap().unwrap();
            f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", 1, "2026-12-09T20:00:00Z");
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), owner).unwrap();
        }
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/q".to_string()], true).unwrap();
        let rows = |v: serde_json::Value| -> Vec<String> {
            v.as_array().unwrap().iter().map(|i| i["ref"].as_str().unwrap().trim_start_matches("refs/heads/").to_string()).collect()
        };
        let alice = rows(f.forge.queue_for(Some("r"), "alice").unwrap());
        assert!(alice.contains(&"agent/a".to_string()) && alice.contains(&"agent/q".to_string()), "{alice:?}");
        assert!(!alice.contains(&"agent/b".to_string()), "another asker's branch is not shown: {alice:?}");
        let bob = rows(f.forge.queue_for(Some("r"), "bob").unwrap());
        assert!(bob.contains(&"agent/b".to_string()) && bob.contains(&"agent/q".to_string()), "{bob:?}");
        assert!(!bob.contains(&"agent/a".to_string()), "another asker's branch is not shown: {bob:?}");
        // The non-owned queued row is there for its place only: no merge state against main.
        let q = f.forge.queue_for(Some("r"), "alice").unwrap();
        let queued = q.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/q").unwrap();
        assert!(queued["merge_queue"].is_object() && queued["merge"].is_null(), "no merge check for a queue entry owned by someone else: {queued}");
        let mine = q.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/a").unwrap();
        assert_eq!(mine["merge"].as_str(), Some("ready"), "the asker's branch has its merge state: {mine}");
        // --all is the whole board.
        let all = rows(f.forge.queue(Some("r")).unwrap());
        assert!(all.contains(&"agent/a".to_string()) && all.contains(&"agent/b".to_string()) && all.contains(&"agent/q".to_string()), "{all:?}");
        // Another author's open review request is kept in every asker's default view (mf-cv9).
        f.forge.request_review(&f.owner, "r", "agent/a", Some("look".into()), None).unwrap();
        let bob_review = f.forge.queue_for(Some("r"), "bob").unwrap();
        let review_row = bob_review.as_array().unwrap().iter().find(|i| i["ref"] == "refs/heads/agent/a").cloned().expect("bob sees alice's review request");
        assert_eq!(review_row["waiting_on"].as_str(), Some("review"), "{review_row}");
        assert!(review_row["merge"].is_null(), "no merge check for another author's branch: {review_row}");
        // An issue's branches only, for mf resolve: no whole board built.
        for b in ["agent/mf-9-a", "agent/mf-9-b"] {
            f.commit(b, Some("main"), b);
        }
        let issue = rows(f.forge.queue_issue(Some("r"), "mf-9").unwrap());
        assert_eq!(issue, vec!["agent/mf-9-a".to_string(), "agent/mf-9-b".to_string()], "only the issue's branches: {issue:?}");
    }

    #[test]
    fn concurrent_all_board_reads_share_one_build() {
        // mf-cv9 review: ?all=1 must not let concurrent readers each build the whole board.
        // Hold the first build after it has put its copy in the cache but before it releases its
        // slot; a second read while the build is still in flight answers from that one copy and
        // starts no build of its own. No wall-clock wait: the hold orders the reads.
        let f = crate::testfx::fx();
        for i in 0..10 {
            f.commit(&format!("agent/b{i}"), Some("main"), &format!("b{i}"));
        }
        let path = f.forge.root.repo_path("r").unwrap();
        let before = board_test_snapshot(&path).2;
        let hold = board_test_hold(&path, BoardTestHoldAt::After);
        let rows: Vec<usize> = std::thread::scope(|sc| {
            let forge = &f.forge;
            let first = sc.spawn(move || forge.queue_fresh(Some("r")).unwrap().as_array().unwrap().len());
            hold.wait_entered();
            assert!(board_is_building(&path), "the first build still holds its slot while the second read runs");
            let second = sc.spawn(move || forge.queue_fresh(Some("r")).unwrap().as_array().unwrap().len());
            let second = second.join().unwrap();
            hold.release();
            let first = first.join().unwrap();
            vec![first, second]
        });
        assert!(rows.iter().all(|&n| n == rows[0] && n >= 10), "both reads got the whole board: {rows:?}");
        let (_, peak, done) = board_test_snapshot(&path);
        assert_eq!(done - before, 1, "two concurrent all reads did one build");
        assert_eq!(peak, 1, "the cold board build never overlapped another");
    }

    #[test]
    fn a_dirty_board_read_returns_the_last_copy_and_never_waits_for_a_build() {
        // mf-cv9 review: the branches page (a ?all=1 read) serves the last copy and says how old
        // it is; a dirty board is rebuilt behind the read, one build at a time. Holds order the
        // dirty reads while the background build is in flight instead of bounding wall-clock time.
        let f = crate::testfx::fx();
        f.commit("agent/a", Some("main"), "a");
        let path = f.forge.root.repo_path("r").unwrap();
        let cold = f.forge.queue_fresh(Some("r")).unwrap();
        assert_eq!(cold.as_array().unwrap().len(), 1);
        assert!(cold.as_array().unwrap().iter().all(|r| r["queue_age_s"].as_u64().is_some()), "the copy carries its age: {cold}");
        let cold_built = board_cached(&path).unwrap().built;
        mark_queue_dirty(&f.forge.root.dir, "r");
        let before = board_test_snapshot(&path);
        let hold_before = board_test_hold(&path, BoardTestHoldAt::Before);
        let hold_after = board_test_hold(&path, BoardTestHoldAt::After);
        let first = f.forge.queue_fresh(Some("r")).unwrap();
        assert_eq!(first.as_array().unwrap().len(), 1, "the last copy was served: {first}");
        assert!(first.as_array().unwrap().iter().all(|r| r["queue_age_s"].as_u64().is_some()), "old copy has its age: {first}");
        hold_before.wait_entered();
        assert!(board_is_building(&path), "the dirty read started one background build");
        assert_eq!(board_test_snapshot(&path), (1, 1, before.2 + 1), "one background build, never overlapping");
        // A second reader while that background build is held is served too, and starts none.
        let second = f.forge.queue_fresh(Some("r")).unwrap();
        assert_eq!(second.as_array().unwrap().len(), 1);
        assert!(second.as_array().unwrap().iter().all(|r| r["queue_age_s"].as_u64().is_some()), "second reader got the old copy with its age: {second}");
        assert_eq!(board_test_snapshot(&path), (1, 1, before.2 + 1), "the second reader started no build");
        hold_before.release();
        hold_after.wait_entered();
        assert!(board_cached(&path).unwrap().built > cold_built, "the background build refreshed the copy");
        hold_after.release();
        // The refreshed copy is served next without another build.
        let done = board_test_snapshot(&path).2;
        let after = f.forge.queue_fresh(Some("r")).unwrap();
        assert_eq!(after.as_array().unwrap().len(), 1);
        assert_eq!(board_test_snapshot(&path).2, done, "the fresh copy was served, not rebuilt");
    }

    #[test]
    fn churning_board_reads_return_fast_and_never_overlap_builds() {
        // mf-cv9 review: N=16 concurrent readers while writes re-mark dirty; the board builds in
        // the background, at most one at a time, and every read returns the cached copy instead
        // of waiting for or starting another build. A test hold keeps a build in flight while
        // the readers and dirty marks run, so no wall-clock bound is needed.
        let f = crate::testfx::fx();
        for i in 0..10 {
            f.commit(&format!("agent/c{i}"), Some("main"), &format!("c{i}"));
        }
        let path = f.forge.root.repo_path("r").unwrap();
        let warm = f.forge.queue_fresh(Some("r")).unwrap();
        assert_eq!(warm.as_array().unwrap().len(), 10);
        board_test_reset(&path);
        let mut built = 0;
        for _ in 0..3 {
            mark_queue_dirty(&f.forge.root.dir, "r");
            let hold_before = board_test_hold(&path, BoardTestHoldAt::Before);
            let hold_after = board_test_hold(&path, BoardTestHoldAt::After);
            let first = f.forge.queue_fresh(Some("r")).unwrap();
            assert!(first.as_array().unwrap().len() >= 10, "the first reader got the cached board: {first}");
            hold_before.wait_entered();
            assert!(board_is_building(&path), "a dirty read started one background build");
            assert_eq!(board_test_snapshot(&path), (1, 1, built + 1), "one background build in flight");
            let forge = &f.forge;
            let root = &f.forge.root.dir;
            std::thread::scope(|sc| {
                for _ in 0..16 {
                    sc.spawn(move || {
                        for _ in 0..4 {
                            mark_queue_dirty(root, "r");
                            let rows = forge.queue_fresh(Some("r")).unwrap();
                            assert!(rows.as_array().unwrap().len() >= 10, "a reader got fewer rows: {rows}");
                            assert!(rows.as_array().unwrap().iter().all(|r| r["queue_age_s"].as_u64().is_some()), "no age: {rows}");
                        }
                    });
                }
            });
            assert!(board_is_building(&path), "the held build is still running after the readers");
            assert_eq!(board_test_snapshot(&path), (1, 1, built + 1), "the readers started no build of their own");
            hold_before.release();
            hold_after.wait_entered();
            hold_after.release();
            while board_is_building(&path) {
                std::thread::yield_now();
            }
            built += 1;
            let (_, peak, done) = board_test_snapshot(&path);
            assert_eq!((peak, done), (1, built), "board builds never overlapped");
        }
    }

    #[test]
    fn the_merge_queue_view_refreshes_while_the_board_build_runs() {
        // mf-cv9 review: the board has its own warmer loop; a board build held in flight never
        // holds back the merge queue view's refresh (the queue page Alex watches). The hold
        // orders the refresh during the build instead of bounding wall-clock time.
        let f = crate::testfx::fx();
        f.commit("agent/c", Some("main"), "c");
        let path = f.forge.root.repo_path("r").unwrap();
        assert!(f.forge.warm_queue("r").unwrap(), "initial merge queue copy");
        assert!(f.forge.warm_board("r").unwrap(), "initial board copy");
        mark_queue_dirty(&f.forge.root.dir, "r");
        let hold = board_test_hold(&path, BoardTestHoldAt::Before);
        std::thread::scope(|sc| {
            let forge = &f.forge;
            let board_thread = sc.spawn(move || warm_boards(forge));
            hold.wait_entered();
            assert!(board_is_building(&path), "the board build is held in flight");
            let before = queue_cached(&path).unwrap().built;
            warm_merge_views(&f.forge);
            assert!(queue_cached(&path).unwrap().built > before, "the merge queue view refreshed during the board build");
            assert!(board_is_building(&path), "the board build is still held while the merge queue view refreshed");
            hold.release();
            board_thread.join().unwrap();
            assert!(!board_is_building(&path), "the board build finished after the hold was released");
        });
    }

    #[test]
    fn the_queue_page_answers_from_the_merge_queue_copy_built_in_the_background_without_touching_git() {
        // mf-cv9: the warmer keeps only the merge queue's view; once built, the page's read is a
        // copy (no git or database work, even with the repo unreadable), and a write marks it
        // dirty until the next warm pass.
        let f = crate::testfx::fx();
        f.commit("agent/c", Some("main"), "c");
        f.commit("agent/plain", Some("main"), "plain");
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/c".to_string()], true).unwrap();
        let places = |v: serde_json::Value| v["places"].as_array().map(Vec::len).unwrap_or(0);
        // Not built yet: the view is worked out once from the merge queue's own state, with no
        // per-branch board rows and no age.
        let v = f.forge.merge_queue_known(Some("r")).unwrap();
        assert_eq!((places(v.clone()), v["queue_age_s"].is_null()), (1, true), "{v}");
        assert!(v["batch"].is_object() && v["next"].is_array() && v.get("run").is_some(), "places, batch, its run and next: {v}");
        assert!(!v["places"].to_string().contains("agent/plain"), "the view only carries the merge queue: {v}");
        assert!(f.forge.warm_queue("r").unwrap(), "the warmer builds the first copy");
        let v = f.forge.merge_queue_known(Some("r")).unwrap();
        assert_eq!(places(v.clone()), 1);
        assert!(v["queue_age_s"].as_u64().is_some(), "the copy says how old it is: {v}");
        // No git work on the read: the repo could not be read at all.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&f.bare).unwrap().permissions().mode();
        std::fs::set_permissions(&f.bare, std::fs::Permissions::from_mode(0o000)).unwrap();
        let v = f.forge.merge_queue_known(Some("r")).unwrap();
        std::fs::set_permissions(&f.bare, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(places(v.clone()), 1, "the copy answered: {v}");
        // A queue write marks the repo dirty; until the next build the page keeps the copy.
        f.commit("agent/d", Some("main"), "d");
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/d".to_string()], true).unwrap();
        assert_eq!(places(f.forge.merge_queue_known(Some("r")).unwrap()), 1, "still the old copy");
        assert!(f.forge.warm_queue("r").unwrap(), "the write marked it dirty");
        assert_eq!(places(f.forge.merge_queue_known(Some("r")).unwrap()), 2, "the next build has both places");
        assert!(!f.forge.warm_queue("r").unwrap(), "an unchanged repo is not rebuilt");
    }

    #[test]
    fn the_queue_and_ci_json_carry_a_runs_waiting_and_running_apart() {
        // mf-og6: the API hands the new fields on, never only their sum.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/t", Some("main"), "t");
        let n: CiNote = serde_json::from_value(json!({
            "status": "pass", "run": 7, "sha": sha, "ref": "refs/heads/agent/t", "started": "2026-12-09T19:00:00Z",
            "duration_s": 645, "waited_s": 574, "ran_s": 71, "log": "mf ci log 7",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "duration_s": 645, "waited_s": 574, "ran_s": 71 }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        let q = f.forge.queue(Some("r")).unwrap();
        let b = q.as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/t").unwrap_or_else(|| panic!("no branch in {q}"));
        assert_eq!((b["ci_waited_s"].as_u64(), b["ci_ran_s"].as_u64()), (Some(574), Some(71)), "{b}");
        let bs = f.forge.ci_branches("r").unwrap();
        let b = bs.as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/t").unwrap_or_else(|| panic!("no branch in {bs}"));
        assert_eq!((b["waited_s"].as_u64(), b["ran_s"].as_u64()), (Some(574), Some(71)), "{b}");
    }

    #[test]
    fn pass_with_warnings_shows_on_branch_queue_and_main() {
        // mf-wqy.1: the API keeps status "pass" for gates, and carries warning_count on the
        // branch list, queue row and main so the pages show "pass with warnings".
        let f = crate::testfx::fx();
        let bsha = f.commit("agent/warn", Some("main"), "w");
        let note = |sha: &str, git_ref: &str, run: u64| -> CiNote {
            serde_json::from_value(json!({
                "status": "pass", "run": run, "sha": sha, "ref": git_ref, "started": "2026-12-17T10:00:00Z",
                "summary": "1 job(s) passed with warnings (1: 1 flaky test(s) passed only on retry)", "log": format!("mf ci log {run}"),
                "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "pass with warnings: 1 flaky test(s) passed only on retry (tests::flaky)",
                    "warnings": [{ "kind": "flaky", "test": "tests::flaky", "file": "src/lib.rs", "line": 8, "retries": 1, "count": 1 }] }],
            }))
            .unwrap()
        };
        f.forge.write_ci_note(&f.bare, &note(&bsha, "refs/heads/agent/warn", 1)).unwrap();
        let bs = f.forge.ci_branches("r").unwrap();
        let row = bs.as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/warn").unwrap_or_else(|| panic!("no branch: {bs}"));
        assert_eq!((row["status"].as_str(), row["warning_count"].as_u64()), (Some("pass"), Some(1)), "{row}");
        let q = f.forge.queue(Some("r")).unwrap();
        let row = q.as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/warn").unwrap_or_else(|| panic!("no queue row: {q}"));
        assert_eq!((row["ci"].as_str(), row["warning_count"].as_u64(), row["waiting_on"].as_str()), (Some("pass"), Some(1), Some("merge")), "{row}");
        let msha = f.commit("main", Some("main"), "m");
        f.forge.write_ci_note(&f.bare, &note(&msha, "refs/heads/main", 2)).unwrap();
        let needs = f.forge.needs(&f.owner).unwrap();
        let main = needs["mains"].as_array().unwrap().iter().find(|m| m["repo"] == "r").unwrap();
        assert_eq!((main["status"].as_str(), main["warning_count"].as_u64()), (Some("pass"), Some(1)), "{main}");
    }

    #[test]
    fn the_queue_says_since_when_a_branch_waits_and_runs_and_how_long_its_runs_usually_take() {
        // Alex, 2026-12-06: waiting and running shown apart, never as one total, with estimates.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/w", Some("main"), "w");
        let row = |f: &crate::testfx::Fx| f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/w").cloned().unwrap();
        // Waiting: since it was spooled, with no run started.
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/w".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let b = row(&f);
        assert_eq!(b["waiting_on"], "ci", "{b}");
        assert!(b["queued_at"].as_str().is_some_and(|t| t.contains('T')) && b["ci_started"].is_null() && b["ci_running_since"].is_null(), "{b}");
        // Running: since its run started, and since its first box did (after waiting for room).
        f.note(&sha, "running", 41, "2026-12-06T10:00:00Z");
        assert!(row(&f)["ci_running_since"].is_null(), "no box has started yet");
        crate::ci::box_started_for_test("r", 41, "ci/test");
        let b = row(&f);
        assert_eq!((b["ci"].as_str(), b["ci_started"].as_str()), (Some("running"), Some("2026-12-06T10:00:00Z")), "{b}");
        assert!(b["ci_running_since"].as_str().is_some_and(|t| t.contains('T')), "{b}");
        // Three passed runs make a typical wait and run, each a median of its own, for branch runs.
        assert!(b["ci_typical_run_s"].is_null(), "{b}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for (w, r, at) in [(10, 100, 1), (900, 300, 2), (30, 200, 3)] {
            crate::store::run_time_add(&c, "r", crate::store::RUN_BRANCH, w, r, at).unwrap();
        }
        let b = row(&f);
        assert_eq!((b["ci_typical_wait_s"].as_u64(), b["ci_typical_run_s"].as_u64()), (Some(30), Some(200)), "{b}");
    }

    /// One branch's row from a repo's queue.
    fn row(f: &crate::testfx::Fx, branch: &str) -> serde_json::Value {
        let full = format!("refs/heads/{branch}");
        f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == full.as_str()).cloned().unwrap_or_else(|| panic!("no row for {branch}: {}", f.forge.queue(Some("r")).unwrap()))
    }

    #[test]
    fn a_runs_typical_times_are_the_medians_of_its_own_kind_for_the_run_page() {
        // mf-lhk: the CI run page says what is left from the same medians the queue page uses,
        // keeping a branch's run, main's and a merge queue candidate's apart.
        let f = crate::testfx::fx();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for (w, r, at) in [(10, 100, 1), (900, 300, 2), (30, 200, 3)] {
            crate::store::run_time_add(&c, "r", crate::store::RUN_BRANCH, w, r, at).unwrap();
        }
        for (w, r, at) in [(20, 400, 4), (40, 500, 5), (60, 600, 6)] {
            crate::store::run_time_add(&c, "r", crate::store::RUN_QUEUE, w, r, at).unwrap();
        }
        assert_eq!(f.forge.run_typical("r", "refs/heads/agent/x", false), Some((30, 200)));
        assert_eq!(f.forge.run_typical("r", "refs/heads/agent/x", true), Some((40, 500)), "a candidate is a queue run");
        assert_eq!(f.forge.run_typical("r", "refs/heads/main", false), None, "main's are counted apart");
    }

    #[test]
    fn the_queue_links_an_issue_when_the_repos_config_names_where_its_issues_live() {
        // mf-gs3: the issue id stays parsed from the branch name; .mf/config.toml's issue_url (on
        // main) says where it links, and mf knows nothing more of the tracker.
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "issue_url = \"https://beads.example/microforge/{issue}\"\n");
        let sha = f.commit("agent/mf-7b2-x", Some("main"), "x");
        f.note_on(&sha, "refs/heads/agent/mf-7b2-x", "pass", 1, "2026-12-09T20:00:00Z");
        let b = row(&f, "agent/mf-7b2-x");
        assert_eq!((b["issue"].as_str(), b["issue_url"].as_str()), (Some("mf-7b2"), Some("https://beads.example/microforge/mf-7b2")), "{b}");
        // A branch with no issue in its name has nothing to link, and no template means no link.
        let plain = f.commit("agent/plain", Some("main"), "plain");
        f.note_on(&plain, "refs/heads/agent/plain", "pass", 2, "2026-12-09T20:00:00Z");
        let b = row(&f, "agent/plain");
        assert!(b["issue"].is_null() && b["issue_url"].is_null(), "{b}");
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = []\n");
        mark_queue_dirty(&f.forge.root.dir, "r");
        let b = row(&f, "agent/mf-7b2-x");
        assert!(b["issue_url"].is_null(), "no template, no link: {b}");
    }

    #[test]
    fn a_branch_behind_main_without_conflicts_is_the_queues_not_the_agents() {
        // mf-a2w: the queue rebases a branch behind main on the server, so only a real conflict
        // is the agent's to rebase; behind but clean is classed by its CI, as a fast-forward is.
        let f = crate::testfx::fx();
        let clean = f.commit("agent/clean", Some("main"), "clean");
        f.note_on(&clean, "refs/heads/agent/clean", "pass", 1, "2026-12-09T20:00:00Z");
        let clash = f.commit("agent/clash", Some("main"), "clash");
        f.note_on(&clash, "refs/heads/agent/clash", "pass", 2, "2026-12-09T20:00:00Z");
        // Main moves on, changing the file the clashing branch changes too.
        f.commit_file("main", Some("main"), "clash", "main's side\n");
        let b = row(&f, "agent/clean");
        assert_eq!((b["merge"].as_str(), b["behind"].as_u64(), b["waiting_on"].as_str(), b["why"].as_str()), (Some("behind"), Some(1), Some("merge"), Some("green: ready to merge")), "behind but clean is no one's work: {b}");
        let b = row(&f, "agent/clash");
        assert_eq!((b["merge"].as_str(), b["waiting_on"].as_str(), b["why"].as_str()), (Some("conflicts"), Some("agent"), Some("rebase onto main")), "a real conflict is: {b}");
        assert_eq!(b["conflicts"], json!(["clash"]), "{b}");
    }

    #[test]
    fn a_branch_in_the_merge_queue_waits_on_the_queue_with_its_place() {
        // mf-a2w: a queued branch is nobody's work, before the CI and review arms both.
        let f = crate::testfx::fx();
        for (branch, file, run) in [("agent/one", "one", 1), ("agent/two", "two", 2)] {
            let sha = f.commit(branch, Some("main"), file);
            f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", run, "2026-12-09T20:00:00Z");
        }
        // The first is also asked for review: the queue still comes first.
        f.forge.request_review(&f.owner, "r", "agent/one", None, None).unwrap();
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/one".to_string(), "agent/two".to_string()], true).unwrap();
        let b = row(&f, "agent/one");
        assert_eq!((b["waiting_on"].as_str(), b["why"].as_str(), b["merge_queue"]["place"].as_u64()), (Some("queue"), Some("in the merge queue, place 1"), Some(1)), "{b}");
        let b = row(&f, "agent/two");
        assert_eq!((b["waiting_on"].as_str(), b["why"].as_str()), (Some("queue"), Some("in the merge queue, place 2")), "{b}");
    }

    #[test]
    fn an_unanswered_request_stands_for_the_branch_until_a_verdict_answers_it() {
        // mf-a2w: the request is of the branch, not of the commit, so a push doesn't clear it; an
        // owner's verdict answers it whatever commit that verdict was on.
        let f = crate::testfx::fx();
        let a = f.commit("agent/req", Some("main"), "a");
        f.note_on(&a, "refs/heads/agent/req", "pass", 1, "2026-12-09T20:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/req", None, None).unwrap();
        let at = crate::review::of_branch(&f.bare, "refs/heads/agent/req").unwrap().unwrap().2.verdicts.last().unwrap().at.clone();
        // A new push with red CI: still the reviewer's, not the agent's.
        let b = f.commit("agent/req", None, "b");
        f.note_on(&b, "refs/heads/agent/req", "fail", 2, "2026-12-09T20:05:00Z");
        let r = row(&f, "agent/req");
        assert_eq!((r["waiting_on"].as_str(), r["why"].as_str()), (Some("review"), Some(format!("review requested {at}").as_str())), "{r}");
        assert_eq!(r["requested_at"], at, "{r}");
        // A verdict on the new head answers the request on the old one.
        f.forge.review(&f.owner, "r", "agent/req", "changes", Some("say why".to_string())).unwrap();
        let r = row(&f, "agent/req");
        assert_ne!(r["waiting_on"], "review", "{r}");
        assert!(r["requested_at"].is_null(), "{r}");
    }

    #[test]
    fn a_green_branch_with_reviewers_needs_an_approve_on_its_head() {
        // mf-5k5: with reviewers, green and clean is not "ready to merge": someone must approve
        // the head. A request says when it was asked for, a request for changes is the author's,
        // and an approve makes it ready (--no-queue keeps the auto-queue of mf-wbi.4 out of it).
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"mf-reviewer\"]\n");
        let sha = f.commit("agent/rv", Some("main"), "rv");
        f.note_on(&sha, "refs/heads/agent/rv", "pass", 1, "2026-12-13T20:00:00Z");
        let b = row(&f, "agent/rv");
        assert_eq!((b["waiting_on"].as_str(), b["why"].as_str()), (Some("review"), Some("green, needs review")), "{b}");
        let text = crate::client::queue::queue_by_state(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains("Needs your review:") && text.contains("green, needs review"), "the text queue says it too: {text}");
        f.forge.request_review(&f.owner, "r", "agent/rv", None, None).unwrap();
        let b = row(&f, "agent/rv");
        assert!(b["why"].as_str().is_some_and(|w| w.starts_with("review requested ")), "{b}");
        f.forge.review(&f.owner, "r", "agent/rv", "changes", Some("1. no".to_string())).unwrap();
        let b = row(&f, "agent/rv");
        assert_eq!((b["waiting_on"].as_str(), b["why"].as_str()), (Some("agent"), Some("changes requested")), "{b}");
        f.forge.review_with_queue(&f.owner, "r", "agent/rv", "approve", None, true).unwrap();
        let b = row(&f, "agent/rv");
        assert_eq!((b["waiting_on"].as_str(), b["why"].as_str()), (Some("merge"), Some("green: ready to merge")), "approved on its head: {b}");
        // The approve is of that head, not of the branch: a new head needs a new one.
        let next = f.commit("agent/rv", None, "rv again");
        f.note_on(&next, "refs/heads/agent/rv", "pass", 2, "2026-12-13T20:10:00Z");
        let b = row(&f, "agent/rv");
        assert_eq!((b["waiting_on"].as_str(), b["why"].as_str()), (Some("review"), Some("green, needs review")), "a new head without an approve: {b}");
    }

    #[test]
    fn an_explicit_request_is_distinct_from_mfs_automatic_request_and_can_use_own_reviewer() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"mf-reviewer\"]\n");
        let sha = f.commit("agent/own", Some("main"), "own");
        f.note_on(&sha, "refs/heads/agent/own", "pass", 1, "2026-12-09T20:00:00Z");
        assert!(f.forge.auto_request_review("r", "refs/heads/agent/own", &sha).unwrap());
        let ordinary = f.forge.request_review(&f.owner, "r", "agent/own", None, None).unwrap();
        assert_eq!(ordinary["already"], true, "an ordinary request still reuses mf's request");
        let response = f.forge.request_review_with_options(&f.owner, "r", "agent/own", Some("own reviewer".into()), None, true).unwrap();
        assert_eq!(response["already"], false, "mf's own request is not the developer's request");
        let reviews = f.forge.reviews(&f.bare, &sha).unwrap();
        assert_eq!(reviews.last().unwrap().actor, f.owner.actor());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let state: String = c.query_row("SELECT state FROM auto_review_heads WHERE repo = 'r' AND head = ?1", [&sha], |r| r.get(0)).unwrap();
        assert_eq!(state, "own_reviewer");
    }

    #[test]
    fn a_review_can_be_asked_for_whatever_the_ci() {
        // mf-a2w: the request is recorded whatever the head's CI; the reviewer decides.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/red", Some("main"), "red");
        f.note_on(&sha, "refs/heads/agent/red", "fail", 7, "2026-12-09T20:00:00Z");
        let v = f.forge.request_review(&f.owner, "r", "agent/red", None, None).unwrap();
        assert_eq!((v["requested"].as_bool(), v["already"].as_bool()), (Some(true), Some(false)), "{v}");
        // Asking again with no verdict since is the same request.
        let v = f.forge.request_review(&f.owner, "r", "agent/red", None, None).unwrap();
        assert_eq!(v["already"], true, "{v}");
        let st = f.forge.status("r", "agent/red").unwrap();
        assert_eq!((st["requested"].as_bool(), st["approved"].as_bool()), (Some(true), Some(false)), "{st}");
    }

    #[test]
    fn a_reviews_request_carries_its_note_and_says_when_the_branch_has_moved() {
        // mf-nqs (a, d): the reviewer reads the author's submission summary on the pending entry,
        // whole in --json and its first line in the by-state view, and sees whether the branch
        // moved since the request (the entry still stands for the branch).
        let f = crate::testfx::fx();
        let a = f.commit("agent/n", Some("main"), "n");
        f.note_on(&a, "refs/heads/agent/n", "pass", 1, "2026-12-09T20:00:00Z");
        let note = "tested: cargo test --bin mf\nnot run: the e2e suite\nfail-without-fix: the new test times out";
        f.forge.request_review(&f.owner, "r", "agent/n", Some(note.into()), None).unwrap();
        let r = row(&f, "agent/n");
        assert_eq!(r["note"].as_str(), Some(note), "the whole note for --json: {r}");
        assert_eq!((r["sha"].as_str(), r["pushed_since_request"].as_bool()), (Some(a.as_str()), Some(false)), "{r}");
        let text = crate::client::queue::queue_by_state(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains("note: tested: cargo test --bin mf"), "the note's first line: {text}");
        assert!(!text.contains("not run:"), "a row is one line: {text}");
        assert!(!text.contains("pushed since request"), "nothing pushed yet: {text}");
        // A push since the request: the entry keeps the note and says the branch moved, and its
        // sha is the head the reviewer is asked about.
        let b = f.commit("agent/n", None, "moved");
        let r = row(&f, "agent/n");
        assert_eq!((r["sha"].as_str(), r["pushed_since_request"].as_bool()), (Some(b.as_str()), Some(true)), "{r}");
        assert_eq!(r["note"].as_str(), Some(note), "the request still stands for the branch: {r}");
        let text = crate::client::queue::queue_by_state(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains("pushed since request") && text.contains("note: tested: cargo test --bin mf"), "{text}");
    }

    #[test]
    fn the_last_verdict_and_what_came_since_it_are_on_the_entry() {
        // mf-nqs (b): a reviewer diffs from the last reviewed sha; the entry says what that
        // verdict was and how much the author added since, with merges of main counted apart.
        let f = crate::testfx::fx();
        let a = f.commit("agent/v", Some("main"), "v");
        f.note_on(&a, "refs/heads/agent/v", "pass", 1, "2026-12-09T20:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/v", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/v", "changes", Some("1. say why".into())).unwrap();
        let at = crate::review::of_branch(&f.bare, "refs/heads/agent/v").unwrap().unwrap().2.verdicts.last().unwrap().at.clone();
        // The author pushes a fix, then brings main in with a merge: two commits, one of them main's.
        let b = f.commit("agent/v", None, "w");
        f.note_on(&b, "refs/heads/agent/v", "pass", 2, "2026-12-09T20:05:00Z");
        f.commit("main", Some("main"), "m");
        let c = f.merge_main("agent/v");
        let r = row(&f, "agent/v");
        assert_eq!(r["last_verdict"], json!({ "sha": a, "kind": "changes", "at": at }), "the verdict is the one on the branch, whatever commit it was on: {r}");
        assert_eq!(r["since"], json!({ "commits": 2, "merges": 1 }), "the commit since and main's merge apart: {r}");
        assert_eq!(r["sha"], c, "the entry is the current head: {r}");
        let text = crate::client::queue::queue_by_state(&f.forge.queue(Some("r")).unwrap());
        assert!(text.contains(&format!("since changes on {}: 2 commits (1 merge of main)", &a[..12])), "{text}");
    }

    #[test]
    fn a_request_can_name_the_branch_it_replaces_for_the_last_verdict() {
        // mf-nqs (b): a branch that continues another names it with --replaces, so the reviewer
        // starts from the last commit reviewed there, with the author's commits since counted.
        let f = crate::testfx::fx();
        let a = f.commit("agent/a", Some("main"), "a");
        f.note_on(&a, "refs/heads/agent/a", "pass", 1, "2026-12-09T20:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "changes", Some("1. no".into())).unwrap();
        let at = crate::review::of_branch(&f.bare, "refs/heads/agent/a").unwrap().unwrap().2.verdicts.last().unwrap().at.clone();
        let b = f.commit("agent/b", Some("agent/a"), "b");
        f.note_on(&b, "refs/heads/agent/b", "pass", 2, "2026-12-09T20:05:00Z");
        f.forge.request_review(&f.owner, "r", "agent/b", Some("tested: cargo test --bin mf".into()), Some("agent/a".into())).unwrap();
        let r = row(&f, "agent/b");
        assert_eq!(r["last_verdict"], json!({ "sha": a, "kind": "changes", "at": at }), "the predecessor's last verdict: {r}");
        assert_eq!(r["since"], json!({ "commits": 1, "merges": 0 }), "only this branch's own commit since: {r}");
        assert_eq!(r["stacked_on"], "agent/a", "{r}");
    }

    #[test]
    fn a_branch_below_another_names_the_nearest_open_branch_it_is_stacked_on() {
        // mf-nqs (c): a stack is reviewed from the bottom up, so an entry names the branch whose
        // head it holds -- the nearest, and never one main's config says mf ignores.
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), crate::repoconf::PATH, "ignore_branches = [\"__dolt_*\"]\n");
        let a = f.commit("agent/a", Some("main"), "a");
        f.note_on(&a, "refs/heads/agent/a", "pass", 1, "2026-12-09T20:00:00Z");
        // An ignored branch between two of them: nearer than the branch that is right to name.
        f.commit("__dolt_skip", Some("agent/a"), "skip");
        let b = f.commit("agent/b", Some("__dolt_skip"), "b");
        f.note_on(&b, "refs/heads/agent/b", "pass", 2, "2026-12-09T20:00:00Z");
        f.commit("agent/c", Some("agent/b"), "c");
        assert!(row(&f, "agent/a")["stacked_on"].is_null(), "main holds nothing below it: {}", row(&f, "agent/a"));
        assert_eq!(row(&f, "agent/b")["stacked_on"], "agent/a", "the ignored branch, nearer but not mf's, doesn't count: {}", row(&f, "agent/b"));
        assert_eq!(row(&f, "agent/c")["stacked_on"], "agent/b", "the nearest, not every ancestor: {}", row(&f, "agent/c"));
    }

    fn r(actor: &str, role: Role, verdict: &str) -> Review {
        Review { verdict: verdict.into(), actor: actor.into(), role, on_behalf_of: None, sha: "s".into(), at: String::new(), comments: None, replaces: None, carried_from: None }
    }

    #[test]
    fn latest_verdict_per_owner_counts() {
        let o = Role::Owner;
        assert!(approved(&[r("alex", o, "approve")], "s"));
        assert!(!approved(&[r("alex", o, "approve"), r("alex", o, "changes")], "s"));
        assert!(approved(&[r("alex", o, "changes"), r("alex", o, "approve")], "s"));
        assert!(!approved(&[r("alex", o, "approve"), r("sam", o, "changes")], "s"));
        assert!(!approved(&[r("alex", o, "approve")], "other-sha"));
    }

    #[test]
    fn issue_ids_from_branch_names() {
        let i = |b: &str| issue_of(&format!("refs/heads/{b}"));
        assert_eq!(i("agent/mf-8xx.1-review-verdicts").as_deref(), Some("mf-8xx.1"));
        assert_eq!(i("agent/mf-ev4.5-bootstrap").as_deref(), Some("mf-ev4.5"));
        assert_eq!(i("agent/mf-1-demo").as_deref(), Some("mf-1"));
        assert_eq!(i("agent/bd-a1b2").as_deref(), Some("bd-a1b2"));
        assert_eq!(i("agent/mf-8xx.1.2-deep").as_deref(), Some("mf-8xx.1.2"));
        assert_eq!(i("agent/nodash"), None);
        assert_eq!(i("agent/MF-1-x"), None);
        assert_eq!(i("agent/mf-8xx.-x"), None);
        assert_eq!(i("agent/mf-8xx.a-x"), None);
        assert_eq!(i("feature/mf-1-x"), None);
    }

    #[test]
    fn a_request_is_not_a_verdict() {
        let o = Role::Owner;
        assert!(approved(&[r("alex", o, "approve"), r("alex", o, "request")], "s"));
        assert_eq!(owner_verdict(&[r("alex", o, "request")], "s"), None);
    }

    #[test]
    fn any_tokens_verdict_counts() {
        // Roles are labels only (mf-8n4): an agent token's verdict is a verdict.
        assert!(approved(&[r("bot", Role::Agent, "approve")], "s"));
        assert_eq!(owner_verdict(&[r("bot", Role::Agent, "changes")], "s").as_deref(), Some("changes"));
    }
    #[test]
    fn default_queue_views_share_repo_inputs_until_a_write_or_ref_moves() {
        // mf-cv9 review: the default view of every actor reuses one read-only snapshot of the
        // repo's branches, notes, reviews and config; a ref moving or a write stamp rebuilds it.
        // DB state (ownership) and merge checks stay per call.
        let f = crate::testfx::fx();
        let sha_a = f.commit("agent/a", Some("main"), "a");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::set_branch_owner(&c, "r", "refs/heads/agent/a", "alice").unwrap();
        let path = f.forge.root.repo_path("r").unwrap();
        let key = path.join(".queue-base");
        let builds = || QUEUE_BUILDS.lock().unwrap().as_ref().and_then(|m| m.get(&key).copied()).unwrap_or(0);
        let before = builds();
        let alice = f.forge.queue_for(Some("r"), "alice").unwrap();
        assert!(alice.as_array().unwrap().iter().any(|r| r["ref"] == "refs/heads/agent/a"), "{alice}");
        assert_eq!(builds() - before, 1, "the first view built the repo inputs once");
        let bob = f.forge.queue_for(Some("r"), "bob").unwrap();
        assert!(bob.as_array().unwrap().is_empty(), "bob owns nothing: {bob}");
        assert_eq!(builds() - before, 1, "another actor's view reused the repo inputs");
        // DB state (ownership) is read per call, so transferring an existing branch to bob shows
        // without rebuilding the git inputs; moving a ref (a new branch) rebuilds them once.
        {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::set_branch_owner(&c, "r", "refs/heads/agent/a", "bob").unwrap();
        }
        let bob = f.forge.queue_for(Some("r"), "bob").unwrap();
        assert!(bob.as_array().unwrap().iter().any(|r| r["ref"] == "refs/heads/agent/a"), "{bob}");
        assert_eq!(builds() - before, 1, "DB-only ownership stayed out of the git-input snapshot");
        let sha_b = f.commit("agent/b", Some("main"), "b");
        {
            let c = crate::store::open(&f.forge.root.dir).unwrap();
            crate::store::set_branch_owner(&c, "r", "refs/heads/agent/b", "bob").unwrap();
        }
        let bob = f.forge.queue_for(Some("r"), "bob").unwrap();
        assert!(bob.as_array().unwrap().iter().any(|r| r["ref"] == "refs/heads/agent/b"), "{bob}");
        assert_eq!(builds() - before, 2, "the moved ref rebuilt the inputs once");
        assert_eq!(sha_b.len(), 40);
        let again = f.forge.queue_for(Some("r"), "bob").unwrap();
        assert_eq!(again, bob);
        assert_eq!(builds() - before, 2, "an unchanged poll reused the new snapshot");
        assert_eq!(sha_a.len(), 40);
    }

    #[test]
    fn a_malformed_repo_config_falls_back_to_the_defaults_in_the_queue() {
        // mf-b38.3 review: a broken .mf/config.toml on main must not fail the queue view.
        let f = crate::testfx::fx();
        f.commit_file("main", None, ".mf/config.toml", "not = [valid");
        assert!(crate::repoconf::RepoConfig::load(&f.bare).is_err());
        assert!(f.forge.queue(Some("r")).is_ok(), "the queue view still answers with the defaults");
    }

    #[test]
    fn queue_needs_review_lists_green_no_verdict_and_unanswered_requests_oldest_first_without_drafts_or_merged() {
        let f = crate::testfx::fx();
        let green = f.commit("agent/mf-1-green", Some("main"), "green");
        f.note_on(&green, "refs/heads/agent/mf-1-green", "pass", 1, "2026-12-09T10:00:00Z");
        // Two unanswered requests with custom times: oldest first, whatever their CI.
        let req_old = f.commit("agent/mf-1-req-old", Some("main"), "req-old");
        let req_new = f.commit("agent/mf-1-req-new", Some("main"), "req-new");
        for (branch, sha, at) in [
            ("agent/mf-1-req-old", &req_old, "2026-12-07T10:00:00Z"),
            ("agent/mf-1-req-new", &req_new, "2026-12-08T10:00:00Z"),
        ] {
            let full = format!("refs/heads/{branch}");
            let r = crate::base::Review {
                verdict: "request".into(),
                actor: "dev".into(),
                role: crate::config::Role::Agent,
                on_behalf_of: None,
                sha: sha.clone(),
                at: at.into(),
                comments: Some("please look".into()),
                replaces: None,
                carried_from: None,
            };
            f.forge.write_review_event(&f.owner, &f.bare, "r", &full, sha, &r).unwrap();
        }
        // Draft green head: left out. A draft ended by a request on the same head is included.
        let draft = f.commit("agent/mf-1-draft", Some("main"), "draft");
        f.note_on(&draft, "refs/heads/agent/mf-1-draft", "pass", 2, "2026-12-06T10:00:00Z");
        f.forge.review_draft(&f.owner, "r", "agent/mf-1-draft", true).unwrap();
        // Approved and changes heads have a verdict; failed CI has no verdict but isn't green.
        let approved = f.commit("agent/mf-1-approved", Some("main"), "approved");
        f.note_on(&approved, "refs/heads/agent/mf-1-approved", "pass", 3, "2026-12-06T11:00:00Z");
        f.forge.review(&f.owner, "r", "agent/mf-1-approved", "approve", None).unwrap();
        let changes = f.commit("agent/mf-1-changes", Some("main"), "changes");
        f.note_on(&changes, "refs/heads/agent/mf-1-changes", "pass", 4, "2026-12-06T12:00:00Z");
        f.forge.review(&f.owner, "r", "agent/mf-1-changes", "changes", Some("fix".into())).unwrap();
        let fail = f.commit("agent/mf-1-fail", Some("main"), "fail");
        f.note_on(&fail, "refs/heads/agent/mf-1-fail", "fail", 5, "2026-12-06T13:00:00Z");
        // A merged branch is not live, even if its old head is green with no verdict.
        let merged = f.commit("agent/mf-1-merged", Some("main"), "merged");
        f.note_on(&merged, "refs/heads/agent/mf-1-merged", "pass", 6, "2026-12-06T14:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-1-merged").unwrap();
        // A green head forced into the merge queue is already queued, not the reviewer's sweep.
        let forced = f.commit("agent/mf-1-forced", Some("main"), "forced");
        f.note_on(&forced, "refs/heads/agent/mf-1-forced", "pass", 7, "2026-12-06T15:00:00Z");
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/mf-1-forced".to_string()], true).unwrap();

        let v = f.forge.queue_needs_review(Some("r")).unwrap();
        let got: Vec<String> = v.as_array().unwrap().iter().map(|i| i["ref"].as_str().unwrap().trim_start_matches("refs/heads/").to_string()).collect();
        assert_eq!(got, ["agent/mf-1-req-old", "agent/mf-1-req-new", "agent/mf-1-green"], "{v}");
        assert!(v.as_array().unwrap().iter().all(|i| i["needs_review"] == true && i["draft"] == false), "{v}");
        let text = crate::client::queue::queue_needs_review(&v);
        let old_at = text.find("agent/mf-1-req-old").unwrap();
        let new_at = text.find("agent/mf-1-req-new").unwrap();
        let green_at = text.find("agent/mf-1-green").unwrap();
        assert!(old_at < new_at && new_at < green_at, "{text}");
        assert!(!text.contains("agent/mf-1-draft") && !text.contains("agent/mf-1-approved") && !text.contains("agent/mf-1-changes") && !text.contains("agent/mf-1-fail") && !text.contains("agent/mf-1-merged") && !text.contains("agent/mf-1-forced"), "{text}");
    }

    #[test]
    fn concurrent_needs_review_reads_share_one_background_board_build_and_return_the_last_copy() {
        // mf-cv9 review: the reviewer's sweep uses the cached board, not an unguarded build per
        // request. Two concurrent sweeps while the dirty board rebuild is held return the last
        // copy and start one background build, not one per request; the hold orders the reads
        // with the build instead of timing them.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/mf-1-green", Some("main"), "green");
        f.note_on(&sha, "refs/heads/agent/mf-1-green", "pass", 1, "2026-12-09T10:00:00Z");
        let warm = f.forge.queue_needs_review(Some("r")).unwrap();
        assert_eq!(warm.as_array().unwrap().len(), 1, "the first copy lists the green head: {warm}");
        let path = f.forge.root.repo_path("r").unwrap();
        board_test_reset(&path);
        mark_queue_dirty(&f.forge.root.dir, "r");
        let hold_before = board_test_hold(&path, BoardTestHoldAt::Before);
        let hold_after = board_test_hold(&path, BoardTestHoldAt::After);
        let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (v1, v2) = std::thread::scope(|sc| {
            let forge = &f.forge;
            let mut hs = vec![];
            for _ in 0..2 {
                let gate = gate.clone();
                hs.push(sc.spawn(move || {
                    gate.wait();
                    forge.queue_needs_review(Some("r")).unwrap()
                }));
            }
            let v1 = hs.remove(0).join().unwrap();
            let v2 = hs.remove(0).join().unwrap();
            (v1, v2)
        });
        hold_before.wait_entered();
        assert!(board_is_building(&path), "the sweeps started one background build");
        assert_eq!(board_test_snapshot(&path), (1, 1, 1), "one background build, not one per sweep");
        for v in [&v1, &v2] {
            let row = &v.as_array().unwrap()[0];
            assert_eq!(row["ref"], "refs/heads/agent/mf-1-green", "{v}");
            assert!(row["queue_age_s"].as_u64().is_some(), "the returned copy says its age: {row}");
        }
        hold_before.release();
        hold_after.wait_entered();
        hold_after.release();
        while board_is_building(&path) {
            std::thread::yield_now();
        }
        let (_, peak, done) = board_test_snapshot(&path);
        assert_eq!((peak, done), (1, 1), "the dirty board rebuilt once, never overlapping");
    }


    #[test]
    fn queue_known_serves_the_warm_board_and_a_cold_answer_is_pending_with_a_null_age() {
        // mf-cv9 review: the watch hub's source stays queue_known: a warm whole-board copy (the
        // warmer now builds it at low priority) answers with numeric queue_age_s; before that a
        // cold known-only answer says pending with a null age, as mf-83s expects.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/a", Some("main"), "a");
        f.note_on(&sha, "refs/heads/agent/a", "pass", 1, "2026-12-15T10:00:00Z");
        let cold = f.forge.queue_known(Some("r")).unwrap();
        let row = cold.as_array().unwrap().iter().find(|r| r["ref"] == "refs/heads/agent/a").expect("cold known-only row");
        assert!(row["queue_age_s"].is_null(), "{row}");
        assert_eq!(row["waiting_on"].as_str(), Some("pending"), "{row}");
        assert!(row["merge"].is_null(), "no merge check in a cold known-only answer: {row}");
        // The board copy built (normally by the warmer) is what queue_known serves next.
        let board = f.forge.queue_fresh(Some("r")).unwrap();
        assert!(board.as_array().unwrap().iter().any(|r| r["ref"] == "refs/heads/agent/a"), "{board}");
        let warm = f.forge.queue_known(Some("r")).unwrap();
        let row = warm.as_array().unwrap().iter().find(|r| r["ref"] == "refs/heads/agent/a").expect("warm row");
        assert!(row["queue_age_s"].as_u64().is_some(), "{row}");
        assert_ne!(row["waiting_on"].as_str(), Some("pending"), "{row}");
        assert_eq!(row["merge"].as_str(), Some("ready"), "{row}");
        // ?known=1 is the cached whole-board form, not the asker's default view.
        let all = f.forge.queue_known(None).unwrap();
        assert!(all.as_array().unwrap().iter().any(|r| r["ref"] == "refs/heads/agent/a"), "{all}");
    }

    #[test]
    fn a_runs_log_streams_file_by_file_with_its_headers() {
        // mf-ni4: run logs are streamed as files are read, not loaded whole per request.
        let f = crate::testfx::fx();
        let dir = f.forge.root.logs_dir().join("r");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(crate::ci::log_file(&dir, 9, Some("ci/test")), "test out\n").unwrap();
        std::fs::write(crate::ci::log_file(&dir, 9, Some("build/job")), "build out\n").unwrap();
        std::fs::write(crate::ci::log_file(&dir, 9, None), "run notice\n").unwrap();
        use std::io::Read as _;
        let (mut s, len) = f.forge.run_log_stream("r", 9, None).unwrap();
        let mut got = String::new();
        s.read_to_string(&mut got).unwrap();
        let want = "run notice\n===== build/job\nbuild out\n===== ci/test\ntest out\n";
        assert_eq!((got.as_str(), len), (want, want.len() as u64));
        let (mut one, len) = f.forge.run_log_stream("r", 9, Some("ci/test")).unwrap();
        let mut got = String::new();
        one.read_to_string(&mut got).unwrap();
        assert_eq!((got.as_str(), len), ("test out\n", 9), "one job's log has no header");
        assert!(f.forge.run_log_stream("r", 9, Some("ci/none")).is_err());
        assert!(f.forge.run_log_stream("r", 10, None).is_err());
    }

    #[test]
    fn a_run_log_that_grows_is_cut_at_its_opened_size_and_a_shrinking_one_is_padded_and_says_so() {
        // mf-ni4 review: each file keeps its own opened size, so a live log growing after open
        // can't eat the later jobs' bytes, and a shrunk log still writes its promised length.
        let f = crate::testfx::fx();
        let dir = f.forge.root.logs_dir().join("r");
        std::fs::create_dir_all(&dir).unwrap();
        let first = crate::ci::log_file(&dir, 28, Some("build/job"));
        let second = crate::ci::log_file(&dir, 28, Some("ci/test"));
        std::fs::write(&first, "build out\n").unwrap();
        std::fs::write(&second, "test out\n").unwrap();
        use std::io::{Read as _, Write as _};
        let (mut s, len) = f.forge.run_log_stream("r", 28, None).unwrap();
        std::fs::OpenOptions::new().append(true).open(&first).unwrap().write_all(b"MORE\n").unwrap();
        let mut got = String::new();
        s.read_to_string(&mut got).unwrap();
        let want = "===== build/job\nbuild out\n===== ci/test\ntest out\n";
        assert_eq!((got.as_str(), len), (want, want.len() as u64), "growth doesn't take the next job's bytes");

        let third = crate::ci::log_file(&dir, 29, Some("build/job"));
        let fourth = crate::ci::log_file(&dir, 29, Some("ci/test"));
        std::fs::write(&third, format!("old log\n{}", "x".repeat(1024))).unwrap();
        std::fs::write(&fourth, "test out\n").unwrap();
        let (mut s, len) = f.forge.run_log_stream("r", 29, None).unwrap();
        std::fs::write(&third, "x\n").unwrap();
        let mut got = String::new();
        s.read_to_string(&mut got).unwrap();
        assert_eq!(got.len() as u64, len, "the short file is padded to the promised length");
        assert!(got.contains("shrank while streaming"), "{got}");
        assert!(got.ends_with("===== ci/test\ntest out\n"), "later files still follow: {got}");
    }

    #[test]
    fn the_repo_lists_quarantined_and_flaky_tests_and_an_owner_marks_one() {
        // mf-wqy.2: quarantined and flaky tests are listed per repo with since-when; an owner
        // marks and lifts one, and a non-owner can't.
        let f = crate::testfx::fx();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::flaky_test_record(&c, "r", "tests::flaky", Some("src/lib.rs"), Some(8), 2, 7, "ci/test", 100).unwrap();
        let v = f.forge.quarantine_test(&f.owner, "r", None, "tests::slow", Some("src/lib.rs"), Some(12), Some("tracking mf-1")).unwrap();
        assert_eq!((v["new"].as_bool(), v["quarantined"]["source"].as_str(), v["quarantined"]["since"].as_i64()), (Some(true), Some("owner"), Some(v["quarantined"]["since"].as_i64().unwrap())), "{v}");
        let list = f.forge.tests("r").unwrap();
        assert_eq!(list["quarantined"].as_array().unwrap()[0]["test"], "tests::slow", "{list}");
        assert_eq!((list["flaky"][0]["test"].as_str(), list["flaky"][0]["count"].as_u64(), list["flaky"][0]["first_at"].as_i64()), (Some("tests::flaky"), Some(1), Some(100)), "{list}");
        let agent = Principal { user: "alex".into(), role: Role::Agent, agent: Some("dev".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert!(f.forge.quarantine_test(&agent, "r", None, "tests::other", None, None, None).is_err());
        assert_eq!(f.forge.unquarantine_test(&f.owner, "r", None, "tests::slow").unwrap()["removed"], true);
        assert!(f.forge.tests("r").unwrap()["quarantined"].as_array().unwrap().is_empty());
    }

#[test]
fn needs_hides_a_standing_merge_ask_of_a_repo_the_token_has_no_grant_on() {
    // mf-3z5b review: /api/needs listed every waiting approval of the token's person, merge
    // asks of repos its grants don't reach included.
    let f = crate::testfx::fx();
    let root = &f.forge.root;
    f.commit("agent/x", Some("main"), "x");
    let sha = crate::git::resolve(&f.bare, "refs/heads/agent/x").unwrap().unwrap();
    let action = format!("merge refs/heads/agent/x at {sha} into main of r, protected paths: .mf/x");
    let c = crate::store::open(&root.dir).unwrap();
    c.execute(
        "INSERT INTO approvals (id, user, action, asked_by, nonce, state, created, expires) VALUES ('ask1', 'alex', ?1, 'alex', x'00', 'waiting', 0, ?2)",
        rusqlite::params![action, chrono::Utc::now().timestamp() + 3600],
    )
    .unwrap();
    let tok = |agent: &str, repo: &str| {
        let secret = root.add_token("alex", crate::config::Role::Agent, &crate::config::NewToken { agent: Some(agent.into()), ..Default::default() }).unwrap();
        c.execute("DELETE FROM grants WHERE principal = ?1", [agent]).unwrap();
        crate::grants::put(&c, &crate::grants::Grant { principal: agent.into(), repo: repo.into(), role: crate::grants::GrantRole::Read, push: None, expires: None, created_by: "t".into(), created: String::new() }).unwrap();
        match root.users().unwrap().find(&secret, chrono::Utc::now()) {
            crate::config::Lookup::Valid(p) => p,
            other => panic!("{other:?}"),
        }
    };
    let (without, with) = (tok("nogrant", "elsewhere"), tok("granted", "r"));
    let hidden = f.forge.needs(&without).unwrap();
    assert!(hidden["approvals"].as_array().unwrap().is_empty(), "no grant on r: the ask isn't listed: {hidden}");
    assert!(!hidden["mains"].as_array().unwrap().iter().any(|m| m["repo"] == "r"), "nor r's main: {hidden}");
    let shown = f.forge.needs(&with).unwrap();
    assert!(shown["approvals"].as_array().unwrap().iter().any(|a| a["id"] == "ask1"), "a grant on r: listed: {shown}");
    assert!(shown["mains"].as_array().unwrap().iter().any(|m| m["repo"] == "r"), "{shown}");
}

    #[test]
    fn ci_run_first_on_a_run_waiting_for_boxes_moves_its_jobs_to_the_front_through_the_forge() {
        // mf-9fz6, end to end through Forge::ci_run: a branch whose run is running and whose job
        // waits for a place in the box line behind an older branch's job moves to the front.
        let f = crate::testfx::fx();
        let sha = f.commit("agent/late", Some("main"), "late");
        let run = 9_960_001;
        f.note_on(&sha, "refs/heads/agent/late", "running", run, "2026-12-23T10:00:00Z");
        let line = crate::ci_line::line_for("mf-9fz6-forge-test");
        let older = line.take_ticket(2, 1, Some(("r".to_string(), run + 1, "ci/test".to_string())));
        let mine = line.take_ticket(2, 99, Some(("r".to_string(), run, "ci/test".to_string())));
        assert_eq!(crate::ci_line::waiting_for("r", run).map(|w| w.0), Some(2), "behind the older branch's job before");
        let v = f.forge.ci_run(&f.owner, "r", "agent/late", true).unwrap();
        assert_eq!((v["already"].as_bool(), v["first"].as_bool()), (Some(true), Some(true)), "{v}");
        assert_eq!(v["moved_jobs"], json!(["ci/test"]), "it names the jobs it moved: {v}");
        assert_eq!(crate::ci_line::waiting_for("r", run).map(|w| w.0), Some(1), "first after the move");
        // Without --first nothing moves.
        let v = f.forge.ci_run(&f.owner, "r", "agent/late", false).unwrap();
        assert_eq!((v["first"].as_bool(), v["moved_jobs"].as_array().map(Vec::len)), (Some(false), Some(0)), "{v}");
        line.release_ticket(older);
        line.release_ticket(mine);
        crate::ci_line::run_ended("r", run);
    }

#[test]
fn a_board_whose_rebuild_failed_says_on_each_row_since_when_it_is_old() {
    // mf-pg06.8. A path no other test's board is cached under.
    let path = Path::new("/nonexistent/stale-board.git");
    let built = chrono::DateTime::parse_from_rfc3339("2026-12-26T09:00:00Z").unwrap().with_timezone(&chrono::Utc);
    board_cache_put(path, vec![json!({})], built, built);
    let rows = || aged(board_cached(path).unwrap(), 1);
    assert!(rows()[0]["stale_since"].is_null(), "{:?}", rows());
    board_cache_failed(path);
    assert_eq!(rows()[0]["stale_since"], "2026-12-26T09:00:00Z");
}

#[test]
fn a_new_repo_is_never_seen_half_made() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = crate::testfx::fx();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        // Whoever reads every repo, as an OIDC sign-in does, finds each one whole.
        let reader = s.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                let all = crate::token_api::Reviewers::read(&f.forge.root)?;
                anyhow::ensure!(all.unread.is_empty(), "{:?}", all.unread);
            }
            anyhow::Ok(())
        });
        let made: Vec<_> = (0..8).map(|i| f.forge.repo_create(&f.owner, &format!("n{i}"))).collect();
        done.store(true, Ordering::SeqCst);
        reader.join().unwrap().unwrap();
        assert!(made.iter().all(|m| m.is_ok()), "{made:?}");
    });
    assert!(f.forge.repo_create(&f.owner, "n0").is_err());
    // Of several at once, one makes it.
    let won = std::thread::scope(|s| {
        let all: Vec<_> = (0..4).map(|_| s.spawn(|| f.forge.repo_create(&f.owner, "same").is_ok())).collect();
        all.into_iter().map(|t| t.join().unwrap()).filter(|ok| *ok).count()
    });
    assert_eq!(won, 1);
    let hidden: Vec<_> = std::fs::read_dir(f.forge.root.repos_dir()).unwrap().flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().starts_with('.')).collect();
    assert!(hidden.is_empty(), "{hidden:?}");
    // What a crash leaves is neither listed nor served.
    let before = f.forge.repo_list().unwrap();
    crate::git::init_bare(&f.forge.root.repos_dir().join(".create-n9-x/new.git")).unwrap();
    assert_eq!(f.forge.repo_list().unwrap(), before);
    assert!([".create-n9-x", ".create-n9-x/new", "new"].iter().all(|n| f.forge.repo(n).is_err()));
}
