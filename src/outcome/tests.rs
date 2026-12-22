    use super::*;
    use crate::config::Role;
    use crate::base::Review;
    use crate::testfx::{fx, Fx};

    fn review(f: &Fx, branch: &str, sha: &str, verdict: &str, actor: &str, at: &str, comments: Option<&str>) {
        let r = Review {
            verdict: verdict.into(),
            actor: actor.into(),
            role: Role::Owner,
            on_behalf_of: None,
            sha: sha.into(),
            at: at.into(),
            comments: comments.map(str::to_string),
            replaces: None,
            carried_from: None,
        };
        crate::review::record(&f.bare, branch, &r).unwrap();
    }

    fn delete_branch(f: &Fx, branch: &str) {
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", &format!("refs/heads/{branch}")]);
    }

    fn branch<'a>(o: &'a Value, r: &str) -> &'a Value {
        o["branches"].as_array().unwrap().iter().find(|b| b["ref"] == r).unwrap_or_else(|| panic!("no {r} in {o}"))
    }

    #[test]
    fn a_branchs_outcome_keeps_both_heads_both_runs_reviews_and_the_merge_after_deletion() {
        let f = fx();
        let b = "refs/heads/agent/mf-em5-a";
        let h1 = f.commit("agent/mf-em5-a", Some("main"), "one");
        f.note_on(&h1, b, "fail", 10, "2026-12-09T10:00:00Z");
        review(&f, b, &h1, "request", "alex", "2026-12-09T10:05:00Z", None);
        review(&f, b, &h1, "changes", "alex", "2026-12-09T10:10:00Z", Some("1. one: handle it"));
        let h2 = f.commit("agent/mf-em5-a", None, "two");
        f.note_on(&h2, b, "pass", 11, "2026-12-09T11:00:00Z");
        review(&f, b, &h2, "request", "alex", "2026-12-09T11:05:00Z", None);
        review(&f, b, &h2, "approve", "alex", "2026-12-09T11:10:00Z", None);
        f.forge.merge(&f.owner, "r", "agent/mf-em5-a").unwrap();
        delete_branch(&f, "agent/mf-em5-a");

        let o = f.forge.outcome("r", Some("agent/mf-em5-a"), None).unwrap();
        let x = branch(&o, b);
        let heads = x["heads"].as_array().unwrap();
        assert_eq!(heads.iter().map(|h| h["sha"].as_str().unwrap()).collect::<Vec<_>>(), [h1.as_str(), h2.as_str()], "both heads, in order: {o}");
        assert_eq!(heads[0]["at"], "2026-12-09T10:00:00Z");
        assert_eq!(heads[1]["at"], "2026-12-09T11:00:00Z");
        assert_eq!(heads[0]["runs"][0]["run"], 10);
        assert_eq!(heads[0]["runs"][0]["status"], "fail");
        assert_eq!(heads[0]["runs"][0]["failed_jobs"][0]["job"], "ci/test");
        assert!(heads[0]["runs"][0]["failed_jobs"][0]["summary"].as_str().unwrap().contains("step 3"), "{o}");
        assert_eq!(heads[1]["runs"][0]["run"], 11);
        assert_eq!(heads[1]["runs"][0]["status"], "pass");
        let verdicts: Vec<&str> = x["reviews"].as_array().unwrap().iter().map(|r| r["verdict"].as_str().unwrap()).collect();
        assert_eq!(verdicts, ["request", "changes", "request", "approve"], "{o}");
        assert_eq!(x["reviews"][1]["comments"], "1. one: handle it");
        assert_eq!(x["merges"].as_array().unwrap().len(), 1);
        assert_eq!((x["merges"][0]["sha"].as_str(), x["merges"][0]["by"].as_str()), (Some(h2.as_str()), Some("alex")), "{o}");
        assert!(!x["merges"][0]["at"].as_str().unwrap_or("").is_empty());

        // The bead finds the same branch after its ref is gone.
        let by_bead = f.forge.outcome("r", Some("mf-em5"), None).unwrap();
        assert_eq!(by_bead["branches"].as_array().unwrap().len(), 1, "{by_bead}");
        assert_eq!(by_bead["branches"][0]["ref"], b);
    }

    #[test]
    fn a_runs_json_carries_its_waiting_and_running_apart() {
        // mf-og6: the outcome hands the new fields on, for --json and its text.
        let f = fx();
        let b = "refs/heads/agent/mf-og6-run";
        let sha = f.commit("agent/mf-og6-run", Some("main"), "run");
        let n: CiNote = serde_json::from_value(json!({
            "status": "pass", "run": 9, "sha": sha, "ref": b, "started": "2026-12-09T19:00:00Z",
            "duration_s": 645, "waited_s": 574, "ran_s": 71, "log": "mf ci log 9",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "duration_s": 645, "waited_s": 574, "ran_s": 71,
                "warnings": [{ "kind": "flaky", "test": "tests::flaky", "file": "src/lib.rs", "line": 8, "retries": 1, "count": 2 }] }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        let o = f.forge.outcome("r", Some("agent/mf-og6-run"), None).unwrap();
        let r = &branch(&o, b)["heads"][0]["runs"][0];
        assert_eq!((r["waited_s"].as_u64(), r["ran_s"].as_u64()), (Some(574), Some(71)), "{o}");
        assert_eq!(r["failed_jobs"].as_array().unwrap().len(), 0);
        assert_eq!(r["warning_count"].as_u64(), Some(1), "warnings don't make a failed job: {r}");
        assert_eq!((r["warnings"][0]["test"].as_str(), r["warnings"][0]["count"].as_u64()), (Some("tests::flaky"), Some(2)), "{r}");
    }

    #[test]
    fn since_lists_every_bead_branch_merged_since_then_and_a_bead_only_its_own() {
        let f = fx();
        let a = f.commit("agent/mf-em5-a", Some("main"), "a");
        f.note_on(&a, "refs/heads/agent/mf-em5-a", "pass", 1, "2026-12-09T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-em5-a").unwrap();
        let b = f.commit("agent/mf-em6-b", Some(&a), "b");
        f.note_on(&b, "refs/heads/agent/mf-em6-b", "pass", 2, "2026-12-09T11:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-em6-b").unwrap();
        delete_branch(&f, "agent/mf-em5-a");
        delete_branch(&f, "agent/mf-em6-b");

        let now = chrono::Utc::now();
        let yesterday = (now - chrono::Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let tomorrow = (now + chrono::Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let all = f.forge.outcome("r", None, Some(&yesterday)).unwrap();
        let refs: Vec<&str> = all["branches"].as_array().unwrap().iter().map(|b| b["ref"].as_str().unwrap()).collect();
        assert_eq!(refs, ["refs/heads/agent/mf-em5-a", "refs/heads/agent/mf-em6-b"], "{all}");
        assert_eq!(f.forge.outcome("r", None, Some(&tomorrow)).unwrap()["branches"].as_array().unwrap().len(), 0);
        let one = f.forge.outcome("r", Some("mf-em6"), None).unwrap();
        assert_eq!(one["branches"].as_array().unwrap().len(), 1, "{one}");
        assert_eq!(one["branches"][0]["ref"], "refs/heads/agent/mf-em6-b");
    }

    #[test]
    fn a_queue_drop_is_still_there_after_the_newest_fifty_rows_forget_it() {
        let f = fx();
        let head = f.commit("agent/mf-em5-q", Some("main"), "q");
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/mf-em5-q".to_string()], true).unwrap();
        crate::merge_queue::step(&f.forge).unwrap();
        let e = crate::merge_queue::load(&f.forge).unwrap().into_iter().find(|e| e.git_ref == "refs/heads/agent/mf-em5-q").unwrap();
        let cand = e.sha.unwrap();
        assert_eq!(cand, head, "one commit on main is its own candidate");
        f.note_on(&cand, "refs/heads/agent/mf-em5-q", "fail", 77, "2999-01-01T00:00:00Z");
        // main's own run passed the job, so the failure is the candidate's to drop (mf-zy1d).
        let main = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        f.note_on(&main, crate::base::MAIN, "pass", 76, "2999-01-01T00:00:00Z");
        crate::merge_queue::step(&f.forge).unwrap();
        assert_eq!(crate::merge_queue::load(&f.forge).unwrap().into_iter().find(|e| e.git_ref == "refs/heads/agent/mf-em5-q").unwrap().state, "dropped");

        // The queue keeps only the newest 50 finished rows: after pruning, the audit line is all
        // that is left, and it must still say why.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("DELETE FROM merge_queue", []).unwrap();
        let o = f.forge.outcome("r", Some("agent/mf-em5-q"), None).unwrap();
        let q = branch(&o, "refs/heads/agent/mf-em5-q")["queue"].as_array().unwrap();
        let d = q.iter().find(|q| q["state"] == "dropped").unwrap_or_else(|| panic!("no drop in {o}"));
        assert_eq!(d["candidate"], cand);
        assert!(d["why"].as_str().unwrap().contains("run 77"), "{d}");
        assert_eq!(d["audited"], true);
        assert!(!d["dropped_at"].as_str().unwrap_or("").is_empty());
        let log = f.forge.audit_show("r").unwrap();
        assert!(log.to_string().contains("merge_queue_drop"), "{log}");
    }

    #[test]
    fn reviews_only_in_notes_are_read_before_a_repo_is_migrated() {
        let f = fx();
        let h = f.commit("agent/mf-em5-n", Some("main"), "n");
        f.note_on(&h, "refs/heads/agent/mf-em5-n", "pass", 3, "2026-12-09T10:00:00Z");
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", crate::review::MIGRATED]);
        let rs = vec![
            Review { verdict: "request".into(), actor: "alex".into(), role: Role::Owner, on_behalf_of: None, sha: h.clone(), at: "2026-12-09T10:05:00Z".into(), comments: None, replaces: None, carried_from: None },
            Review { verdict: "approve".into(), actor: "alex".into(), role: Role::Owner, on_behalf_of: None, sha: h.clone(), at: "2026-12-09T10:10:00Z".into(), comments: None, replaces: None, carried_from: None },
        ];
        crate::git::note_write(&f.bare, crate::base::REVIEW_NOTES, &h, &serde_json::to_string(&rs).unwrap()).unwrap();
        let o = f.forge.outcome("r", Some("agent/mf-em5-n"), None).unwrap();
        let verdicts: Vec<&str> = branch(&o, "refs/heads/agent/mf-em5-n")["reviews"].as_array().unwrap().iter().map(|r| r["verdict"].as_str().unwrap()).collect();
        assert_eq!(verdicts, ["request", "approve"], "{o}");
    }

    #[test]
    fn a_later_main_commit_that_says_it_reverts_the_merge_is_in_the_outcome() {
        let f = fx();
        let h = f.commit("agent/mf-em5-r", Some("main"), "r");
        f.note_on(&h, "refs/heads/agent/mf-em5-r", "pass", 4, "2026-12-09T10:00:00Z");
        f.forge.merge(&f.owner, "r", "agent/mf-em5-r").unwrap();
        delete_branch(&f, "agent/mf-em5-r");

        // A later main commit reverts the merge.
        f.git(&["checkout", "-q", "main"]);
        f.git(&["reset", "-q", "--hard", &h]);
        let w = f.d.path().join("w");
        std::fs::write(w.join("revert"), "revert").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "Revert the change", "-m", &format!("This reverts commit {h}.")]);
        let red = f.git(&["rev-parse", "HEAD"]);
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "fetch", "-q", "-f", w.to_str().unwrap(), "main:refs/heads/main"]);

        let o = f.forge.outcome("r", Some("agent/mf-em5-r"), None).unwrap();
        let x = branch(&o, "refs/heads/agent/mf-em5-r");
        let rv = x["reverts"].as_array().unwrap();
        assert_eq!(rv.len(), 1, "{o}");
        assert_eq!((rv[0]["sha"].as_str(), rv[0]["reverts"].as_str()), (Some(red.as_str()), Some(h.as_str())), "{o}");
        // A red main is decided when it is green again (mf-7ki): one still open charges no merge.
        assert!(x["main_broken_by"].as_array().unwrap().is_empty(), "{o}");
    }

    #[test]
    fn an_unknown_branch_or_bead_says_so_and_a_bare_since_is_refused() {
        let f = fx();
        assert!(matches!(f.forge.outcome("r", None, None), Err(Error::BadRequest(_))));
        assert!(matches!(f.forge.outcome("r", Some("agent/nope"), None), Err(Error::NotFound(_))));
        assert!(matches!(f.forge.outcome("r", Some("not a bead!"), None), Err(Error::NotFound(_))));
    }
