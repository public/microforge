use super::*;
use crate::testfx::{Fx, fx, fx_of};
use std::cell::RefCell;

const ON: &str = "repo = \"public/microforge\"\njobs = [\"ci/test\"]\npush_main = true\n";

/// mf with main's setting, and a bare repo standing in for GitHub's (its git over file://).
struct T {
    f: Fx,
    github: PathBuf,
    http: Http,
}

fn setup(setting: &str) -> T {
    setup_of("sha1", setting)
}

/// `setup` with mf's repo and GitHub's in git's object format `format`.
fn setup_of(format: &'static str, setting: &str) -> T {
    let f = fx_of(format);
    std::fs::write(f.forge.root.config.with_file_name(REPOS_FILE), "[repos]\nr = \"public/microforge\"\n").unwrap();
    f.commit_file("main", Some("main"), SETTING, setting);
    let dir = f.d.path().join("gh");
    let github = dir.join("public/microforge.git");
    init_bare(&github, format).unwrap();
    let http = Http { api: "http://127.0.0.1:1".into(), git: format!("file://{}", dir.display()), repo: "public/microforge".into(), ca: None, agent: ureq::agent(), format };
    T { f, github, http }
}

impl T {
    fn main(&self) -> String {
        String::from_utf8(git_out(&self.f.bare, &["rev-parse", "main"]).unwrap()).unwrap().trim().to_string()
    }
    fn githubs_main(&self) -> Option<String> {
        git_out(&self.github, &["rev-parse", "--verify", "refs/heads/main"]).ok().map(|o| String::from_utf8(o).unwrap().trim().to_string())
    }
    fn allowed(&self) -> Allowed {
        Allowed::check(&self.f.forge.root, "r", &self.f.bare).unwrap().expect("r is listed")
    }
    /// The GitHub box as it runs: mf's request, `mf ci github-box`'s program, mf reading its result.
    fn push<'a>(&'a self, n: &'a RefCell<usize>) -> impl Fn(&Path, &Allowed, &str) -> std::result::Result<(), String> + 'a {
        move |repo, s, sha| {
            *n.borrow_mut() += 1;
            let dir = tempfile::tempdir().unwrap();
            let req = write_request(repo, s, sha, &dir.path().join("box")).map_err(|e| format!("{e:#}"))?;
            let out = dir.path().join("result.json");
            github_box(&self.http, &dir.path().join("box/req.json"), &out, TEST_PATIENCE).map_err(|e| format!("{e:#}"))?;
            read_result(&out, &req)
        }
    }
    fn state(&self) -> State {
        load(&crate::store::open(&self.f.forge.root.dir).unwrap(), "r").unwrap()
    }
}

fn tick_at(t: &T, now: i64, push: &dyn Fn(&Path, &Allowed, &str) -> std::result::Result<(), String>, told: &RefCell<Vec<String>>) {
    tick(&t.f.forge.root, "r", now, push, &|kind, summary, _| told.borrow_mut().push(format!("{kind}: {summary}"))).unwrap();
}

#[test]
fn main_goes_to_github_as_a_fast_forward_and_merges_in_a_row_are_one_push_of_main_as_it_is() {
    let t = setup(ON);
    let (n, told) = (RefCell::new(0), RefCell::new(vec![]));
    let push = t.push(&n);
    tick_at(&t, 1000, &push, &told);
    assert_eq!(t.githubs_main(), Some(t.main()), "all of main went, from its bundle");
    let st = t.state();
    assert_eq!((st.pushed.as_deref(), st.pushed_at, st.behind_since, st.github.as_str()), (Some(t.main().as_str()), Some(1000), None, "public/microforge"));
    // Nothing moved: no box.
    tick_at(&t, 1060, &push, &told);
    assert_eq!(*n.borrow(), 1);
    // Two merges, then one look: one push, of main as it is.
    t.f.commit("main", None, "a.rs");
    t.f.commit("main", None, "b.rs");
    tick_at(&t, 1120, &push, &told);
    assert_eq!(*n.borrow(), 2);
    assert_eq!(t.githubs_main(), Some(t.main()));
    assert!(told.borrow().is_empty(), "never behind for long: {:?}", told.borrow());
    let lines = status(&t.f.forge.root, None).unwrap().concat();
    assert!(lines.contains("r -> GitHub public/microforge") && lines.contains(&format!("main pushed {}", &t.main()[..12])), "{lines}");
}

