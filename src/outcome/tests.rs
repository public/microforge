    use super::*;
    use crate::config::Role;
    use crate::base::Review;
    use crate::testfx::{fx, Fx};

    type EvidenceRow = (i64, String, String, Option<String>, Option<String>);
    type BackfillRow = (i64, Option<String>, Option<String>, Option<String>);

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

    fn write_note(f: &Fx, _sha: &str, _git_ref: &str, v: Value) {
        let n: CiNote = serde_json::from_value(v).unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        crate::ci_evidence::flush();
    }

    fn evidence_runs(f: &Fx) -> Vec<EvidenceRow> {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let mut st = c.prepare("SELECT run, status, commit_sha, cause, ended_at FROM ci_runs WHERE repo = 'r' ORDER BY run, started_at").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().map(|r| r.unwrap()).collect()
    }

    #[test]
    fn a_rerun_keeps_both_runs_with_their_failed_jobs_causes_and_job_nodes() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-run";
        let sha = f.commit("agent/mf-ediz-run", Some("main"), "run");
        write_note(&f, &sha, b, json!({
            "status": "fail", "run": 20, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 60, "waited_s": 10, "ran_s": 50, "summary": "not passed: ci/test", "log": "mf ci log 20",
            "cause": { "cause": "fail", "kind": "failed" },
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "started": "2026-12-10T10:00:10Z",
                "box_started": "2026-12-10T10:00:10Z", "duration_s": 50, "waited_s": 10, "ran_s": 40,
                "summary": "exit 1", "attempt": 1, "node": "n1", "cause": "failed" }],
        }));
        let c = crate::ci_github::db(&f.forge.root.dir).unwrap();
        c.execute("INSERT INTO github_jobs (repo, run, job, attempt, sha, branch, commit_sha, run_id, state, pushed_at, started_at, result, why) VALUES ('r', 21, 'ci/test', 1, ?1, 'mf-github-x', ?1, 555, 'done', 0, 0, 'pass', NULL)", [&sha]).unwrap();
        drop(c);
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 21, "sha": sha, "ref": b, "started": "2026-12-10T11:00:00Z",
            "duration_s": 30, "waited_s": 5, "ran_s": 25, "summary": "1 job(s) passed", "log": "mf ci log 21",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "started": "2026-12-10T11:00:05Z",
                "box_started": "2026-10-10T11:00:10Z", "duration_s": 25, "waited_s": 5, "ran_s": 25,
                "summary": "exit 0", "attempt": 1 }],
        }));
        let o = f.forge.outcome("r", Some("agent/mf-ediz-run"), None).unwrap();
        let runs = branch(&o, b)["heads"][0]["runs"].as_array().unwrap();
        assert_eq!(runs.iter().map(|r| r["run"].as_u64().unwrap()).collect::<Vec<_>>(), [20, 21], "{o}");
        assert_eq!(runs[0]["status"], "fail");
        assert_eq!(runs[0]["failed_jobs"][0]["job"], "ci/test");
        assert_eq!(runs[0]["failed_jobs"][0]["node"], "n1", "{o}");
        assert_eq!(runs[0]["cause"]["cause"], "fail");
        assert_eq!(runs[1]["status"], "pass");
        assert_eq!(runs[1]["jobs"][0]["node"], "github", "{o}");
        let got = evidence_runs(&f);
        assert_eq!(got.iter().map(|r| r.0).collect::<Vec<_>>(), [20, 21], "{got:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let place: String = c.query_row("SELECT a.place FROM ci_job_attempts a JOIN ci_runs r ON r.id = a.run_id WHERE r.run = 21", [], |r| r.get(0)).unwrap();
        assert_eq!(place, "github");
        let ex: Option<i64> = c.query_row("SELECT a.exit_code FROM ci_job_attempts a JOIN ci_runs r ON r.id = a.run_id WHERE r.run = 20", [], |r| r.get(0)).unwrap();
        assert_eq!(ex, Some(1));
    }

    #[test]
    fn a_rerun_after_a_deleted_branch_still_keeps_the_old_run() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-del";
        let sha = f.commit("agent/mf-ediz-del", Some("main"), "del");
        write_note(&f, &sha, b, json!({
            "status": "fail", "run": 30, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 60, "waited_s": 10, "ran_s": 50, "log": "mf ci log 30",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "exit 1", "attempt": 1, "node": "n1" }],
        }));
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 31, "sha": sha, "ref": b, "started": "2026-12-10T11:00:00Z",
            "duration_s": 30, "waited_s": 5, "ran_s": 25, "log": "mf ci log 31",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "node": "n2" }],
        }));
        delete_branch(&f, "agent/mf-ediz-del");
        let o = f.forge.outcome("r", Some("agent/mf-ediz-del"), None).unwrap();
        let runs = branch(&o, b)["heads"][0]["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2, "{o}");
        assert_eq!((runs[0]["run"].as_u64(), runs[1]["run"].as_u64()), (Some(30), Some(31)));
    }

    #[test]
    fn a_run_number_reused_after_a_restore_does_not_overwrite_the_earlier_run() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-restore";
        let sha = f.commit("agent/mf-ediz-restore", Some("main"), "restore");
        for (started, status, node) in [("2026-12-10T10:00:00Z", "fail", "n1"), ("2026-12-11T10:00:00Z", "pass", "n2")] {
            write_note(&f, &sha, b, json!({
                "status": status, "run": 1, "sha": sha, "ref": b, "started": started,
                "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 1",
                "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": status, "summary": if status == "pass" { "exit 0" } else { "exit 1" }, "attempt": 1, "node": node }],
            }));
        }
        let got = evidence_runs(&f);
        assert_eq!(got.len(), 2, "same run number, two runs: {got:?}");
        assert_eq!(got.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["fail", "pass"]);
        let o = f.forge.outcome("r", Some("agent/mf-ediz-restore"), None).unwrap();
        let runs = branch(&o, b)["heads"][0]["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2, "{o}");
        assert_eq!(runs.iter().filter(|r| r["run"] == 1).count(), 2);
    }

    #[test]
    fn a_table_row_that_contradicts_the_note_changes_no_gate_or_status_decision() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-gate";
        let sha = f.commit("agent/mf-ediz-gate", Some("main"), "gate");
        write_note(&f, &sha, b, json!({
            "status": "fail", "run": 40, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 60, "waited_s": 10, "ran_s": 50, "log": "mf ci log 40",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "exit 1", "attempt": 1, "node": "n1" }],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("INSERT INTO ci_runs (repo, source, source_id, run, commit_sha, git_ref, branch, status, started_at, imported_at) VALUES ('r', 'mf', 'test:99', 99, ?1, ?2, 'agent/mf-ediz-gate', 'pass', '2026-12-10T12:00:00Z', '2026-12-10T12:01:00Z')", rusqlite::params![sha, b]).unwrap();
        drop(c);
        let st = f.forge.status("r", "agent/mf-ediz-gate").unwrap();
        assert_eq!(st["ci"]["status"], "fail", "the note still decides: {st}");
        assert_eq!(st["mergeable"], false, "{st}");
        assert!(st["reasons"].to_string().contains("CI is fail"), "{st}");
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "fail");
        assert_eq!(f.forge.ci_of("r", &sha).unwrap().unwrap().status, "fail", "mf ci status reads the note");
        // The queue board reads the note too.
        let q = f.forge.queue(Some("r")).unwrap();
        let qr = q.as_array().unwrap().iter().find(|row| row["ref"] == b).unwrap_or_else(|| panic!("no branch in {q}"));
        assert_eq!(qr["ci"], "fail", "the queue board shows the note's verdict: {qr}");
        assert_eq!(qr["waiting_on"], "agent", "{qr}");
        // A repo's main state (GET /api/needs) reads main's note, not the table.
        let main_sha = crate::git::resolve(&f.bare, crate::base::MAIN).unwrap().unwrap();
        f.note_on(&main_sha, crate::base::MAIN, "fail", 41, "2026-12-10T12:00:00Z");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("INSERT INTO ci_runs (repo, source, source_id, run, commit_sha, git_ref, branch, status, started_at, imported_at) VALUES ('r', 'mf', 'test:98', 98, ?1, ?2, 'main', 'pass', '2026-12-10T12:01:00Z', '2026-12-10T12:02:00Z')", rusqlite::params![main_sha, crate::base::MAIN]).unwrap();
        drop(c);
        let needs = f.forge.needs(&f.owner).unwrap();
        let main_state = needs["mains"].as_array().unwrap().iter().find(|m| m["repo"] == "r").unwrap();
        assert_eq!(main_state["status"], "fail", "main state reads main's note: {main_state}");
        let o = f.forge.outcome("r", Some("agent/mf-ediz-gate"), None).unwrap();
        let runs = branch(&o, b)["heads"][0]["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2, "the evidence table is still listed: {o}");
        assert_eq!(runs.last().unwrap()["status"], "pass");
    }

    #[test]
    fn a_failed_evidence_write_leaves_the_note_written_and_a_later_pass_fills_the_hole() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-hole";
        let sha = f.commit("agent/mf-ediz-hole", Some("main"), "hole");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("CREATE TRIGGER fail_ci_runs BEFORE INSERT ON ci_runs BEGIN SELECT RAISE(ABORT, 'boom'); END;").unwrap();
        drop(c);
        write_note(&f, &sha, b, json!({
            "status": "fail", "run": 50, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 60, "waited_s": 10, "ran_s": 50, "log": "mf ci log 50",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "exit 1", "attempt": 1, "node": "n1" }],
        }));
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "fail");
        assert!(evidence_runs(&f).is_empty());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("DROP TRIGGER fail_ci_runs;").unwrap();
        drop(c);
        assert!(crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap() >= 1);
        assert_eq!(evidence_runs(&f).len(), 1);
    }

    #[test]
    fn kept_files_are_recorded_with_sizes_kinds_and_sha_stays_unknown() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-files";
        let sha = f.commit("agent/mf-ediz-files", Some("main"), "files");
        let logs = f.forge.root.logs_dir().join("r");
        std::fs::create_dir_all(logs.join("60-ci.test.out/nested")).unwrap();
        std::fs::write(logs.join("60-ci.test.log"), "log body").unwrap();
        std::fs::write(logs.join("60-ci.test.out/summary.md"), "# summary\n").unwrap();
        std::fs::write(logs.join("60-ci.test.out/nested/data.bin"), vec![7u8; 2 * 1024 * 1024]).unwrap();
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 60, "sha": sha, "ref": b, "started": now,
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 60",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 2, "node": "n1" }],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let mut st = c.prepare("SELECT kind, rel, size, sha256 FROM ci_files WHERE run_id = (SELECT id FROM ci_runs WHERE run = 60) ORDER BY rel").unwrap();
        let rows: Vec<(String, String, Option<i64>, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(rows.iter().map(|r| (r.0.as_str(), r.1.as_str())).collect::<Vec<_>>(), [
            ("log", "r/60-ci.test.log"),
            ("artifact", "r/60-ci.test.out/nested/data.bin"),
            ("report", "r/60-ci.test.out/summary.md"),
        ], "{rows:?}");
        let by = |rel: &str| rows.iter().find(|r| r.1 == rel).unwrap();
        assert_eq!(by("r/60-ci.test.log").2, Some(8));
        assert_eq!(by("r/60-ci.test.out/nested/data.bin").2, Some(2 * 1024 * 1024));
        assert!(rows.iter().all(|r| r.3.is_none()), "sha256 stays unknown unless mf already has it: {rows:?}");
    }

    #[test]
    fn a_note_write_is_prompt_while_mf_db_is_locked_and_its_row_appears_after_the_lock_ends() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-lock";
        let sha = f.commit("agent/mf-ediz-lock", Some("main"), "lock");
        let c = rusqlite::Connection::open(f.forge.root.dir.join("mf.db")).unwrap();
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        let note: CiNote = serde_json::from_value(json!({
            "status": "pass", "run": 110, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 5, "waited_s": 1, "ran_s": 4, "log": "mf ci log 110",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        })).unwrap();
        let t = std::time::Instant::now();
        f.forge.write_ci_note(&f.bare, &note).unwrap();
        assert!(t.elapsed() < std::time::Duration::from_millis(800), "writing the note waited on mf.db: {:?}", t.elapsed());
        std::thread::sleep(std::time::Duration::from_millis(200));
        let got: i64 = c.query_row("SELECT COUNT(*) FROM ci_runs WHERE repo = 'r' AND run = 110", [], |r| r.get(0)).unwrap();
        assert_eq!(got, 0, "row can't be written while another connection holds the write lock");
        c.execute_batch("ROLLBACK").unwrap();
        drop(c);
        crate::ci_evidence::flush();
        assert_eq!(evidence_runs(&f).iter().filter(|r| r.0 == 110).count(), 1);
    }

    #[test]
    fn the_learned_node_is_kept_not_the_spawn_answer_and_unknown_stays_null() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-place";
        let sha = f.commit("agent/mf-ediz-place", Some("main"), "place");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for (job, node_col, fields, fetched) in [
            ("ci/test", Some("first-choice"), Some(r#"{"node":"learned-n","state":"ended"}"#), 1),
            ("ci/other", Some("first-choice"), Some(r#"{"state":"ended"}"#), 1),
            ("ci/unfetched", Some("spawn-choice"), Some(r#"{"state":"ended"}"#), 0),
        ] {
            c.execute(
                "INSERT INTO start_attempts (repo, run, job, seq, box_run, node, at, fetched, came_to, learned, status, cause, fields) VALUES ('r', 120, ?1, 1, 'box', ?2, 1, ?3, 'ended', 'box', 'ended', NULL, ?4)",
                rusqlite::params![job, node_col, fetched, fields],
            ).unwrap();
        }
        drop(c);
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 120, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 120",
            "jobs": [
                { "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "node": "first-choice" },
                { "job": "ci/other", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "node": "first-choice" },
                { "job": "ci/unfetched", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "node": "first-choice" },
            ],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let places: Vec<(String, Option<String>)> = {
            let mut st = c.prepare("SELECT a.job, a.place FROM ci_job_attempts a JOIN ci_runs r ON r.id = a.run_id WHERE r.run = 120 ORDER BY a.job").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(
            places,
            [
                ("ci/other".to_string(), Some("first-choice".to_string())),
                ("ci/test".to_string(), Some("learned-n".to_string())),
                ("ci/unfetched".to_string(), None),
            ],
            "a fetched box ran on its start attempt's node; an unfetched box's spawn answer is not a fact"
        );
        let o = f.forge.outcome("r", Some("agent/mf-ediz-place"), None).unwrap();
        let jobs = branch(&o, b)["heads"][0]["runs"][0]["jobs"].as_array().unwrap();
        let by = |job: &str| jobs.iter().find(|j| j["job"] == job).unwrap();
        assert_eq!(by("ci/test")["node"], "learned-n");
        assert_eq!(by("ci/other")["node"], "first-choice");
        assert!(by("ci/unfetched")["node"].is_null(), "only an unfetched box's first choice was known: {o}");
    }

    #[test]
    fn a_kept_jobs_attempt_keeps_its_earlier_run_number_and_is_not_counted_again() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-kept";
        let sha = f.commit("agent/mf-ediz-kept", Some("main"), "kept");
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 130, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 10, "waited_s": 2, "ran_s": 8, "log": "mf ci log 130",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "node": "n1" }],
        }));
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 131, "sha": sha, "ref": b, "started": "2026-12-10T11:00:00Z",
            "duration_s": 10, "waited_s": 2, "ran_s": 8, "log": "mf ci log 131",
            "jobs": [
                { "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "run": 130, "node": "n1" },
                { "job": "ci/other", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 },
            ],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let count = |run: i64, job: &str| -> i64 {
            c.query_row("SELECT COUNT(*) FROM ci_job_attempts a JOIN ci_runs r ON r.id = a.run_id WHERE r.run = ?1 AND a.job = ?2", rusqlite::params![run, job], |r| r.get(0)).unwrap()
        };
        assert_eq!(count(130, "ci/test"), 1);
        assert_eq!(count(131, "ci/test"), 1, "run 131 lists the taken-over job under its own row");
        assert_eq!(count(131, "ci/other"), 1);
        let (from_run, run130_before): (Option<i64>, i64) = c
            .query_row("SELECT a.from_run, (SELECT COUNT(*) FROM ci_job_attempts b JOIN ci_runs r2 ON r2.id = b.run_id WHERE r2.run = 130) FROM ci_job_attempts a JOIN ci_runs r ON r.id = a.run_id WHERE r.run = 131 AND a.job = 'ci/test'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(from_run, Some(130));
        assert_eq!(run130_before, 1, "run 130's own row stays untouched");
        let work: i64 = c.query_row("SELECT COUNT(*) FROM ci_job_attempts a JOIN ci_runs r ON r.id = a.run_id WHERE r.run = 131 AND a.from_run IS NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(work, 1, "work counts leave taken-over jobs out");
        let o = f.forge.outcome("r", Some("agent/mf-ediz-kept"), None).unwrap();
        let r131 = &branch(&o, b)["heads"][0]["runs"][1];
        assert_eq!(r131["run"], 131);
        let jobs = r131["jobs"].as_array().unwrap();
        assert_eq!(jobs.iter().map(|j| j["job"].as_str().unwrap()).collect::<Vec<_>>(), ["ci/other", "ci/test"], "run 131 lists both its own and the taken-over job: {o}");
        let kept = jobs.iter().find(|j| j["job"] == "ci/test").unwrap();
        assert_eq!((kept["run"].as_u64(), kept["from_run"].as_u64()), (Some(130), Some(130)), "{kept}");
    }

    #[test]
    fn earlier_job_attempts_survive_a_later_version_of_the_same_run_note() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-attempts";
        let sha = f.commit("agent/mf-ediz-attempts", Some("main"), "attempts");
        for (attempt, status, summary) in [(1, "fail", "exit 1"), (2, "pass", "exit 0")] {
            write_note(&f, &sha, b, json!({
                "status": status, "run": 140, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
                "duration_s": 10, "waited_s": 2, "ran_s": 8, "log": "mf ci log 140",
                "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": status, "summary": summary, "attempt": attempt, "node": "n1" }],
            }));
        }
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let attempts: Vec<i64> = {
            let mut st = c.prepare("SELECT a.attempt FROM ci_job_attempts a JOIN ci_runs r ON r.id = a.run_id WHERE r.run = 140 ORDER BY a.attempt").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(attempts, [1, 2], "the earlier attempt is not erased by the note's newer version");
        let o = f.forge.outcome("r", Some("agent/mf-ediz-attempts"), None).unwrap();
        let jobs = branch(&o, b)["heads"][0]["runs"][0]["jobs"].as_array().unwrap();
        assert_eq!(jobs.iter().map(|j| j["attempt"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn a_requeued_run_left_queued_by_a_restart_ends_interrupted_with_no_end_time() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-interrupted";
        let sha = f.commit("agent/mf-ediz-interrupted", Some("main"), "interrupted");
        write_note(&f, &sha, b, json!({
            "status": "queued", "run": 150, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "log": "mf ci log 150",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "running", "attempt": 1, "node": "n1" }],
        }));
        crate::ci_evidence::mark_interrupted(&f.forge.root.dir, "r", &sha, 150);
        crate::ci_evidence::flush();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let (status, cause, ended): (String, Option<String>, Option<String>) = c
            .query_row("SELECT status, cause, ended_at FROM ci_runs WHERE repo = 'r' AND run = 150", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!((status.as_str(), cause.as_deref(), ended.as_deref()), ("error", Some("interrupted"), None));
        let (jstatus, jcause, jended): (String, Option<String>, Option<String>) = c
            .query_row("SELECT status, cause, ended_at FROM ci_job_attempts WHERE run = 150", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!((jstatus.as_str(), jcause.as_deref(), jended.as_deref()), ("error", Some("interrupted"), None));
    }

    #[test]
    fn resync_ends_an_old_queued_row_as_interrupted_and_the_outcome_says_when_the_table_is_unreadable() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-stale";
        let sha = f.commit("agent/mf-ediz-stale", Some("main"), "stale");
        write_note(&f, &sha, b, json!({
            "status": "queued", "run": 160, "sha": sha, "ref": b, "started": "2020-01-01T00:00:00Z",
            "log": "mf ci log 160",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "queued", "attempt": 1 }],
        }));
        crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap();
        let got = evidence_runs(&f);
        let row = got.iter().find(|r| r.0 == 160).unwrap();
        assert_eq!((row.1.as_str(), row.3.as_deref(), row.4.as_deref()), ("error", Some("interrupted"), None), "{got:?}");
        // A table read failure is said in the answer, while the note's latest run is still shown.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("DROP TABLE ci_runs").unwrap();
        drop(c);
        let o = f.forge.outcome("r", Some("agent/mf-ediz-stale"), None).unwrap();
        let warnings = o["evidence_warnings"].as_array().unwrap();
        assert!(warnings.iter().any(|w| w.as_str().unwrap().contains("could not be read")), "{o}");
        let runs = branch(&o, b)["heads"][0]["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1, "latest note run still shown: {o}");
        assert_eq!(runs[0]["run"], 160);
    }

    #[test]
    fn history_backfill_keeps_both_runs_from_old_note_versions_and_unknowns_stay_null() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-back";
        let sha = f.commit("agent/mf-ediz-back", Some("main"), "back");
        write_note(&f, &sha, b, json!({
            "status": "fail", "run": 70, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 60, "waited_s": 10, "ran_s": 50, "log": "mf ci log 70",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "exit 2", "attempt": 1, "node": "n1" }],
        }));
        write_note(&f, &sha, b, json!({
            "status": "error", "run": 71, "sha": sha, "ref": b, "started": "",
            "log": "mf ci log 71",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "error", "attempt": 1 }],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("DELETE FROM ci_job_attempts; DELETE FROM ci_files; DELETE FROM ci_runs;").unwrap();
        drop(c);
        assert!(crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap() >= 2);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let runs: Vec<BackfillRow> = {
            let mut st = c.prepare("SELECT run, started_at, ended_at, cause FROM ci_runs ORDER BY run").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!(runs[0].0, 70);
        assert!(runs[0].1.is_some() && runs[0].2.is_some());
        assert_eq!(runs[1].0, 71);
        assert_eq!((runs[1].1.as_deref(), runs[1].2.as_deref()), (None, None), "unknown stays NULL");
        assert!(runs[1].3.is_none(), "unknown cause stays NULL");
        // A second pass finds nothing new to change and is safe.
        assert_eq!(crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap(), 0);
    }

    #[test]
    fn a_lost_live_end_write_is_found_as_passed_in_note_history_before_a_newer_run() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-lost";
        let sha = f.commit("agent/mf-ediz-lost", Some("main"), "lost");
        let base = json!({
            "status": "running", "run": 180, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "log": "mf ci log 180",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "running", "attempt": 1 }],
        });
        write_note(&f, &sha, b, base);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("CREATE TRIGGER lose_live_update BEFORE UPDATE ON ci_runs BEGIN SELECT RAISE(ABORT, 'lost update'); END;").unwrap();
        drop(c);
        // The run's end reached the note, but the live table write was lost.
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 180, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 180",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "node": "n1" }],
        }));
        assert_eq!(evidence_runs(&f).iter().find(|r| r.0 == 180).unwrap().1, "running");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("DROP TRIGGER lose_live_update;").unwrap();
        drop(c);
        // A newer run replaces the note; then the periodic catch-up scans history through the tip.
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 181, "sha": sha, "ref": b, "started": "2026-12-10T11:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 181",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "node": "n2" }],
        }));
        crate::ci_evidence::resync(&f.forge, "r", &f.bare).unwrap();
        let got = evidence_runs(&f);
        let old = got.iter().find(|r| r.0 == 180).unwrap();
        assert_eq!((old.1.as_str(), old.3.as_deref()), ("pass", None), "history's ended note wins over the stale mark: {got:?}");
        assert_eq!(old.4.as_deref(), Some("2026-12-10T10:00:20Z"), "{got:?}");
    }

    #[test]
    fn resync_leaves_a_live_workers_run_alone_however_old_and_ends_a_gone_workers_run() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-live";
        let sha = f.commit("agent/mf-ediz-live", Some("main"), "live");
        let note = |worker: &str| json!({
            "status": "queued", "run": 190, "sha": sha, "ref": b, "started": "2020-01-01T00:00:00Z",
            "worker": worker, "log": "mf ci log 190",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "queued", "attempt": 1 }],
        });
        write_note(&f, &sha, b, note(crate::ci_spawn::me()));
        crate::ci_evidence::resync(&f.forge, "r", &f.bare).unwrap();
        assert_eq!(evidence_runs(&f).iter().find(|r| r.0 == 190).unwrap().1, "queued");
        write_note(&f, &sha, b, note("gone-worker:1"));
        crate::ci_evidence::resync(&f.forge, "r", &f.bare).unwrap();
        let got = evidence_runs(&f);
        let row = got.iter().find(|r| r.0 == 190).unwrap();
        assert_eq!((row.1.as_str(), row.3.as_deref(), row.4.as_deref()), ("error", Some("interrupted"), None), "{got:?}");
    }

    #[test]
    fn resync_leaves_an_unreadable_or_missing_note_row_as_it_was() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-unreadable";
        let sha = f.commit("agent/mf-ediz-unreadable", Some("main"), "unreadable");
        write_note(&f, &sha, b, json!({
            "status": "queued", "run": 195, "sha": sha, "ref": b, "started": "2020-01-01T00:00:00Z",
            "log": "mf ci log 195",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "queued", "attempt": 1 }],
        }));
        crate::git::note_write(&f.bare, crate::base::CI_NOTES, &sha, "{not a note").unwrap();
        crate::ci_evidence::resync(&f.forge, "r", &f.bare).unwrap();
        assert_eq!(evidence_runs(&f).iter().find(|r| r.0 == 195).unwrap().1, "queued", "unreadable note is not proof the run ended");
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "notes", &format!("--ref={}", crate::base::CI_NOTES.trim_start_matches("refs/notes/")), "remove", &sha]);
        crate::ci_evidence::resync(&f.forge, "r", &f.bare).unwrap();
        assert_eq!(evidence_runs(&f).iter().find(|r| r.0 == 195).unwrap().1, "queued", "missing note is not proof either");
    }

    #[test]
    fn each_attempt_gets_its_own_boxs_learned_node_and_first_choices_are_never_nodes() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-attempt-place";
        let sha = f.commit("agent/mf-ediz-attempt-place", Some("main"), "attempt-place");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for (attempt, node, fields) in [
            (1, "first-1", r#"{"node":"learned-1","state":"ended"}"#),
            (2, "first-2", r#"{"state":"ended"}"#),
        ] {
            c.execute(
                "INSERT INTO start_attempts (repo, run, job, attempt, seq, box_run, node, at, fetched, came_to, learned, status, cause, fields) VALUES ('r', 121, 'ci/test', ?1, ?2, 'box', ?3, 1, 1, 'ended', 'box', 'ended', NULL, ?4)",
                rusqlite::params![attempt, attempt, node, fields],
            ).unwrap();
        }
        drop(c);
        let job = |attempt: u32, status: &str| json!({
            "job": "ci/test", "runs_on": "rust", "status": status, "summary": if status == "pass" { "exit 0" } else { "exit 1" },
            "attempt": attempt, "node": "first-choice",
        });
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 121, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 121",
            "jobs": [job(1, "fail"), job(2, "pass"), job(3, "pass")],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let places: Vec<(i64, Option<String>)> = {
            let mut st = c.prepare("SELECT a.attempt, a.place FROM ci_job_attempts a JOIN ci_runs r ON r.id = a.run_id WHERE r.run = 121 ORDER BY a.attempt").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(places, [(1, Some("learned-1".into())), (2, Some("first-2".into())), (3, None)], "attempt 1's box is not used for attempt 2; attempt 2's fetched box ran on its node column; attempt 3 has no box so the note's first choice is ignored");
    }

    #[test]
    fn old_files_of_a_reused_run_number_are_not_attached_to_a_new_run() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-old-files";
        let sha = f.commit("agent/mf-ediz-old-files", Some("main"), "old-files");
        let logs = f.forge.root.logs_dir().join("r");
        std::fs::create_dir_all(&logs).unwrap();
        let log = logs.join("61-ci.test.log");
        std::fs::write(&log, "old log body").unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(chrono::Utc::now().timestamp() as u64 - 100_000);
        std::fs::File::options().write(true).open(&log).unwrap().set_modified(old).unwrap();
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 61, "sha": sha, "ref": b, "started": now,
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 61",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM ci_files WHERE run_id = (SELECT id FROM ci_runs WHERE run = 61)", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "a file made long before this run began is not this run's kept file");
    }

    #[test]
    fn trigger_is_schedule_or_merge_queue_and_null_when_unknown_and_interrupted_cause_is_plain() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-trigger";
        let sha = f.commit("agent/mf-ediz-trigger", Some("main"), "trigger");
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 65, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 65", "pushed_by": "alex",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        }));
        write_note(&f, &sha, "refs/heads/agent/mf-ediz-trigger-2", json!({
            "status": "pass", "run": 66, "sha": sha, "ref": b, "started": "2026-12-10T11:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 66", "pushed_by": "schedule",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        }));
        write_note(&f, &sha, b, json!({
            "status": "error", "run": 67, "sha": sha, "ref": b, "started": "2026-12-10T12:00:00Z",
            "summary": "interrupted before it started", "log": "mf ci log 67",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "error", "summary": "interrupted before it started", "attempt": 1 }],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let triggers: Vec<(i64, Option<String>, Option<String>)> = {
            let mut st = c.prepare("SELECT run, trigger, cause FROM ci_runs WHERE repo = 'r' ORDER BY run").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(triggers, [(65, None, None), (66, Some("schedule".into()), None), (67, None, Some("interrupted".into()))], "{triggers:?}");
    }

    #[test]
    fn opening_the_new_database_with_the_old_start_attempts_insert_still_works() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-rollback";
        let sha = f.commit("agent/mf-ediz-rollback", Some("main"), "rollback");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        // Exactly main's old column list, without the additive attempt column.
        c.execute(
            "INSERT INTO start_attempts (repo, run, job, seq, box_run, node, at, fetched, came_to, learned, status, cause, fields) VALUES ('r', 12, 'ci/test', 1, 'box', 'first', 1, 1, 'ended', 'box', 'ended', NULL, ?1)",
            rusqlite::params![r#"{"node":"learned"}"#],
        ).unwrap();
        let (attempt, node): (Option<i64>, Option<String>) = c.query_row("SELECT attempt, node FROM start_attempts WHERE repo = 'r' AND run = 12", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((attempt, node.as_deref()), (None, Some("first")));
        drop(c);
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 12, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 12",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let place: Option<String> = c.query_row("SELECT place FROM ci_job_attempts WHERE run = 12", [], |r| r.get(0)).unwrap();
        assert_eq!(place.as_deref(), Some("learned"), "legacy attempt-less records still supply learned nodes");
    }

    #[test]
    fn an_hourly_pass_with_nothing_new_only_compares_the_tip() {
        let f = fx();
        let sha = f.commit("agent/mf-ediz-hourly", Some("main"), "hourly");
        write_note(&f, &sha, "refs/heads/agent/mf-ediz-hourly", json!({
            "status": "pass", "run": 15, "sha": sha, "ref": "refs/heads/agent/mf-ediz-hourly",
            "started": "2026-12-10T10:00:00Z", "duration_s": 20, "waited_s": 5, "ran_s": 15,
            "log": "mf ci log 15", "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "attempt": 1 }],
        }));
        let _ = crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let saved: Option<String> = c.query_row("SELECT value FROM meta WHERE key = 'ci_evidence_progress:r'", [], |r| r.get(0)).ok();
        assert!(saved.is_some(), "the scan saved its place at the tip");
        drop(c);
        let t = std::time::Instant::now();
        assert_eq!(crate::ci_evidence::resync(&f.forge, "r", &f.bare).unwrap(), 0);
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "cheap no-new pass: {:?}", t.elapsed());
    }


    fn notes_history_by_fast_import(f: &Fx, sha: &str, runs: &[u64]) -> Vec<String> {
        use std::io::Write;
        let path = format!("{}/{}", &sha[..2], &sha[2..]);
        let mut input = Vec::new();
        for (i, run) in runs.iter().enumerate() {
            let body = serde_json::to_vec(&json!({
                "status": "pass", "run": run, "sha": sha, "ref": "refs/heads/agent/mf-ediz-batches",
                "started": format!("2026-12-10T10:{:02}:{:02}Z", (i / 60) % 60, i % 60),
                "duration_s": 5, "waited_s": 1, "ran_s": 4, "log": format!("mf ci log {run}"),
                "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
            })).unwrap();
            let msg = format!("note {i}");
            write!(input, "commit refs/notes/ci\ncommitter t <t@t> {} +0000\ndata {}\n{}\n", 1700000000 + i as i64, msg.len(), msg).unwrap();
            write!(input, "M 100644 inline {path}\ndata {}\n", body.len()).unwrap();
            input.write_all(&body).unwrap();
            input.write_all(b"\n").unwrap();
        }
        let mut child = std::process::Command::new("git")
            .arg("--git-dir").arg(&f.bare).args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
            .spawn().unwrap();
        child.stdin.take().unwrap().write_all(&input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "fast-import notes: {}", String::from_utf8_lossy(&out.stderr));
        let out = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["rev-list", "--reverse", "refs/notes/ci"]).output().unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect()
    }

    #[test]
    fn a_locked_database_failing_the_third_history_batch_keeps_the_progress_of_the_first_two() {
        use std::sync::{Arc, Mutex};
        let f = fx();
        let sha = f.commit("agent/mf-ediz-batches", Some("main"), "batches");
        let runs: Vec<u64> = (300..385).collect();
        let commits = notes_history_by_fast_import(&f, &sha, &runs);
        assert_eq!(commits.len(), 85);
        let hold: Arc<Mutex<Option<rusqlite::Connection>>> = Arc::new(Mutex::new(None));
        let handles: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(vec![]));
        let root = f.forge.root.dir.clone();
        {
            let hold = Arc::clone(&hold);
            let handles = Arc::clone(&handles);
            let root = root.clone();
            *crate::ci_evidence::test_hooks::BEFORE_BATCH_TX.lock().unwrap() = Some(Box::new(move |batch_no, c| {
                if batch_no == 2 {
                    // Long enough for the third transaction to fail at 150ms; the lock is released
                    // at 250ms so an old error handler deleting the saved progress would succeed.
                    c.busy_timeout(std::time::Duration::from_millis(150)).unwrap();
                    let lock = rusqlite::Connection::open(root.join("mf.db")).unwrap();
                    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
                    *hold.lock().unwrap() = Some(lock);
                    let hold = Arc::clone(&hold);
                    handles.lock().unwrap().push(std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(250));
                        *hold.lock().unwrap() = None;
                    }));
                }
            }));
        }
        let err = crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap_err();
        *crate::ci_evidence::test_hooks::BEFORE_BATCH_TX.lock().unwrap() = None;
        for h in handles.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        assert!(format!("{err:#}").to_lowercase().contains("locked"), "{err:#}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let saved: String = c.query_row("SELECT value FROM meta WHERE key = 'ci_evidence_progress:r'", [], |r| r.get(0)).unwrap();
        assert_eq!(saved, commits[79], "first two batches (80 commits) kept their progress");
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM ci_runs WHERE repo = 'r'", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 80);
        drop(c);
        assert_eq!(crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap(), 5, "the next pass resumes at the third batch");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM ci_runs WHERE repo = 'r'", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 85);
    }

    #[test]
    fn a_missing_note_blob_in_history_is_skipped_and_progress_reaches_the_tip() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-missing-blob";
        let sha = f.commit("agent/mf-ediz-missing-blob", Some("main"), "missing-blob");
        let note = |run: u64| json!({
            "status": "pass", "run": run, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 5, "waited_s": 1, "ran_s": 4, "log": format!("mf ci log {run}"),
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        });
        write_note(&f, &sha, b, note(201));
        let note_path = f.git(&["--git-dir", f.bare.to_str().unwrap(), "ls-tree", "-r", "--name-only", "refs/notes/ci"]);
        let old_blob = f.git(&["--git-dir", f.bare.to_str().unwrap(), "rev-parse", &format!("refs/notes/ci:{note_path}")]);
        write_note(&f, &sha, b, note(202));
        let obj = f.bare.join("objects").join(&old_blob[..2]).join(&old_blob[2..]);
        std::fs::remove_file(&obj).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("DELETE FROM ci_job_attempts; DELETE FROM ci_files; DELETE FROM ci_runs; DELETE FROM meta WHERE key = 'ci_evidence_progress:r';").unwrap();
        drop(c);
        assert_eq!(crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap(), 1, "the readable note was imported");
        let runs: Vec<i64> = evidence_runs(&f).into_iter().map(|r| r.0).collect();
        assert_eq!(runs, [202], "the missing blob was skipped, not fatal");
        assert_eq!(crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap(), 0, "progress reached the tip");
    }

    #[test]
    fn missing_saved_commit_restarts_the_scan_but_an_error_keeps_its_progress() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-missing-commit";
        let sha = f.commit("agent/mf-ediz-missing-commit", Some("main"), "missing-commit");
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 210, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 5, "waited_s": 1, "ran_s": 4, "log": "mf ci log 210",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("DELETE FROM ci_job_attempts", []).unwrap();
        c.execute("DELETE FROM ci_runs", []).unwrap();
        c.execute("INSERT INTO meta (key, value) VALUES ('ci_evidence_progress:r', '0000000000000000000000000000000000000000') ON CONFLICT(key) DO UPDATE SET value = excluded.value", []).unwrap();
        drop(c);
        assert_eq!(crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap(), 1, "really missing saved commit restarts");
        assert_eq!(evidence_runs(&f).len(), 1);
    }

