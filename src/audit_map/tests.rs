use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

fn map_of(pairs: &[(&str, &str)]) -> Arc<Map> {
    Arc::new(pairs.iter().map(|(o, n)| (o.to_string(), n.to_string())).collect())
}

fn rewrite_line(seq: u64) -> String {
    json_line(serde_json::json!({"seq": seq, "event": EVENT, "map": {"package": "history-map", "version": "1", "sha256": "00"}}))
}

fn json_line(v: Value) -> String {
    serde_json::to_string(&v).unwrap()
}

#[test]
fn a_map_is_old_new_lines_with_an_optional_header_and_dropped_commits_left_out() {
    let m = parse_map(&format!("old new\n{A} {B}\n\n{C} {}\n", "0".repeat(40))).unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m[A], B);
    assert!(parse_map(&format!("{A}\n")).is_err());
    assert!(parse_map(&format!("{A} {B}\nold new\n")).is_err(), "a header only first");
    assert!(parse_map("abc def\n").is_err());
}

#[test]
fn a_log_without_a_rewrite_line_reads_exactly_as_it_is() {
    let text = format!("{}\n{}\n", json_line(serde_json::json!({"seq":1,"event":"merge","sha":A})), "not json");
    let (out, warnings) = translate(&text, |_| panic!("no map is loaded without a rewrite line"));
    assert_eq!(out, text);
    assert!(warnings.is_empty());
}

#[test]
fn ids_before_the_rewrite_line_are_translated_and_after_it_kept() {
    let before = json_line(serde_json::json!({"seq":1,"event":"merge","sha":A,"prev":A,"main":{"from":A,"to":C},"list":[A]}));
    let after = json_line(serde_json::json!({"seq":3,"event":"merge","sha":A}));
    let text = format!("{before}\n{}\n{after}\n", rewrite_line(2));
    let (out, warnings) = translate(&text, |m| {
        assert_eq!(m.package, "history-map");
        assert_eq!(m.file, DEFAULT_FILE);
        Ok(map_of(&[(A, B)]))
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    let lines: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines[0]["sha"], B);
    assert_eq!(lines[0]["main"]["from"], B);
    assert_eq!(lines[0]["main"]["to"], C, "an id the map doesn't hold stays");
    assert_eq!(lines[0]["list"][0], B);
    assert_eq!(lines[0]["prev"], A, "the chain's own hashes are never touched");
    assert_eq!(lines[2]["sha"], A, "a line after the rewrite has the new history's ids already");
}

#[test]
fn a_map_that_cant_be_used_is_said_and_the_old_ids_stay() {
    let before = json_line(serde_json::json!({"seq":1,"event":"merge","sha":A}));
    let text = format!("{before}\n{}\n", rewrite_line(2));
    let (out, warnings) = translate(&text, |_| bail!("no such file"));
    assert_eq!(out.lines().next().unwrap(), before);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("history-map 1") && warnings[0].contains("no such file") && warnings[0].contains("keep their old commit ids"), "{warnings:?}");
    // A line that names no map.
    let text = format!("{before}\n{}\n", json_line(serde_json::json!({"seq":2,"event":EVENT})));
    let (out, warnings) = translate(&text, |_| panic!("nothing to load"));
    assert_eq!(out.lines().next().unwrap(), before);
    assert!(warnings[0].contains("names no map"), "{warnings:?}");
}

#[test]
fn an_id_from_before_two_rewrites_goes_through_both_maps() {
    let text = format!("{}\n{}\n{}\n", json_line(serde_json::json!({"seq":1,"event":"merge","sha":A})), rewrite_line(2), rewrite_line(3));
    let mut n = 0;
    let (out, _) = translate(&text, |_| {
        n += 1;
        Ok(if n == 1 { map_of(&[(A, B)]) } else { map_of(&[(B, C)]) })
    });
    let first: Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
    assert_eq!(first["sha"], C);
}

#[test]
fn a_map_with_the_wrong_sha_is_never_used_and_map_names_stay_inside_the_store() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("commit-map.txt");
    std::fs::write(&p, format!("{A} {B}\n")).unwrap();
    let sha = hex::encode(Sha256::digest(std::fs::read(&p).unwrap()));
    assert_eq!(load_map(&p, &sha).unwrap()[A], B);
    let e = format!("{:#}", load_map(&p, &"0".repeat(64)).unwrap_err());
    assert!(e.contains("not the"), "{e}");
    // An edit after a good load isn't hidden by the cache.
    std::fs::write(&p, format!("{A} {C}\n\n")).unwrap();
    assert!(load_map(&p, &sha).is_err());
    let m = |package: &str, version: &str, file: &str| MapRef { package: package.into(), version: version.into(), file: file.into(), sha256: String::new() };
    assert!(map_path(d.path(), "r", &m("..", "1", DEFAULT_FILE)).is_err());
    assert!(map_path(d.path(), "r", &m("p", "1", "../x")).is_err());
    assert_eq!(map_path(d.path(), "r", &m("p", "1", DEFAULT_FILE)).unwrap(), d.path().join("r/p/1/commit-map.txt"));
}

