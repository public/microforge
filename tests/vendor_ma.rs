//! scripts/vendor-ma.sh and scripts/ma-behind.sh (mf-vgpf), on a made-up ma: what is copied into
//! assets/ma, what is removed from it, and how far behind ma's main the copy is said to be.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// What the made-up ma has that is copied, "<in ma> <in assets/ma>".
const COPIED: [(&str, &str); 12] = [
    ("src/ma.css", "ma.css"),
    ("src/styles/base.css", "styles/base.css"),
    ("src/fonts/A.woff2", "fonts/A.woff2"),
    ("src/fonts/A-OFL.txt", "fonts/A-OFL.txt"),
    ("docs/reference/core.md", "docs/reference/core.md"),
    ("docs/how-to/build-a-screen.md", "docs/how-to/build-a-screen.md"),
    ("docs/tutorials/first-screen.md", "docs/tutorials/first-screen.md"),
    ("docs/explanation/motion.md", "docs/explanation/motion.md"),
    ("skills/review/SKILL.md", "skills/review/SKILL.md"),
    ("skills/review/more/x.md", "skills/review/more/x.md"),
    ("LICENSE", "LICENSE"),
    ("DESIGN.md", "DESIGN.md"),
];
/// And what it has that is not.
const LEFT: [&str; 5] = ["docs/explanation/research/01.md", "docs/README.md", "src/core/checks.ts", "core/checks.js", "package.json"];

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn run(dir: &Path, program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

fn said(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn ok(o: Output) -> String {
    assert!(o.status.success(), "{}", said(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A repository with our scripts in it, and a made-up ma beside it.
fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let (app, ma) = (t.path().join("app"), t.path().join("ma"));
    for s in ["vendor-ma.sh", "ma-behind.sh"] {
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts").join(s);
        write(&app.join("scripts").join(s), &std::fs::read_to_string(from).unwrap());
    }
    for f in COPIED.iter().map(|c| c.0).chain(LEFT) {
        write(&ma.join(f), f);
    }
    (t, app, ma)
}

fn files(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = ok(run(dir, "find", &[".", "-type", "f"])).lines().map(|l| l.trim_start_matches("./").to_string()).collect();
    found.sort();
    found
}

fn vendor(app: &Path, ma: &Path) -> Output {
    run(app, "sh", &["scripts/vendor-ma.sh", ma.to_str().unwrap()])
}

#[test]
fn vendor_ma_copies_the_listed_files_and_removes_what_is_no_longer_listed() {
    let (_t, app, ma) = setup();
    let ours = app.join("assets/ma");
    write(&ours.join("VENDOR.md"), "ours\n");
    write(&ours.join("styles/gone.css"), "old\n");
    write(&ours.join("core/checks.js"), "old\n");
    ok(vendor(&app, &ma));
    let mut want: Vec<String> = COPIED.iter().map(|c| c.1.to_string()).chain(["VENDOR.md".to_string()]).collect();
    want.sort();
    assert_eq!(files(&ours), want);
    for (from, to) in COPIED {
        assert_eq!(std::fs::read_to_string(ours.join(to)).unwrap(), from, "unchanged");
    }
    assert!(!ours.join("core").exists(), "an emptied folder goes too");
}

#[test]
fn vendor_ma_changes_nothing_when_a_listed_file_is_missing() {
    let (_t, app, ma) = setup();
    write(&app.join("assets/ma/styles/kept.css"), "old\n");
    std::fs::remove_file(ma.join("DESIGN.md")).unwrap();
    let out = vendor(&app, &ma);
    assert!(!out.status.success() && said(&out).contains("DESIGN.md"), "{}", said(&out));
    assert_eq!(files(&app.join("assets/ma")), ["styles/kept.css"]);
}

#[test]
fn vendor_ma_changes_nothing_when_a_listed_folder_is_empty() {
    for (folder, gone) in [
        ("src/styles", vec!["src/styles/base.css"]),
        ("skills", vec!["skills/review/SKILL.md", "skills/review/more/x.md"]),
        ("docs/explanation", vec!["docs/explanation/motion.md"]),
    ] {
        let (_t, app, ma) = setup();
        write(&app.join("assets/ma/styles/kept.css"), "old\n");
        for f in gone {
            std::fs::remove_file(ma.join(f)).unwrap();
        }
        assert!(ma.join(folder).is_dir(), "there, but with nothing to copy");
        let out = vendor(&app, &ma);
        assert!(!out.status.success() && said(&out).contains(folder), "{folder}: {}", said(&out));
        assert_eq!(files(&app.join("assets/ma")), ["styles/kept.css"], "{folder}");
    }
}

/// Makes `ma` a clone's work tree with everything in it committed.
fn committed(ma: &Path) {
    ok(run(ma, "git", &["init", "-q", "-b", "main"]));
    ok(run(ma, "git", &["add", "-A"]));
    ok(run(ma, "git", &["commit", "-qm", "start"]));
}

#[test]
fn vendor_ma_takes_a_clone_only_as_committed() {
    let (_t, app, ma) = setup();
    committed(&ma);
    write(&app.join("assets/ma/styles/kept.css"), "old\n");
    // Untracked, ignored or not, and edited: each stops it before anything is written.
    write(&ma.join(".git/info/exclude"), "*.swp\n");
    for (file, text) in [("src/styles/.base.css.swp", "swap"), ("skills/new.md", "new"), ("LICENSE", "edited")] {
        let before = std::fs::read_to_string(ma.join(file)).ok();
        write(&ma.join(file), text);
        let out = vendor(&app, &ma);
        assert!(!out.status.success() && said(&out).contains(file), "{file}: {}", said(&out));
        assert_eq!(files(&app.join("assets/ma")), ["styles/kept.css"], "{file}");
        match before {
            Some(t) => write(&ma.join(file), &t),
            None => std::fs::remove_file(ma.join(file)).unwrap(),
        }
    }
    // What isn't listed may be as it likes.
    write(&ma.join("README.swp"), "swap");
    ok(vendor(&app, &ma));
}

#[test]
fn ma_behind_says_up_to_date_only_when_main_is_our_commit() {
    let (_t, app, ma) = setup();
    committed(&ma);
    let commit = |file: &str| {
        write(&ma.join(file), "changed");
        ok(run(&ma, "git", &["add", "-A"]));
        ok(run(&ma, "git", &["commit", "-qm", file]));
        ok(run(&ma, "git", &["rev-parse", "HEAD"]))
    };
    let base = ok(run(&ma, "git", &["rev-parse", "HEAD"]));
    let behind = || ok(run(&app, "sh", &["scripts/ma-behind.sh", ma.to_str().unwrap()]));
    let ours = commit("src/styles/base.css");
    write(&app.join("assets/ma/VENDOR.md"), &format!("at {ours}\n"));
    // main one commit behind our copy: the clone still has our commit's objects.
    ok(run(&ma, "git", &["branch", "ours"]));
    ok(run(&ma, "git", &["reset", "-q", "--hard", &base]));
    assert!(behind().contains("NOT CHECKED") && behind().contains("not in the history"), "{}", behind());
    // main parted from our copy.
    commit("src/styles/other.css");
    assert!(behind().contains("NOT CHECKED") && behind().contains("not in the history"), "{}", behind());
    ok(run(&ma, "git", &["reset", "-q", "--hard", &ours]));
    commit("LICENSE");
    assert!(behind().ends_with("behind ma's main: 1 commit, 1 of them in files we copy"), "{}", behind());
}

#[test]
fn ma_behind_prints_no_token_of_a_url() {
    let (_t, app, _ma) = setup();
    write(&app.join("assets/ma/VENDOR.md"), &format!("at {}\n", "0".repeat(40)));
    // Nothing listens on port 1, so git fails at once and says why.
    let url = "http://someone:made-up-token@127.0.0.1:1/ma.git";
    let by_argument = run(&app, "sh", &["scripts/ma-behind.sh", url]);
    ok(run(&app, "git", &["init", "-q"]));
    ok(run(&app, "git", &["remote", "add", "origin", &url.replace("ma.git", "app.git")]));
    let by_origin = run(&app, "sh", &["scripts/ma-behind.sh"]);
    for out in [by_argument, by_origin] {
        let out = said(&out);
        assert!(out.contains("can't read http://127.0.0.1:1/ma.git"), "{out}");
        assert!(!out.contains("made-up-token") && !out.contains("someone"), "{out}");
    }
}

#[test]
fn ma_behind_counts_commits_and_those_in_files_we_copy_and_never_fails() {
    let (t, app, ma) = setup();
    ok(run(&ma, "git", &["init", "-q", "-b", "main"]));
    let commit = |file: &str| {
        write(&ma.join(file), "changed");
        ok(run(&ma, "git", &["add", "-A"]));
        ok(run(&ma, "git", &["commit", "-qm", file]));
        ok(run(&ma, "git", &["rev-parse", "HEAD"]))
    };
    let at = commit("README.md");
    write(&app.join("assets/ma/VENDOR.md"), &format!("from ma's main at {at}: more\n"));
    let behind = |url: &str| ok(run(&app, "sh", &["scripts/ma-behind.sh", url]));
    let url = ma.to_str().unwrap().to_string();
    assert!(behind(&url).starts_with("ma: up to date"), "{}", behind(&url));
    commit("src/styles/base.css");
    commit("docs/explanation/research/01.md");
    commit("src/core/checks.ts");
    commit("docs/explanation/new.md");
    assert!(behind(&url).ends_with("behind ma's main: 4 commits, 2 of them in files we copy"), "{}", behind(&url));
    // Without a URL: ma.git beside origin.
    ok(run(t.path(), "git", &["clone", "-q", "--bare", "ma", "ma.git"]));
    ok(run(&app, "git", &["init", "-q"]));
    ok(run(&app, "git", &["remote", "add", "origin", t.path().join("app.git").to_str().unwrap()]));
    assert!(behind("").contains("4 commits, 2 of them"), "{}", behind(""));
    let gone = behind(t.path().join("nothing.git").to_str().unwrap());
    assert!(gone.contains("NOT CHECKED, how far assets/ma is behind is unknown: can't read"), "{gone}");
    write(&app.join("assets/ma/VENDOR.md"), &format!("at {}\n", "0".repeat(40)));
    assert!(behind(&url).contains("has no commit"), "{}", behind(&url));
}
