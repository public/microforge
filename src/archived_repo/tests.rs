use super::*;
use crate::base::MAIN;
use crate::config::{NewToken, Role};
use crate::testfx::{Fx, fx};
use std::process::Command;

const NAME: &str = "old";

fn git(args: &[&str]) -> String {
    let o = Command::new("git").args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

fn listing(repo: &Path) -> String {
    git_text(repo, &["for-each-ref", "--format=%(objectname) %(refname)"]).unwrap()
}

/// A forge, and beside it a snapshot with a workflow on a schedule, a landed and an archived
/// branch, a review, notes, a tag and a ref of another forge's, with its ref list.
struct Snap {
    f: Fx,
    bare: PathBuf,
    refs: PathBuf,
}

fn snap() -> Snap {
    let f = fx();
    f.commit_file("main", Some("main"), ".mf/workflows/ci.yml", "on:\n  schedule:\n    - cron: '* * * * *'\n  push:\njobs:\n  test:\n    steps:\n      - run: 'true'\n");
    let side = f.commit("agent/x", Some("main"), "side");
    f.forge.request_review(&f.owner, "r", "agent/x", None, None).unwrap();
    crate::git::note_write(&f.bare, crate::base::CI_NOTES, &side, "{}").unwrap();
    let bare = f.d.path().join("snapshot.git");
    git(&["clone", "-q", "--mirror", f.bare.to_str().unwrap(), bare.to_str().unwrap()]);
    let b = bare.to_str().unwrap();
    for r in ["refs/mf/merged/agent/a/1", "refs/mf/archived/agent/b/2", "refs/forgejo/pull/1/head"] {
        let tree = git(&["--git-dir", b, "rev-parse", &format!("{side}^{{tree}}")]);
        let c = git(&["--git-dir", b, "-c", "user.name=a", "-c", "user.email=a@example.com", "commit-tree", &tree, "-m", r]);
        git(&["--git-dir", b, "update-ref", r, &c]);
    }
    git(&["--git-dir", b, "-c", "user.name=a", "-c", "user.email=a@example.com", "tag", "-a", "v1", "-m", "one", &side]);
    let refs = f.d.path().join("refs.txt");
    std::fs::write(&refs, listing(&bare)).unwrap();
    Snap { f, bare, refs }
}

impl Snap {
    fn register(&self, readers: &[&str]) -> Result<Marker> {
        let readers: Vec<String> = readers.iter().map(|r| r.to_string()).collect();
        register(&self.f.forge.root, &Register { name: NAME, from: &self.bare, refs: &self.refs, owner: "person:alex", readers: &readers })
    }
    fn path(&self) -> PathBuf {
        self.f.forge.root.repo_path(NAME).unwrap()
    }
    fn agent(&self, name: &str, o: NewToken) -> String {
        self.f.forge.root.add_token("alex", Role::Agent, &NewToken { agent: Some(name.into()), ..o }).unwrap()
    }
}

fn call(url: &str, token: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    match ureq::request(method, &format!("{url}{path}")).set("Authorization", &format!("Bearer {token}")).set("content-type", "application/json").send_string(body) {
        Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
        Err(e) => panic!("{method} {path}: {e}"),
    }
}

#[test]
fn a_registered_archive_has_every_ref() {
    let s = snap();
    let m = s.register(&["agent:reader"]).unwrap();
    assert_eq!(listing(&s.path()), listing(&s.bare));
    assert_eq!(marker(&s.f.forge.root.dir, NAME).unwrap(), Some(m.clone()));

}

#[test]
fn only_a_whole_and_exact_snapshot_is_registered() {
    let s = snap();
    let list = std::fs::read_to_string(&s.refs).unwrap();
    let root = &s.f.forge.root;
    let refused = |list: &str, why: &str| {
        std::fs::write(&s.refs, list).unwrap();
        let e = format!("{:#}", s.register(&[]).unwrap_err());
        assert!(e.contains(why), "{e}");
        assert!(!s.path().exists() && marker(&root.dir, NAME).unwrap().is_none(), "{why}: nothing is left");
    };
    let without = |r: &str| list.lines().filter(|l| !l.ends_with(r)).map(|l| format!("{l}\n")).collect::<String>();
    let side = list.split_once(' ').unwrap().0;
    refused(&without(" refs/tags/v1"), "refs/tags/v1 is not in the list");
    refused(&format!("{list}{side} refs/heads/gone\n"), "refs/heads/gone is missing");
    refused(&format!("{list}{side} refs/notes/mf-tmp/1-a\n"), "mf's scratch refs");
    refused(&format!("{list}{side}  refs/heads/x\n"), "is not \"<object id> <full ref>\"");
    refused(&without(" refs/heads/main"), "has no refs/heads/main");
    // Git LFS objects it would only point to.
    let b = s.bare.to_str().unwrap();
    let ptr = s.f.commit_file("lfs", Some("main"), "big", &format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 5\n", "a".repeat(64)));
    git(&["--git-dir", b, "fetch", "-q", s.f.bare.to_str().unwrap(), &format!("{ptr}:refs/mf/archived/lfs/1")]);
    refused(&listing(&s.bare), "Git LFS object(s)");
    git(&["--git-dir", b, "update-ref", "-d", "refs/mf/archived/lfs/1"]);
    std::fs::write(&s.refs, &list).unwrap();
    assert!(register(root, &Register { name: "r", from: &s.bare, refs: &s.refs, owner: "person:alex", readers: &[] }).unwrap_err().to_string().contains("exists already"));
    assert!(register(root, &Register { name: NAME, from: &s.bare, refs: &s.refs, owner: "agent:x", readers: &[] }).unwrap_err().to_string().contains("is a person"));
    s.register(&[]).unwrap();
}

#[test]
fn every_write_is_refused_over_http_and_only_the_markers_readers_read() {
    let s = snap();
    let owner = s.f.forge.root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
    let reader = s.agent("reader", NewToken::default());
    let other = s.agent("other", NewToken::default());
    // Named outright by a token and a grant: neither opens it.
    let named = s.agent("named", NewToken { repos: Some(vec![NAME.into()]), ..Default::default() });
    let runner = s.agent("runner.ci", NewToken::default());
    let short = s.agent("short", NewToken { repos: Some(vec!["r".into()]), ..Default::default() });
    s.register(&["agent:reader", "agent:short"]).unwrap();
    let before = listing(&s.path());
    let url = crate::server::serve_here(crate::forge::Forge::new(s.f.forge.root.clone()));

    // Every route of the table that names a repository and isn't a read.
    for e in crate::routes::TABLE.iter().filter(|e| e.path.starts_with("/api/repos/{r}")) {
        let method = match e.verb {
            crate::routes::Verb::Get => continue,
            crate::routes::Verb::Post => "POST",
            crate::routes::Verb::Delete => "DELETE",
        };
        let path = e.path.replace("{r}", NAME).replace("{who}", "x").replace("{pkg}", "p").replace("{ver}", "1");
        let (code, body) = call(&url, &owner, method, &path, "{}");
        assert!(code == 403 && body.contains("is an archived repository"), "{method} {path}: {code} {body}");
    }
    for (method, path) in [("PUT", format!("/api/repos/{NAME}/packages/p/1/f")), ("PUT", format!("/api/repos/{NAME}/beads-dump")), ("POST", format!("/git/{NAME}.git/git-receive-pack")), ("PUT", format!("/git/{NAME}.git/info/lfs/objects/{}?size=1", "a".repeat(64)))] {
        let (code, body) = call(&url, &owner, method, &path, "x");
        assert!(code == 403 && body.contains("is an archived repository"), "{method} {path}: {code} {body}");
    }
    let push = Command::new("git").args(["--git-dir", s.bare.to_str().unwrap(), "-c", &format!("http.extraHeader=Authorization: Bearer {owner}"), "push", "-q", &format!("{url}/git/{NAME}.git"), "refs/heads/main:refs/heads/new"]).output().unwrap();
    assert!(!push.status.success());

    let info = format!("/git/{NAME}.git/info/refs?service=git-upload-pack");
    let status = format!("/api/repos/{NAME}/review?ref=agent/x");
    for (who, token, reads) in [("owner", &owner, true), ("reader", &reader, true), ("other", &other, false), ("named", &named, false), ("runner", &runner, false), ("a token for r only", &short, false)] {
        for path in [&info, &status] {
            let (code, body) = call(&url, token, "GET", path, "");
            assert_eq!(code == 200, reads, "{who} {path}: {code} {body}");
            assert!(reads || code == 403, "{who} {path}: {code}");
        }
        if who != "runner" {
            let (_, repos) = call(&url, token, "GET", "/api/repos", "");
            assert_eq!(repos.contains(&format!("\"{NAME}\"")), reads, "{who}: {repos}");
        }
    }
    // A clone has everything.
    let clone = s.f.d.path().join("clone.git");
    git(&["-c", &format!("http.extraHeader=Authorization: Bearer {reader}"), "clone", "-q", "--mirror", &format!("{url}/git/{NAME}.git"), clone.to_str().unwrap()]);
    assert_eq!(listing(&clone), before);
    // No one but an owner, or the reader, makes a token in the reader's name.
    let mint = |token: &str, agent: &str| call(&url, token, "POST", "/api/tokens", &format!("{{\"agent\":\"{agent}\",\"expires\":\"1d\"}}")).0;
    assert_eq!((mint(&other, "reader"), mint(&other, "fresh"), mint(&reader, "reader"), mint(&owner, "reader")), (403, 201, 201, 201));
    assert_eq!(listing(&s.path()), before);
}

#[test]
fn an_id_token_has_a_readers_name_only_as_its_registered_identity() {
    use crate::oidc::testissuer::{TestKey, claims, serve};
    let s = snap();
    let root = &s.f.forge.root;
    let (issuer, key) = (serve(), TestKey::ed("k1"));
    issuer.keys.lock().unwrap().push(key.jwk());
    std::fs::write(
        &root.config,
        format!("[[auth.oidc]]\nissuer = \"{}\"\naudience = \"mf\"\njwks_min_refresh_s = 0\n[[auth.oidc.rules]]\nmatch = {{ zone = \"wicket-dev\" }}\nuser = \"alex\"\nrepos = [\"*\"]\n", issuer.url),
    )
    .unwrap();
    let sign_in = |agent: &str, sub: &str| {
        let mut c = claims(&issuer.url, chrono::Utc::now().timestamp());
        c["agent"] = agent.into();
        c["sub"] = sub.into();
        crate::oidc::authenticate(root, &key.sign(&c))
    };
    let sub = "spiffe://forge.example.com/a/reader";
    s.register(&["agent:reader"]).unwrap();
    let e = sign_in("reader", sub).unwrap_err();
    assert!(e.status == 403 && e.why.contains("a reader of the archived repository old"), "{}", e.why);
    let c = crate::store::open(&root.dir).unwrap();
    assert_eq!(crate::store::identity(&c, "reader", crate::wake::WICKET).unwrap(), None, "a refused sign-in links nothing");
    crate::store::identity_set(&c, "reader", crate::wake::WICKET, sub).unwrap();
    let mut p = sign_in("reader", sub).unwrap().unwrap();
    assert!(resolve(root, &mut p, NAME).unwrap());
    assert!(sign_in("reader", "spiffe://forge.example.com/b/reader").is_err());
    // Any other name signs in as before, and reads no archive.
    let mut p = sign_in("other", "spiffe://forge.example.com/a/other").unwrap().unwrap();
    assert!(resolve(root, &mut p, NAME).is_err());
    // A record that can't be read stops a name with no identity registered, and no other.
    c.execute("UPDATE archived_repos SET marker = '{'", []).unwrap();
    assert!(sign_in("reader", sub).unwrap().is_some());
    let e = sign_in("fresh", "spiffe://forge.example.com/a/fresh").unwrap_err();
    assert!(e.status == 503 && e.why.contains("the marker of old in mf.db"), "{}", e.why);
}

#[test]
fn an_archives_config_that_does_not_parse_holds_nothing_up() {
    let s = snap();
    s.f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\n");
    std::fs::remove_dir_all(&s.bare).unwrap();
    git(&["clone", "-q", "--mirror", s.f.bare.to_str().unwrap(), s.bare.to_str().unwrap()]);
    std::fs::write(&s.refs, listing(&s.bare)).unwrap();
    s.register(&[]).unwrap();
    let broken = || crate::token_api::Reviewers::read(&s.f.forge.root).unwrap().broken;
    assert_eq!(broken(), ["r"]);
    s.f.commit_file("main", Some("main"), ".mf/config.toml", "");
    assert!(broken().is_empty());
}

#[test]
fn background_work_leaves_an_archive_alone() {
    let s = snap();
    s.register(&[]).unwrap();
    let (f, root, before) = (&s.f.forge, &s.f.forge.root, listing(&s.path()));
    assert!(f.repo_list().unwrap().contains(&NAME.to_string()));
    assert_eq!(f.live_repos().unwrap(), ["r"]);
    assert_eq!(live_paths(root).unwrap(), std::slice::from_ref(&s.f.bare));
    // Its schedule is due every minute; r has the same workflow.
    crate::ci::fire_schedules(f, chrono::Utc::now()).unwrap();
    let c = crate::store::open(&root.dir).unwrap();
    let queued: Vec<String> = crate::store::spool_waiting(&c).unwrap().into_iter().map(|j| j.repo).collect();
    assert_eq!(queued, ["r"]);
    let main = crate::git::resolve(&s.path(), MAIN).unwrap().unwrap();
    let job = |repo: &str| crate::hooks::Job { repo: repo.into(), git_ref: MAIN.into(), sha: main.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
    assert!(crate::hooks::spool_job(&root.dir, &job(NAME)).is_err());
    crate::hooks::spool_job(&root.dir, &job("r")).unwrap();
    // Upkeep and mf's own calls.
    crate::archive::archive_recorded(root).unwrap();
    assert!(crate::audit::append(&s.path(), &s.f.owner, "x", serde_json::json!({})).is_err());
    assert!(f.package_upload(&s.f.owner, NAME, "p", "1", "f", &mut &b"x"[..]).is_err());
    assert!(f.merge(&s.f.owner, NAME, "agent/x").is_err());
    let repo = s.path();
    let zero = crate::git::ZERO;
    assert!(crate::git::update_ref(&repo, "refs/heads/n", &main, zero, "m").is_err());
    assert!(crate::git::set_ref(&repo, "refs/heads/n", &main, "m").is_err());
    assert!(crate::git::delete_ref(&repo, "refs/heads/agent/x", "m").is_err());
    assert!(crate::git::delete_ref_if(&repo, MAIN, &main, "m").is_err());
    assert!(crate::git::note_write(&repo, crate::base::CI_NOTES, &main, "{}").is_err());
    assert!(crate::git::tag_create(&repo, "v2", &main, "m").is_err());
    assert!(crate::git::fetch_refs(&repo, s.f.bare.to_str().unwrap(), &["+refs/heads/main:refs/heads/n".into()], &["file".into()]).is_err());
    assert_eq!(listing(&repo), before);
}

#[test]
fn a_linked_repos_directory_or_repository_still_refuses_ref_writes() {
    let s = snap();
    s.register(&[]).unwrap();
    // The row alone, which knows the archive only by its own name.
    std::fs::remove_file(s.path().join(FILE)).unwrap();
    let (repos, store) = (s.f.forge.root.repos_dir(), s.f.d.path().join("disk/repos"));
    let alias = repos.join("alias.git");
    std::os::unix::fs::symlink(s.path(), &alias).unwrap();
    let main = crate::git::resolve(&s.path(), crate::base::MAIN).unwrap().unwrap();
    let e = crate::git::update_ref(&alias, "refs/heads/n", &main, crate::git::ZERO, "m").unwrap_err();
    assert!(format!("{e:#}").contains("is an archived repository"), "{e:#}");
    std::fs::remove_file(&alias).unwrap();
    std::fs::create_dir(s.f.d.path().join("disk")).unwrap();
    std::fs::rename(&repos, &store).unwrap();
    std::os::unix::fs::symlink(&store, &repos).unwrap();
    let before = listing(&s.path());
    let e = crate::git::update_ref(&s.path(), "refs/heads/n", &main, crate::git::ZERO, "m").unwrap_err();
    assert!(format!("{e:#}").contains("is an archived repository"), "{e:#}");
    assert_eq!(listing(&s.path()), before);
    crate::git::update_ref(&s.f.bare, "refs/heads/n", &crate::git::resolve(&s.f.bare, crate::base::MAIN).unwrap().unwrap(), crate::git::ZERO, "m").unwrap();
    assert!(!s.f.d.path().join("disk/mf.db").exists(), "the link's target is no data root");
}

#[test]
fn either_sign_refuses_and_one_that_cant_be_read_does_too() {
    let s = snap();
    s.register(&["agent:reader"]).unwrap();
    let root = &s.f.forge.root;
    let reader = || Principal { agent: Some("reader".into()), role: Role::Agent, ..s.f.owner.clone() };
    let may = |p: &Principal| crate::grants::resolve(root, &mut p.clone(), NAME).is_ok();
    assert!(may(&s.f.owner) && may(&reader()));
    let c = crate::store::open(&root.dir).unwrap();
    let file = s.path().join(FILE);
    let text = std::fs::read_to_string(&file).unwrap();
    // The row alone.
    std::fs::remove_file(&file).unwrap();
    assert!(may(&reader()) && refuse_write(&root.dir, NAME).is_err());
    std::fs::write(&file, &text).unwrap();
    // A row that says something else, then none: only the owner reads.
    c.execute("UPDATE archived_repos SET marker = replace(marker, 'reader\"', 'someone\"')", []).unwrap();
    let someone = Principal { agent: Some("someone".into()), ..reader() };
    assert!(may(&s.f.owner) && !may(&reader()) && !may(&someone) && refuse_write(&root.dir, NAME).is_err());
    c.execute("DELETE FROM archived_repos", []).unwrap();
    assert!(may(&s.f.owner) && !may(&reader()) && refuse_write(&root.dir, NAME).is_err());
    assert_eq!(leave_out(&root.dir, vec![NAME.into(), "r".into()]), ["r"]);
    // Neither sign can be read: no one reads, nothing writes.
    std::fs::write(&file, "{").unwrap();
    assert!(!may(&s.f.owner) && refuse_write(&root.dir, NAME).is_err());
    assert!(leave_out(&root.dir, vec![NAME.into()]).is_empty());
    std::fs::write(&file, &text).unwrap();
    c.execute_batch("DROP TABLE archived_repos").unwrap();
    assert!(!may(&s.f.owner) && refuse_write(&root.dir, NAME).is_err() && refuse_write(&root.dir, "r").is_err());
    assert!(leave_out(&root.dir, vec![NAME.into(), "r".into()]).is_empty());
}

#[test]
fn the_check_names_an_archive_that_lacks_a_mark_or_has_other_refs() {
    let s = snap();
    s.register(&[]).unwrap();
    let root = &s.f.forge.root;
    let said = || match check(root).unwrap().remove(NAME).unwrap() {
        Ok((m, refs)) => format!("{} {refs}", m.owner),
        Err(e) => format!("{e:#}"),
    };
    let good = said();
    assert!(good.starts_with("person:"), "{good}");
    assert_eq!(check(root).unwrap().len(), 1, "ordinary repositories are not its business");

    let (file, aside) = (s.path().join(FILE), s.f.d.path().join("aside"));
    std::fs::rename(&file, &aside).unwrap();
    assert!(said().contains("can't be read"), "{}", said());
    std::fs::rename(&aside, &file).unwrap();

    // A ref moved behind mf's back, as plain git can.
    let plain = |args: &[&str]| assert!(std::process::Command::new("git").arg("--git-dir").arg(s.path()).args(args).status().unwrap().success());
    plain(&["update-ref", "refs/heads/more", crate::base::MAIN]);
    assert!(said().contains("are not those registered"), "{}", said());
    plain(&["update-ref", "-d", "refs/heads/more"]);
    assert_eq!(said(), good);

    std::fs::rename(s.path(), &aside).unwrap();
    assert!(said().contains("the repository is not there"), "{}", said());
    std::fs::rename(&aside, s.path()).unwrap();
    let c = crate::store::open(&root.dir).unwrap();
    c.execute("UPDATE archived_repos SET marker = replace(marker, '[]', '[\"x\"]')", []).unwrap();
    assert!(said().contains("differ"), "{}", said());
    c.execute("DELETE FROM archived_repos", []).unwrap();
    assert!(said().contains("mf.db is missing"), "{}", said());
    c.execute("DROP TABLE archived_repos", []).unwrap();
    assert!(said().contains("mf.db is missing"), "{}", said());

    // It reads only: an mf.db that is missing stays so.
    let bare = Root::new(s.f.d.path().join("no-db"));
    std::fs::create_dir_all(bare.repos_dir()).unwrap();
    assert!(check(&bare).is_err() && !bare.dir.join(crate::store::FILE).exists());
}