/// A repo whose branch mf merged, then a rewrite of its history: the merge's commit gets a new
/// id, main is switched, and the map is published as a package.
#[test]
fn after_a_recorded_rewrite_readers_see_new_ids_verify_sees_the_raw_log_and_a_bad_map_is_said() {
    let f = crate::testfx::fx();
    let head = f.commit("agent/mf-1-a", Some("main"), "a");
    f.note_on(&head, "refs/heads/agent/mf-1-a", "pass", 1, "2026-12-24T10:00:00Z");
    f.forge.merge(&f.owner, "r", "agent/mf-1-a").unwrap();
    let bare = |args: &[&str]| {
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let old_main = bare(&["rev-parse", "main"]);
    assert_eq!(old_main, head);
    let raw_head = crate::audit::verify_repo(&f.bare, None).unwrap().head;
    // The rewrite: the same tree, a new message, so a new id.
    let parent = bare(&["rev-parse", "main^"]);
    let tree = bare(&["rev-parse", "main^{tree}"]);
    let new_main = bare(&["commit-tree", &tree, "-p", &parent, "-m", "a, rewritten"]);
    let dir = f.forge.root.dir.join("packages/r/history-map/1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(DEFAULT_FILE), format!("{parent} {parent}\n{old_main} {new_main}\n")).unwrap();
    let w = Rewrite { repo_name: "r", old_main: &old_main, new_main: &new_main, package: "history-map", version: "1", file: DEFAULT_FILE, sha256: None, archive: "refs/archive/old-main" };
    let e = format!("{:#}", record(&f.forge.root, &w).unwrap_err());
    assert!(e.contains("record the rewrite once main is switched"), "{e}");
    crate::git::set_ref(&f.bare, crate::base::MAIN, &new_main, "the rewrite").unwrap();
    let wrong = "0".repeat(64);
    assert!(record(&f.forge.root, &Rewrite { sha256: Some(&wrong), ..w }).is_err(), "a sha the operator gave must match");
    let line = record(&f.forge.root, &Rewrite { repo_name: "r", old_main: &old_main, new_main: &new_main, package: "history-map", version: "1", file: DEFAULT_FILE, sha256: None, archive: "refs/archive/old-main" }).unwrap();
    assert_eq!((line["commits"].as_u64(), line["changed"].as_u64()), (Some(2), Some(1)), "{line}");
    let again = Rewrite { repo_name: "r", old_main: &old_main, new_main: &new_main, package: "history-map", version: "1", file: DEFAULT_FILE, sha256: None, archive: "x" };
    assert!(format!("{:#}", record(&f.forge.root, &again).unwrap_err()).contains("already recorded"));

    // Readers: the merge reads as new main's commit.
    let log = read(&f.bare).unwrap();
    assert!(log.warnings.is_empty(), "{:?}", log.warnings);
    assert!(log.text.contains(&new_main) && !log.text.lines().next_back().unwrap().is_empty());
    let merge: Value = log.text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|v| v["event"] == "merge").unwrap();
    assert_eq!(merge["sha"], new_main.as_str());
    // As rewrite.py does: refs/mf/merged/<branch>/<id12> renamed to the new id.
    let old_arc = crate::archive::archive_ref("refs/heads/agent/mf-1-a", &old_main).unwrap();
    assert!(crate::git::resolve(&f.bare, &old_arc).unwrap().is_some(), "the merge archived the branch");
    bare(&["update-ref", "-d", &old_arc]);
    bare(&["update-ref", &crate::archive::archive_ref("refs/heads/agent/mf-1-a", &new_main).unwrap(), &new_main]);
    assert_eq!(crate::archive::archived_head(&f.bare, "refs/heads/agent/mf-1-a").unwrap().as_deref(), Some(new_main.as_str()));
    // verify: the raw log, with the head from before the rewrite still in it.
    let c = crate::audit::verify_repo(&f.bare, Some(&raw_head)).unwrap();
    assert!(c.lines >= 2);

    // The map edited after the line: never guessed at; the old ids stay and the reader is told.
    std::fs::write(dir.join(DEFAULT_FILE), format!("{old_main} {parent}\n")).unwrap();
    let log = read(&f.bare).unwrap();
    assert_eq!(log.warnings.len(), 1, "{:?}", log.warnings);
    assert!(log.warnings[0].contains("sha256"), "{:?}", log.warnings);
    let merge: Value = log.text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|v| v["event"] == "merge").unwrap();
    assert_eq!(merge["sha"], old_main.as_str());
    // And gone.
    std::fs::remove_file(dir.join(DEFAULT_FILE)).unwrap();
    assert_eq!(read(&f.bare).unwrap().warnings.len(), 1);
    crate::audit::verify_repo(&f.bare, Some(&raw_head)).unwrap();
}
