    use super::*;
    use crate::forge::{InProcess, enqueue};
    use crate::base::{CiNote, JobResult};

    #[test]
    fn the_in_process_worker_claims_appends_posts_and_publishes() {
        let f = crate::testfx::fx();
        let sha = f.commit("agent/x", Some("main"), "work.txt");
        let job = Job { repo: "r".into(), git_ref: "refs/heads/agent/x".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        enqueue(&f.forge, &job).unwrap();
        let worker = InProcess::new(&f.forge);
        let (id, got) = worker.claim_job("test:1", i64::MAX).unwrap().expect("a queued job");
        assert_eq!((got.repo.as_str(), got.sha.as_str()), ("r", sha.as_str()));
        assert!(worker.claim_job("test:1", i64::MAX).unwrap().is_none(), "a claimed job is not claimed twice");

        let log = f.forge.root.logs_dir().join("r").join("1.log");
        worker.append_log(&log, b"hello ").unwrap();
        worker.append_log(&log, b"world\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "hello world\n");

        let note = CiNote {
            status: "pass".into(),
            run: 1,
            sha: sha.clone(),
            git_ref: "refs/heads/agent/x".into(),
            started: "2026-12-16T00:00:00Z".into(),
            duration_s: Some(0),
            waited_s: None,
            ran_s: None,
            summary: Some("passed".into()),
            log: "mf ci log 1".into(),
            pushed_by: Some("alex".into()),
            on_behalf_of: None,
            jobs: vec![JobResult { job: "ci/test".into(), runs_on: "default".into(), status: "pass".into(), started: None, duration_s: Some(0), waited_s: None, ran_s: None, summary: Some("exit 0".into()), run: None, attempt: Some(1), steps: vec![], box_started: None, mf_setup: None, infra: None, warnings: vec![], live: None, node: None, warm: None, github: None, compile_s: None, test_s: None, cause: None, continue_on_error: None }],
            worker: Some("test:1".into()),
            cause: None,
            scheduled: vec![],
        };
        worker.post_result("r", &note).unwrap();
        assert_eq!(f.forge.ci_note(&f.bare, &sha).unwrap().unwrap().status, "pass");
        worker.finish_claim(id).unwrap();
        assert!(crate::store::spool_waiting(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap().is_empty());

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dist")).unwrap();
        std::fs::write(dir.path().join("dist/a"), "payload").unwrap();
        let p = Publish { package: "pkg".into(), version: "${MF_SHA}".into(), files: vec!["dist/a".into()], sign: vec![] };
        worker
            .publish_files(&PublishRequest { repo: "r", repo_path: &f.bare, run: 1, attempt: 1, sha: &sha, git_ref: "refs/heads/agent/x", job_id: "ci/test", publish: &p, dir: dir.path(), log_path: &log })
            .unwrap();
        let v = f.forge.package_version("r", "pkg", &sha).unwrap();
        assert_eq!(v.files.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), vec!["a"]);
        assert!(std::fs::read_to_string(&log).unwrap().contains("published pkg"));
    }

    /// mf-chb.4: ci.rs writes no CI state itself: notes, logs, packages and spool go through
    /// this module's worker interface (the non-test code is read from disk).
    #[test]
    fn ci_writes_only_through_the_worker_interface() {
        let src = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ci.rs")).unwrap();
        let live = src.split("#[cfg(test)]\nmod tests").next().unwrap_or(&src);
        let direct = ["write_ci_note", "package_upload", "spool_claim", "spool_done", "spool_reassign", "spool_drop_claims_but", "hooks::spool_job", "OpenOptions::new().append", "OpenOptions::new().create(true).append"];
        for needle in direct {
            assert!(!live.contains(needle), "ci.rs still writes CI state directly: {needle}");
        }
    }
