    use super::*;
    use crate::config::Principal;
    use crate::forge::Forge;

    #[test]
    fn a_packages_views_say_newest_pinned_signed_and_which_ci_run_and_commit() {
        // mf-2wg: what the package pages read: a package's newest and pinned count, a version's
        // pin and signature, and the CI run and commit that published it.
        let f = crate::testfx::fx();
        let commit = "a".repeat(40);
        let mut one = &b"one"[..];
        f.forge.package_upload_meta(&f.owner, "r", "builds", "v1", "app.tar.gz", &mut one, Some(7), Some(&commit), None).unwrap();
        let mut sig = &b"sig"[..];
        f.forge.package_upload_meta(&f.owner, "r", "builds", "v1", "app.tar.gz.sig", &mut sig, Some(7), Some(&commit), None).unwrap();
        let mut two = &b"two"[..];
        f.forge.package_upload(&f.owner, "r", "builds", "v2", "app.tar.gz", &mut two).unwrap();
        let list = f.forge.package_list("r").unwrap();
        assert_eq!((list[0]["package"].as_str(), list[0]["versions"].as_u64(), list[0]["newest"].as_str(), list[0]["pinned"].as_u64()), (Some("builds"), Some(2), Some("v2"), Some(0)), "{list}");
        let v = f.forge.package_version_view("r", "builds", "v1").unwrap();
        assert_eq!((v["pinned"].as_bool(), v["signed"].as_bool(), v["run"].as_u64(), v["commit"].as_str()), (Some(false), Some(true), Some(7), Some(commit.as_str())), "{v}");
        f.forge.package_pin(&f.owner, "r", "builds", "v1").unwrap();
        let v = f.forge.package_version_view("r", "builds", "v1").unwrap();
        assert_eq!(v["pinned"], true, "{v}");
        let list = f.forge.package_list("r").unwrap();
        assert_eq!(list[0]["pinned"].as_u64(), Some(1), "{list}");
        // A token's upload names no CI run; a 40-hex version is still its commit.
        let vs = f.forge.package_versions_view("r", "builds").unwrap();
        assert_eq!(vs[0]["version"], "v2", "newest first: {vs}");
        assert!(vs[0]["run"].is_null() && vs[0]["commit"].is_null(), "{vs}");
    }

    #[test]
    fn package_storage_uses_only_the_store() {
        // mf-chb.6: packages.rs keeps no files itself; backup's package upload reads packages/
        // through the store too.
        let packages = include_str!("../packages.rs");
        assert!(!packages.contains(concat!("std::fs", "::")), "packages.rs touches the filesystem directly");
        let backup = include_str!("../backup.rs");
        let live = backup.split("#[cfg(test)]").next().unwrap_or(backup);
        assert!(!live.contains(concat!("root.dir.join(\"pack", "ages\")")), "backup scans packages/ directly");
    }

    #[test]
    fn package_upload_download_and_delete_go_through_the_injected_store() {
        use crate::package_store::CountingStore;
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let store = std::sync::Arc::new(CountingStore::new(&d.path().join("store")));
        let forge = Forge::with_package_store(root.clone(), store.clone());
        let owner = Principal { user: "alex".into(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "r").unwrap();
        let mut body = &b"built"[..];
        let info = forge.package_upload(&owner, "r", "builds", "v1", "app.tar.gz", &mut body).unwrap();
        assert_eq!(info.size, 5);
        assert_eq!(info.sha256.len(), 64);
        let (mut r, size) = forge.package_file("r", "builds", "v1", "app.tar.gz").unwrap();
        let mut got = String::new();
        r.read_to_string(&mut got).unwrap();
        assert_eq!((got.as_str(), size), ("built", 5));
        forge.package_delete(&owner, "r", "builds", "v1").unwrap();
        assert!(!root.dir.join("packages").exists(), "the root's own packages/ was never touched: {:?}", store.calls());
        let calls = store.calls();
        for need in ["stage", "put_file", "save_version", "version", "open_file", "lock_repo", "remove_version"] {
            assert!(calls.iter().any(|c| c == need), "{need} not called: {calls:?}");
        }
    }

    #[test]
    fn names() {
        for ok in ["wicket-main", "0123abcd", "wicket-0.0.1-abc-x86_64-linux.tar.gz.sig", "v1.2.3"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", ".hidden", "..", "a/b", "a b", "%2e", "v1+meta", &"x".repeat(129)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