#[test]
fn a_main_github_has_moved_past_is_refused_never_forced_tried_again_and_the_watchers_hear_once_each_way() {
    let t = setup(ON);
    let (n, told) = (RefCell::new(0), RefCell::new(vec![]));
    let push = t.push(&n);
    tick_at(&t, 0, &push, &told);
    let first = t.main();
    // Someone else's commit on GitHub's main: mf's next main isn't a fast-forward of it.
    let tree = String::from_utf8(git_out(&t.github, &["hash-object", "-t", "tree", "-w", "/dev/null"]).unwrap()).unwrap().trim().to_string();
    let theirs = String::from_utf8(Command::new("git").arg("--git-dir").arg(&t.github).args(["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", &tree, "-p", &first, "-m", "theirs"]).output().unwrap().stdout).unwrap().trim().to_string();
    git_out(&t.github, &["update-ref", "refs/heads/main", &theirs]).unwrap();
    t.f.commit("main", None, "a.rs");
    tick_at(&t, 100, &push, &told);
    assert_eq!(t.githubs_main().as_deref(), Some(theirs.as_str()), "never forced");
    let st = t.state();
    assert_eq!((st.failures, st.next_try, st.behind_since), (1, 100 + RETRY, Some(100)));
    assert!(st.error.as_deref().is_some_and(|e| e.contains("rejected") || e.contains("fast-forward")), "git's own words: {:?}", st.error);
    // Not before its time; then again, minutes apart.
    tick_at(&t, 200, &push, &told);
    assert_eq!(*n.borrow(), 2);
    tick_at(&t, 100 + RETRY, &push, &told);
    assert_eq!(*n.borrow(), 3);
    assert!(told.borrow().is_empty(), "not yet 15 minutes");
    // Past 15 minutes behind: the watchers hear once, with why.
    tick_at(&t, 100 + BEHIND + 1, &push, &told);
    tick_at(&t, 100 + BEHIND + 61, &push, &told);
    assert_eq!(told.borrow().len(), 1, "{:?}", told.borrow());
    assert!(told.borrow()[0].starts_with("github_main_behind: GitHub's main (public/microforge) is behind mf's since 1970-01-01 00:01 UTC: GitHub's main has commits that mf's main lacks"), "{:?}", told.borrow());
    let lines = status(&t.f.forge.root, Some("r")).unwrap().concat();
    assert!(lines.contains("behind since") && lines.contains("failure(s) in a row"), "{lines}");
    // GitHub's commit gone again (by a human): the next try goes, and they hear it caught up, once.
    git_out(&t.github, &["update-ref", "refs/heads/main", &first]).unwrap();
    tick_at(&t, 100 + BEHIND + 2 * RETRY, &push, &told);
    assert_eq!(t.githubs_main(), Some(t.main()));
    tick_at(&t, 100 + BEHIND + 3 * RETRY, &push, &told);
    assert_eq!(told.borrow().len(), 2, "{:?}", told.borrow());
    assert!(told.borrow()[1].starts_with("github_main_caught_up: "), "{:?}", told.borrow());
    assert_eq!(t.state().failures, 0);
}

