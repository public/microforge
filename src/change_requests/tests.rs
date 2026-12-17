use super::*;

    #[test]
    fn memory_changes_lists_says_and_records_landing() {
        let c = testing::MemoryChanges::new();
        let change = Change { repo: "r".into(), git_ref: "refs/heads/agent/x".into(), sha: "abc".into(), actor: "alex".into(), queued_by: Some("queuer".into()) };
        c.open.borrow_mut().push(change.clone());
        assert_eq!(c.open().unwrap(), vec![change.clone()]);
        c.say(&change, "why").unwrap();
        c.landed(&change, "def").unwrap();
        assert_eq!(c.said.borrow().as_slice(), &[("refs/heads/agent/x".to_string(), "why".to_string())]);
        assert_eq!(c.landed.borrow().as_slice(), &[("refs/heads/agent/x".to_string(), "def".to_string(), "alex".to_string())]);
    }

    #[test]
    fn the_mf_adapter_reads_open_change_requests_from_open_review_refs() {
        let f = crate::testfx::fx();
        f.commit("agent/x", Some("main"), "x");
        f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
        let changes = MfChangeRequests::new(&f.forge.root, "r", &f.bare);
        let open = changes.open().unwrap();
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!((open[0].repo.as_str(), open[0].git_ref.as_str()), ("r", "refs/heads/agent/x"));
    }