#[cfg(test)]
mod resync_race_tests {
    use super::*;

    #[test]
    fn a_stale_interrupt_does_not_overwrite_a_row_that_ended_between_decision_and_transaction() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-race";
        let sha = f.commit("agent/mf-ediz-race", Some("main"), "race");
        write_note(&f, &sha, b, json!({
            "status": "queued", "run": 196, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "log": "mf ci log 196",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "queued", "attempt": 1 }],
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let (id, seen): (i64, i64) = c.query_row("SELECT id, version_at FROM ci_runs WHERE repo = 'r' AND run = 196", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let note: CiNote = serde_json::from_value(json!({
            "status": "pass", "run": 196, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 5, "waited_s": 1, "ran_s": 4, "log": "mf ci log 196",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        })).unwrap();
        crate::store::in_transaction(&c, || {
            let p = crate::ci_evidence::prepare_note_for_test(&c, &f.forge.root.dir, "r", &f.bare, &note, None, true)?;
            crate::ci_evidence::apply_prepared_for_test(&c, &p, seen + 1, "live")?;
            Ok(())
        }).unwrap();
        assert!(!crate::ci_evidence::mark_row_interrupted_if_version(&c, id, seen).unwrap());
        let (status, cause, jstatus): (String, Option<String>, String) = c.query_row(
            "SELECT r.status, r.cause, a.status FROM ci_runs r JOIN ci_job_attempts a ON a.run_id = r.id WHERE r.id = ?1",
            [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        ).unwrap();
        assert_eq!((status.as_str(), cause.as_deref(), jstatus.as_str()), ("pass", None, "pass"));
    }
}

#[cfg(test)]
mod version_rule_tests {
    use super::*;

    fn prepared(f: &Fx, note: &CiNote) -> crate::ci_evidence::PreparedRun {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::ci_evidence::prepare_note_for_test(&c, &f.forge.root.dir, "r", &f.bare, note, None, false).unwrap()
    }

    #[test]
    fn a_live_end_same_second_beats_a_history_version_of_the_same_run() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-end-beats";
        let sha = f.commit("agent/mf-ediz-end-beats", Some("main"), "end-beats");
        let t = 1_700_000_000_i64;
        let running: CiNote = serde_json::from_value(json!({
            "status": "running", "run": 220, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "log": "mf ci log 220",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "running", "attempt": 1 }],
        })).unwrap();
        let ended: CiNote = serde_json::from_value(json!({
            "status": "pass", "run": 220, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 5, "waited_s": 1, "ran_s": 4, "log": "mf ci log 220",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        })).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let p_run = prepared(&f, &running);
        crate::ci_evidence::apply_prepared_for_test(&c, &p_run, t * 1000 + 999, "backfill").unwrap();
        let p_end = prepared(&f, &ended);
        // Live end wrote 799 ms earlier in the same second than the history version's +999.
        crate::ci_evidence::apply_prepared_for_test(&c, &p_end, t * 1000 + 200, "live").unwrap();
        let (status, origin, version, jstatus): (String, String, i64, String) = c.query_row(
            "SELECT r.status, r.origin, r.version_at, a.status FROM ci_runs r JOIN ci_job_attempts a ON a.run_id = r.id WHERE r.run = 220",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).unwrap();
        assert_eq!((status.as_str(), origin.as_str(), version, jstatus.as_str()), ("pass", "live", t * 1000 + 200, "pass"));
    }

    #[test]
    fn a_history_version_of_run_4_does_not_interrupt_a_live_run_5_same_second() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-same-second";
        let sha = f.commit("agent/mf-ediz-same-second", Some("main"), "same-second");
        let t = 1_700_000_000_i64;
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        for (run, version) in [(5, t * 1000 + 200), (6, (t - 1) * 1000 + 500)] {
            c.execute(
                "INSERT INTO ci_runs (repo, source, source_id, run, commit_sha, git_ref, branch, status, started_at, imported_at, version_at, origin)
                 VALUES ('r', 'mf', ?1, ?2, ?3, ?4, 'agent/mf-ediz-same-second', 'running', '2026-12-10T10:00:00Z', '2026-12-10T10:00:00Z', ?5, 'live')",
                rusqlite::params![format!("live:{run}"), run, sha, b, version],
            ).unwrap();
            let id = c.last_insert_rowid();
            c.execute(
                "INSERT INTO ci_job_attempts (run_id, repo, run, job, attempt, status) VALUES (?1, 'r', ?2, 'ci/test', 1, 'running')",
                rusqlite::params![id, run],
            ).unwrap();
        }
        let hist: CiNote = serde_json::from_value(json!({
            "status": "pass", "run": 4, "sha": sha, "ref": b, "started": "2026-12-10T09:00:00Z",
            "duration_s": 5, "waited_s": 1, "ran_s": 4, "log": "mf ci log 4",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1 }],
        })).unwrap();
        let p_hist = prepared(&f, &hist);
        crate::ci_evidence::apply_prepared_for_test(&c, &p_hist, t * 1000 + 999, "backfill").unwrap();
        let rows: Vec<(i64, String, String)> = {
            let mut st = c.prepare("SELECT run, status, COALESCE(cause,'') FROM ci_runs WHERE run IN (5,6) ORDER BY run").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(rows, [(5, "running".into(), "".into()), (6, "error".into(), "interrupted".into())], "same-second live row survives, older-second live row is interrupted");
        let j: Vec<(i64, String)> = {
            let mut st = c.prepare("SELECT run, status FROM ci_job_attempts WHERE run IN (5,6) ORDER BY run").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(j, [(5, "running".into()), (6, "error".into())]);
    }
}

