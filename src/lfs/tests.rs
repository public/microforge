    use super::*;
    use crate::config::{Principal, Role};
    use crate::s3::Client;
    use std::io::Cursor;
    use std::sync::atomic::Ordering;

    fn sha(b: &[u8]) -> String {
        hex::encode(Sha256::digest(b))
    }

    fn read_only() -> Principal {
        Principal { user: "alex".into(), role: Role::Agent, agent: Some("follower".into()), repos: Some(vec!["r".into()]), read_repos: None, expires: None, read_only: true, push: None, no_merge: false }
    }

    /// An LFS store on the fixture's data root, its cache cap set to `cache` bytes.
    fn lfs(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3, cache: u64) -> Lfs {
        let cfg = lfs_cfg(f, s3);
        let mut l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        l.cache = cache;
        l
    }

    /// The `[lfs]` this fixture's store would have in mf.toml: its cache cap from `cache_gb`,
    /// and the inline cap on (mf-1l2.13's tests, except the one that tests it is off by default).
    fn lfs_cfg(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3) -> LfsConfig {
        let secret = f.d.path().join("lfs.secret");
        std::fs::write(&secret, "s").unwrap();
        LfsConfig {
            cache_gb: 1,
            max_object_mb: 8,
            gc_grace_days: 14,
            gc: GcMode::Delete,
            inline_max_kb: INLINE_MAX_KB,
            s3: S3Config { endpoint: s3.url.clone(), bucket: "b".into(), region: "r".into(), prefix: "mf/".into(), access_key_id: "k".into(), secret_file: secret, ca_file: None },
        }
    }

    /// mf.toml with `[lfs]`, for the code that reads it (`mf lfs status`, a maintenance pass).
    fn write_config(f: &crate::testfx::Fx, cfg: &LfsConfig) {
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[lfs]\ncache_gb = {}\nmax_object_mb = {}\ngc_grace_days = {}\ngc = \"{}\"\ninline_max_kb = {}\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"{}\"\nregion = \"{}\"\nprefix = \"{}\"\naccess_key_id = \"{}\"\nsecret_file = \"{}\"\n",
                cfg.cache_gb,
                cfg.max_object_mb,
                cfg.gc_grace_days,
                cfg.gc.as_str(),
                cfg.inline_max_kb,
                cfg.s3.endpoint,
                cfg.s3.bucket,
                cfg.s3.region,
                cfg.s3.prefix,
                cfg.s3.access_key_id,
                cfg.s3.secret_file.display()
            ),
        )
        .unwrap();
    }

    fn upload(l: &Lfs, repo: &str, body: &[u8]) -> String {
        let oid = sha(body);
        l.upload(repo, &oid, body.len() as u64, &mut Cursor::new(body)).unwrap();
        oid
    }

    /// A body just over the inline cap, for the tests that need the chunk-and-manifest form now
    /// that a small object may be carried in its manifest instead (mf-1l2.13).
    fn large(seed: &str) -> Vec<u8> {
        let mut body = seed.as_bytes().to_vec();
        while body.len() <= (INLINE_MAX_KB << 10) as usize {
            body.extend_from_slice(seed.as_bytes());
        }
        body
    }

    fn later(days: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() + chrono::Duration::days(days)
    }

    fn pointer(body: &[u8]) -> Vec<u8> {
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n", sha(body), body.len()).into_bytes()
    }

    /// A commit in the fixture's work tree adding `body`'s pointer over main, and its sha. It goes
    /// into no repo until `put_ref` does, so a test can make its only ref a branch, a tag or refs/mf.
    fn pointer_commit(f: &crate::testfx::Fx, body: &[u8]) -> String {
        f.git(&["checkout", "-q", "-B", "ptrwork", "main"]);
        std::fs::write(f.d.path().join("w/ptr.bin"), pointer(body)).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "a pointer"]);
        f.git(&["rev-parse", "HEAD"])
    }

    fn put_ref(f: &crate::testfx::Fx, repo: &str, refname: &str, sha: &str) {
        let bare = f.forge.repo(repo).unwrap();
        let o = std::process::Command::new("git").arg("--git-dir").arg(&bare).args(["fetch", "-q", "-f"]).arg(f.d.path().join("w")).arg(sha).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let o = std::process::Command::new("git").arg("--git-dir").arg(&bare).args(["update-ref", refname, sha]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    /// A loose ref pointing at an object the repo does not hold: what a ref being deleted can
    /// look like to another git process, and what mf's private notes refs are excluded from walks.
    fn bad_ref(f: &crate::testfx::Fx, repo: &str, refname: &str) {
        let bare = f.forge.repo(repo).unwrap();
        let path = bare.join(refname);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{}\n", "1".repeat(40))).unwrap();
    }

    fn del_ref(f: &crate::testfx::Fx, repo: &str, refname: &str) {
        let bare = f.forge.repo(repo).unwrap();
        let o = std::process::Command::new("git").arg("--git-dir").arg(&bare).args(["update-ref", "-d", refname]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    /// An import as `mf repo import` runs it: the objects fetched into the store, then, with the
    /// repo in place (as the fixture's is), recorded for it.
    fn import(f: &crate::testfx::Fx, name: &str, from: &str, repo: &Path) -> Imported {
        let got = import_objects(&f.forge.root, name, from, repo).unwrap();
        record_imported(&f.forge.root, name, &got).unwrap();
        got
    }

    fn has_manifest(s3: &crate::testfx::FakeS3, oid: &str) -> bool {
        s3.objects.lock().unwrap().contains_key(&format!("mf/lfs/manifests/{oid}"))
    }

    fn has_chunk(s3: &crate::testfx::FakeS3, hash: &str) -> bool {
        s3.objects.lock().unwrap().contains_key(&format!("mf/{}", chunk_key(hash)))
    }

    /// As if `oid` had been uploaded at `at`: its records and its writer's row.
    fn set_added(f: &crate::testfx::Fx, oid: &str, at: &str) {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE lfs_written SET at = ?1 WHERE hash = ?2", rusqlite::params![at, oid]).unwrap();
        c.execute("UPDATE lfs_objects SET added = ?1 WHERE oid = ?2", rusqlite::params![at, oid]).unwrap();
    }

    /// Every manifest left in the store names chunks the store still has: the invariant a crash
    /// between deleting a manifest and its chunks must not break.
    fn every_manifest_names_chunks_that_are_there(s3: &crate::testfx::FakeS3) {
        let o = s3.objects.lock().unwrap();
        let mut seen = 0;
        for (k, v) in o.iter().filter(|(k, _)| k.starts_with("mf/lfs/manifests/")) {
            let m: Manifest = serde_json::from_slice(v).unwrap();
            for c in &m.chunks {
                assert!(o.contains_key(&format!("mf/{}", chunk_key(&c.hash))), "{k} names chunk {} but it is missing: {:?}", c.hash, o.keys().collect::<Vec<_>>());
            }
            seen += 1;
        }
        assert!(seen > 0, "the store still has a manifest to check: {:?}", o.keys().collect::<Vec<_>>());
    }

    /// Called by a GC pass once it has judged what goes, before it deletes anything (its tests).
    type AfterJudging = Box<dyn Fn(&Path) + Send>;
    static AFTER_JUDGING: std::sync::Mutex<Option<AfterJudging>> = std::sync::Mutex::new(None);

    pub(super) fn after_judging(root: &Path) {
        if let Some(f) = AFTER_JUDGING.lock().unwrap().as_ref() {
            f(root);
        }
    }

    /// Called by an upload after it has put the object and before it takes the GC lock (its tests):
    /// where a pass that dropped the object's record earlier would delete what the upload just put.
    type BeforeRecord = Box<dyn Fn(&Path) + Send>;
    static BEFORE_RECORD: std::sync::Mutex<Option<BeforeRecord>> = std::sync::Mutex::new(None);

    pub(super) fn before_record(root: &Path) {
        if let Some(f) = BEFORE_RECORD.lock().unwrap().as_ref() {
            f(root);
        }
    }

    /// Where a GC pass is, for a test to act at, on the pass's own thread.
    #[derive(Debug, Clone, PartialEq)]
    pub(super) enum Step {
        /// Not a pass's: a batch has found the repo holds an object and is about to mark it seen.
        BatchFoundHeld,
        /// The manifest deletes done, the listing and reads of manifests about to start.
        ReadingManifests,
        /// About to drop the claims of repos that are gone.
        DroppingClaims,
        /// About to take the last look at a key and mark it.
        BeforeMark(String),
        /// The key is marked and its DELETE not sent yet.
        Marked(String),
    }

    type InPass = Box<dyn FnMut(&Step)>;
    type AtWait = Box<dyn FnMut()>;
    thread_local! {
        static IN_PASS: std::cell::RefCell<Option<InPass>> = std::cell::RefCell::new(None);
        static AT_MARK_WAIT: std::cell::RefCell<Option<AtWait>> = std::cell::RefCell::new(None);
    }

    pub(super) fn in_pass(step: Step) {
        IN_PASS.with_borrow_mut(|f| {
            if let Some(f) = f {
                f(&step);
            }
        });
    }

    /// Called by a writer each time it finds a live mark, before it sleeps, on its own thread.
    pub(super) fn at_mark_wait() {
        AT_MARK_WAIT.with_borrow_mut(|f| {
            if let Some(f) = f {
                f();
            }
        });
    }

    fn writer() -> Principal {
        Principal { read_only: false, agent: Some("dev".into()), ..read_only() }
    }

    /// The Lfs an LFS request gets from mf.toml: what `lfs_route` builds for each request.
    fn routed(f: &crate::testfx::Fx) -> Lfs {
        Lfs::for_root(&f.forge.root).unwrap().expect("the fixture's mf.toml has [lfs]")
    }

    /// A stand-in for a source repo's LFS endpoint: answers the batch with a download href for the
    /// objects it has, and serves their bytes, recording what mf asked it for and how it came in.
    fn a_source_lfs(has: Vec<(String, Vec<u8>)>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let asked = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = asked.clone();
        let base2 = base.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let auth = req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("authorization")).map(|h| h.value.as_str().to_string()).unwrap_or_default();
                let mut body = vec![];
                std::io::Read::read_to_end(req.as_reader(), &mut body).unwrap();
                if req.url().ends_with("/objects/batch") {
                    let want: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    log.lock().unwrap().push(serde_json::json!({ "batch": want, "authorization": auth }));
                    let objects: Vec<serde_json::Value> = want["objects"].as_array().unwrap().iter().map(|o| {
                        let oid = o["oid"].as_str().unwrap_or_default();
                        match has.iter().find(|(h, _)| h == oid) {
                            Some((_, bytes)) => serde_json::json!({ "oid": oid, "size": bytes.len(), "actions": { "download": { "href": format!("{base2}/git/src.git/info/lfs/objects/{oid}") } } }),
                            None => serde_json::json!({ "oid": oid, "size": o["size"], "error": { "code": 404, "message": "the source holds no such object" } }),
                        }
                    }).collect();
                    let answer = serde_json::json!({ "transfer": "basic", "objects": objects }).to_string();
                    let _ = req.respond(tiny_http::Response::from_string(answer));
                } else {
                    let oid = req.url().rsplit('/').next().unwrap_or_default().to_string();
                    log.lock().unwrap().push(serde_json::json!({ "download": oid, "authorization": auth }));
                    match has.iter().find(|(h, _)| *h == oid) {
                        Some((_, bytes)) => {
                            let _ = req.respond(tiny_http::Response::from_data(bytes.clone()));
                        }
                        None => {
                            let _ = req.respond(tiny_http::Response::from_string("no").with_status_code(404));
                        }
                    }
                }
            }
        });
        (base, asked)
    }

    #[test]
    fn an_import_brings_the_sources_lfs_objects_into_the_store_for_the_new_repo() {
        // mf-1l2.8: an imported repo's LFS files came along as pointers, with the bytes left behind.
        // The pointers the imported refs hold are fetched from the source's LFS endpoint (the git
        // url's own /info/lfs, with the credentials it carries), checked, stored and recorded.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = b"the reference scan a pointer stands for\n".repeat(50);
        let oid = sha(&body);
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        let (source, asked) = a_source_lfs(vec![(oid.clone(), body.clone())]);
        let got = import(&f, "r", &format!("http://tok:the-token@{}", source.trim_start_matches("http://")), &f.bare);
        assert_eq!(got, Imported { objects: 1, bytes: body.len() as u64, missing: vec![], note: None, fetched: vec![(oid.clone(), body.len() as u64)] }, "{got:?}");
        // It asked the source's LFS for the oid the pointer names, with the url's credentials.
        let said = asked.lock().unwrap().clone();
        assert_eq!(said[0]["batch"]["operation"], "download", "{said:?}");
        assert_eq!(said[0]["batch"]["objects"][0]["oid"], oid.as_str(), "{said:?}");
        assert_eq!(said[0]["authorization"], format!("Basic {}", {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode("tok:the-token")
        }));
        // The repo holds it, and a clone of the import gets the bytes, not the pointer.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "r", &oid).unwrap(), Some(body.len() as u64), "recorded for the new repo");
        assert!(has_manifest(&s3, &oid), "in the store");
        let l = routed(&f);
        let (mut file, size) = l.download("r", &oid).unwrap();
        let mut out = vec![];
        file.read_to_end(&mut out).unwrap();
        assert_eq!((size, out), (body.len() as u64, body.clone()), "the object rebuilt from the store");
    }

    #[test]
    fn an_import_leaves_a_pointer_whose_object_the_source_lacks_a_pointer_and_names_it() {
        // The source's history can outlive its objects: the import says which it could not get
        // (a `git lfs push --all` from the source brings them later), rather than failing the code.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = b"an object the source has lost\n".to_vec();
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        let (source, _asked) = a_source_lfs(vec![]);
        let got = import(&f, "r", &source, &f.bare);
        assert_eq!((got.objects, got.missing.clone()), (0, vec![sha(&body)]), "{got:?}");
        assert!(!has_manifest(&s3, &sha(&body)));
    }

    #[test]
    fn an_import_hands_the_urls_credentials_to_the_sources_own_host_and_no_other() {
        // The batch's download href can name any host, and the url's user:token is a credential:
        // it goes only to the source's own host, and the action's own header map goes with the href
        // wherever it points (git-lfs's rule). Otherwise a source, or whoever answers for it, is
        // handed the token by naming its own host in the action.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = b"an object served from somewhere else\n".repeat(20);
        let oid = sha(&body);
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        // The other host: it serves the bytes, and records how it was asked.
        let other = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let other_url = format!("http://127.0.0.1:{}", other.server_addr().to_ip().unwrap().port());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = seen.clone();
        let bytes = body.clone();
        std::thread::spawn(move || {
            for req in other.incoming_requests() {
                let auth = req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("authorization")).map(|h| h.value.as_str().to_string());
                let ticket = req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("x-source-ticket")).map(|h| h.value.as_str().to_string());
                log.lock().unwrap().push(serde_json::json!({ "url": req.url(), "authorization": auth, "ticket": ticket }));
                let _ = req.respond(tiny_http::Response::from_data(bytes.clone()));
            }
        });
        // The source: its batch answers with a href on the other host, with that host's own header.
        let source = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let source_url = format!("http://127.0.0.1:{}", source.server_addr().to_ip().unwrap().port());
        let href = format!("{other_url}/objects/{oid}");
        std::thread::spawn(move || {
            for mut req in source.incoming_requests() {
                let mut b = vec![];
                std::io::Read::read_to_end(req.as_reader(), &mut b).unwrap();
                let want: serde_json::Value = serde_json::from_slice(&b).unwrap();
                let objects: Vec<serde_json::Value> = want["objects"].as_array().unwrap().iter().map(|o| serde_json::json!({
                    "oid": o["oid"], "size": o["size"],
                    "actions": { "download": { "href": href, "header": { "X-Source-Ticket": "tkt" } } },
                })).collect();
                let _ = req.respond(tiny_http::Response::from_string(serde_json::json!({ "transfer": "basic", "objects": objects }).to_string()));
            }
        });
        let from = format!("http://tok:the-token@{}", source_url.trim_start_matches("http://"));
        let got = import(&f, "r", &from, &f.bare);
        assert_eq!((got.objects, got.missing.len()), (1, 0), "the object came even without our credentials: {got:?}");
        let said = seen.lock().unwrap().clone();
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0]["authorization"], serde_json::Value::Null, "no Authorization to a host that isn't the source's: {said:?}");
        assert_eq!(said[0]["ticket"], "tkt", "the action's own header goes: {said:?}");
    }

    #[test]
    fn an_import_with_no_lfs_here_fetches_nothing_and_says_so() {
        let f = crate::testfx::fx();
        // mf.toml without [lfs]: there is no store to put an object in.
        std::fs::write(&f.forge.root.config, "[serve]\nlisten = \"127.0.0.1:0\"\n").unwrap();
        let body = b"nothing to store it in\n".to_vec();
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        let got = import(&f, "r", "http://127.0.0.1:9/git/src.git", &f.bare);
        assert!(got.note.as_deref().unwrap_or_default().contains("LFS is not enabled"), "{got:?}");
        assert_eq!((got.objects, got.missing.len()), (0, 0));
    }

    #[test]
    fn an_import_takes_its_objects_from_the_pointers_not_from_the_sources_answer() {
        // The batch's answer is the source's word about what it has: before, mf fetched every oid
        // it named, at the size it named, so a source could put objects no pointer holds in the
        // store and claim them for the new repo. The pointers decide now: which objects come, and
        // what size they must be, so an answer's own sizes decide nothing.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        // Two pointers in one commit: one the source has, one it names but serves short.
        let body = b"the object a pointer names\n".repeat(30);
        let short = b"an object the source serves in part\n".repeat(10);
        let (oid, short_oid) = (sha(&body), sha(&short));
        let extra = b"an object no pointer here names\n".to_vec();
        let extra_oid = sha(&extra);
        f.git(&["checkout", "-q", "-B", "ptrwork", "main"]);
        std::fs::write(f.d.path().join("w/a.bin"), pointer(&body)).unwrap();
        std::fs::write(f.d.path().join("w/b.bin"), pointer(&short)).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "two pointers"]);
        let sha_commit = f.git(&["rev-parse", "HEAD"]);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let served = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = served.clone();
        let (b1, b2, x) = (body.clone(), short.clone(), extra.clone());
        let (o2, x2) = (short_oid.clone(), extra_oid.clone());
        let base2 = base.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut b = vec![];
                std::io::Read::read_to_end(req.as_reader(), &mut b).unwrap();
                let url = req.url().to_string();
                log.lock().unwrap().push(url.clone());
                if url.ends_with("/objects/batch") {
                    let want: serde_json::Value = serde_json::from_slice(&b).unwrap();
                    // Every object it was asked for at a size of its own choosing, and one more.
                    let mut objects: Vec<serde_json::Value> = want["objects"].as_array().unwrap().iter().map(|o| serde_json::json!({
                        "oid": o["oid"], "size": 1,
                        "actions": { "download": { "href": format!("{base2}/objects/{}", o["oid"].as_str().unwrap_or_default()) } },
                    })).collect();
                    objects.push(serde_json::json!({ "oid": x2, "size": x2.len(), "actions": { "download": { "href": format!("{base2}/objects/{x2}") } } }));
                    let _ = req.respond(tiny_http::Response::from_string(serde_json::json!({ "transfer": "basic", "objects": objects }).to_string()));
                } else {
                    let want = url.rsplit('/').next().unwrap_or_default().to_string();
                    // The one it has in full, the other one byte, the one nobody asked for in full.
                    let bytes = if want == o2 { vec![b2[0]] } else if want == x2 { x.clone() } else { b1.clone() };
                    let _ = req.respond(tiny_http::Response::from_data(bytes));
                }
            }
        });
        let got = import(&f, "r", &base, &f.bare);
        assert_eq!((got.objects, got.bytes), (1, body.len() as u64), "only the pointer's object came: {got:?}");
        assert_eq!(got.missing.clone(), vec![short_oid.clone()], "the one the source served short is named: {got:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "r", &oid).unwrap(), Some(body.len() as u64), "at the pointer's size, not the answer's 1");
        assert_eq!(crate::store::lfs_held(&c, "r", &extra_oid).unwrap(), None, "an object no pointer names is not recorded");
        assert!(!has_manifest(&s3, &extra_oid), "nor put in the store");
        assert!(!has_manifest(&s3, &short_oid), "a short body is not stored for its pointer");
        let asked = served.lock().unwrap().clone();
        assert!(!asked.iter().any(|u| u.ends_with(&format!("/objects/{extra_oid}"))), "nor fetched: {asked:?}");
    }

    /// A repo as an import builds it, out of sight: a bare dir the data root doesn't list, holding
    /// one commit's refs.
    fn an_import_dir(f: &crate::testfx::Fx, name: &str, sha: &str) -> PathBuf {
        let tmp = f.forge.root.repos_dir().join(format!(".import-{name}-{}.git", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let o = std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(&tmp).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let o = std::process::Command::new("git").arg("--git-dir").arg(&tmp).args(["fetch", "-q", "-f"]).arg(f.d.path().join("w")).arg(sha).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let o = std::process::Command::new("git").arg("--git-dir").arg(&tmp).args(["update-ref", "refs/heads/main", sha]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        tmp
    }

    #[test]
    fn a_gc_pass_between_an_imports_fetch_and_its_move_keeps_its_claims() {
        // An import builds its repo out of sight (.import-<name>-<pid>.git), and the data root
        // lists no repo `name` until it is moved into place. A claim recorded before that names a
        // repo that isn't there: a GC pass takes it for a gone repo's and drops it, and the import
        // lands without it. So the objects are fetched first and claimed once the repo is there.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = b"an object two repos hold\n".repeat(30);
        let oid = sha(&body);
        let sha_commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &sha_commit);
        // A live repo already holds and reaches it, so a pass takes the oid as referenced and drops
        // the claims of the repos it doesn't list.
        let l = routed(&f);
        assert_eq!(upload(&l, "r", &body), oid);
        let tmp = an_import_dir(&f, "imp", &sha_commit);
        let (source, _asked) = a_source_lfs(vec![(oid.clone(), body.clone())]);
        let got = import_objects(&f.forge.root, "imp", &source, &tmp).unwrap();
        assert_eq!(got.objects, 1, "fetched into the store: {got:?}");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "imp", &oid).unwrap(), None, "nothing claimed for a repo that isn't there yet");
        // The pass that would drop such a claim, in the window before the move.
        assert!(l.gc(false).unwrap().claims.iter().all(|c| c.repo != "imp"));
        // The move, then the claims, as `mf repo import` does it.
        let path = f.forge.root.repo_path("imp").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        record_imported(&f.forge.root, "imp", &got).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "imp", &oid).unwrap(), Some(body.len() as u64), "recorded once the repo is in place");
        // And a pass now keeps it: the repo is there and its main reaches the pointer.
        let report = l.gc(false).unwrap();
        assert!(report.claims.is_empty(), "no claim dropped: {report:?}");
        assert_eq!(crate::store::lfs_held(&c, "imp", &oid).unwrap(), Some(body.len() as u64), "the claim is still there after a pass");
    }

    #[test]
    fn the_sources_lfs_url_is_its_own_info_lfs_with_the_urls_credentials() {
        assert_eq!(source_lfs("https://home1.local:20000/git/x.git"), ("https://home1.local:20000/git/x.git/info/lfs/objects/batch".into(), None));
        assert_eq!(source_lfs("https://home1.local:20000/git/x.git/"), ("https://home1.local:20000/git/x.git/info/lfs/objects/batch".into(), None));
        let (url, auth) = source_lfs("https://alex:abc@example.test/git/x.git");
        assert_eq!(url, "https://example.test/git/x.git/info/lfs/objects/batch");
        use base64::Engine;
        assert_eq!(auth, Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("alex:abc"))), "the token is basic's password, as mf's own endpoint takes it");
        assert_eq!(origin_of("https://h:1/git/x.git/info/lfs/objects/batch"), "https://h:1");
    }

    #[test]
    fn a_changed_store_config_is_used_by_the_next_request() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let mut cfg = lfs_cfg(&f, &s3);
        write_config(&f, &cfg);
        upload(&routed(&f), "r", b"before the change");
        // mf.toml is re-read per request: a changed [lfs.s3] names a different store namespace,
        // and must not keep being served by the old config's client.
        cfg.s3.prefix = "changed/".into();
        write_config(&f, &cfg);
        let body = b"after the change";
        upload(&routed(&f), "r", body);
        let manifest = format!("changed/lfs/manifests/{}", sha(body));
        let keys: Vec<String> = s3.objects.lock().unwrap().keys().cloned().collect();
        assert!(keys.iter().any(|k| k == &manifest), "written under the changed prefix: {keys:?}");
    }

    #[test]
    fn a_dead_mfs_temporary_files_are_swept_and_a_live_ones_are_not() {
        // mf-6om1: work/ held 22 GB, much of it temporary files an mf killed mid-transfer left
        // (a crash, or a restart's SIGTERM). The sweep takes a `.tmp*` older than this server and
        // than TMP_SWEEP_AGE, file or directory, and nothing else.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let work = f.forge.root.dir.join("work");
        let now = std::time::SystemTime::now();
        let started = now - std::time::Duration::from_secs(600);
        let ago = |secs: u64| now - std::time::Duration::from_secs(secs);
        let aged = |p: &std::path::Path, t: std::time::SystemTime| std::fs::File::open(p).unwrap().set_modified(t).unwrap();
        // What Lfs::tmp makes, kept as a dead process's would be: named so the sweep knows it.
        let leaked = l.tmp().unwrap().into_temp_path().keep().unwrap();
        assert!(leaked.file_name().unwrap().to_string_lossy().starts_with(TMP_PREFIX), "{}", leaked.display());
        assert_eq!(leaked.parent().unwrap(), work);
        std::fs::write(&leaked, vec![0u8; 4096]).unwrap();
        aged(&leaked, ago(86_400));
        // An older mf's (tempfile's default name), and a directory of the same age.
        let legacy = work.join(".tmpAbC123");
        std::fs::write(&legacy, b"from 23 Dec").unwrap();
        aged(&legacy, ago(7200));
        std::fs::create_dir_all(work.join(".tmpDir456/inner")).unwrap();
        aged(&work.join(".tmpDir456"), ago(7200));
        // Kept: one newer than this server (this process's own), one older than this server but
        // under an hour old (another live process's upload), and what isn't a temporary file.
        let mine = work.join(".tmp-lfs-mine");
        std::fs::write(&mine, b"in flight").unwrap();
        aged(&mine, ago(60));
        let young = work.join(".tmp-lfs-young");
        std::fs::write(&young, b"a peer's").unwrap();
        aged(&young, ago(1200));
        std::fs::create_dir_all(work.join("mf-ci-old")).unwrap();
        aged(&work.join("mf-ci-old"), ago(86_400));
        let (n, bytes) = sweep_tmp(&work, started, now).unwrap();
        let mut left: Vec<String> = std::fs::read_dir(&work).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        assert_eq!(left, [".tmp-lfs-mine", ".tmp-lfs-young", "mf-ci-old"], "the dead mf's three went");
        assert_eq!(n, 3);
        assert!(bytes >= 4096 + 11, "their bytes are counted: {bytes}");
        // Once the peer's is an hour old, a later sweep (after a run) takes it too.
        let (n, _) = sweep_tmp(&work, started, now + std::time::Duration::from_secs(3600)).unwrap();
        assert_eq!(n, 1);
        assert!(!young.exists() && mine.exists(), "this server's own is never taken");
        // No work/ at all: nothing to do.
        assert_eq!(sweep_tmp(&f.d.path().join("nowhere"), started, now).unwrap(), (0, 0));
    }

    #[test]
    fn the_clean_up_sends_each_delete_once_and_retries_a_silent_read() {
        // mf-c1nm: the clean-up must not repeat a DELETE. A DELETE that got no answer may yet be
        // applied; the mark that holds writers off the key is for that one send. Its reads and
        // listings, though, use the client's retries (mf-757z).
        for silent in ["DELETE /b/mf/lfs/manifests/", "DELETE /b/mf/lfs/chunks/", "GET /b?list-type", "GET /b/mf/lfs/manifests/"] {
            let f = crate::testfx::fx();
            let s3 = crate::testfx::fake_s3();
            let mut l = lfs(&f, &s3, 1 << 20);
            // Nothing reaches it, so the pass deletes its manifest and then its chunk.
            upload(&l, "r", &large("unreferenced\n"));
            let ms = std::time::Duration::from_millis;
            let limits = crate::s3::Limits { connect: ms(200), send: ms(200), answer: ms(200), one_try: ms(200), waits: [ms(1), ms(1), ms(1)], ..Default::default() };
            l.s3 = Client::with_limits(lfs_cfg(&f, &s3).s3, limits, None).unwrap();
            let at = later(15);
            if silent == "GET /b/mf/lfs/manifests/" {
                // A manifest the pass reads but does not delete.
                s3.objects.lock().unwrap().insert(format!("mf/lfs/manifests/{}", sha(b"kept")), b"{}".to_vec());
            }
            s3.requests.lock().unwrap().clear();
            *s3.mute.lock().unwrap() = Some(silent.to_string());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(format!("{:#}", l.gc_at(at, false).unwrap_err())));
            let e = rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the pass gave the silent request up");
            let delete = silent.starts_with("DELETE");
            assert!(e.contains(if delete { "tried once" } else { "tried 4 times" }), "{silent}: {e}");
            let sent: Vec<String> = s3.requests.lock().unwrap().iter().filter(|r| r.starts_with(silent)).cloned().collect();
            assert_eq!(sent.len(), if delete { 1 } else { 4 }, "{silent}: {sent:?}");
            let marks: i64 = crate::store::open(&f.forge.root.dir).unwrap().query_row("SELECT COUNT(*) FROM lfs_deleting", [], |r| r.get(0)).unwrap();
            assert_eq!(marks, i64::from(delete), "{silent}: the mark of a DELETE with no answer stays");
        }
    }

    #[test]
    fn an_upload_whose_manifest_a_pass_deletes_after_the_put_puts_it_again() {
        // mf-ut29: a pass drops an object's record and (still holding the lock) deletes its manifest;
        // an upload of the same object that read the record as gone has put the manifest in the gap,
        // and the pass's delete then removes it. The upload took the lock afterwards and recorded
        // the object as held, with nothing in the store: silent data loss. It reads the manifest
        // back under the lock, and puts it again.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("lost to a pass\n");
        let oid = upload(&l, "r", &body);
        // The pass's first step, as gc_locked does it: the record is dropped.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::lfs_forget_claim(&c, "r", &oid).unwrap();
        // The upload then sees no holder, puts the object, and before it takes the lock the pass
        // deletes the manifest it judged.
        let mine = f.forge.root.dir.clone();
        let (s3_objects, key) = (s3.objects.clone(), format!("mf/lfs/manifests/{oid}"));
        *BEFORE_RECORD.lock().unwrap() = Some(Box::new(move |root| {
            if root == mine.as_path() {
                assert!(s3_objects.lock().unwrap().remove(&key).is_some(), "the upload had put the manifest");
            }
        }));
        let l2 = lfs(&f, &s3, 1 << 20);
        let r = l2.upload("r", &oid, body.len() as u64, &mut Cursor::new(&body[..]));
        *BEFORE_RECORD.lock().unwrap() = None;
        r.unwrap();
        assert!(has_manifest(&s3, &oid), "the manifest is in the store again");
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64), "and the repo holds it");
        let (mut f2, n) = l.download("r", &oid).unwrap();
        let mut got = vec![];
        std::io::Read::read_to_end(&mut f2, &mut got).unwrap();
        assert_eq!((got, n), (body.clone(), body.len() as u64));
    }

    #[test]
    fn an_upload_that_skipped_the_put_because_the_object_was_stored_puts_it_when_a_pass_deletes_it_after() {
        // mf-ut29, the other race: repo "a" holds the object, so repo "b"'s upload skips the put.
        // Before it takes the lock, a pass drops a's record (the last holder) and deletes the
        // manifest. Under the lock the upload sees no holder and puts the object again.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("skipped then deleted\n");
        let oid = upload(&l, "a", &body);
        let mine = f.forge.root.dir.clone();
        let (s3_objects, key, oid2) = (s3.objects.clone(), format!("mf/lfs/manifests/{oid}"), oid.clone());
        *BEFORE_RECORD.lock().unwrap() = Some(Box::new(move |root| {
            if root == mine.as_path() {
                let c = crate::store::open(root).unwrap();
                crate::store::lfs_forget_claim(&c, "a", &oid2).unwrap();
                assert!(s3_objects.lock().unwrap().remove(&key).is_some(), "the manifest was there to delete");
            }
        }));
        let l2 = lfs(&f, &s3, 1 << 20);
        let r = l2.upload("b", &oid, body.len() as u64, &mut Cursor::new(&body[..]));
        *BEFORE_RECORD.lock().unwrap() = None;
        r.unwrap();
        assert!(has_manifest(&s3, &oid), "the manifest is in the store again");
        assert_eq!(l.held("b", &oid).unwrap(), Some(body.len() as u64));
        let (mut f2, n) = l.download("b", &oid).unwrap();
        let mut got = vec![];
        std::io::Read::read_to_end(&mut f2, &mut got).unwrap();
        assert_eq!((got, n), (body.clone(), body.len() as u64));
    }

    #[test]
    fn fewer_than_a_hundred_uploads_print_a_line_once_the_time_trigger_passes_and_not_before() {
        // mf-h3qy: the window prints at the hundredth upload or when print_after has passed since
        // the last line, whichever is first. The clock is the window's own last_print, set back,
        // so the test never sleeps or depends on the machine's speed.
        let mut w = UploadWindow::new();
        assert_eq!(w.print_after, UPLOAD_PRINT_AFTER, "a window starts with the real 60 s");
        for _ in 0..3 {
            assert!(w.record(UploadTimes::default()).is_none(), "a young window with few uploads prints nothing");
        }
        // Just short of the trigger: still nothing.
        w.last_print = std::time::Instant::now().checked_sub(UPLOAD_PRINT_AFTER - std::time::Duration::from_secs(10)).expect("a clock that has run for a minute");
        assert!(w.record(UploadTimes::default()).is_none(), "50 s since the last line is not due");
        assert!(w.printed.is_empty());
        // Past it: the next upload prints, with the uploads counted so far, and the clock restarts.
        w.last_print = std::time::Instant::now().checked_sub(UPLOAD_PRINT_AFTER + std::time::Duration::from_secs(1)).expect("a clock that has run for a minute");
        let s = w.record(UploadTimes::default()).expect("61 s since the last line is due");
        assert_eq!(s.uploads, 5);
        assert_eq!(w.printed.len(), 1);
        assert_eq!(w.since_print, 0);
        assert!(w.record(UploadTimes::default()).is_none(), "the line restarted the clock");
        // A short print_after does the same without moving the clock.
        let mut w = UploadWindow::new();
        w.print_after = std::time::Duration::ZERO;
        assert!(w.record(UploadTimes::default()).is_some(), "a zero print_after prints at once");
        // The count still prints early with the clock out of reach.
        let mut w = UploadWindow::new();
        w.print_after = std::time::Duration::MAX;
        for n in 1..UPLOAD_PRINT_EVERY {
            assert!(w.record(UploadTimes::default()).is_none(), "upload {n}");
        }
        assert!(w.record(UploadTimes::default()).is_some(), "the hundredth prints");
    }

    #[test]
    fn an_object_a_push_brings_back_while_a_pass_runs_is_kept() {
        // A pass judges an object unreferenced past the grace; before it deletes it, a batch for
        // a push that brings it back finds it held (so sends nothing). It must stay: the pushed
        // pointer would otherwise name an object the store just lost (mf-1l2.6).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("brought back by a push\n");
        let oid = upload(&l, "r", &body);
        let mine = f.forge.root.dir.clone();
        let (oid2, size) = (oid.clone(), body.len());
        let l2 = lfs(&f, &s3, 1 << 20);
        *AFTER_JUDGING.lock().unwrap() = Some(Box::new(move |root| {
            if root == mine.as_path() {
                let b = serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid2, "size": size }] });
                let v = l2.batch(&writer(), "r", "http://mf", &b).unwrap();
                assert!(v["objects"][0]["actions"].is_null(), "held: nothing to send: {v}");
            }
        }));
        let r = l.gc_at(later(15), false);
        *AFTER_JUDGING.lock().unwrap() = None;
        let r = r.unwrap();
        assert!(r.objects.is_empty(), "kept: {}", r.text());
        assert!(has_manifest(&s3, &oid) && has_chunk(&s3, &oid), "still in the store");
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64), "still the repo's");
        let (mut f2, n) = l.download("r", &oid).unwrap();
        let mut got = vec![];
        std::io::Read::read_to_end(&mut f2, &mut got).unwrap();
        assert_eq!((got, n), (body.clone(), body.len() as u64));
    }

    #[test]
    fn uploading_an_object_the_repo_holds_marks_it_seen() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"uploaded twice\n".to_vec();
        let oid = upload(&l, "r", &body);
        let seen = || crate::store::lfs_objects(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap().into_iter().find(|r| r.oid == oid).unwrap().seen;
        assert_eq!(seen(), None);
        upload(&l, "r", &body);
        assert!(seen().is_some(), "a second upload means a push of it is coming");
    }

    /// One ref of `r` reaching a pointer to each of `oids`, made in one `git fast-import`.
    fn many_pointers(f: &crate::testfx::Fx, oids: &[String]) {
        use std::process::{Command, Stdio};
        let mut s = String::new();
        for (i, oid) in oids.iter().enumerate() {
            let p = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 1\n");
            s.push_str(&format!("blob\nmark :{}\ndata {}\n{p}\n", i + 1, p.len()));
        }
        s.push_str("commit refs/heads/many\ncommitter t <t@t> 0 +0000\ndata 0\n");
        for i in 0..oids.len() {
            s.push_str(&format!("M 100644 :{} p{i}\n", i + 1));
        }
        let mut child = Command::new("git").arg("--git-dir").arg(f.forge.repo("r").unwrap()).args(["fast-import", "--quiet"]).stdin(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
    }

    type AtPause = Box<dyn FnMut()>;
    thread_local! {
        static AT_PAUSE: std::cell::RefCell<Option<AtPause>> = std::cell::RefCell::new(None);
    }

    /// Called by a GC pass's writes after each transaction, on the pass's own thread (its tests).
    pub(super) fn at_pause() {
        AT_PAUSE.with_borrow_mut(|f| {
            if let Some(f) = f {
                f();
            }
        });
    }

    /// What `run` leaves at each pause of the writes it makes: a second connection that waits for
    /// no lock writes, then says what `count` sees committed.
    fn at_each_pause<T: 'static>(root: &Path, count: impl Fn(&rusqlite::Connection) -> T + 'static, run: impl FnOnce()) -> Vec<T> {
        let other = crate::store::open(root).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let seen = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let into = seen.clone();
        AT_PAUSE.set(Some(Box::new(move || {
            crate::store::meta_set(&other, "another writer", Some("in")).expect("the write lock is free at a pause");
            into.borrow_mut().push(count(&other));
        })));
        run();
        AT_PAUSE.set(None);
        seen.take()
    }

    fn number(c: &rusqlite::Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_passs_writes_leave_the_lock_free_between_batches() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::store::open(d.path()).unwrap();
        let items: Vec<usize> = (0..2 * GC_BATCH + 100).collect();
        let written = |c: &rusqlite::Connection| number(c, "SELECT COUNT(*) FROM meta WHERE key LIKE 'item %'");
        let at = at_each_pause(d.path(), written, || gc_writes(&c, &items, |i| crate::store::meta_set(&c, &format!("item {i}"), Some("x"))).unwrap());
        assert!(at.len() >= 3, "{at:?}");
        assert!(std::iter::once(&0).chain(&at).zip(&at).all(|(a, b)| b > a && b - a <= GC_BATCH as i64), "{at:?}");
        assert_eq!(at.last(), Some(&(items.len() as i64)));
    }

    #[test]
    fn a_slow_batch_of_a_passs_writes_ends_early() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::store::open(d.path()).unwrap();
        let items: Vec<usize> = (0..12).collect();
        let each = GC_BATCH_TIME * 2 / 5;
        let written = |c: &rusqlite::Connection| number(c, "SELECT COUNT(*) FROM meta WHERE key LIKE 'item %'");
        let at = at_each_pause(d.path(), written, || {
            gc_writes(&c, &items, |i| {
                std::thread::sleep(each);
                crate::store::meta_set(&c, &format!("item {i}"), Some("x"))
            })
            .unwrap()
        });
        // The third of a batch is past its time, however slow the machine: three at most.
        assert!(std::iter::once(&0).chain(&at).zip(&at).all(|(a, b)| b > a && b - a <= 3), "{at:?}");
        assert_eq!(at.last(), Some(&12));
    }

    #[test]
    fn a_pass_over_many_objects_writes_in_batches() {
        // mf-yxfb: each referenced object was marked seen on its own, by a statement that read the
        // whole table, back to back: other writers of mf.db gave up as "database is locked". Here
        // each of the pass's three kinds of write takes more than two batches.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let n = 2 * GC_BATCH + 100;
        let oids: Vec<String> = (0..n).map(|i| sha(format!("kept {i}").as_bytes())).collect();
        let gone: Vec<String> = (0..n).map(|i| sha(format!("gone {i}").as_bytes())).collect();
        many_pointers(&f, &oids);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::in_transaction(&c, || {
            for oid in oids.iter().chain(&gone) {
                crate::store::lfs_record(&c, "r", oid, 1, "2000-01-01T00:00:00Z")?;
            }
            for oid in &oids {
                crate::store::lfs_record(&c, "deleted", oid, 1, "2000-01-01T00:00:00Z")?;
            }
            Ok(())
        })
        .unwrap();
        // Objects marked, a gone repo's claims, objects recorded.
        let counts = |c: &rusqlite::Connection| {
            [
                number(c, "SELECT COUNT(DISTINCT oid) FROM lfs_objects WHERE seen IS NOT NULL"),
                number(c, "SELECT COUNT(*) FROM lfs_objects WHERE repo = 'deleted'"),
                number(c, "SELECT COUNT(DISTINCT oid) FROM lfs_objects"),
            ]
        };
        let before = counts(&c);
        let report = std::rc::Rc::new(std::cell::RefCell::new(None));
        let into = report.clone();
        let at = at_each_pause(&f.forge.root.dir, counts, move || *into.borrow_mut() = Some(l.gc_at(chrono::Utc::now(), false).unwrap()));
        assert!(at.len() >= 9, "{at:?}");
        for (a, b) in std::iter::once(&before).chain(&at).zip(&at) {
            let changed: i64 = a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum();
            assert!(changed > 0 && changed <= GC_BATCH as i64, "{a:?} to {b:?}");
        }
        let report = report.take().unwrap();
        assert_eq!((report.objects.len(), report.claims.len()), (n, n));
        let rows = crate::store::lfs_objects(&c).unwrap();
        assert_eq!(rows.len(), n);
        assert!(rows.iter().all(|r| r.repo == "r" && r.seen.is_some()));
    }

    #[test]
    fn statements_by_oid_use_an_index_an_older_database_gets_at_open() {
        // mf-yxfb. A database from before the index: its table and no more.
        let d = tempfile::tempdir().unwrap();
        let old = rusqlite::Connection::open(d.path().join("mf.db")).unwrap();
        old.execute_batch("CREATE TABLE lfs_objects (repo TEXT NOT NULL, oid TEXT NOT NULL, size INTEGER NOT NULL, added TEXT NOT NULL, seen TEXT, PRIMARY KEY (repo, oid))").unwrap();
        drop(old);
        let c = crate::store::open(d.path()).unwrap();
        for sql in [
            "UPDATE lfs_objects SET seen = 'x' WHERE oid = 'o'",
            "SELECT COUNT(*) FROM lfs_objects WHERE oid = 'o'",
            "SELECT repo, added, seen FROM lfs_objects WHERE oid = 'o' ORDER BY repo",
            "DELETE FROM lfs_objects WHERE oid = 'o'",
        ] {
            let plan: Vec<String> = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap().query_map([], |r| r.get(3)).unwrap().collect::<Result<_, _>>().unwrap();
            assert!(plan.iter().any(|p| p.contains("lfs_objects_oid")), "{sql}: {plan:?}");
        }
    }

    #[test]
    fn a_record_changed_since_it_was_judged_is_not_dropped() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let oid = upload(&l, "r", b"judged, then seen\n");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let judged: Vec<(String, String, Option<String>)> = crate::store::lfs_objects(&c).unwrap().into_iter().filter(|r| r.oid == oid).map(|r| (r.repo, r.added, r.seen)).collect();
        crate::store::lfs_touch(&c, &oid, "2026-12-11T00:00:00Z").unwrap();
        assert!(!crate::store::lfs_forget_if_unchanged(&c, &oid, &judged).unwrap(), "changed: kept");
        let now: Vec<(String, String, Option<String>)> = crate::store::lfs_objects(&c).unwrap().into_iter().filter(|r| r.oid == oid).map(|r| (r.repo, r.added, r.seen)).collect();
        assert!(crate::store::lfs_forget_if_unchanged(&c, &oid, &now).unwrap(), "unchanged: dropped");
        assert_eq!(l.held("r", &oid).unwrap(), None);
    }

    #[test]
    fn uploads_write_the_store_outside_the_gc_lock() {
        // Under the lock they went one at a time (0.9 MB/s for pen's references, 2026-12-11): an
        // upload's chunk and manifest reach the store while another holds the lock, and only its
        // record waits for it.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("written while the lock is held\n");
        let oid = sha(&body);
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let lock = l.gc_lock();
        std::thread::scope(|sc| {
            sc.spawn(move || {
                crate::store::with_file_lock(&lock, || -> anyhow::Result<()> {
                    held_tx.send(()).unwrap();
                    let _ = go_rx.recv_timeout(std::time::Duration::from_secs(30));
                    Ok(())
                })
                .unwrap();
            });
            held_rx.recv().unwrap();
            let up = sc.spawn(|| l.upload("r", &oid, body.len() as u64, &mut Cursor::new(&body)).unwrap());
            let t = std::time::Instant::now();
            while !has_manifest(&s3, &oid) {
                // Waits for the PUT itself; the bound only ends a real deadlock, and is far past what a
                // loaded machine takes to run an upload's few requests (mf-5som).
                assert!(t.elapsed() < std::time::Duration::from_secs(120), "the store was not written while the lock was held");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(has_chunk(&s3, &oid));
            assert_eq!(l.held("r", &oid).unwrap(), None, "the record waits for the lock");
            go_tx.send(()).unwrap();
            up.join().unwrap();
        });
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64));
    }

    #[test]
    fn a_chunk_no_manifest_names_yet_survives_a_pass_while_it_is_young() {
        // An upload puts its chunk, then its manifest, outside the lock: a pass between them must
        // not take the chunk.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let key = "mf/lfs/chunks/ab/cd/abcdef-a-chunk-on-its-way";
        s3.objects.lock().unwrap().insert(key.into(), b"bytes".to_vec());
        let r = l.gc_at(chrono::Utc::now(), false).unwrap();
        assert!(r.chunks.is_empty() && s3.objects.lock().unwrap().contains_key(key), "young: kept ({})", r.text());
        let r = l.gc_at(later(2), false).unwrap();
        assert_eq!(r.chunks.len(), 1, "a day on, still named by nothing: swept");
        assert!(!s3.objects.lock().unwrap().contains_key(key));
    }

    #[test]
    fn an_unreferenced_object_past_the_grace_goes_completely() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("nobody refers to these bytes\n");
        let oid = upload(&l, "r", &body);
        assert!(l.cache_path(&oid).exists());
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [oid.as_str()], "{}", r.text());
        assert!(!has_manifest(&s3, &oid), "the manifest went");
        assert!(!has_chunk(&s3, &oid), "its only chunk went");
        assert!(!l.cache_path(&oid).exists(), "the cache copy went");
        assert_eq!(l.held("r", &oid).unwrap(), None, "the repo's record went");
    }

    #[test]
    fn an_object_on_any_ref_stays() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kinds = ["refs/heads/live", "refs/tags/v1", "refs/mf/reviews/1", "refs/notes/ci"];
        let bodies: Vec<Vec<u8>> = kinds.iter().map(|kind| large(&format!("on {kind}\n"))).collect();
        let oids: Vec<String> = kinds.iter().copied().zip(&bodies).map(|(kind, body)| {
            let oid = upload(&l, "r", body);
            let sha = pointer_commit(&f, body);
            put_ref(&f, "r", kind, &sha);
            if kind != "refs/heads/live" {
                // The commit is reachable only from the ref under test, not also a branch.
                del_ref(&f, "r", "refs/heads/ptrwork");
            }
            oid
        }).collect();
        let at = later(15);
        let r = l.gc_at(at, false).unwrap();
        assert!(r.objects.is_empty(), "nothing goes while a ref reaches it: {}", r.text());
        for oid in &oids {
            assert!(has_manifest(&s3, oid), "{oid} stayed");
            assert!(has_chunk(&s3, oid), "{oid}'s chunk stayed");
            assert!(l.cache_path(oid).exists(), "{oid} stayed cached");
            assert_eq!(l.held("r", oid).unwrap(), Some(bodies[oids.iter().position(|x| x == oid).unwrap()].len() as u64));
        }
        // Each pass that found a ref records it, so the grace runs from then.
        let seen = crate::store::lfs_objects(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap();
        assert!(seen.iter().all(|r| r.seen.as_deref() == Some(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true).as_str())), "{seen:?}");
    }

    #[test]
    fn an_upload_within_the_grace_stays_though_unreferenced() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("too new to delete\n");
        let oid = upload(&l, "r", &body);
        let r = l.gc_at(chrono::Utc::now(), false).unwrap();
        assert!(r.objects.is_empty() && r.chunks.is_empty(), "{}", r.text());
        assert!(has_manifest(&s3, &oid) && has_chunk(&s3, &oid) && l.cache_path(&oid).exists());
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64));
        // The same object, after its grace, does go: the upload time is what held it.
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.len(), 1, "{}", r.text());
        assert!(!has_manifest(&s3, &oid) && !has_chunk(&s3, &oid));
        assert_eq!(l.held("r", &oid).unwrap(), None);
    }

    #[test]
    fn two_repos_keep_an_object_until_neither_references_it() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        f.forge.repo_create(&f.owner, "other").unwrap();
        let body = large("shared by two repos\n");
        let oid = upload(&l, "r", &body);
        upload(&l, "other", &body);
        // Old enough that the grace would allow it, but one repo's ref is enough to keep it.
        set_added(&f, &oid, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339());
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "other", "refs/heads/main", &sha);
        let at = chrono::Utc::now();
        assert!(l.gc_at(at, false).unwrap().objects.is_empty(), "other holds it, though r does not");
        put_ref(&f, "r", "refs/heads/hold", &sha);
        del_ref(&f, "other", "refs/heads/main");
        assert!(l.gc_at(at + chrono::Duration::days(15), false).unwrap().objects.is_empty(), "r holds it, though other does not");
        del_ref(&f, "r", "refs/heads/hold");
        let r = l.gc_at(at + chrono::Duration::days(30), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [oid.as_str()], "{}", r.text());
        assert!(!has_manifest(&s3, &oid) && !has_chunk(&s3, &oid));
        assert_eq!(l.held("r", &oid).unwrap(), None);
        assert_eq!(l.held("other", &oid).unwrap(), None);
    }

    #[test]
    fn a_deleted_repo_drops_its_claim() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        f.forge.repo_create(&f.owner, "other").unwrap();
        let body = b"claimed by a repo that goes\n".repeat(20);
        let oid = upload(&l, "r", &body);
        upload(&l, "other", &body);
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/live", &sha);
        std::fs::remove_dir_all(f.forge.root.repo_path("other").unwrap()).unwrap();
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.claims.iter().map(|c| (c.repo.as_str(), c.oid.as_str())).collect::<Vec<_>>(), [("other", oid.as_str())], "{}", r.text());
        assert!(r.objects.is_empty(), "r still references it");
        let rows = crate::store::lfs_objects(&crate::store::open(&f.forge.root.dir).unwrap()).unwrap();
        assert_eq!(rows.iter().map(|r| (r.repo.as_str(), r.oid.as_str())).collect::<Vec<_>>(), [("r", oid.as_str())], "the missing repo's claim went");
    }

    #[test]
    fn a_chunk_shared_by_two_manifests_stays_when_one_goes() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("the object that stays\n");
        let kept_oid = upload(&l, "r", &kept);
        let commit = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &commit);
        // A second manifest naming the first object's chunk, as FastCDC's later shared chunks will.
        let gone_oid = sha(b"the object that goes");
        let m: Manifest = serde_json::from_slice(&s3.objects.lock().unwrap()[&format!("mf/lfs/manifests/{kept_oid}")]).unwrap();
        let other = Manifest { oid: gone_oid.clone(), size: m.size, chunks: m.chunks.clone(), inline: None };
        s3.objects.lock().unwrap().insert(format!("mf/lfs/manifests/{gone_oid}"), serde_json::to_vec(&other).unwrap());
        set_added(&f, &gone_oid, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339());
        crate::store::lfs_record(&crate::store::open(&f.forge.root.dir).unwrap(), "r", &gone_oid, m.size, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339()).unwrap();
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", r.text());
        assert!(!has_manifest(&s3, &gone_oid), "the unreferenced manifest went");
        assert!(has_manifest(&s3, &kept_oid), "the referenced one stayed");
        assert!(has_chunk(&s3, &kept_oid), "the chunk both named stayed for the one that remains");
        assert!(r.chunks.is_empty(), "no chunk left alone: {}", r.text());
        assert_eq!(l.held("r", &kept_oid).unwrap(), Some(kept.len() as u64));
        assert_eq!(l.held("r", &gone_oid).unwrap(), None);
    }

    #[test]
    fn a_dry_run_lists_what_the_real_pass_deletes_and_deletes_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("still on a branch\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("nothing reaches this\n");
        let gone_oid = upload(&l, "r", &gone);
        let at = later(15);
        let would = l.gc_at(at, true).unwrap();
        assert_eq!(would.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", would.text());
        assert_eq!(would.chunks.iter().map(|c| c.hash.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", would.text());
        assert!(would.text().contains("would delete object") && would.text().contains("nothing was deleted"), "{}", would.text());
        // Nothing moved: manifest, chunk, cache and the claim are all still there.
        assert!(has_manifest(&s3, &gone_oid) && has_chunk(&s3, &gone_oid) && l.cache_path(&gone_oid).exists());
        assert_eq!(l.held("r", &gone_oid).unwrap(), Some(gone.len() as u64));
        let did = l.gc_at(at, false).unwrap();
        assert_eq!(would.objects, did.objects, "the dry run listed the same objects");
        assert_eq!(would.chunks, did.chunks, "and the same chunks");
        assert!(!has_manifest(&s3, &gone_oid) && !has_chunk(&s3, &gone_oid) && !l.cache_path(&gone_oid).exists());
        assert_eq!(l.held("r", &gone_oid).unwrap(), None);
        assert!(has_manifest(&s3, &kept_oid) && has_chunk(&s3, &kept_oid) && l.cache_path(&kept_oid).exists());
        assert_eq!(l.held("r", &kept_oid).unwrap(), Some(kept.len() as u64));
    }

    #[test]
    fn a_crash_between_the_manifest_and_its_chunks_leaves_no_manifest_naming_a_missing_chunk() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("the object that stays\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("the object whose chunks cannot go\n");
        let gone_oid = upload(&l, "r", &gone);
        let at = later(15);
        *s3.fail_delete.lock().unwrap() = Some("mf/lfs/chunks/".into());
        let e = l.gc_at(at, false).unwrap_err();
        assert!(format!("{e:#}").contains("deleting chunk"), "{e:#}");
        assert!(!has_manifest(&s3, &gone_oid), "its manifest went first");
        assert!(has_chunk(&s3, &gone_oid), "its chunk is an orphan, not a missing chunk");
        every_manifest_names_chunks_that_are_there(&s3);
        // The next pass removes what the crash left, and still keeps the referenced object whole.
        *s3.fail_delete.lock().unwrap() = None;
        l.gc_at(at, false).unwrap();
        assert!(!has_chunk(&s3, &gone_oid), "the orphan chunk went");
        every_manifest_names_chunks_that_are_there(&s3);
        assert!(has_manifest(&s3, &kept_oid) && has_chunk(&s3, &kept_oid));
        assert_eq!(l.held("r", &kept_oid).unwrap(), Some(kept.len() as u64));
        assert_eq!(l.held("r", &gone_oid).unwrap(), None);
    }

    #[test]
    fn a_private_notes_ref_does_not_break_a_pass_or_keep_garbage() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("on a live branch\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("unreferenced beside a private ref\n");
        let gone_oid = upload(&l, "r", &gone);
        bad_ref(&f, "r", "refs/notes/mf-tmp/1-x");
        let did = l.gc_at(later(15), false).unwrap();
        assert_eq!(did.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", did.text());
        assert!(!has_manifest(&s3, &gone_oid) && !has_chunk(&s3, &gone_oid) && l.held("r", &gone_oid).unwrap().is_none());
        assert!(has_manifest(&s3, &kept_oid) && has_chunk(&s3, &kept_oid) && l.held("r", &kept_oid).unwrap().is_some());
    }

    #[test]
    fn a_failed_ref_walk_is_an_error_and_deletes_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("on a live branch\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("would be garbage if the walk had said nothing is in use\n");
        let gone_oid = upload(&l, "r", &gone);
        bad_ref(&f, "r", "refs/heads/broken");
        for dry_run in [true, false] {
            let e = l.gc_at(later(15), dry_run).unwrap_err();
            assert!(format!("{e:#}").contains("refs/heads/broken"), "{e:#}");
            assert!(has_manifest(&s3, &gone_oid) && has_chunk(&s3, &gone_oid) && l.cache_path(&gone_oid).exists());
            assert_eq!(l.held("r", &gone_oid).unwrap(), Some(gone.len() as u64));
            assert!(has_manifest(&s3, &kept_oid) && has_chunk(&s3, &kept_oid) && l.held("r", &kept_oid).unwrap().is_some());
        }
    }

    #[test]
    fn the_lfs_gc_command_takes_a_dry_run_and_a_root() {
        use clap::Parser;
        let cli = crate::Cli::try_parse_from(["mf", "lfs", "gc", "--dry-run", "--root", "/data"]).unwrap();
        match cli.cmd {
            crate::Cmd::Lfs { cmd: crate::LfsCmd::Gc { dry_run, root, .. } } => {
                assert!(dry_run);
                assert_eq!(root.as_deref(), Some(std::path::Path::new("/data")));
            }
            _ => panic!("mf lfs gc is a command"),
        }
    }

    #[test]
    fn the_maintenance_pass_runs_lfs_gc_too() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = large("old and unreferenced\n");
        let oid = upload(&l, "r", &body);
        set_added(&f, &oid, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339());
        trust_the_clock(&f);
        let said = crate::maintenance::run_once(&f.forge.root, &crate::maintenance::MaintenanceConfig { every_hours: 24, prune_hours: None, prune_days: Some(0) }).unwrap();
        assert!(said.contains("lfs: removed 1 object(s)"), "{said}");
        // Its chunk is younger than CHUNK_SWEEP_AGE: it goes with the first pass after that.
        assert!(!has_manifest(&s3, &oid) && has_chunk(&s3, &oid) && !l.cache_path(&oid).exists());
        assert_eq!(l.held("r", &oid).unwrap(), None);
    }

    #[test]
    fn lfs_gc_removes_nothing_while_the_time_is_not_confirmed() {
        // mf-lal1: to a clock weeks ahead every unreferenced object is past its grace.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        write_config(&f, &lfs_cfg(&f, &s3));
        let oid = upload(&l, "r", &large("old and unreferenced\n"));
        set_added(&f, &oid, &old_at());
        let behind = crate::clock::tests::time_server(200, 27 * 86400, None);
        let mut toml = std::fs::read_to_string(&f.forge.root.config).unwrap();
        toml.push_str(&format!("[clock]\nurl = \"{behind}\"\n"));
        std::fs::write(&f.forge.root.config, toml).unwrap();
        let said = crate::maintenance::run_once(&f.forge.root, &crate::maintenance::MaintenanceConfig { every_hours: 24, prune_hours: None, prune_days: Some(1) }).unwrap();
        assert!(said.contains("ran no LFS gc") && said.contains("ahead of"), "{said}");
        let by_hand = format!("{:#}", gc_pass(&f.forge.root, false).unwrap_err());
        assert!(by_hand.contains("nothing is removed") && by_hand.contains("ahead of"), "{by_hand}");
        assert!(has_manifest(&s3, &oid) && l.cache_path(&oid).exists());
        // A dry run removes nothing anyway, so it still reports.
        assert!(gc_pass(&f.forge.root, true).unwrap().is_some());
    }

    /// The stand-in store is on this machine, so the config says what tells the time.
    fn trust_the_clock(f: &crate::testfx::Fx) {
        let mut toml = std::fs::read_to_string(&f.forge.root.config).unwrap();
        toml.push_str("[clock]\nurl = \"local\"\n");
        std::fs::write(&f.forge.root.config, toml).unwrap();
    }

    fn lfs_in_gc(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3, gc: GcMode) -> Lfs {
        let mut cfg = lfs_cfg(f, s3);
        cfg.gc = gc;
        write_config(f, &cfg);
        let mut l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        l.cache = 1 << 20;
        l
    }

    fn old_at() -> String {
        (chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    #[test]
    fn a_list_pass_lists_what_it_would_remove_and_deletes_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let kept = large("kept by a ref\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("no ref reaches this one\n");
        let gone_oid = upload(&l, "r", &gone);
        set_added(&f, &gone_oid, &old_at());
        // A gone repo's claim on the kept object is listed too, not dropped.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::lfs_record(&c, "gone", &kept_oid, kept.len() as u64, &old_at()).unwrap();
        c.execute("INSERT INTO lfs_written (hash, at) VALUES ('old-list-pass-write', '2000-01-01T00:00:00Z')", []).unwrap();
        drop(c);
        let before = s3.objects.lock().unwrap().clone();
        let report = l.gc_at(later(15), false).unwrap();
        assert!(report.dry_run && report.list_only, "{}", report.text());
        assert_eq!(report.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", report.text());
        assert_eq!(report.chunks.iter().map(|c| c.hash.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", report.text());
        assert_eq!(report.claims.iter().map(|c| (c.repo.as_str(), c.oid.as_str())).collect::<Vec<_>>(), [("gone", kept_oid.as_str())], "{}", report.text());
        assert!(report.text().contains("list only: nothing was deleted"), "{}", report.text());
        assert_eq!(*s3.objects.lock().unwrap(), before, "a list pass deletes nothing from the store");
        assert!(l.cache_path(&gone_oid).exists(), "nor its cache copy");
        assert_eq!(l.held("r", &gone_oid).unwrap(), Some(gone.len() as u64), "nor its record");
        let list = std::fs::read_to_string(f.forge.root.dir.join(GC_LIST_FILE)).unwrap();
        assert!(list.contains("# complete: true"), "{list}");
        assert!(list.contains(&format!("would delete object {gone_oid}")), "{list}");
        assert!(list.contains(&format!("would delete chunk {gone_oid}")), "{list}");
        assert!(list.contains(&format!("would drop claim gone -> {kept_oid}")), "{list}");
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        let g = st.last_gc.clone().expect("a list pass is recorded");
        assert!(g.complete && g.list_only && g.error.is_none(), "{g:?}");
        assert_eq!((g.objects, g.chunks, g.claims), (1, 1, 1), "{g:?}");
        assert!(st.text().contains("list only: would remove 1 object(s), 1 chunk(s), 1 stale claim(s)"), "{}", st.text());
        // A list pass drops no claim and prunes no writer row: both are still in mf.db.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let objs = crate::store::lfs_objects(&c).unwrap();
        assert!(objs.iter().any(|o| o.repo == "gone" && o.oid == kept_oid), "the gone repo's claim row remains: {objs:?}");
        assert_eq!(text(&c, "SELECT hash FROM lfs_written WHERE hash = 'old-list-pass-write'"), ["old-list-pass-write"], "lfs_written was not pruned by a list pass");
    }

    #[test]
    fn the_deployed_mf_toml_lists_lfs_gc_before_any_deletion() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        std::fs::write(&root.config, include_str!("../../deploy/wicket/program/mf.toml")).unwrap();
        let c = LfsConfig::load(&root).unwrap().expect("its [lfs]");
        assert_eq!((c.gc, c.gc_grace_days), (GcMode::List, 14), "the live config lists until someone reads the list");
    }

    #[test]
    fn a_bad_gc_mode_is_refused_with_a_clear_message() {
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        std::fs::write(
            &root.config,
            "[lfs]\ncache_gb = 1\nmax_object_mb = 8\ngc = \"remove\"\n[lfs.s3]\nendpoint = \"https://s3.example\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"p/\"\naccess_key_id = \"k\"\nsecret_file = \"/s\"\n",
        )
        .unwrap();
        let e = format!("{:#}", LfsConfig::load(&root).unwrap_err());
        assert!(e.contains("[lfs]") && e.contains("unknown variant `remove`") && e.contains("delete") && e.contains("list"), "{e}");
    }

    #[test]
    fn a_manifest_read_that_fails_once_is_tried_again_and_the_pass_finishes() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("kept while a read fails once\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("goes once the read passes\n");
        let gone_oid = upload(&l, "r", &gone);
        set_added(&f, &gone_oid, &old_at());
        let failed = format!("mf/lfs/manifests/{kept_oid}");
        let gets = |key: &str| s3.requests.lock().unwrap().iter().filter(|r| r.starts_with("GET /b/") && r.contains(key)).count();
        // A dry run retries too, and records nothing.
        *s3.fail_get_once.lock().unwrap() = vec![(failed.clone(), 503)];
        let would = l.gc_at(later(15), true).unwrap();
        assert_eq!(would.chunks.iter().map(|c| c.hash.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", would.text());
        assert!(gets(&failed) >= 2, "the failed read was tried again: {:?}", s3.requests.lock().unwrap());
        assert!(status_pass(&f.forge.root).unwrap().is_none_or(|st| st.last_gc.is_none()), "a dry run is not recorded");
        // And the real pass finishes, deleting the unreferenced chunk, keeping the referenced one.
        *s3.fail_get_once.lock().unwrap() = vec![(failed.clone(), 503)];
        let before = gets(&failed);
        let report = l.gc_at(later(15), false).unwrap();
        assert_eq!(report.chunks.iter().map(|c| c.hash.as_str()).collect::<Vec<_>>(), [gone_oid.as_str()], "{}", report.text());
        assert!(gets(&failed) >= before + 2, "the real pass retried too");
        assert!(!has_chunk(&s3, &gone_oid) && !has_manifest(&s3, &gone_oid));
        assert!(has_chunk(&s3, &kept_oid) && has_manifest(&s3, &kept_oid));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let g = crate::store::lfs_gc_last(&c).unwrap().unwrap();
        assert!(g.complete && g.error.is_none(), "the pass finished: {g:?}");
    }

    #[test]
    fn a_manifest_read_that_still_fails_deletes_no_chunk_and_says_so() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        let kept = large("kept by a ref whose manifest cannot be read\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("its chunk must wait for the next pass\n");
        let gone_oid = upload(&l, "r", &gone);
        set_added(&f, &gone_oid, &old_at());
        let key = format!("mf/lfs/manifests/{kept_oid}");
        *s3.fail_get.lock().unwrap() = Some((key.clone(), 503));
        let e = l.gc_at(later(15), false).unwrap_err();
        let why = format!("{e:#}");
        assert!(why.contains("reading") && why.contains(&key) && why.contains("tried 4 times"), "{why}");
        assert!(has_chunk(&s3, &gone_oid), "no chunk is deleted when a manifest cannot be read");
        assert!(has_chunk(&s3, &kept_oid) && has_manifest(&s3, &kept_oid));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let g = crate::store::lfs_gc_last(&c).unwrap().unwrap();
        assert!(!g.complete && g.error.as_deref().is_some_and(|e| e.contains(&key)), "{g:?}");
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        assert!(st.text().contains("did not finish") && st.text().contains(&key), "{}", st.text());
    }

    #[test]
    fn a_list_pass_that_cannot_read_a_manifest_is_marked_incomplete_and_deletes_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let kept = large("referenced, manifest unreadable\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("old and unreferenced\n");
        let gone_oid = upload(&l, "r", &gone);
        set_added(&f, &gone_oid, &old_at());
        let key = format!("mf/lfs/manifests/{kept_oid}");
        *s3.fail_get.lock().unwrap() = Some((key.clone(), 503));
        let before = s3.objects.lock().unwrap().clone();
        let e = l.gc_at(later(15), false).unwrap_err();
        assert!(format!("{e:#}").contains(&key), "{e:#}");
        assert_eq!(*s3.objects.lock().unwrap(), before, "nothing in the store was deleted");
        assert!(l.cache_path(&gone_oid).exists());
        assert_eq!(l.held("r", &gone_oid).unwrap(), Some(gone.len() as u64), "not even the record");
        let list = std::fs::read_to_string(f.forge.root.dir.join(GC_LIST_FILE)).unwrap();
        assert!(list.contains("# complete: false"), "{list}");
        assert!(list.contains("# reason: ") && list.contains(&key), "{list}");
        assert!(list.contains("no ground for deleting"), "{list}");
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        let g = st.last_gc.clone().unwrap();
        assert!(!g.complete && g.list_only && g.error.as_deref().is_some_and(|e| e.contains(&key)), "{g:?}");
        assert!(st.text().contains("did not finish") && st.text().contains(&key), "{}", st.text());
        let c = gc_check(&f.forge.root).unwrap();
        let why = c.text();
        assert!(!c.clean());
        assert!(why.contains("incomplete") && why.contains("no ground for deleting"), "{why}");
        assert!(why.contains("result: NOT clean:"), "{why}");
        let result = std::fs::read_to_string(f.forge.root.dir.join(GC_CHECK_FILE)).unwrap();
        assert_eq!(result.lines().last(), Some(c.result_line().as_str()), "the result file is written with the check");
    }

    #[test]
    fn the_checks_git_input_fills_both_pipes_without_deadlocking() {
        // 10,000 blobs and 3,001 commits: the batched cat-file and diff-tree inputs are both
        // larger than a pipe, and so are their outputs. Writing stdin before reading output hung
        // the check and mf serve's maintenance for good (mf-757z review).
        use std::io::Write as _;
        let f = crate::testfx::fx();
        let stream = f.d.path().join("stream");
        let mut w = std::io::BufWriter::new(std::fs::File::create(&stream).unwrap());
        write!(w, "commit refs/heads/live\ncommitter t <t@t> 1700000000 +0000\ndata 5\nbulk\n").unwrap();
        for i in 0..10_000 {
            let body = format!("{i:05}\n");
            write!(w, "M 100644 inline b{i:05}\ndata {}\n{}\n", body.len(), body).unwrap();
        }
        for i in 0..3_000 {
            write!(w, "commit refs/heads/live\ncommitter t <t@t> {} +0000\ndata 1\nc\n", 1_700_000_001 + i).unwrap();
        }
        drop(w);
        let st = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).arg("fast-import").arg("--quiet").stdin(std::fs::File::open(&stream).unwrap()).status().unwrap();
        assert!(st.success());
        let commits = String::from_utf8(std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["rev-list", "refs/heads/live"]).output().unwrap().stdout).unwrap();
        let commits: String = commits.lines().map(|l| format!("{l}\n")).collect();
        assert!(commits.lines().count() >= 3_001, "{}", commits.lines().count());
        let listing = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["ls-tree", "-r", "--format=%(objectname)", "refs/heads/live"]).output().unwrap();
        assert!(listing.status.success(), "{}", String::from_utf8_lossy(&listing.stderr));
        let blobs: String = String::from_utf8(listing.stdout).unwrap().lines().map(|l| format!("{l}\n")).collect();
        assert_eq!(blobs.lines().count(), 10_000);
        // Own time limit: a deadlock fails here at 45s, not after the test watchdog's 60s.
        let (tx, rx) = std::sync::mpsc::channel();
        let bare = f.bare.clone();
        std::thread::spawn(move || {
            let r = (|| -> anyhow::Result<()> {
                let out = check_git_input(&bare, &["rev-list", "--stdin"], &commits)?;
                assert_eq!(String::from_utf8_lossy(&out).lines().count(), commits.lines().count());
                check_git_input(&bare, &["diff-tree", "--stdin", "--root", "-m", "-r", "--no-renames", "--raw", "--no-abbrev"], &commits)?;
                let out = check_git_input(&bare, &["cat-file", "--batch-check"], &blobs)?;
                assert_eq!(String::from_utf8_lossy(&out).lines().count(), 10_000);
                Ok(())
            })();
            let _ = tx.send(r.map_err(|e| format!("{e:#}")));
        });
        rx.recv_timeout(std::time::Duration::from_secs(45)).expect("git fed its input without deadlocking within 45s").unwrap();
    }

    #[test]
    fn the_second_way_check_compares_the_saved_list_with_refs_and_must_be_empty() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs_in_gc(&f, &s3, GcMode::List);
        let kept = large("named by a ref, so never on the list\n");
        let kept_oid = upload(&l, "r", &kept);
        let sha = pointer_commit(&f, &kept);
        put_ref(&f, "r", "refs/heads/live", &sha);
        let gone = large("old and unreferenced\n");
        let gone_oid = upload(&l, "r", &gone);
        set_added(&f, &gone_oid, &old_at());
        l.gc_at(later(15), false).unwrap();
        let c = gc_check(&f.forge.root).unwrap();
        assert!(c.clean(), "{}", c.text());
        assert_eq!((c.repos, c.referenced_objects, c.manifests_read), (1, 1, 1), "{}", c.text());
        assert!(c.refs > 0 && c.commits > 0, "refs and commits were searched: {}", c.text());
        assert!(c.list_started.is_some() && c.list_finished.is_some(), "the result names the list's times: {}", c.text());
        assert!(!c.started.is_empty() && !c.finished.is_empty(), "the result names the check's own times: {}", c.text());
        assert_eq!((c.object_overlap.len(), c.chunk_overlap.len()), (0, 0), "{}", c.text());
        assert!(c.text().contains("overlap: 0 object(s), 0 chunk(s)"), "{}", c.text());
        assert!(c.text().contains("commits searched:"), "{}", c.text());
        assert!(c.text().contains("result: clean"), "{}", c.text());
        let result = std::fs::read_to_string(f.forge.root.dir.join(GC_CHECK_FILE)).unwrap();
        assert_eq!(result.lines().last(), Some("result: clean"), "{result}");
        assert!(result.contains(&format!("list started: {}", c.list_started.as_deref().unwrap())), "{result}");
        assert!(result.contains(&format!("list finished: {}", c.list_finished.as_deref().unwrap())), "{result}");
        assert!(result.contains(&format!("check started: {}", c.started)), "{result}");
        assert!(result.contains(&format!("check finished: {}", c.finished)), "{result}");
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        assert!(st.last_gc_check.as_deref().is_some_and(|l| l.starts_with("result: clean") && l.contains("gc-list.txt")), "{:?}", st.last_gc_check);
        assert!(st.text().contains("gc check: result: clean") && st.text().contains("gc-list.txt"), "{}", st.text());
        // A list naming a referenced object or chunk is caught, and prints the overlap.
        let path = f.forge.root.dir.join(GC_LIST_FILE);
        let mut list = std::fs::read_to_string(&path).unwrap();
        list = list.replace("# would remove: 1 object(s), 1 chunk(s), 0 stale claim(s)", "# would remove: 2 object(s), 2 chunk(s), 0 stale claim(s)");
        list.push_str(&format!("would delete object {kept_oid} (0 bytes; held by r): planted\nwould delete chunk {kept_oid} (planted)\n"));
        std::fs::write(&path, list).unwrap();
        let c = gc_check(&f.forge.root).unwrap();
        assert!(!c.clean());
        assert_eq!(c.object_overlap, vec![kept_oid.clone()]);
        assert_eq!(c.chunk_overlap, vec![kept_oid.clone()]);
        assert!(c.text().contains("overlap: 1 object(s), 1 chunk(s)"), "{}", c.text());
        assert!(c.text().contains(&format!("overlap object: {kept_oid}")), "{}", c.text());
        assert!(c.text().contains(&format!("overlap chunk: {kept_oid}")), "{}", c.text());
        assert!(c.result_line().starts_with("result: NOT clean:"));
    }

    fn planted_gc_list(_f: &crate::testfx::Fx, objects: &[&str], chunks: &[&str], claims: &[&str]) -> String {
        let mut out = String::from("# mf LFS GC list\n# complete: true\n# started: 2026-01-01T00:00:00Z\n# finished: 2026-01-01T00:01:00Z\n");
        out.push_str(&format!("# would remove: {} object(s), {} chunk(s), {} stale claim(s)\n", objects.len(), chunks.len(), claims.len()));
        for oid in objects {
            out.push_str(&format!("would delete object {oid} (1 bytes; held by r): planted\n"));
        }
        for h in chunks {
            out.push_str(&format!("would delete chunk {h} (planted)\n"));
        }
        for c in claims {
            out.push_str(&format!("would drop claim gone -> {c} (planted)\n"));
        }
        out
    }

    fn write_gc_list_raw(f: &crate::testfx::Fx, text: &str) {
        std::fs::create_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        std::fs::write(f.forge.root.dir.join(GC_LIST_FILE), text).unwrap();
    }

    #[test]
    fn a_list_pass_marks_referenced_objects_seen_so_a_later_delete_pass_keeps_the_grace() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("referenced while listing, then the ref goes\n");
        let oid = upload(&l, "r", &body);
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/live", &sha);
        set_added(&f, &oid, &old_at());
        // A dry run writes nothing (seen stays NULL).
        assert!(l.gc_at(later(15), true).unwrap().objects.is_empty());
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(text(&c, &format!("SELECT COALESCE(seen, 'NULL') FROM lfs_objects WHERE oid = '{oid}'")), ["NULL"]);
        drop(c);
        // The list pass marks the referenced object seen (30 days after its upload).
        l.gc_at(later(15), false).unwrap();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let seen: String = c.query_row("SELECT seen FROM lfs_objects WHERE oid = ?1", [&oid], |r| r.get(0)).unwrap();
        assert_ne!(seen, old_at());
        drop(c);
        del_ref(&f, "r", "refs/heads/live");
        // A delete pass one day later keeps it: the grace runs from the list pass's seen, not the old upload.
        let mut del_cfg = cfg.clone();
        del_cfg.gc = GcMode::Delete;
        write_config(&f, &del_cfg);
        let l2 = Lfs::new(del_cfg.clone(), Client::new(del_cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let report = l2.gc_at(later(16), false).unwrap();
        assert!(report.objects.is_empty(), "the list pass's seen protects the object: {}", report.text());
        assert!(has_manifest(&s3, &oid) && has_chunk(&s3, &oid) && l2.held("r", &oid).unwrap().is_some());
    }

    #[test]
    fn the_second_way_check_names_a_referenced_object_with_no_manifest_and_counts_its_chunk_overlap() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("referenced object whose manifest is missing\n");
        let oid = upload(&l, "r", &body);
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/live", &sha);
        // Drop its record, manifest and cache, leaving only its chunk (as a failed delete would).
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::lfs_forget_claim(&c, "r", &oid).unwrap();
        drop(c);
        assert!(s3.objects.lock().unwrap().remove(&format!("mf/lfs/manifests/{oid}")).is_some());
        std::fs::remove_file(l.cache_path(&oid)).unwrap();
        let report = l.gc_at(later(15), false).unwrap();
        assert!(report.chunks.iter().any(|ch| ch.hash == oid), "the list says it would delete chunk X: {}", report.text());
        let list = std::fs::read_to_string(f.forge.root.dir.join(GC_LIST_FILE)).unwrap();
        assert!(list.contains(&format!("would delete chunk {oid}")), "{list}");
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean(), "{}", chk.text());
        assert_eq!(chk.missing_manifests, vec![oid.clone()], "{}", chk.text());
        assert_eq!(chk.chunk_overlap, vec![oid.clone()], "a listed chunk hash equal to a referenced oid is overlap: {}", chk.text());
        let t = chk.text();
        assert!(t.contains(&format!("missing manifest: {oid}")) && t.contains(&format!("overlap chunk: {oid}")), "{t}");
        assert!(t.contains("result: NOT clean:"), "{t}");
        let result = std::fs::read_to_string(f.forge.root.dir.join(GC_CHECK_FILE)).unwrap();
        assert!(result.lines().last().unwrap().starts_with("result: NOT clean:") && result.contains(&oid), "{result}");
        assert!(status_pass(&f.forge.root).unwrap().unwrap().text().contains("gc check: result: NOT clean:"));
    }

    #[test]
    fn the_second_way_check_counts_a_listed_chunk_whose_hash_is_a_referenced_oid() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("referenced with a manifest that names no chunk\n");
        let oid = upload(&l, "r", &body);
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/live", &sha);
        // A manifest exists for X (but names no chunks), and no record holds X: the pass lists
        // chunk X as unnamed.
        let empty = serde_json::to_vec(&Manifest { oid: oid.clone(), size: body.len() as u64, chunks: vec![], inline: None }).unwrap();
        s3.objects.lock().unwrap().insert(format!("mf/lfs/manifests/{oid}"), empty);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::lfs_forget_claim(&c, "r", &oid).unwrap();
        drop(c);
        let report = l.gc_at(later(15), false).unwrap();
        assert!(report.chunks.iter().any(|ch| ch.hash == oid), "{}", report.text());
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean(), "chunk hash equal to a referenced oid is overlap: {}", chk.text());
        assert!(chk.missing_manifests.is_empty(), "{}", chk.text());
        assert_eq!(chk.chunk_overlap, vec![oid.clone()], "{}", chk.text());
    }

    #[test]
    fn the_second_way_check_finds_pointers_in_old_commits_tags_archived_refs_trees_and_blobs() {
        use std::io::Write as _;
        use std::process::Stdio;
        let check_planted = |f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3, oid: &str| {
            let mut l = lfs_in_gc(f, s3, GcMode::List);
            l.cache = 1 << 20;
            write_gc_list_raw(f, &planted_gc_list(f, &[], &[oid], &[]));
            let chk = gc_check(&f.forge.root).unwrap();
            assert!(!chk.clean(), "{}", chk.text());
            assert!(chk.chunk_overlap.contains(&oid.to_string()), "pointer named only where the tip scan would miss it: {}", chk.text());
        };

        // Only an old commit names it: main's tip removed the pointer.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("named only by an old commit\n");
        let oid = upload(&l, "r", &body);
        let old = pointer_commit(&f, &body);
        f.git(&["checkout", "-q", "-B", "main", &old]);
        f.git(&["rm", "-q", "ptr.bin"]);
        f.git(&["commit", "-q", "-m", "remove pointer"]);
        std::fs::write(f.d.path().join("w/after.txt"), "a later commit\n").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "after the removal"]);
        f.publish("main");
        check_planted(&f, &s3, &oid);

        // Only a tag names it.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("named only by a tag\n");
        let oid = upload(&l, "r", &body);
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/tags/v1", &sha);
        check_planted(&f, &s3, &oid);

        // Only refs/mf/archived/* names it.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("named only by an archived ref\n");
        let oid = upload(&l, "r", &body);
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/mf/archived/agent/old/x", &sha);
        check_planted(&f, &s3, &oid);

        // A ref pointing directly at a blob, and one pointing directly at a tree, name it too.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("named by a blob and tree ref\n");
        let oid = upload(&l, "r", &body);
        let mut c = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["hash-object", "-w", "--stdin"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all(&pointer(&body)).unwrap();
        let blob = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string();
        let mut c = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["mktree"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all(format!("100644 blob {blob}\tptr.bin\n").as_bytes()).unwrap();
        let tree = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string();
        let up = |r: &str, o: &str| {
            let st = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", r, o]).status().unwrap();
            assert!(st.success());
        };
        up("refs/mf/blobref", &blob);
        check_planted(&f, &s3, &oid);
        // The tree ref names the same pointer on its own, without the blob ref.
        let st = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "-d", "refs/mf/blobref"]).status().unwrap();
        assert!(st.success());
        up("refs/mf/treeref", &tree);
        check_planted(&f, &s3, &oid);
    }

    #[test]
    fn the_second_way_check_finds_a_pointer_only_in_a_merge_commit() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("named only by a merge commit\n");
        let oid = upload(&l, "r", &body);
        f.git(&["checkout", "-q", "-B", "side1", "main"]);
        std::fs::write(f.d.path().join("w/side1.txt"), "a side commit\n").unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "side"]);
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-commit", "--no-ff", "side1"]);
        std::fs::write(f.d.path().join("w/ptr.bin"), pointer(&body)).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "a pointer added only by the merge"]);
        f.publish("main");
        write_gc_list_raw(&f, &planted_gc_list(&f, &[], &[&oid], &[]));
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.chunk_overlap.contains(&oid), "the merge commit's tree names the pointer: {}", chk.text());
    }

    #[test]
    fn the_second_way_check_skips_blobs_over_the_grep_size_bound() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("pointer text buried in a large plain blob\n");
        let oid = upload(&l, "r", &body);
        let mut big = pointer(&body);
        while big.len() <= CHECK_GREP_BLOB_MAX as usize {
            big.extend_from_slice(b"plain plain text, not a pointer, padding the blob\n");
        }
        f.git(&["checkout", "-q", "-B", "main", "main"]);
        std::fs::write(f.d.path().join("w/big.bin"), &big).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "a large plain blob"]);
        f.publish("main");
        write_gc_list_raw(&f, &planted_gc_list(&f, &[], &[&oid], &[]));
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(chk.clean(), "a blob over the grep bound is not grepped: {}", chk.text());
        assert_eq!((chk.referenced_objects, chk.chunk_overlap.len()), (0, 0), "{}", chk.text());
    }

    #[test]
    fn the_second_way_check_reads_every_grep_batch() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("named in a later grep batch\n");
        let oid = upload(&l, "r", &body);
        let hash = |data: &[u8]| -> String {
            use std::io::Write as _;
            use std::process::Stdio;
            let mut c = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["hash-object", "--stdin"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            c.stdin.take().unwrap().write_all(data).unwrap();
            String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
        };
        let ptr = pointer(&body);
        let ptr_blob = hash(&ptr);
        let mut other = String::new();
        for i in 0..10_000 {
            let cand = format!("not a pointer {i}\n");
            if hash(cand.as_bytes()) < ptr_blob {
                other = cand;
                break;
            }
        }
        assert!(!other.is_empty(), "found a non-pointer blob sorting before the pointer blob");
        f.git(&["checkout", "-q", "-B", "main", "main"]);
        std::fs::write(f.d.path().join("w/other.txt"), &other).unwrap();
        std::fs::write(f.d.path().join("w/ptr.bin"), &ptr).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "two blobs, pointer last"]);
        f.publish("main");
        write_gc_list_raw(&f, &planted_gc_list(&f, &[], &[&oid], &[]));
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.chunk_overlap.contains(&oid), "the pointer blob is in a later grep batch than the first: {}", chk.text());
    }

    #[test]
    fn the_second_way_check_is_not_fooled_by_git_grep_display_config() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("named under noisy git grep config\n");
        let oid = upload(&l, "r", &body);
        let sha = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/live", &sha);
        for (k, v) in [("grep.lineNumber", "true"), ("grep.column", "true"), ("color.ui", "always")] {
            let st = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["config", k, v]).status().unwrap();
            assert!(st.success());
        }
        write_gc_list_raw(&f, &planted_gc_list(&f, &[], &[&oid], &[]));
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.chunk_overlap.contains(&oid), "git grep output is parsed whatever the display config: {}", chk.text());
        assert!(chk.problems.is_empty(), "the configured output is not a problem: {}", chk.text());
    }

    #[test]
    fn the_second_way_check_ignores_replace_refs() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("named by the real commit, hidden by a replace ref\n");
        let oid = upload(&l, "r", &body);
        let real = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &real);
        // A commit with no pointer, and refs/replace/<real> pointing at it: if replacements were
        // applied, git would show the replacement's tree and miss the pointer.
        let replacement = f.commit_file("other", Some("main"), "replacement.txt", "no pointer here\n");
        let st = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", &format!("refs/replace/{real}"), &replacement]).status().unwrap();
        assert!(st.success());
        write_gc_list_raw(&f, &planted_gc_list(&f, &[], &[&oid], &[]));
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.chunk_overlap.contains(&oid), "replacement objects are not applied: {}", chk.text());
    }

    #[test]
    fn the_second_way_check_refuses_wrong_lists_no_repo_and_failed_git() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs_in_gc(&f, &s3, GcMode::List);
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean(), "no list yet is not clean: {}", chk.text());

        // The pass's own unedited list matches its counts and is clean.
        let body = large("old, unreferenced, for the list\n");
        let oid = upload(&l, "r", &body);
        set_added(&f, &oid, &old_at());
        l.gc_at(later(15), false).unwrap();
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(chk.clean(), "{}", chk.text());

        // A list cut short: header says one chunk, the chunk line is gone.
        let good = std::fs::read_to_string(f.forge.root.dir.join(GC_LIST_FILE)).unwrap();
        let cut: String = good.lines().filter(|line| !line.starts_with("would delete chunk ")).collect::<Vec<_>>().join("\n") + "\n";
        write_gc_list_raw(&f, &cut);
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.problems.iter().any(|p| p.contains("do not match its header")), "{}", chk.text());

        // An unknown non-comment line is refused even with matching counts.
        let unknown = format!("{good}surprise line\n");
        write_gc_list_raw(&f, &unknown);
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.problems.iter().any(|p| p.contains("unknown line")), "{}", chk.text());

        // Empty list is valid; no repository found is never clean.
        write_gc_list_raw(&f, &planted_gc_list(&f, &[], &[], &[]));
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(chk.clean(), "a complete empty list with the repo present checks clean: {}", chk.text());
        let repos = f.forge.root.dir.join("repos");
        let moved = f.d.path().join("repos-moved");
        std::fs::rename(&repos, &moved).unwrap();
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.text().contains("no repository found"), "{}", chk.text());
        std::fs::rename(&moved, &repos).unwrap();

        // A failed git call is never clean: a directory under repos/ that is not a repository.
        let bad = repos.join("bad.git");
        std::fs::create_dir_all(&bad).unwrap();
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.problems.iter().any(|p| p.contains("git for-each-ref")), "{}", chk.text());
        std::fs::remove_dir_all(&bad).unwrap();

        // A repo entry the check cannot read is a problem, never skipped.
        let link = repos.join("missing.git");
        std::os::unix::fs::symlink(f.d.path().join("nowhere"), &link).unwrap();
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.problems.iter().any(|p| p.contains("missing.git")), "{}", chk.text());
        std::fs::remove_file(&link).unwrap();

        // A broken ref that for-each-ref only warns about is a problem.
        let broken = repos.join("r.git/refs/heads/broken");
        std::fs::write(&broken, "").unwrap();
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.problems.iter().any(|p| p.contains("ignoring broken ref")), "{}", chk.text());
        std::fs::remove_file(&broken).unwrap();

        // A ref'd history with a missing blob is a failed check, never clean.
        use std::io::Write as _;
        use std::process::Stdio;
        let missing = "ab".repeat(20);
        let mut c = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["mktree", "--missing"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all(format!("100644 blob {missing}\tmissing.bin\n").as_bytes()).unwrap();
        let tree = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string();
        let c = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["commit-tree", &tree, "-m", "missing blob"]).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        assert!(c.status.success(), "{}", String::from_utf8_lossy(&c.stderr));
        let bad_commit = String::from_utf8(c.stdout).unwrap().trim().to_string();
        let st = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "refs/mf/broken", &bad_commit]).status().unwrap();
        assert!(st.success());
        let chk = gc_check(&f.forge.root).unwrap();
        assert!(!chk.clean() && chk.problems.iter().any(|p| p.contains(&missing) || p.contains("cannot size")), "{}", chk.text());
        assert!(chk.text().contains("result: NOT clean:") && chk.text().contains("missing"), "{}", chk.text());
        let st = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "-d", "refs/mf/broken"]).status().unwrap();
        assert!(st.success());
    }

    #[test]
    fn a_list_pass_marks_list_and_status_incomplete_mid_pass_and_removes_old_results() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_in_gc(&f, &s3, GcMode::List).cfg;
        write_config(&f, &cfg);
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let body = large("listed while checking the running pass\n");
        let oid = upload(&l, "r", &body);
        set_added(&f, &oid, &old_at());
        let root = f.forge.root.dir.clone();
        let root2 = root.clone();
        let seen = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen2 = seen.clone();
        during_pass(
            move |step| {
                if *step == Step::ReadingManifests {
                    let list = std::fs::read_to_string(root2.join(GC_LIST_FILE)).unwrap();
                    assert!(list.contains("# complete: false") && list.contains("the pass is running or was stopped before it finished"), "{list}");
                    let c = crate::store::open(&root2).unwrap();
                    let g = crate::store::lfs_gc_last(&c).unwrap().unwrap();
                    assert!(!g.complete && g.list_only && g.error.as_deref().is_some_and(|e| e.contains("running or was stopped")), "{g:?}");
                    assert!(!root2.join(GC_CHECK_FILE).exists(), "the new list pass removed the old check result first");
                    seen2.set(true);
                }
            },
            || {
                write_gc_list_raw(&f, &planted_gc_list(&f, &[], &[&oid], &[]));
                std::fs::write(root.join(GC_CHECK_FILE), "result: clean\n").unwrap();
                l.gc_at(later(15), false).unwrap()
            },
        );
        assert!(seen.get(), "the mid-pass hook ran");
        let list = std::fs::read_to_string(root.join(GC_LIST_FILE)).unwrap();
        assert!(list.contains("# complete: true") && list.contains(&oid), "{list}");

        // If the placeholder cannot be written, the old complete list and result are already gone
        // and the status row is unfinished, and the pass fails.
        write_gc_list_raw(&f, &planted_gc_list(&f, &[], &[&oid], &[]));
        std::fs::write(root.join(GC_CHECK_FILE), "result: clean\n").unwrap();
        let part = root.join("lfs/gc-list.txt.part");
        std::fs::create_dir_all(&part).unwrap();
        let e = l.gc_at(later(15), false).unwrap_err();
        assert!(format!("{e:#}").contains("gc-list.txt.part"), "{e:#}");
        assert!(!root.join(GC_LIST_FILE).exists(), "the old complete list was removed before the failed write");
        assert!(!root.join(GC_CHECK_FILE).exists(), "the old check result was removed too");
        let c = crate::store::open(&root).unwrap();
        let g = crate::store::lfs_gc_last(&c).unwrap().unwrap();
        assert!(!g.complete && g.list_only && g.error.as_deref().is_some_and(|e| e.contains("running or was stopped")), "{g:?}");
        std::fs::remove_dir_all(&part).unwrap();
    }

    #[test]
    fn maintenance_runs_a_list_pass_without_the_second_way_check() {
        // mf-mj7p: the scheduled list pass no longer runs the check (mf-8zv8 gives it a memory
        // bound); the manual command still runs it.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs_in_gc(&f, &s3, GcMode::List);
        write_config(&f, &l.cfg);
        let body = large("old and unreferenced, listed by maintenance\n");
        let oid = upload(&l, "r", &body);
        set_added(&f, &oid, &old_at());
        trust_the_clock(&f);
        let said = crate::maintenance::run_once(&f.forge.root, &crate::maintenance::MaintenanceConfig { every_hours: 24, prune_hours: None, prune_days: Some(0) }).unwrap();
        assert!(said.contains("lfs: list only: would remove"), "{said}");
        let list = std::fs::read_to_string(f.forge.root.dir.join(GC_LIST_FILE)).unwrap();
        assert!(list.contains("# complete: true") && list.contains(&oid), "{list}");
        assert!(!f.forge.root.dir.join(GC_CHECK_FILE).exists(), "the scheduled list pass did not run the check");
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        assert!(st.last_gc_check.is_none(), "{:?}", st.last_gc_check);
        assert!(st.text().contains("gc check: never"), "{}", st.text());

        // The manual command still works and writes the result.
        let c = gc_check(&f.forge.root).unwrap();
        assert!(c.clean(), "{}", c.text());
        let result = std::fs::read_to_string(f.forge.root.dir.join(GC_CHECK_FILE)).unwrap();
        assert_eq!(result.lines().last(), Some("result: clean"), "{result}");
        assert!(result.contains("list started:") && result.contains("list finished:"), "{result}");
        assert!(result.contains("check started:") && result.contains("check finished:"), "{result}");
        assert!(result.contains("repos: 1") && result.contains("refs searched:") && result.contains("commits searched:"), "{result}");
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        assert!(st.last_gc_check.as_deref().is_some_and(|l| l.starts_with("result: clean") && l.contains("gc-list.txt")), "{:?}", st.last_gc_check);
        assert!(st.text().contains("gc check: result: clean") && st.text().contains("gc-list.txt"), "{}", st.text());
    }

    #[test]
    fn status_says_the_cache_against_its_cap_the_stores_totals_and_the_last_gc() {
        // mf-1l2.5: what the cache holds against the cap it must stay under, what the store holds
        // (one object once, from mf.db's records, not a listing), and the last GC pass's outcome.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_cfg(&f, &s3);
        write_config(&f, &cfg);
        let l = lfs(&f, &s3, 1 << 20);
        let one = large("one object, held by one repo\n");
        let shared = large("the object both repos hold\n");
        let one_oid = upload(&l, "r", &one);
        upload(&l, "r", &shared);
        f.forge.repo_create(&f.owner, "other").unwrap();
        upload(&l, "other", &shared);
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        assert_eq!((st.store.objects, st.store.bytes), (2, (one.len() + shared.len()) as u64), "an object two repos hold is one object in the store: {}", st.text());
        assert_eq!((st.cache.objects, st.cache.bytes, st.cache.cap), (2, (one.len() + shared.len()) as u64, cfg.cache_gb << 30), "{}", st.text());
        assert_eq!(st.last_gc, None);
        assert!(st.text().contains("last gc: never"), "{}", st.text());
        // A `.part` is a cache_put that crashed; make_room leaves it out of the cap's count, so the
        // status does too.
        std::fs::write(l.cache_path(&one_oid).with_extension("part"), b"half an object").unwrap();
        assert_eq!(status_pass(&f.forge.root).unwrap().unwrap().cache.bytes, (one.len() + shared.len()) as u64);
        // The store's totals are mf.db's, so status answers with the store unreachable. (A port
        // nothing listens on: a listing would fail rather than this quietly using the records.)
        let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = live.local_addr().unwrap().port();
        drop(live);
        let mut down = cfg.clone();
        down.s3.endpoint = format!("http://127.0.0.1:{port}");
        write_config(&f, &down);
        assert_eq!(status_pass(&f.forge.root).unwrap().unwrap().store, st.store, "the store was not asked");
        write_config(&f, &cfg);
        // A dry run removes nothing and is not the last pass status reports.
        assert!(l.gc_at(later(15), true).unwrap().dry_run);
        assert_eq!(status_pass(&f.forge.root).unwrap().unwrap().last_gc, None);
        // A real pass records when it ran and what it removed; the totals follow it.
        let before = chrono::Utc::now() - chrono::Duration::seconds(1);
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.len(), 2, "{}", r.text());
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        let g = st.last_gc.clone().expect("the pass was recorded");
        assert_eq!((g.objects, g.chunks, g.claims, g.grace_days), (2, 2, 0, cfg.gc_grace_days), "{}", st.text());
        assert!(chrono::DateTime::parse_from_rfc3339(&g.at).unwrap() >= before, "when it ran: {}", g.at);
        assert_eq!((st.store.objects, st.store.bytes, st.cache.objects, st.cache.bytes), (0, 0, 0, 0), "it removed what the pass recorded: {}", st.text());
        assert!(st.text().contains("last gc: ") && st.text().contains("removed 2 object(s)"), "{}", st.text());
    }

    #[test]
    fn a_few_uploads_leave_a_summary_with_every_step_and_their_puts() {
        // mf-1l2.10: the last uploads' time split, so the next bottleneck is measured, not guessed.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        for i in 0..3 {
            // One large object (a chunk PUT and a manifest PUT) and two small ones (inlined in
            // their manifests): the summary counts both forms' PUTs (mf-1l2.13).
            let body = if i == 0 { large("object for the summary\n") } else { format!("object {i} for the summary\n").repeat(20).into_bytes() };
            upload(&l, "r", &body);
        }
        let u = status_pass(&f.forge.root).unwrap().unwrap().uploads.expect("three uploads were measured");
        assert_eq!((u.uploads, u.chunk_puts, u.manifest_puts), (3, 1, 3), "each upload is counted, with its chunk PUTs and its manifest PUT: the large one has both, the small ones only a manifest");
        // Every step has a median and a p90 over the window, and each reads as a time a local store
        // and tiny bodies could take: not a missing value, and not a minute for one small object.
        for (name, s) in [
            ("read+hash", u.read_hash),
            ("compress", u.compress),
            ("chunk PUT", u.chunk_put),
            ("manifest PUT", u.manifest_put),
            ("lock", u.lock),
            ("record", u.record),
            ("cache", u.cache),
        ] {
            assert!(s.median_ms <= s.p90_ms, "{name}: the p90 is at or past the median: {s:?}");
            assert!(s.p90_ms < 60_000, "{name}: a fake store and tiny bodies take milliseconds: {s:?}");
        }
    }

    #[test]
    fn the_upload_summary_line_goes_out_at_the_hundredth_upload_and_not_before() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let root = f.forge.root.dir.clone();
        print_on_count_only(&root);
        let body = |i: usize| format!("summary threshold object {i}\n").repeat(8).into_bytes();
        for i in 0..99 {
            upload(&l, "r", &body(i));
        }
        assert!(printed_upload_lines(&root).is_empty(), "no line before the threshold: {:?}", printed_upload_lines(&root));
        upload(&l, "r", &body(99));
        let lines = printed_upload_lines(&root);
        assert_eq!(lines.len(), 1, "one line at the hundredth upload: {lines:?}");
        let line = &lines[0];
        assert!(line.starts_with("mf lfs: last 100 uploads: "), "{line}");
        for step in ["read+hash", "compress", "chunk PUT", "manifest PUT", "lock", "record", "cache"] {
            assert!(line.contains(&format!("{step} ")), "{step} is in the line: {line}");
        }
        assert!(line.ends_with("(medians and p90)"), "{line}");
        // The count starts again at that line: the next upload is not another line.
        upload(&l, "r", &body(100));
        assert_eq!(printed_upload_lines(&root).len(), 1, "not every upload prints");
    }

    #[test]
    fn lfs_status_shows_the_upload_summary() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        upload(&l, "r", b"one upload for status\n");
        upload(&l, "r", b"a second upload for status\n");
        let st = status_pass(&f.forge.root).unwrap().unwrap();
        let text = st.text();
        assert!(text.contains("uploads: last 2 upload(s), 0 chunk PUT(s), 2 manifest PUT(s)"), "both small objects are one manifest PUT each: {text}");
        for step in ["read+hash", "compress", "chunk PUT", "manifest PUT", "lock", "record", "cache"] {
            assert!(text.contains(&format!("  {step}: ")) && text.contains(" ms median, ") && text.contains(" ms p90"), "{step} in status: {text}");
        }
        assert_eq!(st.uploads.expect("status carries the summary").uploads, 2);
    }

    #[test]
    fn status_in_another_process_reads_the_last_upload_summary_announced() {
        // `mf lfs status` is a process of its own, so it cannot see the server's window. It shows
        // the summary the server recorded in mf.db when it wrote the line (mf-1l2.10).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        let root = f.forge.root.dir.clone();
        print_on_count_only(&root);
        for i in 0..100 {
            upload(&l, "r", format!("object {i} announced once\n").as_bytes());
        }
        let live = status_pass(&f.forge.root).unwrap().unwrap().uploads.expect("the server measured its uploads");
        assert_eq!(live.uploads, 100);
        forget_uploads(&root);
        let other = status_pass(&f.forge.root).unwrap().unwrap().uploads.expect("the announced summary is in mf.db");
        assert_eq!(other, live, "the numbers the line last said");
    }

    #[test]
    fn the_lfs_download_command_writes_a_repos_object_from_an_empty_cache() {
        // The check a restore makes (mf-1l2.5): the bytes come from the store, the cache refills,
        // and a repo that does not hold the oid gets nothing.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"an object a restore check downloads\n".repeat(200);
        let oid = upload(&l, "r", &body);
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        let out = f.d.path().join("got/one-object.bin");
        let n = download_to(&f.forge.root, "r", &oid, &out).unwrap();
        assert_eq!((n, sha(&std::fs::read(&out).unwrap())), (body.len() as u64, oid.clone()));
        assert_eq!(sha(&std::fs::read(l.cache_path(&oid)).unwrap()), oid, "the cache refilled");
        f.forge.repo_create(&f.owner, "other").unwrap();
        let elsewhere = f.d.path().join("got/not-mine.bin");
        let e = download_to(&f.forge.root, "other", &oid, &elsewhere).unwrap_err();
        assert!(format!("{e:#}").contains("holds no LFS object"), "{e:#}");
        assert!(!elsewhere.exists(), "nothing written for an object the repo does not hold");
    }

    /// A stand-in mf for deploy/backup.sh and restore.sh: the tarball's mf.db is a copy here, and
    /// the hooks a restore installs are not used (this test never pushes).
    fn stand_in_mf_exe(f: &crate::testfx::Fx) -> PathBuf {
        let p = f.d.path().join("stand-in/mf");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "#!/bin/sh\n# db snapshot --root ROOT DEST: what mf db snapshot writes\n[ \"$1\" = db ] && cp \"$4/mf.db\" \"$5\"\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn deploy_script(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy").join(name)
    }

    #[test]
    fn a_restore_brings_back_a_repo_whose_lfs_objects_download_from_the_same_store() {
        // mf-1l2.5's acceptance: the tarball carries the repo and mf.db's LFS records, not the
        // objects (the store is canonical), and the restored root downloads them with an empty
        // cache from the same bucket.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let cfg = lfs_cfg(&f, &s3);
        write_config(&f, &cfg);
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"the object a restored repo needs\n".repeat(500);
        let oid = upload(&l, "r", &body);
        let commit = pointer_commit(&f, &body);
        put_ref(&f, "r", "refs/heads/main", &commit);
        let bin = stand_in_mf_exe(&f);
        let backups = f.d.path().join("backups");
        let out = std::process::Command::new("sh")
            .arg(deploy_script("backup.sh"))
            .env("MF_ROOT", &f.forge.root.dir)
            .env("MF", &bin)
            .env("MF_BACKUP_DIR", &backups)
            .env("MF_BACKUP_FORMAT", "gzip")
            .env_remove("MF_BACKUP_DEST")
            .output()
            .unwrap();
        assert!(out.status.success(), "backup.sh: {}", String::from_utf8_lossy(&out.stderr));
        let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
        let names = String::from_utf8(std::process::Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
        assert!(names.lines().any(|n| n.ends_with("/mf.db")), "the LFS records are in it with mf.db: {names}");
        assert!(names.lines().any(|n| n.ends_with("/repos/r.bundle")), "{names}");
        assert!(!names.lines().any(|n| n.contains("/lfs")), "neither an object nor the cache is in it: {names}");
        let restored = f.d.path().join("restored");
        let out = std::process::Command::new("sh").arg(deploy_script("restore.sh")).arg("--unverified").arg(&tarball).arg(&restored).env("MF_BIN", &bin).output().unwrap();
        assert!(out.status.success(), "restore.sh: {}", String::from_utf8_lossy(&out.stderr));
        let l2 = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), restored.clone());
        assert!(!l2.cache_path(&oid).exists(), "the restored root's cache is empty");
        let (mut file, size) = l2.download("r", &oid).unwrap();
        let mut got = vec![];
        file.read_to_end(&mut got).unwrap();
        assert_eq!((size, sha(&got)), (body.len() as u64, oid.clone()), "from the store, checked against its oid");
        assert_eq!(sha(&std::fs::read(l2.cache_path(&oid)).unwrap()), oid, "the cache refilled from the store");
        // And the restored repo still holds the pointer at main, so a clone gets the repo too.
        let head = std::process::Command::new("git").arg("--git-dir").arg(restored.join("repos/r.git")).args(["rev-parse", "refs/heads/main"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), commit);
    }

    #[test]
    fn an_upload_is_in_the_store_before_it_is_answered_and_again_sends_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("hello lfs\n");
        let oid = upload(&l, "r", &body);
        // The store holds the object's chunk and manifest, and mf.db records it for the repo.
        let o = s3.objects.lock().unwrap();
        assert!(o.contains_key(&format!("mf/{}", chunk_key(&oid))), "{:?}", o.keys().collect::<Vec<_>>());
        let m: Manifest = serde_json::from_slice(&o[&format!("mf/lfs/manifests/{oid}")]).unwrap();
        assert_eq!(m, Manifest { oid: oid.clone(), size: body.len() as u64, chunks: vec![Chunk { hash: oid.clone(), size: body.len() as u64, zstd: true }], inline: None });
        drop(o);
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64));
        assert_eq!(std::fs::read(l.cache_path(&oid)).unwrap(), body, "cached too");
        // A second upload of the same object sends the store nothing more.
        let puts = s3.puts.load(Ordering::SeqCst);
        upload(&l, "r", &body);
        assert_eq!(s3.puts.load(Ordering::SeqCst), puts, "no further PUT to the store");
    }

    #[test]
    fn a_small_object_is_one_put_carried_in_its_manifest() {
        // mf-1l2.13: a chunk PUT and a manifest PUT for every object doubled the store's requests
        // for the many small files of a reference archive (JSON, XML, thumbnails). An object at or
        // under the `[lfs] inline_max_kb` cap carries its bytes in its manifest, so it is one PUT;
        // a reader and a GC pass take either form.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"a small file of a reference archive\n".repeat(30);
        assert!(body.len() as u64 <= (INLINE_MAX_KB << 10));
        let oid = upload(&l, "r", &body);
        assert_eq!(s3.puts.load(Ordering::SeqCst), 1, "one PUT: its manifest, carrying the object");
        let o = s3.objects.lock().unwrap();
        assert!(!o.contains_key(&format!("mf/{}", chunk_key(&oid))), "no chunk: {:?}", o.keys().collect::<Vec<_>>());
        let m: Manifest = serde_json::from_slice(&o[&format!("mf/lfs/manifests/{oid}")]).unwrap();
        assert!(m.chunks.is_empty(), "no chunk named: {m:?}");
        assert_eq!(m.inline.as_ref().map(|i| i.zstd), Some(true), "its bytes are zstd in the manifest: {m:?}");
        drop(o);
        // A reader rebuilds it from the store alone: the cache emptied first.
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        let (mut file, size) = l.download("r", &oid).unwrap();
        let mut got = vec![];
        file.read_to_end(&mut got).unwrap();
        assert_eq!((size, got), (body.len() as u64, body.clone()), "the object rebuilt from its manifest");
        // A GC pass on an object no ref reaches removes the manifest, and there is no chunk to sweep.
        let r = l.gc_at(later(15), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [oid.as_str()], "{}", r.text());
        assert!(r.chunks.is_empty(), "no chunk to remove: {}", r.text());
        assert!(!has_manifest(&s3, &oid), "the manifest went");
        assert_eq!(l.held("r", &oid).unwrap(), None);
    }

    #[test]
    fn the_inline_cap_is_off_unless_the_config_turns_it_on_and_a_reader_takes_both_forms() {
        // mf-1l2.13's review: a build that reads inline manifests must be safe to deploy before any
        // is written, since a rollback to a build without the reader would find every small object
        // held but unservable. So the writer is off unless mf.toml's [lfs] says otherwise (0, the
        // default); a build with it off writes the chunk form as before, and a reader here takes
        // both forms from one store.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let mut cfg = lfs_cfg(&f, &s3);
        cfg.inline_max_kb = 0;
        // mf.toml with no inline_max_kb at all: the field is absent, and the default is off.
        std::fs::write(
            &f.forge.root.config,
            format!(
                "[lfs]\ncache_gb = 1\nmax_object_mb = 8\n[lfs.s3]\nendpoint = \"{}\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"mf/\"\naccess_key_id = \"k\"\nsecret_file = \"{}\"\n",
                s3.url,
                cfg.s3.secret_file.display()
            ),
        )
        .unwrap();
        assert_eq!(LfsConfig::load(&f.forge.root).unwrap().unwrap().inline_max_kb, 0, "no [lfs] inline_max_kb: off");
        let off = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let small = b"a small object while the switch is off\n".repeat(20);
        let chunked = upload(&off, "r", &small);
        assert!(has_chunk(&s3, &chunked), "off: the chunk form, as any build before this wrote");
        // On, the same size of object is one PUT in its manifest; both forms read back.
        cfg.inline_max_kb = INLINE_MAX_KB;
        let l = Lfs::new(cfg.clone(), Client::new(cfg.s3.clone()).unwrap(), f.forge.root.dir.clone());
        let small2 = b"a small object once the switch is on\n".repeat(20);
        let inlined = upload(&l, "r", &small2);
        let m: Manifest = serde_json::from_slice(&s3.objects.lock().unwrap()[&format!("mf/lfs/manifests/{inlined}")]).unwrap();
        assert!(m.inline.is_some() && m.chunks.is_empty(), "on: one PUT, its manifest carrying it: {m:?}");
        for (oid, body) in [(&chunked, &small), (&inlined, &small2)] {
            std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
            let (mut file, size) = l.download("r", oid).unwrap();
            let mut got = vec![];
            file.read_to_end(&mut got).unwrap();
            assert_eq!((size as usize, &got), (body.len(), body), "the reader takes a chunk manifest and an inline one");
        }
    }

    #[test]
    fn a_manifests_inline_bytes_are_checked_against_the_oid() {
        // The inline form is verified as the chunk form is: a manifest whose bytes don't hash to
        // its oid serves nothing (a store that lost or corrupted it).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"checked inline bytes\n".repeat(20);
        let oid = upload(&l, "r", &body);
        {
            let mut o = s3.objects.lock().unwrap();
            let key = format!("mf/lfs/manifests/{oid}");
            let mut m: Manifest = serde_json::from_slice(&o[&key]).unwrap();
            let mut wrong = body.clone();
            wrong[0] = b'X';
            m.inline = Some(Inline { bytes: base64::engine::general_purpose::STANDARD.encode(zstd::stream::encode_all(&wrong[..], 3).unwrap()), zstd: true });
            o.insert(key, serde_json::to_vec(&m).unwrap());
        }
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        let e = l.download("r", &oid).unwrap_err();
        assert!(format!("{e:?}").contains("store's manifest") && format!("{e:?}").contains("with sha256"), "the oid check refuses it: {e:?}");
        assert!(!l.cache_path(&oid).exists(), "nothing cached from a body that isn't the object");
    }

    #[test]
    fn an_upload_the_store_refuses_is_not_recorded_or_cached() {
        // The store is canonical: an upload mf can't put there is not answered as kept.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        s3.fail_puts.store(true, Ordering::SeqCst);
        let body = b"not kept".to_vec();
        let oid = sha(&body);
        let e = l.upload("r", &oid, body.len() as u64, &mut Cursor::new(&body)).unwrap_err();
        assert!(format!("{e:?}").contains("putting"), "{e:?}");
        assert_eq!(l.held("r", &oid).unwrap(), None);
        assert!(!l.cache_path(&oid).exists(), "nothing cached for an object the store doesn't have");
        assert!(s3.objects.lock().unwrap().is_empty());
    }

    #[test]
    fn a_wrong_size_or_hash_is_refused_and_nothing_is_kept() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"the bytes".to_vec();
        let oid = sha(&body);
        // Another object's oid: the bytes aren't what was asked for.
        let e = l.upload("r", &sha(b"other"), body.len() as u64, &mut Cursor::new(&body)).unwrap_err();
        assert!(format!("{e:?}").contains("sha256"), "{e:?}");
        // Fewer bytes than the batch named.
        let e = l.upload("r", &oid, body.len() as u64 + 5, &mut Cursor::new(&body)).unwrap_err();
        assert!(format!("{e:?}").contains("not the"), "{e:?}");
        // More than it named: refused as it streams, without reading the rest.
        let e = l.upload("r", &oid, 2, &mut Cursor::new(&body)).unwrap_err();
        assert!(format!("{e:?}").contains("longer"), "{e:?}");
        // A bad oid, and an object past max_object_mb.
        assert!(l.upload("r", "nope", 1, &mut Cursor::new(b"x")).is_err());
        let big = vec![0u8; 9 << 20];
        let e = l.upload("r", &sha(&big), big.len() as u64, &mut Cursor::new(&big)).unwrap_err();
        assert!(matches!(e, Error::TooLarge(_)), "{e:?}");
        assert_eq!(l.held("r", &oid).unwrap(), None);
        assert!(s3.objects.lock().unwrap().is_empty(), "the store kept nothing");
        assert!(!l.cache_path(&oid).exists());
    }

    #[test]
    fn a_read_token_downloads_and_never_uploads() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"shared".to_vec();
        let oid = upload(&l, "r", &body);
        let base = "http://mf.test";
        let down = serde_json::json!({ "operation": "download", "objects": [{ "oid": oid, "size": body.len() }] });
        let a = l.batch(&read_only(), "r", base, &down).unwrap();
        assert_eq!(a["transfer"], "basic");
        assert_eq!(a["objects"][0]["actions"]["download"]["href"], format!("{base}/git/r.git/info/lfs/objects/{oid}"));
        assert!(a["objects"][0]["actions"]["download"]["expires_in"].as_u64().is_some());
        // The same token may not ask to upload, and the owner's token may.
        let up = serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid, "size": body.len() }] });
        let e = l.batch(&read_only(), "r", base, &up).unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "{e:?}");
        let a = l.batch(&f.owner, "r", base, &up).unwrap();
        // Held already: no upload action (nothing to send), and the size the repo has.
        assert!(a["objects"][0]["actions"].is_null(), "{a}");
        // A new object is given a PUT back to mf, carrying the size the batch named.
        let fresh = b"fresh".to_vec();
        let a = l.batch(&f.owner, "r", base, &serde_json::json!({ "operation": "upload", "objects": [{ "oid": sha(&fresh), "size": fresh.len() }] })).unwrap();
        assert_eq!(a["objects"][0]["actions"]["upload"]["href"], format!("{base}/git/r.git/info/lfs/objects/{}?size={}", sha(&fresh), fresh.len()));
        assert_eq!(a["objects"][0]["actions"]["verify"]["href"], format!("{base}/git/r.git/info/lfs/objects/{}/verify", sha(&fresh)));
        // An object past the cap is an object-level error, not a failed batch.
        let a = l.batch(&f.owner, "r", base, &serde_json::json!({ "operation": "upload", "objects": [{ "oid": sha(&fresh), "size": 9 << 20 }] })).unwrap();
        assert_eq!(a["objects"][0]["error"]["code"], 422, "{a}");
    }

    #[test]
    fn a_repo_serves_only_the_oids_it_holds() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = b"mine".to_vec();
        let oid = upload(&l, "r", &body);
        f.forge.repo_create(&f.owner, "other").unwrap();
        // The other repo downloads nothing of r's.
        let e = l.download("other", &oid).unwrap_err();
        assert!(matches!(e, Error::NotFound(_)), "{e:?}");
        let a = l.batch(&f.owner, "other", "http://mf.test", &serde_json::json!({ "operation": "download", "objects": [{ "oid": oid, "size": body.len() }] })).unwrap();
        assert_eq!(a["objects"][0]["error"]["code"], 404, "{a}");
        // And r's own download is the bytes.
        let (mut file, size) = l.download("r", &oid).unwrap();
        assert_eq!(size, body.len() as u64);
        let mut got = Vec::new();
        file.read_to_end(&mut got).unwrap();
        assert_eq!(got, body);
        // Verify says what mf holds, and refuses a size it doesn't.
        assert!(l.verify("r", &oid, body.len() as u64).is_ok());
        assert!(l.verify("r", &oid, body.len() as u64 + 1).is_err());
        assert!(l.verify("other", &oid, body.len() as u64).is_err());
    }

    #[test]
    fn a_cache_miss_is_rebuilt_from_the_store_and_kept() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("rebuild me\n");
        let oid = upload(&l, "r", &body);
        // The whole cache gone: the object comes back from the store, checked, and is kept.
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        assert!(!l.cache_path(&oid).exists());
        let (mut file, size) = l.download("r", &oid).unwrap();
        let mut got = Vec::new();
        file.read_to_end(&mut got).unwrap();
        assert_eq!((size, got), (body.len() as u64, body.clone()));
        assert_eq!(std::fs::read(l.cache_path(&oid)).unwrap(), body, "cached again after a miss");
        // A store that lost or corrupted a chunk is refused, not served: the oid is checked.
        s3.objects.lock().unwrap().remove(&format!("mf/{}", chunk_key(&oid)));
        std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
        assert!(l.download("r", &oid).is_err());
        assert!(!l.cache_path(&oid).exists());
    }

    #[test]
    fn a_put_into_the_cache_doesnt_walk_it_unless_it_is_full() {
        // 2026-12-12: every upload walked and statted the whole cache under its lock, and 12 at
        // once waited up to 140 s each, until mf refused every request. Now the size is kept: a put
        // walks only to measure the cache once, or when it's over its cap (then to 90% of it).
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 2 << 20);
        let walks = || CACHE_WALKS.with(|n| n.get());
        let before = walks();
        for i in 0..30 {
            let mut body = format!("object {i} ").into_bytes();
            body.resize(100 << 10, b'x');
            upload(&l, "r", &body);
        }
        let used = walks() - before;
        let total: u64 = l.cache_files().unwrap().iter().filter(|(p, ..)| !is_part(p)).map(|(_, n, _)| n).sum();
        assert!(total <= l.cache, "the cache holds {total} of {}", l.cache);
        // 30 puts of 100 KiB into 2 MiB: one walk to measure, then one each time it fills (to 90%,
        // so a few), never one per put.
        assert!(used <= 6, "30 puts walked the cache {used} times");
    }

    #[test]
    fn the_cache_cap_evicts_the_least_recently_used_first() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 100);
        let bodies: Vec<Vec<u8>> = (0..3).map(|i| format!("object {i} padded to about 50 bytes ......\n").into_bytes()).collect();
        assert!(bodies.iter().all(|b| b.len() <= 100));
        let oids: Vec<String> = bodies.iter().map(|b| upload(&l, "r", b)).collect();
        let total = || -> u64 { l.cache_files().unwrap().iter().filter(|(p, _, _)| p.extension().is_none_or(|x| x != "part")).map(|(_, n, _)| n).sum() };
        // Two fit in 100 bytes; the oldest went.
        assert!(total() <= l.cache, "cache holds {} of 100 bytes", total());
        assert!(!l.cache_path(&oids[0]).exists(), "the first object made room for the third");
        assert!(l.cache_path(&oids[2]).exists());
        // Using the rest does not save it; using one does. The oldest (by when it was last used)
        // goes, which is the second: the first is gone already, and the third is younger.
        let ago = |oid: &str, secs: u64| {
            let p = l.cache_path(oid);
            let f = std::fs::File::options().write(true).open(p).unwrap();
            f.set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))).unwrap();
        };
        ago(&oids[1], 100);
        ago(&oids[2], 10);
        let fourth = upload(&l, "r", b"a fourth object, its own 50 bytes of content ....\n");
        assert!(total() <= l.cache, "cache holds {} of 100 bytes after the fourth", total());
        assert!(!l.cache_path(&oids[1]).exists(), "the least recently used went");
        assert!(l.cache_path(&oids[2]).exists() && l.cache_path(&fourth).exists());
        // A use makes an object the newest: downloading it keeps it while another goes.
        let _ = l.download("r", &oids[2]).unwrap();
        let fifth = upload(&l, "r", b"a fifth object, its own 50 bytes of content .....\n");
        assert!(total() <= l.cache);
        assert!(l.cache_path(&oids[2]).exists(), "one used a moment ago is not the first to go");
        assert!(!l.cache_path(&fourth).exists());
        assert!(l.cache_path(&fifth).exists());
    }

    #[test]
    fn zstd_and_raw_bytes_both_read_back_in_a_chunk_and_in_a_manifest() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        // Compressible (zstd wins) and incompressible (stored raw), in both forms: a large object's
        // chunk, and a small one's bytes in its manifest (mf-1l2.13).
        let mut noise = vec![];
        for inline in [false, true] {
            let n = if inline { 40_000 } else { 80_000 };
            let repeats = vec![b'a'; n];
            noise.resize(n, 0);
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut noise);
            for (body, want_zstd) in [(&repeats, true), (&noise, false)] {
                let oid = upload(&l, "r", body);
                let m: Manifest = serde_json::from_slice(&s3.objects.lock().unwrap()[&format!("mf/lfs/manifests/{oid}")]).unwrap();
                if inline {
                    let i = m.inline.as_ref().unwrap_or_else(|| panic!("a small object is carried in its manifest: {m:?}"));
                    assert!(m.chunks.is_empty(), "and names no chunk: {m:?}");
                    assert_eq!(i.zstd, want_zstd);
                    let stored = base64::engine::general_purpose::STANDARD.decode(&i.bytes).unwrap();
                    if want_zstd {
                        assert_eq!(&stored[..4], &[0x28, 0xb5, 0x2f, 0xfd], "zstd's magic, and smaller than its object ({} of {})", stored.len(), body.len());
                        assert!(stored.len() < body.len());
                    } else {
                        assert_eq!(&stored, body, "stored raw, as zstd made it no smaller");
                    }
                } else {
                    let chunk = &m.chunks[0];
                    assert_eq!(chunk.zstd, want_zstd);
                    let stored = s3.objects.lock().unwrap()[&format!("mf/{}", chunk_key(&oid))].clone();
                    if want_zstd {
                        assert_eq!(&stored[..4], &[0x28, 0xb5, 0x2f, 0xfd], "zstd's magic, and smaller than its object ({} of {})", stored.len(), body.len());
                        assert!(stored.len() < body.len());
                    } else {
                        assert_eq!(stored, *body, "stored raw, as zstd made it no smaller");
                    }
                }
                // Each reads back to its bytes, from the store (the cache emptied first).
                std::fs::remove_dir_all(f.forge.root.dir.join("lfs")).unwrap();
                let (mut file, size) = l.download("r", &oid).unwrap();
                let mut got = Vec::new();
                file.read_to_end(&mut got).unwrap();
                assert_eq!((size as usize, got), (body.len(), body.clone()));
            }
        }
    }

    #[test]
    fn only_sha256_hex_oids_are_ones() {
        assert!(valid_oid(&sha(b"x")));
        for bad in ["", "abc", &sha(b"x").to_uppercase(), &"g".repeat(64)] {
            assert!(!valid_oid(bad), "{bad}");
        }
    }

    #[test]
    fn a_pointer_is_the_version_its_sha256_oid_and_its_objects_size() {
        let oid = sha(b"the object");
        let body = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 4096\n");
        assert_eq!(parse_pointer(body.as_bytes()), Some(Pointer { oid: oid.clone(), size: 4096 }));
        // git on Windows may leave CRLF; git-lfs's extension lines do not make it not a pointer.
        let crlf = format!("version https://git-lfs.github.com/spec/v1\r\noid sha256:{oid}\r\nsize 7\r\next-0-foo sha256:{}\r\n", sha(b"x"));
        assert_eq!(parse_pointer(crlf.as_bytes()), Some(Pointer { oid: oid.clone(), size: 7 }));
        // A blob that merely mentions LFS, or has a bad oid or size, is not a pointer.
        for bad in [
            String::new(),
            format!("oid sha256:{oid}\nsize 7\n"),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n", sha(b"x").to_uppercase()),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize many\n"),
            format!("version https://git-lfs.github.com/spec/v2\noid sha256:{oid}\nsize 7\n"),
        ] {
            assert_eq!(parse_pointer(bad.as_bytes()), None, "{bad:?}");
        }
    }

    // mf-7ljf: uploads go on beside a GC pass, and the pass deletes nothing of theirs. The tests
    // act from inside a pass, at the steps it names, on the pass's own thread; a writer that has to
    // wait for the pass runs on a thread of its own and says so through `AT_MARK_WAIT`.

    /// Run `then` at each step of a pass on this thread while `run` runs it.
    fn during_pass<T>(then: impl FnMut(&Step) + 'static, run: impl FnOnce() -> T) -> T {
        IN_PASS.set(Some(Box::new(then)));
        let r = run();
        IN_PASS.set(None);
        r
    }

    /// Whether an upload's record can take the lock it takes, so a test of a pass that holds it
    /// fails there rather than hang.
    fn record_lock_is_free(root: &Path) -> bool {
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(root.join("lfs/gc.lock")).unwrap().try_lock_shared().is_ok()
    }

    fn downloads(l: &Lfs, repo: &str, body: &[u8]) {
        let oid = sha(body);
        std::fs::remove_file(l.cache_path(&oid)).ok();
        let (mut file, n) = l.download(repo, &oid).expect("the object downloads from the store");
        let mut got = vec![];
        std::io::Read::read_to_end(&mut file, &mut got).unwrap();
        assert_eq!((got.len(), n, sha(&got)), (body.len(), body.len() as u64, oid));
    }

    /// The store holds `body`'s chunk and no manifest, record or cache: what a dropped object leaves
    /// when its chunk's delete was missed, long enough ago that no writer's row protects it.
    fn an_old_unnamed_chunk(f: &crate::testfx::Fx, s3: &crate::testfx::FakeS3, l: &Lfs, body: &[u8]) -> String {
        let oid = upload(l, "r", body);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::lfs_forget_claim(&c, "r", &oid).unwrap();
        assert!(s3.objects.lock().unwrap().remove(&format!("mf/lfs/manifests/{oid}")).is_some());
        std::fs::remove_file(l.cache_path(&oid)).unwrap();
        oid
    }

    fn text(c: &rusqlite::Connection, sql: &str) -> Vec<String> {
        c.prepare(sql).unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    }

    fn minutes_ago(n: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::minutes(n)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    #[test]
    fn an_upload_is_recorded_while_a_pass_reads_manifests() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("uploaded while a pass reads\n");
        let recorded = std::rc::Rc::new(std::cell::Cell::new(false));
        let (seen, l2, b) = (recorded.clone(), lfs(&f, &s3, 1 << 20), body.clone());
        let report = during_pass(
            move |step| {
                if *step == Step::ReadingManifests && record_lock_is_free(&l2.root) {
                    let oid = upload(&l2, "r", &b);
                    seen.set(l2.held("r", &oid).unwrap() == Some(b.len() as u64));
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        assert!(recorded.get(), "the upload was recorded before the pass read any manifest");
        assert!(report.objects.is_empty() && report.chunks.is_empty(), "{}", report.text());
        downloads(&l, "r", &body);
    }

    #[test]
    fn an_old_chunk_uploaded_again_between_the_listing_and_its_delete_stays() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("dropped earlier, offered again\n");
        let oid = an_old_unnamed_chunk(&f, &s3, &l, &body);
        let again = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (thread, l2, s3_objects, b) = (again.clone(), lfs(&f, &s3, 1 << 20), s3.objects.clone(), body.clone());
        let manifest = format!("mf/lfs/manifests/{oid}");
        let chunk = format!("mf/{}", chunk_key(&oid));
        let at = Step::BeforeMark(chunk.clone());
        let report = during_pass(
            move |step| {
                if *step != at {
                    return;
                }
                if record_lock_is_free(&l2.root) {
                    upload(&l2, "r", &b);
                } else {
                    // A pass that holds the record's lock: the upload gets as far as the store and
                    // records once the pass is done.
                    let (root, endpoint, cfg, b) = (l2.root.clone(), l2.s3.clone(), l2.cfg.clone(), b.clone());
                    *thread.borrow_mut() = Some(std::thread::spawn(move || {
                        upload(&Lfs::new(cfg, endpoint, root), "r", &b);
                    }));
                    while !s3_objects.lock().unwrap().contains_key(&manifest) {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        if let Some(t) = again.borrow_mut().take() {
            t.join().unwrap();
        }
        assert!(has_chunk(&s3, &oid), "the chunk that was just uploaded is still there: {}", report.text());
        assert!(report.chunks.is_empty(), "and the report does not say it went: {}", report.text());
        downloads(&l, "r", &body);
    }

    /// Upload `body` for `repo` on a thread of its own, and return once it is waiting for a mark.
    fn upload_that_waits(l: &Lfs, repo: &str, body: &[u8]) -> std::thread::JoinHandle<Result<(), Error>> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let l = Lfs::new(l.cfg.clone(), l.s3.clone(), l.root.clone());
        let (repo, body) = (repo.to_string(), body.to_vec());
        let t = std::thread::spawn(move || {
            AT_MARK_WAIT.set(Some(Box::new(move || {
                let _ = tx.send(());
            })));
            l.upload(&repo, &sha(&body), body.len() as u64, &mut Cursor::new(&body[..]))
        });
        rx.recv().expect("the upload waits for the mark, rather than go on beside the delete");
        t
    }

    #[test]
    fn uploads_of_an_object_being_deleted_wait_for_the_delete_and_put_it_after() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("being deleted as it comes back\n");
        let oid = an_old_unnamed_chunk(&f, &s3, &l, &body);
        let waiting = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let (threads, l2, b, puts) = (waiting.clone(), lfs(&f, &s3, 1 << 20), body.clone(), s3.puts.clone());
        let at = Step::Marked(format!("mf/{}", chunk_key(&oid)));
        let report = during_pass(
            move |step| {
                if *step == at {
                    let before = puts.load(Ordering::SeqCst);
                    // Two repos at once.
                    for repo in ["a", "b"] {
                        threads.borrow_mut().push(upload_that_waits(&l2, repo, &b));
                    }
                    assert_eq!(puts.load(Ordering::SeqCst), before, "nothing is put before the DELETE is answered");
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        assert_eq!(report.chunks.len(), 1, "the old chunk went: {}", report.text());
        let threads: Vec<_> = waiting.borrow_mut().drain(..).collect();
        assert_eq!(threads.len(), 2);
        for t in threads {
            t.join().unwrap().unwrap();
        }
        downloads(&l, "a", &body);
        downloads(&l, "b", &body);
        assert!(measured_uploads(&f.forge.root.dir).unwrap().mark.p90_ms > 0, "the wait is in the upload summary");
    }

    #[test]
    fn a_mark_holds_however_old_while_its_pass_runs() {
        // A pass stalled between its mark and the DELETE: the mark must not expire under it.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("a stalled pass\n");
        let oid = an_old_unnamed_chunk(&f, &s3, &l, &body);
        let answer = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (said, mut l2, b) = (answer.clone(), lfs(&f, &s3, 1 << 20), body.clone());
        l2.mark_wait = std::time::Duration::ZERO;
        let at = Step::Marked(format!("mf/{}", chunk_key(&oid)));
        during_pass(
            move |step| {
                if *step == at {
                    crate::store::open(&l2.root).unwrap().execute("UPDATE lfs_deleting SET at = ?1", [minutes_ago(60)]).unwrap();
                    *said.borrow_mut() = Some(l2.upload("r", &sha(&b), b.len() as u64, &mut Cursor::new(&b[..])));
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        let said = answer.borrow_mut().take().expect("the hook ran");
        assert!(matches!(said, Err(Error::Unavailable(_))), "{said:?}");
    }

    #[test]
    fn a_delete_that_fails_leaves_its_mark_to_settle_and_the_next_pass_finishes() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let mut l = lfs(&f, &s3, 1 << 20);
        l.mark_wait = std::time::Duration::ZERO;
        let body = large("a delete with no answer\n");
        let oid = an_old_unnamed_chunk(&f, &s3, &l, &body);
        *s3.fail_delete.lock().unwrap() = Some("mf/lfs/chunks/".into());
        let e = l.gc_at(later(15), false).unwrap_err();
        assert!(format!("{e:#}").contains("deleting chunk"), "{e:#}");
        *s3.fail_delete.lock().unwrap() = None;
        // The store may yet apply that DELETE: no upload of the object until it has settled.
        let e = l.upload("r", &oid, body.len() as u64, &mut Cursor::new(&body[..])).unwrap_err();
        assert!(matches!(&e, Error::Unavailable(m) if m == "this object is being cleaned up; try again in 15 minute(s)"), "{e:?}");
        assert_eq!(l.held("r", &oid).unwrap(), None);
        // Another object is not held up.
        upload(&l, "r", b"another one\n");
        let report = l.gc_at(later(15), false).unwrap();
        assert!(report.chunks.iter().any(|c| c.hash == oid) && !has_chunk(&s3, &oid), "the next pass finishes: {}", report.text());
        // The first DELETE's mark is still its own, and a later pass, running for however long,
        // does not bring it back to life once it has settled.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(text(&c, "SELECT hash FROM lfs_deleting"), std::slice::from_ref(&oid));
        let recorded = std::rc::Rc::new(std::cell::Cell::new(false));
        let (seen, mut l2, b) = (recorded.clone(), lfs(&f, &s3, 1 << 20), body.clone());
        l2.mark_wait = std::time::Duration::ZERO;
        during_pass(
            move |step| {
                if *step == Step::ReadingManifests && record_lock_is_free(&l2.root) {
                    // Aged here, the pass's own pruning done.
                    crate::store::open(&l2.root).unwrap().execute("UPDATE lfs_deleting SET at = ?1", [minutes_ago(16)]).unwrap();
                    upload(&l2, "r", &b);
                    seen.set(true);
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        assert!(recorded.get());
        downloads(&l, "r", &body);
    }

    #[test]
    fn an_object_a_writers_row_protects_keeps_its_record_as_well_as_its_manifest() {
        // Forgetting the record and keeping the manifest would keep it for ever: nothing judges a
        // manifest no record names.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("recorded long ago, put again just now\n");
        let oid = upload(&l, "r", &body);
        set_record_only(&f, &oid, "2000-01-01T00:00:00Z");
        let report = l.gc(false).unwrap();
        assert!(report.objects.is_empty(), "{}", report.text());
        assert!(has_manifest(&s3, &oid) && has_chunk(&s3, &oid));
        assert_eq!(l.held("r", &oid).unwrap(), Some(body.len() as u64), "the record stays, to be judged again");
        let report = l.gc_at(later(8), false).unwrap();
        assert_eq!(report.objects.len(), 1, "a week on, it goes: {}", report.text());
        assert!(!has_manifest(&s3, &oid) && !has_chunk(&s3, &oid));
    }

    fn set_record_only(f: &crate::testfx::Fx, oid: &str, at: &str) {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute("UPDATE lfs_objects SET added = ?1 WHERE oid = ?2", rusqlite::params![at, oid]).unwrap();
    }

    #[test]
    fn what_an_import_has_put_and_not_yet_recorded_stays_under_an_older_record_that_expires() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("imported, not yet recorded\n");
        let oid = upload(&l, "old", &body);
        set_added(&f, &oid, "2000-01-01T00:00:00Z");
        // The import's part: register and put, its record to follow.
        guard::register(&f.forge.root.dir, &oid, l.mark_wait).unwrap();
        let report = l.gc(false).unwrap();
        assert!(report.objects.is_empty(), "{}", report.text());
        write_config(&f, &lfs_cfg(&f, &s3));
        record_imported(&f.forge.root, "new", &Imported { fetched: vec![(oid.clone(), body.len() as u64)], ..Default::default() }).unwrap();
        downloads(&l, "new", &body);
    }

    #[test]
    fn a_holder_that_appears_after_the_record_was_dropped_keeps_the_manifest_and_chunk() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("held again before its delete\n");
        let oid = upload(&l, "r", &body);
        let (root, size, hash) = (f.forge.root.dir.clone(), body.len() as u64, oid.clone());
        let at = Step::BeforeMark(format!("mf/lfs/manifests/{oid}"));
        let report = during_pass(
            move |step| {
                if *step == at {
                    // The record alone, with no writer's row: what the last look must see by itself.
                    crate::store::lfs_record(&crate::store::open(&root).unwrap(), "b", &hash, size, &crate::base::now()).unwrap();
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        assert!(report.objects.is_empty() && report.chunks.is_empty(), "{}", report.text());
        assert!(l.cache_path(&oid).exists(), "a kept object stays cached");
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        assert_eq!(crate::store::lfs_gc_last(&c).unwrap().unwrap().objects, 0, "and is not counted as removed");
        downloads(&l, "b", &body);
    }

    #[test]
    fn a_recorded_objects_chunk_stays_when_the_manifest_listing_misses_its_manifest() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("a listing that lags\n");
        let oid = upload(&l, "r", &body);
        put_ref(&f, "r", "refs/heads/live", &pointer_commit(&f, &body));
        let manifest = s3.objects.lock().unwrap().remove(&format!("mf/lfs/manifests/{oid}")).unwrap();
        let report = l.gc_at(later(15), false).unwrap();
        assert!(report.chunks.is_empty(), "{}", report.text());
        s3.objects.lock().unwrap().insert(format!("mf/lfs/manifests/{oid}"), manifest);
        downloads(&l, "r", &body);
    }

    #[test]
    fn what_is_put_while_a_pass_runs_stays_before_it_is_recorded() {
        // As an import puts it: registered and in the store, its record far off. Only the row
        // written since the pass began says so, and it is a row that was there already.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("put while a pass runs\n");
        let oid = an_old_unnamed_chunk(&f, &s3, &l, &body);
        let tmp = f.d.path().join("imported");
        std::fs::write(&tmp, &body).unwrap();
        let (l2, hash, size) = (lfs(&f, &s3, 1 << 20), oid.clone(), body.len() as u64);
        let at = Step::BeforeMark(format!("mf/{}", chunk_key(&oid)));
        let report = during_pass(
            move |step| {
                if *step == at {
                    guard::register(&l2.root, &hash, l2.mark_wait).unwrap();
                    l2.put_object(&hash, size, &tmp, &mut UploadTimes::default()).unwrap();
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        assert!(report.chunks.is_empty(), "{}", report.text());
        assert!(has_manifest(&s3, &oid) && has_chunk(&s3, &oid));
    }

    #[test]
    fn a_row_registered_again_is_newer_than_any_watermark_read_before() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::store::open(d.path()).unwrap();
        let seq = || text(&c, "SELECT CAST(seq AS TEXT) FROM lfs_written WHERE hash = 'h'")[0].parse::<i64>().unwrap();
        guard::register(d.path(), "h", guard::MARK_WAIT).unwrap();
        let first = seq();
        guard::register(d.path(), "h", guard::MARK_WAIT).unwrap();
        assert!(seq() > first);
    }

    #[test]
    fn an_upload_that_waited_out_an_older_mfs_pass_puts_what_that_pass_deleted() {
        // An older mf's pass holds gc.lock alone for its whole run. It has dropped the record; the
        // upload puts the object and waits; the pass then deletes the manifest and ends.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("deleted while the record waits\n");
        let oid = sha(&body);
        std::fs::create_dir_all(l.root.join("lfs")).unwrap();
        let older = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(l.gc_lock()).unwrap();
        older.lock().unwrap();
        let (l2, b) = (lfs(&f, &s3, 1 << 20), body.clone());
        let upload = std::thread::spawn(move || upload(&l2, "r", &b));
        let manifest = format!("mf/lfs/manifests/{oid}");
        let began = std::time::Instant::now();
        while !s3.objects.lock().unwrap().contains_key(&manifest) {
            assert!(began.elapsed() < std::time::Duration::from_secs(30), "the upload puts the object without the lock");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Time for it to reach the lock: this only matters to an upload that looks before it waits.
        std::thread::sleep(std::time::Duration::from_millis(300));
        s3.objects.lock().unwrap().remove(&manifest);
        older.unlock().unwrap();
        upload.join().unwrap();
        assert!(has_manifest(&s3, &oid), "a record with no manifest");
        downloads(&l, "r", &body);
    }

    /// A mark on `hash` of a pass `by`, taken `at`.
    fn mark(root: &Path, hash: &str, by: &str, at: &str) {
        let c = crate::store::open(root).unwrap();
        c.execute("INSERT INTO lfs_deleting (hash, key, pass, at) VALUES (?1, 'k', ?2, ?3)", rusqlite::params![hash, by, at]).unwrap();
    }

    #[test]
    fn a_mark_that_cannot_go_within_the_wait_is_answered_at_once() {
        // git-lfs gives an answer 30 s by default: the wait stays well under it.
        assert_eq!(guard::MARK_WAIT, std::time::Duration::from_secs(10));
        let d = tempfile::tempdir().unwrap();
        let waits = std::rc::Rc::new(std::cell::Cell::new(0));
        let w = waits.clone();
        AT_MARK_WAIT.set(Some(Box::new(move || w.set(w.get() + 1))));
        // No pass holds it, and it has a quarter of an hour left.
        mark(d.path(), "stuck", "ended", &crate::base::now());
        let e = guard::register(d.path(), "stuck", guard::MARK_WAIT).unwrap_err();
        assert!(matches!(&e, Error::Unavailable(m) if m.contains("try again in 15 minute(s)")), "{e:?}");
        assert_eq!(waits.get(), 0, "no waiting for what cannot go");
        // One that settles within the wait is waited out.
        mark(d.path(), "soon", "ended", &(chrono::Utc::now() - guard::MARK_SETTLE + chrono::Duration::seconds(3)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        assert!(guard::register(d.path(), "soon", guard::MARK_WAIT).unwrap() > std::time::Duration::ZERO);
        assert!(waits.get() > 0);
        AT_MARK_WAIT.set(None);
    }

    #[test]
    fn an_upload_registers_before_it_asks_whether_the_object_is_stored() {
        // What changes while it waits to register must be what it then reads: here another repo
        // comes to hold the object, so nothing is left to put.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("held by the time it is registered\n");
        let oid = upload(&l, "a", &body);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::lfs_forget_claim(&c, "a", &oid).unwrap();
        let running = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(guard::marks_lock(&l.root)).unwrap();
        running.lock().unwrap();
        crate::store::meta_set(&c, "lfs-gc-pass", Some("p")).unwrap();
        mark(&l.root, &oid, "p", &crate::base::now());
        let (root, hash, size) = (l.root.clone(), oid.clone(), body.len() as u64);
        AT_MARK_WAIT.set(Some(Box::new(move || {
            let c = crate::store::open(&root).unwrap();
            c.execute("DELETE FROM lfs_deleting", []).unwrap();
            crate::store::lfs_record(&c, "a", &hash, size, &crate::base::now()).unwrap();
        })));
        let puts = s3.puts.load(Ordering::SeqCst);
        upload(&l, "b", &body);
        AT_MARK_WAIT.set(None);
        assert_eq!(s3.puts.load(Ordering::SeqCst), puts);
        downloads(&l, "b", &body);
    }

    #[test]
    fn what_is_registered_before_a_pass_lists_the_chunks_stays() {
        // The watermark is the one read when the pass began, not one read at its sweep.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("registered before the listing\n");
        let oid = an_old_unnamed_chunk(&f, &s3, &l, &body);
        let (root, hash) = (l.root.clone(), oid.clone());
        let report = during_pass(
            move |step| {
                if *step == Step::ReadingManifests {
                    guard::register(&root, &hash, guard::MARK_WAIT).unwrap();
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        assert!(report.chunks.is_empty() && has_chunk(&s3, &oid), "{}", report.text());
    }

    #[test]
    fn an_import_beside_a_pass_that_would_delete_its_object_keeps_it() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        write_config(&f, &lfs_cfg(&f, &s3));
        let body = large("dropped earlier, imported again\n");
        let l = routed(&f);
        let oid = an_old_unnamed_chunk(&f, &s3, &l, &body);
        let tmp = an_import_dir(&f, "imp", &pointer_commit(&f, &body));
        let (source, _asked) = a_source_lfs(vec![(oid.clone(), body.clone())]);
        let got = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (fetched, root, dir) = (got.clone(), f.forge.root.clone(), tmp.clone());
        let at = Step::BeforeMark(format!("mf/{}", chunk_key(&oid)));
        during_pass(
            move |step| {
                if *step == at {
                    *fetched.borrow_mut() = Some(import_objects(&root, "imp", &source, &dir).unwrap());
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        let got = got.borrow_mut().take().expect("the hook ran");
        assert_eq!(got.objects, 1, "{got:?}");
        std::fs::rename(&tmp, f.forge.root.repo_path("imp").unwrap()).unwrap();
        record_imported(&f.forge.root, "imp", &got).unwrap();
        downloads(&l, "imp", &body);
    }

    #[test]
    fn a_batch_asks_for_an_object_whose_record_went_since_it_looked() {
        // Another repo's record of the same object is not this repo's.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("dropped between the look and the mark\n");
        let oid = upload(&l, "r", &body);
        upload(&l, "other", &body);
        let (root, hash) = (l.root.clone(), oid.clone());
        let b = serde_json::json!({ "operation": "upload", "objects": [{ "oid": oid, "size": body.len() }] });
        let v = during_pass(
            move |step| {
                if *step == Step::BatchFoundHeld {
                    crate::store::lfs_forget_claim(&crate::store::open(&root).unwrap(), "r", &hash).unwrap();
                }
            },
            || l.batch(&writer(), "r", "http://mf", &b).unwrap(),
        );
        assert!(!v["objects"][0]["actions"]["upload"].is_null(), "{v}");
    }

    #[test]
    fn a_pass_never_moves_seen_back() {
        // A push marked it after the pass took its `now`.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("seen after the pass began\n");
        let oid = upload(&l, "r", &body);
        put_ref(&f, "r", "refs/heads/live", &pointer_commit(&f, &body));
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::store::lfs_touch(&c, &oid, "2999-01-01T00:00:00Z").unwrap();
        l.gc(false).unwrap();
        assert_eq!(text(&c, "SELECT seen FROM lfs_objects"), ["2999-01-01T00:00:00Z"]);
    }

    #[test]
    fn a_pass_waiting_for_an_older_mfs_does_not_yet_hold_the_marks_lock() {
        // Held while it waits, it would keep the last pass's marks alive all that while.
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        std::fs::create_dir_all(l.root.join("lfs")).unwrap();
        let open = |p: PathBuf| std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(p).unwrap();
        let older = open(l.gc_lock());
        older.lock().unwrap();
        let l2 = lfs(&f, &s3, 1 << 20);
        let pass = std::thread::spawn(move || l2.gc(false).map(|_| ()));
        let began = std::time::Instant::now();
        let probe = open(l.pass_lock());
        while probe.try_lock().is_ok() {
            probe.unlock().unwrap();
            assert!(began.elapsed() < std::time::Duration::from_secs(30), "the pass starts");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Time for it to go on to the older pass's lock.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(open(guard::marks_lock(&l.root)).try_lock().is_ok());
        older.unlock().unwrap();
        pass.join().unwrap().unwrap();
    }

    #[test]
    fn a_repo_made_again_while_a_pass_runs_keeps_its_claim() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("claimed by a repo that comes back\n");
        let oid = upload(&l, "r", &body);
        upload(&l, "back", &body);
        put_ref(&f, "r", "refs/heads/live", &pointer_commit(&f, &body));
        let dir = f.forge.root.dir.join("repos/back.git");
        std::fs::remove_dir_all(&dir).ok();
        let report = during_pass(
            move |step| {
                if *step == Step::DroppingClaims {
                    std::fs::create_dir_all(&dir).unwrap();
                }
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        assert!(report.claims.is_empty(), "{}", report.text());
        assert_eq!(l.held("back", &oid).unwrap(), Some(body.len() as u64));
    }

    #[test]
    fn a_running_pass_keeps_out_another_pass_and_an_older_mfs_but_no_record() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
        let (seen, root) = (ran.clone(), f.forge.root.dir.clone());
        during_pass(
            move |step| {
                if *step != Step::ReadingManifests {
                    return;
                }
                let open = |name: &str| std::fs::OpenOptions::new().write(true).open(root.join(name)).unwrap();
                assert!(open("lfs/gc-pass.lock").try_lock_shared().is_err(), "no second pass");
                assert!(open("lfs/gc.lock").try_lock().is_err(), "no older mf's pass, which takes this alone");
                assert!(record_lock_is_free(&root), "an upload's record goes on");
                seen.set(true);
            },
            || l.gc_at(later(15), false).unwrap(),
        );
        assert!(ran.get());
    }

    #[test]
    fn a_real_pass_prunes_what_no_longer_protects_and_a_dry_run_writes_nothing() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        c.execute_batch(&format!(
            "INSERT INTO lfs_written (hash, at) VALUES ('old', '2000-01-01T00:00:00Z'), ('new', '{now}');
             INSERT INTO lfs_deleting (hash, key, pass, at) VALUES ('old', 'k', 'ended', '2000-01-01T00:00:00Z'), ('new', 'k', 'ended', '{now}');",
            now = crate::base::now()
        ))
        .unwrap();
        let body = large("doomed, for a dry run\n");
        let oid = an_old_unnamed_chunk(&f, &s3, &l, &body);
        let rows = |c: &rusqlite::Connection| {
            (text(c, "SELECT hash FROM lfs_written WHERE hash IN ('old', 'new') ORDER BY hash"), text(c, "SELECT hash FROM lfs_deleting ORDER BY hash"), crate::store::meta_get(c, "lfs-gc-pass").unwrap())
        };
        let before = rows(&c);
        let report = l.gc_at(later(15), true).unwrap();
        assert!(report.chunks.iter().any(|c| c.hash == oid), "{}", report.text());
        assert_eq!(rows(&c), before);
        l.gc(false).unwrap();
        let after = rows(&c);
        assert_eq!((after.0, after.1), (vec!["new".to_string()], vec!["new".to_string()]));
    }

    #[test]
    fn an_archived_ref_keeps_its_lfs_object_alive_through_gc() {
        let f = crate::testfx::fx();
        let s3 = crate::testfx::fake_s3();
        let l = lfs(&f, &s3, 1 << 20);
        let body = large("kept alive by an archived ref\n");
        let oid = upload(&l, "r", &body);
        set_added(&f, &oid, &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339());
        let sha = pointer_commit(&f, &body);
        let archive = format!("refs/mf/archived/agent/old/{}", &sha[..12]);
        put_ref(&f, "r", &archive, &sha);
        let at = chrono::Utc::now();
        assert!(l.gc_at(at + chrono::Duration::days(15), false).unwrap().objects.is_empty(), "the archived ref reaches the pointer");
        assert!(has_manifest(&s3, &oid) && has_chunk(&s3, &oid));
        del_ref(&f, "r", &archive);
        let r = l.gc_at(at + chrono::Duration::days(30), false).unwrap();
        assert_eq!(r.objects.iter().map(|o| o.oid.as_str()).collect::<Vec<_>>(), [oid.as_str()], "{}", r.text());
        assert!(!has_manifest(&s3, &oid) && !has_chunk(&s3, &oid));
    }