#[test]
fn main_goes_to_github_in_either_object_format_and_parted_mains_are_said_in_plain_words() {
    for (format, len) in [("sha1", 40), ("sha256", 64)] {
        let t = setup_of(format, ON);
        let (n, told) = (RefCell::new(0), RefCell::new(vec![]));
        let push = t.push(&n);
        // The first push, into an empty repository.
        tick_at(&t, 0, &push, &told);
        assert_eq!((t.main().len(), t.githubs_main()), (len, Some(t.main())), "{format}: {:?}", t.state().error);
        // The second, after main moved.
        t.f.commit("main", None, "a.rs");
        tick_at(&t, 100, &push, &told);
        assert_eq!(t.githubs_main(), Some(t.main()), "{format}: {:?}", t.state().error);
        // A branch of mf's goes with a delete, from a scratch repository of the same format.
        t.http.push(&t.f.bare, &t.main(), "mf/x").unwrap();
        t.http.delete("mf/x").unwrap();
        assert!(git_out(&t.github, &["rev-parse", "--verify", "refs/heads/mf/x"]).is_err(), "{format}");
        // The mains part: GitHub's has a commit mf's lacks. Ahead of mf's, and beside it.
        let theirs = String::from_utf8(Command::new("git").arg("--git-dir").arg(&t.github).args(["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", &format!("{}^{{tree}}", t.main()), "-p", &t.main(), "-m", "theirs"]).output().unwrap().stdout).unwrap().trim().to_string();
        assert_eq!(theirs.len(), len, "{format}");
        git_out(&t.github, &["update-ref", "refs/heads/main", &theirs]).unwrap();
        t.f.commit("main", None, "b.rs");
        tick_at(&t, 200, &push, &told);
        assert_eq!(t.githubs_main().as_deref(), Some(theirs.as_str()), "{format}: never forced");
        let why = t.state().error.unwrap();
        assert!(why.starts_with(MAINS_PARTED) && why.contains("git said: git:") && why.contains("rejected"), "{format}: {why}");
        tick_at(&t, 200 + BEHIND + 1, &push, &told);
        assert!(told.borrow()[0].starts_with("github_main_behind: ") && told.borrow()[0].contains(MAINS_PARTED), "{format}: {:?}", told.borrow());
        let lines = status(&t.f.forge.root, Some("r")).unwrap().concat();
        assert!(lines.contains(MAINS_PARTED), "{format}: {lines}");
    }
    // Only a full id of one of the two, in lowercase.
    for (id, ok) in [("a".repeat(40), true), ("a".repeat(64), true), ("a".repeat(39), false), ("a".repeat(41), false), ("a".repeat(63), false), ("a".repeat(65), false), ("A".repeat(64), false), ("g".repeat(64), false)] {
        assert_eq!(sha_ok(&id), ok, "{id}");
    }
}

#[test]
fn a_failed_push_survives_a_restart_and_a_push_mf_didnt_hear_of_goes_again_harmlessly() {
    let t = setup(ON);
    let told = RefCell::new(vec![]);
    // GitHub gives no answer: recorded in mf.db, which is all a restarted mf has.
    tick_at(&t, 0, &|_, _, _| Err("git: unable to access: 503".into()), &told);
    assert_eq!(t.state().failures, 1);
    assert_eq!(t.githubs_main(), None);
    // mf restarts: the new one's first look at its time pushes main.
    let n = RefCell::new(0);
    let push = t.push(&n);
    tick_at(&t, RETRY, &push, &told);
    assert_eq!((t.githubs_main(), *n.borrow()), (Some(t.main()), 1));
    // A box that pushed while mf restarted under it: mf pushes again, and GitHub has it already.
    t.f.commit("main", None, "a.rs");
    push(&t.f.bare, &t.allowed(), &t.main()).unwrap();
    tick_at(&t, RETRY + 60, &push, &told);
    assert_eq!(t.state().pushed, Some(t.main()));
    assert_eq!(t.state().failures, 0);
}