#[cfg(test)]
mod place_tests {
    use super::*;

    #[test]
    fn last_real_box_node_is_used_refusals_are_skipped_and_other_github_states_have_no_place() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-place-rules";
        let sha = f.commit("agent/mf-ediz-place-rules", Some("main"), "place-rules");
        let c = crate::ci_github::db(&f.forge.root.dir).unwrap();
        let insert = |job: &str, seq: i64, box_run: Option<&str>, fields: Option<&str>| {
            c.execute(
                "INSERT INTO start_attempts (repo, run, job, attempt, seq, box_run, node, at, fetched, came_to, learned, status, cause, fields)
                 VALUES ('r', 125, ?1, 1, ?2, ?3, 'first-choice', 1, 1, 'ended', 'box', 'ended', NULL, ?4)",
                rusqlite::params![job, seq, box_run, fields],
            ).unwrap();
        };
        insert("ci/last-box-node-lost", 1, Some("box1"), Some(r#"{"node":"earlier-box"}"#));
        insert("ci/last-box-node-lost", 2, Some("box2"), Some(r#"{"state":"ended"}"#));
        insert("ci/refusal-skipped", 1, Some("box1"), Some(r#"{"node":"real-box"}"#));
        insert("ci/refusal-skipped", 2, None, Some(r#"{"node":"refused","came_to":"no-room"}"#));
        insert("ci/only-refusal", 1, None, Some(r#"{"node":"spawn-answer"}"#));
        insert("ci/github-home", 1, Some("boxg"), Some(r#"{"node":"github-box-node"}"#));
        c.execute(
            "INSERT INTO github_jobs (repo, run, job, attempt, sha, branch, commit_sha, run_id, state, pushed_at, started_at, result, why)
             VALUES ('r', 125, 'ci/github-home', 1, ?1, 'mf-github-x', ?1, 555, 'home', 0, 0, NULL, 'cancelled')",
            [&sha],
        ).unwrap();
        drop(c);
        let jobs: Vec<Value> = ["ci/last-box-node-lost", "ci/refusal-skipped", "ci/only-refusal", "ci/github-home", "ci/no-attempts"]
            .into_iter()
            .map(|job| json!({ "job": job, "runs_on": "rust", "status": "pass", "summary": "exit 0", "attempt": 1, "node": "note-first-choice" }))
            .collect();
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 125, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 125",
            "jobs": jobs,
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let places: Vec<(String, Option<String>, Option<String>)> = {
            let mut st = c.prepare("SELECT job, place, link FROM ci_job_attempts WHERE run = 125 ORDER BY job").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(places, [
            ("ci/github-home".to_string(), Some("github-box-node".to_string()), None),
            ("ci/last-box-node-lost".to_string(), Some("first-choice".to_string()), None),
            ("ci/no-attempts".to_string(), Some("note-first-choice".to_string()), None),
            ("ci/only-refusal".to_string(), None, None),
            ("ci/refusal-skipped".to_string(), Some("real-box".to_string()), None),
        ]);
    }

    #[test]
    fn fetched_boxes_supply_their_node_column_when_fields_have_none_and_legacy_attemptless_rows_serve_reruns() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-place-fetched";
        let sha = f.commit("agent/mf-ediz-place-fetched", Some("main"), "place-fetched");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let insert = |job: &str, attempt: Option<i64>, seq: i64, node: Option<&str>, fetched: i64, fields: Option<&str>| {
            c.execute(
                "INSERT INTO start_attempts (repo, run, job, attempt, seq, box_run, node, at, fetched, came_to, learned, status, cause, fields)
                 VALUES ('r', 126, ?1, ?2, ?3, 'box', ?4, 1, ?5, 'ended', 'box', 'ended', NULL, ?6)",
                rusqlite::params![job, attempt, seq, node, fetched, fields],
            ).unwrap();
        };
        // As record_attempt really writes a box that posted its exit before wicket's run_finished: fields NULL, node set.
        insert("ci/fields-null", Some(1), 1, Some("ran-there"), 1, None);
        insert("ci/fields-wins", Some(1), 1, Some("node-col"), 1, Some(r#"{"node":"learned-node","state":"ended"}"#));
        insert("ci/unfetched", Some(1), 1, Some("spawn-first"), 0, None);
        insert("ci/rerun", None, 1, Some("legacy-node"), 1, None);
        drop(c);
        let jobs: Vec<Value> = ["ci/fields-null", "ci/fields-wins", "ci/unfetched", "ci/rerun"]
            .into_iter()
            .map(|job| json!({
                "job": job, "runs_on": "rust", "status": "pass", "summary": "exit 0",
                "attempt": if job == "ci/rerun" { 2 } else { 1 }, "node": "note-first-choice",
            }))
            .collect();
        write_note(&f, &sha, b, json!({
            "status": "pass", "run": 126, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 20, "waited_s": 5, "ran_s": 15, "log": "mf ci log 126",
            "jobs": jobs,
        }));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let places: Vec<(String, Option<String>)> = {
            let mut st = c.prepare("SELECT job, place FROM ci_job_attempts WHERE run = 126 ORDER BY job").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(places, [
            ("ci/fields-null".to_string(), Some("ran-there".to_string())),
            ("ci/fields-wins".to_string(), Some("learned-node".to_string())),
            ("ci/rerun".to_string(), Some("legacy-node".to_string())),
            ("ci/unfetched".to_string(), None),
        ]);
    }
}

#[cfg(test)]
mod job_run_field_tests {
    use super::*;

    #[test]
    fn failed_jobs_run_stays_null_for_the_runs_own_job_and_earlier_for_a_kept_job() {
        let f = fx();
        let b = "refs/heads/agent/mf-ediz-job-run";
        let sha = f.commit("agent/mf-ediz-job-run", Some("main"), "job-run");
        write_note(&f, &sha, b, json!({
            "status": "fail", "run": 230, "sha": sha, "ref": b, "started": "2026-12-10T10:00:00Z",
            "duration_s": 10, "waited_s": 2, "ran_s": 8, "log": "mf ci log 230",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "exit 1", "attempt": 1 }],
        }));
        write_note(&f, &sha, b, json!({
            "status": "fail", "run": 231, "sha": sha, "ref": b, "started": "2026-12-10T11:00:00Z",
            "duration_s": 10, "waited_s": 2, "ran_s": 8, "log": "mf ci log 231",
            "jobs": [
                { "job": "ci/test", "runs_on": "rust", "status": "fail", "summary": "exit 1", "attempt": 1, "run": 230 },
                { "job": "ci/own", "runs_on": "rust", "status": "fail", "summary": "exit 2", "attempt": 1 },
            ],
        }));
        // Live note rows first, then the same history only in the table.
        let check = |o: &Value, label: &str| {
            let runs = branch(o, b)["heads"][0]["runs"].as_array().unwrap();
            let r230 = runs.iter().find(|r| r["run"] == 230).unwrap();
            let own230 = r230["failed_jobs"].as_array().unwrap().iter().find(|j| j["job"] == "ci/test").unwrap();
            assert!(own230["run"].is_null(), "{label}: own job's run is null: {own230}");
            assert!(own230["from_run"].is_null(), "{label}: own job's from_run is null: {own230}");
            let r231 = runs.iter().find(|r| r["run"] == 231).unwrap();
            let jobs = r231["failed_jobs"].as_array().unwrap();
            let kept = jobs.iter().find(|j| j["job"] == "ci/test").unwrap();
            assert_eq!((kept["run"].as_u64(), kept["from_run"].as_u64()), (Some(230), Some(230)), "{label}: {kept}");
            let own = jobs.iter().find(|j| j["job"] == "ci/own").unwrap();
            assert!(own["run"].is_null(), "{label}: own job's run is null: {own}");
            assert!(own["from_run"].is_null(), "{label}: {own}");
        };
        check(&f.forge.outcome("r", Some("agent/mf-ediz-job-run"), None).unwrap(), "note+table");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch("DELETE FROM ci_job_attempts; DELETE FROM ci_files; DELETE FROM ci_runs;").unwrap();
        drop(c);
        crate::ci_evidence::backfill(&f.forge, "r", &f.bare).unwrap();
        check(&f.forge.outcome("r", Some("agent/mf-ediz-job-run"), None).unwrap(), "history only");
    }
}
