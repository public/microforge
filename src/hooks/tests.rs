    use super::*;
    use crate::git::ZERO;
    use sha2::Digest;

    /// A SHA-256 repo's null id is 64 zeros: a new branch there lists from its tip (not a range
    /// from the null id, which git refuses), and a ref that must not exist yet is created.
    #[test]
    fn a_sha256_repos_null_id_is_a_new_ref() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("r.git");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("--git-dir").arg(&repo).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert!(std::process::Command::new("git").args(["init", "-q", "--bare", "--object-format=sha256"]).arg(&repo).status().unwrap().success());
        let tree = git(&["mktree"]);
        let head = git(&["commit-tree", &tree, "-m", "a"]);
        let null = "0".repeat(64);
        let added = added_objects(&repo, &null, &head).unwrap();
        assert!(added.iter().any(|(oid, _)| *oid == head));
        crate::git::update_ref(&repo, "refs/heads/a", &head, ZERO, "t").unwrap();
        crate::git::update_ref(&repo, "refs/heads/b", &head, &null, "t").unwrap();
        assert!(crate::git::update_ref(&repo, "refs/heads/b", &head, &null, "t").is_err(), "an existing ref is not created again");
        assert!(crate::git::is_null(&null) && crate::git::is_null(ZERO) && !crate::git::is_null(&head) && !crate::git::is_null(""));
    }

    #[test]
    fn a_private_notes_ref_pointing_at_a_missing_object_does_not_break_a_new_refs_walk() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("r.git");
        assert!(std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(&repo).status().unwrap().success());
        let bad = repo.join("refs/notes/mf-tmp/1-x");
        std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
        std::fs::write(&bad, format!("{}\n", "1".repeat(40))).unwrap();
        let blob = crate::git::write_blob(&repo, b"new\n").unwrap();
        let tree = crate::git::mktree_one(&repo, "f", &blob).unwrap();
        let head = crate::git::commit_tree(&repo, &tree, None, "new").unwrap();
        let added = added_objects(&repo, ZERO, &head).unwrap();
        assert!(added.iter().any(|(oid, _)| *oid == head), "the new commit is still listed beside the private ref");
        assert!(crate::git::refs(&repo).unwrap().iter().all(|(r, _)| !r.starts_with("refs/notes/mf-tmp/")), "a private notes ref is not listed as a repo ref");
        // A commit that really is missing is still an error, never an empty answer.
        let missing = "2".repeat(40);
        let e = added_objects(&repo, ZERO, &missing).unwrap_err();
        assert!(e.contains(&missing), "{e}");
    }

    #[test]
    fn any_token_pushes_any_branch_but_main() {
        let a = Some(Role::Agent);
        assert!(check_push(a, "refs/heads/agent/mf-1-x", None).is_ok());
        assert!(check_push(a, "refs/heads/main", None).is_err());
        assert!(check_push(a, "refs/heads/feature/x", None).is_ok());
        assert!(check_push(a, "refs/tags/v1", None).is_ok(), "the update hook decides tags");
        assert!(check_push(a, "refs/notes/ci", None).is_err());
        assert!(check_push(a, "refs/notes/review", None).is_err());
        assert!(check_push(a, "refs/mf/audit", None).is_err());
    }

    #[test]
    fn a_scoped_token_pushes_only_its_branches() {
        let a = Some(Role::Agent);
        let pats = vec!["agent/*".to_string()];
        let p = Some(pats.as_slice());
        assert!(check_push(a, "refs/heads/agent/wk-1-x", p).is_ok());
        assert!(check_push(a, "refs/heads/agent/", p).is_err(), "the prefix alone isn't a branch");
        assert!(check_push(a, "refs/heads/feature/x", p).unwrap_err().contains("pushes only agent/*"));
        assert!(check_push(a, "refs/heads/main", p).is_err());
        assert!(check_push(a, "refs/dolt/data", p).is_err(), "not even Beads' refs");
        assert!(check_push(a, "refs/tags/v1", p).is_err());
        let exact = vec!["release".to_string()];
        assert!(check_push(a, "refs/heads/release", Some(exact.as_slice())).is_ok());
        assert!(check_push(a, "refs/heads/release2", Some(exact.as_slice())).is_err());
    }

    #[test]
    fn owners_cannot_push_main_or_notes_either() {
        let o = Some(Role::Owner);
        assert!(check_push(o, "refs/heads/feature/x", None).is_ok());
        assert!(check_push(o, "refs/heads/agent/x", None).is_ok());
        assert!(check_push(o, "refs/heads/main", None).is_err());
        assert!(check_push(o, "refs/notes/ci", None).is_err());
    }

    #[test]
    fn an_unscoped_token_pushes_tags_and_the_update_hook_applies_protection() {
        // mf-wgx.13: plain git for any unscoped token; check_tag then applies protected tags.
        assert!(check_push(Some(Role::Owner), "refs/tags/v1", None).is_ok());
        assert!(check_push(Some(Role::Agent), "refs/tags/scratch", None).is_ok());
        let pats = vec!["agent/*".to_string()];
        assert!(check_push(Some(Role::Owner), "refs/tags/v1", Some(pats.as_slice())).unwrap_err().contains("not tags"));
        assert!(check_push(None, "refs/tags/v1", None).is_err());
    }

    #[test]
    fn beads_syncs_through_refs_dolt() {
        assert!(check_push(Some(Role::Agent), "refs/dolt/data", None).is_ok());
        assert!(check_push(Some(Role::Owner), "refs/dolt/data", None).is_ok());
        // A token once minted as a reader is a full token now (mf-8n4).
        assert!(check_push(Some(Role::Reader), "refs/dolt/data", None).is_ok());
        assert!(check_push(Some(Role::Reader), "refs/heads/agent/x", None).is_ok());
        assert!(check_push(None, "refs/dolt/data", None).is_err());
    }

    #[test]
    fn no_role_means_no() {
        assert!(check_push(None, "refs/heads/agent/x", None).is_err());
    }

    /// A fixture with [lfs] in its mf.toml, and the store those settings name. The object bytes
    /// are uploaded by the returned `Lfs`, so the fake S3 and mf.db's lfs table are real.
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

    fn pointer(oid: &str, size: usize) -> String {
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
    }

    /// The fixture's commit is already fetched into its bare repo; a real push's ref is not there
    /// yet when the update hook runs, so take it away to leave exactly the objects the push adds.
    fn unpublish(f: &crate::testfx::Fx, branch: &str) {
        f.git(&["--git-dir", f.bare.to_str().unwrap(), "update-ref", "-d", &format!("refs/heads/{branch}")]);
    }

    #[test]
    fn a_pushed_lfs_pointer_without_its_object_is_refused() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs_fixture(&f, &s3);
        let body = b"the bytes behind the pointer\n".repeat(50);
        let oid = hex::encode(sha2::Sha256::digest(&body));
        let head = f.commit_file("agent/lfs", Some("main"), "data/big.bin", &pointer(&oid, body.len()));
        unpublish(&f, "agent/lfs");
        let refname = "refs/heads/agent/lfs";
        let why = check_lfs(&f.forge.root, &f.bare, "r", refname, ZERO, &head).unwrap_err();
        assert!(why.contains("data/big.bin: "), "names the file: {why}");
        assert!(why.contains(&oid), "names the oid: {why}");
        assert!(why.contains("git lfs push --all origin agent/lfs"), "says how to bring it: {why}");

        // Another repo holding the object is not enough: this repo must hold it.
        f.forge.repo_create(&f.owner, "other").unwrap();
        l.upload("other", &oid, body.len() as u64, &mut std::io::Cursor::new(&body)).unwrap();
        assert!(check_lfs(&f.forge.root, &f.bare, "r", refname, ZERO, &head).is_err());

        // This repo's own upload records it, and then the same push is allowed.
        l.upload("r", &oid, body.len() as u64, &mut std::io::Cursor::new(&body)).unwrap();
        assert!(check_lfs(&f.forge.root, &f.bare, "r", refname, ZERO, &head).is_ok());

        // A deletion adds no objects, and an update is checked by old..new, not by every ref.
        assert!(check_lfs(&f.forge.root, &f.bare, "r", refname, &head, ZERO).is_ok());
        let first = f.commit_file("agent/update", Some("main"), "base.txt", "base");
        let later_oid = hex::encode(sha2::Sha256::digest(b"later missing"));
        let later = f.commit_file("agent/update", None, "later.bin", &pointer(&later_oid, 13));
        let why = check_lfs(&f.forge.root, &f.bare, "r", "refs/heads/agent/update", &first, &later).unwrap_err();
        assert!(why.contains("later.bin: ") && why.contains(&later_oid), "{why}");

        // With no [lfs] at all, pushes are as they were.
        std::fs::write(&f.forge.root.config, "[serve]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        let missing = f.commit_file("agent/other", Some("main"), "big.bin", &pointer(&hex::encode(sha2::Sha256::digest(b"missing")), 7));
        assert!(check_lfs(&f.forge.root, &f.bare, "r", "refs/heads/agent/other", ZERO, &missing).is_ok());
    }

    #[test]
    fn a_blob_past_the_pointer_size_limit_is_never_read_as_one() {
        // An LFS pointer is under 1024 bytes: a bigger blob is filtered by cat-file --batch-check,
        // not read, so text that looks like a pointer cannot refuse a push.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let _l = lfs_fixture(&f, &s3);
        let oid = hex::encode(sha2::Sha256::digest(b"not uploaded"));
        let mut big = pointer(&oid, 7);
        big.push_str(&"#".repeat(crate::lfs::POINTER_MAX as usize));
        assert!(big.len() as u64 > crate::lfs::POINTER_MAX);
        let head = f.commit_file("agent/big", Some("main"), "big.txt", &big);
        unpublish(&f, "agent/big");
        assert!(check_lfs(&f.forge.root, &f.bare, "r", "refs/heads/agent/big", ZERO, &head).is_ok());
    }

    #[test]
    fn the_hook_reads_the_config_it_is_told_else_the_data_roots() {
        let told = hook_root("/volumes/mf", Some("/workspace/mf.toml".into()));
        assert_eq!((told.dir.as_path(), told.config.as_path()), (Path::new("/volumes/mf"), Path::new("/workspace/mf.toml")));
        let older = hook_root("/volumes/mf", None);
        assert_eq!(older.config, Path::new("/volumes/mf/mf.toml"), "an older server sets no MF_CONFIG");
        assert_eq!(hook_root("/r", Some("".into())).config, Path::new("/r/mf.toml"));
    }