#[test]
fn without_push_main_on_main_no_box_starts_and_nothing_is_kept() {
    let t = setup("repo = \"public/microforge\"\njobs = [\"ci/test\"]\n");
    let told = RefCell::new(vec![]);
    tick_at(&t, 0, &|_, _, _| panic!("no box"), &told);
    assert_eq!(t.state(), State::default());
    assert!(status(&t.f.forge.root, None).unwrap().is_empty());
    // A branch's own setting never turns it on: main's alone counts.
    t.f.commit_file("agent/x", Some("main"), SETTING, ON);
    tick_at(&t, 60, &|_, _, _| panic!("no box"), &told);
}

#[test]
fn a_listed_repo_without_a_github_setting_does_nothing_at_all() {
    // The server's github.toml names the repo, but main has no .mf/github.toml: no box, no state,
    // no status line, no notice.
    let f = fx();
    std::fs::write(f.forge.root.config.with_file_name(REPOS_FILE), "[repos]\nr = \"public/microforge\"\n").unwrap();
    f.commit("main", None, "a.rs");
    let told = RefCell::new(vec![]);
    tick(&f.forge.root, "r", 0, &|_, _, _| panic!("no push-main box"), &|kind, summary, _| told.borrow_mut().push(format!("{kind}: {summary}"))).unwrap();
    let c = crate::store::open(&f.forge.root.dir).unwrap();
    assert_eq!(load(&c, "r").unwrap(), State::default());
    assert!(status(&f.forge.root, Some("r")).unwrap().is_empty());
    assert!(told.borrow().is_empty());
}

#[test]
fn a_push_of_main_pushes_main_alone_and_a_job_never_pushes_main() {
    let req = BoxRequest { repo: "o/r".into(), branch: "main".into(), commit: "a".repeat(40), bundle: "main.bundle".into(), timeout_s: 60, sweep_prefix: None, live: vec![], delete: vec![], main: true, pickup: false, known_run: None };
    req.check().unwrap();
    for bad in [
        BoxRequest { branch: "mf/r/1/x".into(), ..req.clone() },
        BoxRequest { delete: vec!["mf/r/1/x".into()], ..req.clone() },
        BoxRequest { sweep_prefix: Some("mf/r/".into()), ..req.clone() },
    ] {
        assert!(bad.check().unwrap_err().to_string().contains("main alone"), "{bad:?}");
    }
    assert!(BoxRequest { main: false, ..req.clone() }.check().unwrap_err().to_string().contains("not one of mf's"));
    // A job's request reads as before, without the field.
    let json = serde_json::to_value(BoxRequest { main: false, ..req }).unwrap();
    assert!(json.get("main").is_none(), "{json}");
}

/// The box's stand-in: main pushed, as `mf ci github-box` says it.
fn box_pushes(r: &BoxRequest) -> String {
    let res = BoxResult { commit: r.commit.clone(), branch: r.branch.clone(), run_id: None, conclusion: "pushed".into(), why: None, deleted: vec![], terminal: false, out: None };
    format!("cat \"$MF_BOX/req.json\"; printf '%s' '{}' > \"$MF_BOX/result.json\"", serde_json::to_string(&res).unwrap())
}

#[test]
fn a_server_denial_sends_no_push_main_box_and_says_why_in_state_status_and_notice() {
    let t = setup(ON);
    let file = t.f.forge.root.config.with_file_name("github.toml");
    std::fs::write(&file, "[repos]\nother = \"public/microforge\"\n").unwrap();
    let told = RefCell::new(vec![]);
    tick_at(&t, 0, &|_, _, _| panic!("no box"), &told);
    let st = t.state();
    assert_eq!((st.failures, st.next_try, st.behind_since), (0, 0, Some(0)));
    assert!(st.error.as_deref().is_some_and(|e| e.contains("r is not listed in github.toml")), "{:?}", st.error);
    let lines = status(&t.f.forge.root, Some("r")).unwrap().concat();
    assert!(lines.contains("r is not listed in github.toml") && !lines.contains("failure(s) in a row"), "{lines}");
    tick_at(&t, BEHIND + 1, &|_, _, _| panic!("no box"), &told);
    assert_eq!(told.borrow().len(), 1, "{:?}", told.borrow());
    assert!(told.borrow()[0].starts_with("github_main_behind: ") && told.borrow()[0].contains("r is not listed in github.toml"), "{:?}", told.borrow());
    // The server file fixed: the next look pushes and clears the denial.
    std::fs::write(&file, "[repos]\nr = \"public/microforge\"\n").unwrap();
    let (n, told2) = (RefCell::new(0), RefCell::new(vec![]));
    let push = t.push(&n);
    tick_at(&t, BEHIND + 2, &push, &told2);
    assert_eq!(*n.borrow(), 1);
    let st = t.state();
    assert_eq!((st.failures, st.next_try, st.behind_since), (0, 0, None));
    assert!(st.error.is_none(), "{:?}", st.error);
    assert!(told2.borrow().iter().any(|s| s.starts_with("github_main_caught_up: ")), "{:?}", told2.borrow());
}

#[test]
fn a_missing_or_broken_server_list_sends_no_push_main_box() {
    for (server, want) in [
        (None, "github.toml is missing"),
        (Some("[repos]\nr = \"someone/else\"\n"), "lists someone/else for r"),
        (Some("[repos]\nr = \"public/microforge\"\nother = \"Public/MicroForge\"\n"), "both name GitHub repo"),
        (Some("[repos]\nr = \"public/microforge\"\n[extra]\nx = 1\n"), "unknown"),
        (Some("[repos]\nr = \"public/microforge\n"), "github.toml is unreadable"),
    ] {
        let t = setup(ON);
        let file = t.f.forge.root.config.with_file_name("github.toml");
        match server {
            Some(text) => std::fs::write(&file, text).unwrap(),
            None => std::fs::remove_file(&file).unwrap_or(()),
        }
        let told = RefCell::new(vec![]);
        tick_at(&t, 0, &|_, _, _| panic!("no box"), &told);
        let st = t.state();
        assert_eq!((st.failures, st.next_try, st.behind_since), (0, 0, Some(0)), "{server:?}");
        assert!(st.error.as_deref().is_some_and(|e| e.contains(want)), "{server:?}: {:?}", st.error);
    }
}

#[test]
fn a_second_repo_naming_the_same_github_repo_sends_no_main_box() {
    let t = setup(ON);
    let other = t.f.forge.root.repo_path("other").unwrap();
    let o = Command::new("git").args(["init", "--quiet", "--bare"]).arg(&other).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = Command::new("git").arg("--git-dir").arg(&other).args(["fetch", "--quiet", &t.f.bare.to_string_lossy(), "refs/heads/main:refs/heads/main"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let told = RefCell::new(vec![]);
    let work = t.f.d.path().join("work");
    tick(&t.f.forge.root, "other", 10, &|_, _, _| panic!("no main box"), &|kind, summary, _| told.borrow_mut().push(format!("{kind}: {summary}"))).unwrap();
    let c = crate::store::open(&t.f.forge.root.dir).unwrap();
    let st = load(&c, "other").unwrap();
    assert_eq!((st.failures, st.next_try, st.behind_since), (0, 0, Some(10)));
    assert!(st.error.as_deref().is_some_and(|e| e.contains("other is not listed in github.toml")), "{:?}", st.error);
    assert!(work.read_dir().is_err() || work.read_dir().unwrap().next().is_none(), "no main request written");
    let lines = status(&t.f.forge.root, Some("other")).unwrap().concat();
    assert!(lines.contains("other is not listed in github.toml") && !lines.contains("failure(s) in a row"), "{lines}");
}

#[test]
fn main_goes_from_a_github_box_with_the_jobs_zone_and_token_never_from_mf() {
    use crate::ci_github::tests::{BOXES, github_gateway, runner};
    let _one = BOXES.lock().unwrap_or_else(|e| e.into_inner());
    reset_off();
    let t = setup(ON);
    let s = t.allowed();
    let (gw, asks) = github_gateway(t.f.d.path().join("boxes"), None);
    *BOX_COMMAND.lock().unwrap() = Some(box_pushes);
    let work = t.f.d.path().join("work");
    push_in_box(&runner(gw.clone()), &work, &t.f.bare, &s, &t.main()).unwrap();
    let args = asks.lock().unwrap()[0].clone();
    assert_eq!(args["name"], BOX_NAME);
    assert_eq!((&args["zone"]["reach"], &args["zone"]["inject"]), (&box_zone(&s)["reach"], &box_zone(&s)["inject"]), "{args}");
    // Past the server's GitHub boxes it waits for the next look; a box that says nothing pushed nothing.
    let full = crate::ci_spawn::SpawnRunner { github_boxes: 0, ..runner(gw.clone()) };
    assert!(push_in_box(&full, &work, &t.f.bare, &s, &t.main()).unwrap_err().contains("github_boxes"));
    *BOX_COMMAND.lock().unwrap() = Some(|_| "exit 0".into());
    assert!(push_in_box(&runner(gw), &work, &t.f.bare, &s, &t.main()).unwrap_err().contains("no result"));
    *BOX_COMMAND.lock().unwrap() = None;
}

// mf-0pb6: each state's facts, and `mf mirror status`'s whole text for it, byte for byte.

fn read(root: &Root) -> Facts {
    facts(root, &crate::store::open(&root.dir).unwrap(), "r").unwrap()
}

fn yes(push_main: bool) -> Configured {
    Configured::Yes { github: "public/microforge".into(), jobs: vec!["ci/test".into()], push_main }
}

fn shown(root: &Root) -> String {
    status(root, Some("r")).unwrap().concat()
}

fn keep(root: &Root, st: &State) {
    save(&crate::store::open(&root.dir).unwrap(), "r", st).unwrap();
}

const HEAD: &str = "r -> GitHub public/microforge (main, after each move)\n";

fn pushed_state() -> State {
    State { github: "public/microforge".into(), pushed: Some("0123456789abcdef0123456789abcdef01234567".into()), pushed_at: Some(0), ..State::default() }
}

#[test]
fn status_of_a_pushed_main_says_the_commit_and_time() {
    let t = setup(ON);
    keep(&t.f.forge.root, &pushed_state());
    let f = read(&t.f.forge.root);
    assert_eq!(f, Facts { repo: "r".into(), setting: yes(true), main: pushed_state() });
    assert_eq!(f.unused(&t.f.forge.root), None);
    assert_eq!(shown(&t.f.forge.root), format!("{HEAD}  main pushed 0123456789ab at 1970-01-01 00:00 UTC\n"));
}

#[test]
fn status_without_push_main_says_nothing_until_main_has_been_pushed() {
    let t = setup("repo = \"public/microforge\"\njobs = [\"ci/test\"]\n");
    let f = read(&t.f.forge.root);
    assert_eq!((&f.setting, &f.main, f.listed()), (&yes(false), &State::default(), false));
    assert_eq!(f.unused(&t.f.forge.root), None);
    assert_eq!(shown(&t.f.forge.root), "");
    keep(&t.f.forge.root, &pushed_state());
    assert_eq!(shown(&t.f.forge.root), format!("{HEAD}  main pushed 0123456789ab at 1970-01-01 00:00 UTC\n"));
}

#[test]
fn status_of_a_failing_push_says_since_when_and_why() {
    let t = setup(ON);
    let st = State { behind_since: Some(60), failures: 2, error: Some("GitHub is off for this mf: no token".into()), ..pushed_state() };
    keep(&t.f.forge.root, &st);
    assert_eq!(read(&t.f.forge.root).main, st);
    assert_eq!(shown(&t.f.forge.root), format!("{HEAD}  main pushed 0123456789ab at 1970-01-01 00:00 UTC\n  behind since 1970-01-01 00:01 UTC (2 failure(s) in a row): GitHub is off for this mf: no token\n"));
}

#[test]
fn status_of_a_disallowed_repo_says_why_once() {
    let t = setup(ON);
    let root = &t.f.forge.root;
    std::fs::write(root.config.with_file_name(REPOS_FILE), "[repos]\n").unwrap();
    let why = format!("r is not listed in {REPOS_FILE}");
    let f = read(root);
    assert_eq!((&f.setting, f.unused(root).as_deref()), (&yes(true), Some(why.as_str())));
    assert_eq!(shown(root), format!("r -> GitHub  (main, after each move)\n  main never pushed yet\n  GitHub not used: {why}\n"));
    // Kept by the loop as the push's error: not said twice.
    keep(root, &State { github: "public/microforge".into(), behind_since: Some(60), error: Some(why.clone()), ..State::default() });
    assert_eq!(shown(root), format!("{HEAD}  main never pushed yet\n  behind since 1970-01-01 00:01 UTC: {why}\n"));
}

#[test]
fn status_of_an_unreadable_setting_is_silent_until_main_has_been_pushed() {
    let t = setup("repo = ");
    let root = &t.f.forge.root;
    let f = read(root);
    assert_eq!((&f.setting, f.listed()), (&Configured::Unreadable, false));
    assert!(f.unused(root).is_some_and(|w| w.starts_with("its GitHub setting is unreadable: ")));
    assert_eq!(shown(root), "");
    keep(root, &pushed_state());
    let why = read(root).unused(root).unwrap();
    assert!(why.starts_with("its GitHub setting is unreadable: .mf/github.toml on main"), "{why}");
    assert_eq!(shown(root), format!("{HEAD}  main pushed 0123456789ab at 1970-01-01 00:00 UTC\n  GitHub not used: {why}\n"));
}

#[test]
fn status_of_an_unconfigured_repo_is_silent() {
    let f = fx();
    let r = read(&f.forge.root);
    assert_eq!((&r.setting, &r.main, r.listed(), r.unused(&f.forge.root)), (&Configured::No, &State::default(), false, None));
    assert_eq!(shown(&f.forge.root), "");
}

// mf-uaa4.1: the same facts as the API gives them to a repo's readers.

fn api(root: &Root) -> serde_json::Value {
    let listed = GithubRepos::load(root).ok().flatten().and_then(|r| r.get("r").map(str::to_string));
    super::shown(root, &crate::store::open(&root.dir).unwrap(), "r", listed.as_deref()).unwrap()
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn the_api_names_the_repo_the_jobs_and_the_last_push() {
    let t = setup(ON);
    let root = &t.f.forge.root;
    keep(root, &pushed_state());
    assert_eq!(
        api(root),
        serde_json::json!({ "setting": "set", "connected": true, "github": "public/microforge", "url": "https://github.com/public/microforge", "reads": "public/microforge", "jobs": ["ci/test"], "push_main": true,
            "main": { "github": "public/microforge", "sha": SHA, "pushed_at": "1970-01-01T00:00:00Z" } })
    );
}

#[test]
fn the_api_says_since_when_and_why_main_is_behind_and_only_while_it_is_pushed() {
    let t = setup(ON);
    let root = &t.f.forge.root;
    let st = State { behind_since: Some(60), failures: 2, error: Some("git: To https://github.com/public/microforge\n ! [rejected] main -> main (non-fast-forward)\nerror: failed".into()), ..pushed_state() };
    keep(root, &st);
    let v = api(root);
    assert_eq!((v["main"]["behind_since"].as_str(), v["main"]["failures"].as_u64()), (Some("1970-01-01T00:01:00Z"), Some(2)));
    assert_eq!(v["main"]["error"], "git said: ! [rejected] main -> main (non-fast-forward)");
    let t = setup("repo = \"public/microforge\"\njobs = [\"ci/test\"]\n");
    keep(&t.f.forge.root, &st);
    let v = api(&t.f.forge.root);
    assert_eq!((v["push_main"].as_bool(), v["main"]["sha"].as_str(), v["main"]["behind_since"].as_str()), (Some(false), Some(SHA), None), "{v}");
}

#[test]
fn the_api_says_why_a_setting_isnt_used_without_the_servers_own_words() {
    let t = setup(ON);
    let root = &t.f.forge.root;
    let file = root.config.with_file_name(REPOS_FILE);
    std::fs::write(&file, "[repos]\n").unwrap();
    let v = api(root);
    assert_eq!((v["connected"].as_bool(), v["reason"].as_str()), (Some(false), Some("r is not listed in github.toml")), "{v}");
    // Its parse error would show other repos' lines and the server's path.
    std::fs::write(&file, "[repos]\nsecret = ").unwrap();
    let v = api(root);
    assert_eq!(v["reason"], "github.toml is unreadable (the server's log says why)", "{v}");
    assert!(!v.to_string().contains("secret"), "{v}");
    for (why, said) in [
        ("GitHub is off for this mf: node n1 refused", "GitHub is off for this mf (the server's log says why)"),
        ("its GitHub box didn't run: gateway at /srv", "its GitHub box didn't run (the server's log says why)"),
        ("making its box's directory: /srv/work: full", "making its box's directory (the server's log says why)"),
        ("its GitHub setting is unreadable: git -C /srv/r.git failed", "its GitHub setting is unreadable (the server's log says why)"),
        ("its GitHub box ended: node n1 lost /srv/nodes", "its GitHub box ended (the server's log says why)"),
        ("mf.toml's [ci]: parsing /srv/mf.toml: secret", "mf.toml's [ci] (the server's log says why)"),
        ("6 GitHub boxes are running already ([ci.spawn] github_boxes)", "all of mf's GitHub boxes are busy"),
        ("no result from the GitHub box: /srv/work/result.json", "the server's log says why"),
        ("something new about /srv", "the server's log says why"),
        ("git: remote: blocked by node n1\nfatal: unable to access 'http://node.internal/'", "git's push failed (the server's log says why)"),
        ("git: To https://github.com/o/r\n ! [rejected]        abc -> main (non-fast-forward)\nremote: node n1\nerror: failed", "git said: ! [rejected] abc -> main (non-fast-forward)"),
        ("its GitHub box exited 2", "its GitHub box exited 2"),
        ("git: no end after 120s", "git: no end after 120s"),
        ("secret /srv is not listed in github.toml", "the server's log says why"),
    ] {
        assert_eq!(super::for_readers(why), said);
    }
}

#[test]
fn the_api_says_github_is_off_while_the_server_holds_it_off() {
    // A repo of its own: the "off" memory is the process's.
    let t = setup("repo = \"public/off-for-uaa41\"\njobs = [\"ci/test\"]\n");
    let root = &t.f.forge.root;
    std::fs::write(root.config.with_file_name(REPOS_FILE), "[repos]\nr = \"public/off-for-uaa41\"\n").unwrap();
    assert_eq!(api(root)["connected"], true);
    set_off("public/off-for-uaa41", "no node may take its box");
    let v = api(root);
    assert_eq!((v["connected"].as_bool(), v["reason"].as_str()), (Some(false), Some("GitHub is off for this mf (the server's log says why)")), "{v}");
}

#[test]
fn the_api_has_a_never_pushed_unreadable_settings_reason() {
    let t = setup("repo = ");
    let v = api(&t.f.forge.root);
    assert_eq!((v["setting"].as_str(), v["connected"].as_bool(), &v["main"]), (Some("unreadable"), Some(false), &serde_json::json!({})), "{v}");
    assert!(v["reason"].as_str().is_some_and(|w| w.starts_with("its GitHub setting is unreadable: .mf/github.toml on main") && !w.contains('\n')), "{v}");
}

#[test]
fn the_api_says_a_repo_without_a_setting_is_not_connected() {
    let f = fx();
    assert_eq!(api(&f.forge.root), serde_json::json!({ "setting": "none", "connected": false, "main": {} }));
}
