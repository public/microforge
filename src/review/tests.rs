    use super::*;
    use crate::testfx::{Fx, fx};

    /// A branch from main with green CI on its head, as a review request needs.
    fn green(f: &Fx, branch: &str, file: &str) -> String {
        let sha = f.commit(branch, Some("main"), file);
        f.note_on(&sha, &format!("refs/heads/{branch}"), "pass", 1, "2026-12-09T09:00:00Z");
        sha
    }

    /// The notes as they are, whatever the store holds.
    fn notes(f: &Fx, sha: &str) -> Vec<Review> {
        crate::git::note_show(&f.bare, crate::base::REVIEW_NOTES, sha).unwrap().map(|n| serde_json::from_str(&n).unwrap()).unwrap_or_default()
    }

    /// A repo as it was before review refs: no marker, reviews only as notes.
    fn old_repo(f: &Fx) {
        let mut c = git(&f.bare);
        c.args(["update-ref", "-d", MIGRATED]);
        run(c).unwrap();
    }

    #[test]
    fn the_migration_copies_each_branchs_verdicts_in_order_once_and_leaves_the_notes() {
        let f = fx();
        old_repo(&f);
        let a = green(&f, "agent/a", "a");
        let b = green(&f, "agent/b", "b");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "changes", Some("1. rename it".into())).unwrap();
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "approve", None).unwrap();
        f.forge.review(&f.owner, "r", "agent/b", "approve", None).unwrap();
        assert!(list(&f.bare).unwrap().is_empty(), "nothing is recorded on review refs before the migration");
        let notes_before = crate::git::resolve(&f.bare, crate::base::REVIEW_NOTES).unwrap();

        assert_eq!(migrate(&f.bare).unwrap(), 2);
        let all = list(&f.bare).unwrap();
        let of = |b: &str| all.iter().find(|(_, _, d)| d.branch.as_deref() == Some(b)).unwrap().2.clone();
        assert_eq!(of("refs/heads/agent/a").verdicts, notes(&f, &a), "same verdicts, same order: verdict_since_request depends on it");
        assert_eq!(of("refs/heads/agent/b").verdicts, notes(&f, &b));
        assert!(of("refs/heads/agent/a").closed.is_none(), "an unmerged branch's review stays open");
        // History: one commit per verdict, each with the reviewed commit as its second parent.
        let head = &all.iter().find(|(_, _, d)| d.branch.as_deref() == Some("refs/heads/agent/a")).unwrap().1;
        let mut c = git(&f.bare);
        c.args(["rev-list", "--first-parent", "--count", head]);
        assert_eq!(run(c).unwrap(), "5", "the review's own root, then one commit per verdict");
        let mut c = git(&f.bare);
        c.args(["rev-parse", &format!("{head}^2")]);
        assert_eq!(run(c).unwrap(), a);

        // Once: a second run copies nothing and moves nothing; the notes are as they were.
        assert_eq!(migrate(&f.bare).unwrap(), 0);
        assert_eq!(list(&f.bare).unwrap(), all);
        assert_eq!(crate::git::resolve(&f.bare, crate::base::REVIEW_NOTES).unwrap(), notes_before);
    }

    #[test]
    fn after_the_migration_verdicts_go_to_both_and_a_merge_closes_the_branchs_review() {
        let f = fx();
        assert!(crate::git::resolve(&f.bare, MIGRATED).unwrap().is_some(), "a new repo starts on review refs");
        assert_eq!(migrate(&f.bare).unwrap(), 0);
        let a = green(&f, "agent/a", "a");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.forge.review(&f.owner, "r", "agent/a", "approve", None).unwrap();
        let all = list(&f.bare).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].2.verdicts, notes(&f, &a), "written to both");
        f.forge.merge(&f.owner, "r", "agent/a").unwrap();
        assert_eq!(list(&f.bare).unwrap()[0].2.closed.as_deref(), Some(a.as_str()), "closed by its merge, naming what landed");
        // The name comes back for new work: its review is a new one.
        let a2 = f.commit("agent/a", Some("main"), "a2");
        f.note_on(&a2, "refs/heads/agent/a", "pass", 2, "2026-12-09T10:00:00Z");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        let all = list(&f.bare).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!((all[1].0, all[1].2.verdicts.len(), all[1].2.closed.is_none()), (2, 1, true));
    }

    #[test]
    fn a_reviewed_commit_with_no_known_branch_is_its_own_closed_review() {
        // Four approvals of 2026-11-27 were given on main before anything named their branch.
        let f = fx();
        old_repo(&f);
        let sha = crate::git::resolve(&f.bare, MAIN).unwrap().unwrap();
        f.note_on(&sha, MAIN, "pass", 1, "2026-11-27T23:12:05Z");
        let r = Review { verdict: "approve".into(), actor: "alex".into(), role: crate::config::Role::Owner, on_behalf_of: None, sha: sha.clone(), at: "2026-11-27T23:12:05Z".into(), comments: Some("Reviewed.".into()), replaces: None, carried_from: None };
        crate::git::note_write(&f.bare, crate::base::REVIEW_NOTES, &sha, &serde_json::to_string(&vec![r.clone()]).unwrap()).unwrap();
        assert_eq!(migrate(&f.bare).unwrap(), 1);
        let d = list(&f.bare).unwrap().remove(0).2;
        assert_eq!((d.branch, d.commit.as_deref(), d.closed.as_deref(), d.verdicts), (None, Some(sha.as_str()), Some(sha.as_str()), vec![r]));
    }

    fn agent(user: &str) -> crate::config::Principal {
        crate::config::Principal { user: user.into(), role: crate::config::Role::Agent, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    fn thread(f: &Fx, branch: &str, id: &str) -> Thread {
        let v = f.forge.review_threads("r", branch, false).unwrap();
        serde_json::from_value(v["threads"].as_array().unwrap().iter().find(|t| t["id"] == id).unwrap().clone()).unwrap()
    }

    #[test]
    fn a_thread_on_file_lines_keeps_them_and_goes_open_addressed_resolved_by_its_rules() {
        let f = fx();
        f.git(&["checkout", "-q", "-B", "agent/t", "main"]);
        std::fs::write(f.d.path().join("w/lib.rs"), "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
        let head = f.commit("agent/t", None, "x");
        let (alex, dev1, dev2) = (f.owner.clone(), agent("dev1"), agent("dev2"));
        let open = |p: &crate::config::Principal, path: Option<(&str, u32, u32)>, body: &str| f.forge.review_thread(p, "r", "agent/t", Act::Open { anchor: path.map(|(a, b, c)| (a.to_string(), Some([b, c]))), body: body.into() });
        // On lines 2-3 of lib.rs at the head: the lines are kept with it.
        open(&dev2, Some(("lib.rs", 2, 3)), "1. b and c belong together").unwrap();
        let t = thread(&f, "agent/t", "r1");
        assert_eq!((t.state.as_str(), t.opened_by.as_str()), ("open", "dev2"));
        assert_eq!(t.anchor.as_ref().map(|a| (a.commit.as_str(), a.lines, a.snippet.as_str())), Some((head.as_str(), Some([2, 3]), "fn b() {}\nfn c() {}")));
        // Lines that aren't there, or a file that isn't, are refused, saying why.
        assert!(format!("{:?}", open(&dev2, Some(("lib.rs", 3, 9)), "x").unwrap_err()).contains("has 3 line(s)"));
        assert!(format!("{:?}", open(&dev2, Some(("nope.rs", 1, 1)), "x").unwrap_err()).contains("isn't in the branch's head"));
        // The author replies and says it's addressed; that isn't resolving it for the reviewer.
        f.forge.review_thread(&dev1, "r", "agent/t", Act::Reply { id: "r1".into(), body: "Merged them.".into() }).unwrap();
        f.forge.review_thread(&dev1, "r", "agent/t", Act::Addressed { id: "r1".into(), commit: None, body: None }).unwrap();
        assert_eq!(thread(&f, "agent/t", "r1").state, "addressed");
        let no = f.forge.review_thread(&dev1, "r", "agent/t", Act::Resolve { id: "r1".into(), body: None }).unwrap_err();
        assert!(format!("{no:?}").contains("only they or an owner resolve it"), "{no:?}");
        // Its opener resolves it; an owner may reopen it, and dismiss it saying why.
        f.forge.review_thread(&dev2, "r", "agent/t", Act::Resolve { id: "r1".into(), body: None }).unwrap();
        assert_eq!(thread(&f, "agent/t", "r1").state, "resolved");
        f.forge.review_thread(&alex, "r", "agent/t", Act::Reopen { id: "r1".into(), body: Some("Not quite.".into()) }).unwrap();
        f.forge.review_thread(&alex, "r", "agent/t", Act::Dismiss { id: "r1".into(), body: "Fine as it is.".into() }).unwrap();
        let t = thread(&f, "agent/t", "r1");
        assert_eq!(t.state, "dismissed");
        let kinds: Vec<&str> = t.messages.iter().map(|m| m.kind.as_str()).collect();
        assert_eq!(kinds, ["open", "reply", "addressed", "resolve", "reopen", "dismiss"]);
        // A thread on the whole branch; review show lists what is still to act on.
        open(&alex, None, "Needs a changelog fragment.").unwrap();
        let show = f.forge.review_show("r", "agent/t").unwrap();
        let ids: Vec<&str> = show["threads"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["r2"], "{show}");
        assert!(thread(&f, "agent/t", "r2").anchor.is_none());
        // Every event is a commit on the review's ref; the thread opened on lib.rs keeps its commit.
        let (_, at, _) = of_branch(&f.bare, "refs/heads/agent/t").unwrap().unwrap();
        let mut c = git(&f.bare);
        c.args(["rev-list", "--first-parent", "--count", &at]);
        assert_eq!(run(c).unwrap(), "8", "the review's root and its seven events (refusals write nothing)");
    }

    #[test]
    fn an_agent_named_like_the_opener_but_acting_for_someone_else_cannot_settle_the_thread() {
        let f = fx();
        green(&f, "agent/s", "s");
        let alex = agent("alex");
        let opened = f.forge.review_thread(&alex, "r", "agent/s", Act::Open { anchor: None, body: "a point".into() }).unwrap();
        assert_eq!(opened["thread"]["opened_by"], "alex");
        // An agent called "alex", but acting for carol: the name is the same, the person is not.
        let impostor = crate::config::Principal { user: "carol".into(), role: crate::config::Role::Agent, agent: Some("alex".into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        let e = f.forge.review_thread(&impostor, "r", "agent/s", Act::Resolve { id: "r1".into(), body: None }).unwrap_err();
        assert!(format!("{e:?}").contains("only they or an owner resolve it"), "{e:?}");
        // The opener's own person token still may settle it.
        f.forge.review_thread(&alex, "r", "agent/s", Act::Resolve { id: "r1".into(), body: None }).unwrap();
        let t = thread(&f, "agent/s", "r1");
        assert_eq!(t.state, "resolved");
    }

    #[test]
    fn a_thread_on_a_file_with_no_lines_anchors_to_the_file_and_follows_it() {
        // mf-1l2.4: an LFS file's page has no lines to point at, so a thread on it is on the
        // file: it follows the file's name, and pointer lines changing in it don't make it
        // outdated.
        let f = fx();
        f.git(&["checkout", "-q", "-B", "agent/l", "main"]);
        let pointer = |size: u64| format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {size}\n", "a".repeat(64));
        f.commit_file("agent/l", None, "big.bin", &pointer(4_096));
        let t = f.forge.review_thread(&f.owner, "r", "agent/l", Act::Open { anchor: Some(("big.bin".into(), None)), body: "Is this the right object?".into() }).unwrap();
        assert_eq!(t["thread"]["anchor"]["path"], "big.bin", "{t}");
        assert!(t["thread"]["anchor"]["lines"].is_null(), "no lines: {t}");
        assert_eq!(t["thread"]["anchor"]["snippet"], "", "and no snippet: {t}");
        // Renamed, then its pointer changed: the thread is still on the file, not outdated.
        f.git(&["mv", "big.bin", "huge.bin"]);
        f.commit_file("agent/l", None, "huge.bin", &pointer(8_192));
        let v = f.forge.review_threads("r", "agent/l", false).unwrap();
        let now = &v["threads"][0]["now"];
        assert_eq!((now["path"].as_str(), now["lines"].is_null(), now["outdated"].as_bool()), (Some("huge.bin"), true, Some(false)), "{v}");
        // Gone, it is outdated.
        f.git(&["rm", "-q", "huge.bin"]);
        f.git(&["commit", "-q", "-m", "gone"]);
        f.publish("agent/l");
        let v = f.forge.review_threads("r", "agent/l", false).unwrap();
        assert_eq!((v["threads"][0]["now"]["path"].is_null(), v["threads"][0]["now"]["outdated"].as_bool()), (true, Some(true)), "{v}");
        // A file that isn't in the head is refused.
        let e = f.forge.review_thread(&f.owner, "r", "agent/l", Act::Open { anchor: Some(("nope.bin".into(), None)), body: "x".into() }).unwrap_err();
        assert!(format!("{e:?}").contains("isn't in the branch's head"), "{e:?}");
    }

    #[test]
    fn a_threads_lines_move_with_the_code_and_go_outdated_when_they_change() {
        let f = fx();
        f.git(&["checkout", "-q", "-B", "agent/a", "main"]);
        // A file of realistic size: rename detection needs half of it unchanged.
        let tail: String = (7..40).map(|n| format!("{n}\n")).collect();
        let file = |body: &str, name: &str| {
            std::fs::write(f.d.path().join("w").join(name), format!("{body}{tail}")).unwrap();
        };
        file("1\n2\n3\n4\n5\n6\n", "f.txt");
        let c0 = f.commit("agent/a", None, "x0");
        let a = Anchor { commit: c0.clone(), path: "f.txt".into(), lines: Some([3, 4]), snippet: "3\n4".into() };
        let now = |head: &str| follow(&f.bare, &a, head).unwrap();
        assert_eq!(now(&c0), Now { path: Some("f.txt".into()), lines: Some([3, 4]), outdated: false });
        // Two lines added above, and one above made two: it moves down three; changes after it
        // change nothing.
        file("0a\n0b\n1a\n1b\n2\n3\n4\n5\n6 changed\n", "f.txt");
        let c1 = f.commit("agent/a", None, "x1");
        assert_eq!(now(&c1), Now { path: Some("f.txt".into()), lines: Some([6, 7]), outdated: false });
        // Renamed, same content: it follows the file.
        f.git(&["mv", "f.txt", "g.txt"]);
        let c2 = f.commit("agent/a", None, "x2");
        assert_eq!(now(&c2).path.as_deref(), Some("g.txt"));
        assert_eq!(now(&c2).lines, Some([6, 7]));
        // One of its lines changed: outdated, wherever it is.
        file("0a\n0b\n1a\n1b\n2\n3!\n4\n5\n6 changed\n", "g.txt");
        let c3 = f.commit("agent/a", None, "x3");
        assert!(now(&c3).outdated);
        // A line added between its lines is a change to them too; the file gone is outdated.
        let b = Anchor { commit: c0.clone(), path: "f.txt".into(), lines: Some([2, 5]), snippet: String::new() };
        let c4 = {
            f.git(&["checkout", "-q", "-B", "agent/b", &c0]);
            file("1\n2\n3\nnew\n4\n5\n6\n", "f.txt");
            f.commit("agent/b", None, "y")
        };
        assert!(follow(&f.bare, &b, &c4).unwrap().outdated);
        f.git(&["rm", "-q", "f.txt"]);
        let c5 = f.commit("agent/b", None, "y2");
        assert_eq!(follow(&f.bare, &b, &c5).unwrap(), Now { path: None, lines: None, outdated: true });
    }

    #[test]
    fn where_the_policy_says_so_unresolved_threads_hold_a_merge() {
        let f = fx();
        green(&f, "agent/h", "h");
        f.forge.review_thread(&f.owner, "r", "agent/h", Act::Open { anchor: None, body: "1. needs a test\nmore".into() }).unwrap();
        // Off by default: threads are notes, as verdicts are.
        let held = |f: &Fx| f.forge.merge(&f.owner, "r", "agent/h");
        f.git(&["checkout", "-q", "main"]);
        std::fs::create_dir_all(f.d.path().join("w/.mf")).unwrap();
        std::fs::write(f.d.path().join("w/.mf/policy.toml"), "unresolved_threads_hold = true\n").unwrap();
        f.commit("main", None, "policy");
        // The branch is now behind main; put it on main again, keeping its review.
        f.git(&["checkout", "-q", "agent/h"]);
        f.git(&["rebase", "-q", "main"]);
        let o = std::process::Command::new("git").arg("--git-dir").arg(&f.bare).args(["fetch", "-q", "-f"]).arg(f.d.path().join("w")).arg("agent/h:refs/heads/agent/h").output().unwrap();
        assert!(o.status.success());
        let head = f.git(&["rev-parse", "HEAD"]);
        f.note_on(&head, "refs/heads/agent/h", "pass", 3, "2026-12-09T12:00:00Z");
        let e = format!("{:?}", held(&f).unwrap_err());
        assert!(e.contains("thread r1 is open: 1. needs a test") && e.contains("holds merges on unresolved threads"), "{e}");
        // Addressed isn't enough; resolved (or dismissed) is.
        f.forge.review_thread(&f.owner, "r", "agent/h", Act::Addressed { id: "r1".into(), commit: None, body: None }).unwrap();
        assert!(format!("{:?}", held(&f).unwrap_err()).contains("thread r1 is addressed"));
        f.forge.review_thread(&f.owner, "r", "agent/h", Act::Resolve { id: "r1".into(), body: None }).unwrap();
        held(&f).unwrap();
    }

    #[test]
    fn without_the_policy_open_threads_hold_nothing() {
        let f = fx();
        green(&f, "agent/n", "n");
        f.forge.review_thread(&f.owner, "r", "agent/n", Act::Open { anchor: None, body: "a note".into() }).unwrap();
        f.forge.merge(&f.owner, "r", "agent/n").unwrap();
    }

    #[test]
    fn a_merged_branchs_threads_stay_with_its_closed_review_and_new_work_starts_a_new_one() {
        let f = fx();
        green(&f, "agent/m", "m");
        f.forge.review_thread(&f.owner, "r", "agent/m", Act::Open { anchor: None, body: "Later: split this.".into() }).unwrap();
        f.forge.merge(&f.owner, "r", "agent/m").unwrap();
        // Still readable after the merge, from the closed review.
        let v = f.forge.review_threads("r", "agent/m", false).unwrap();
        assert!(v["closed"].is_string() && v["threads"][0]["id"] == "r1", "{v}");
        // The name's next work is a new review: its threads start again at r1, and the old one
        // can't be acted on through it.
        f.commit("agent/m", Some("main"), "m2");
        let e = f.forge.review_thread(&f.owner, "r", "agent/m", Act::Reply { id: "r1".into(), body: "x".into() }).unwrap_err();
        assert!(format!("{e:?}").contains("no thread r1"), "{e:?}");
        f.forge.review_thread(&f.owner, "r", "agent/m", Act::Open { anchor: None, body: "New point.".into() }).unwrap();
        let v = f.forge.review_threads("r", "agent/m", false).unwrap();
        assert_eq!((v["review"].as_u64(), v["threads"].as_array().unwrap().len()), (Some(2), 1), "{v}");
    }

    #[test]
    fn a_branch_found_only_in_the_audit_log_is_still_its_reviews_branch() {
        // Main's run replaces a merged commit's CI note, so the note no longer names the branch.
        let f = fx();
        old_repo(&f);
        let a = green(&f, "agent/a", "a");
        f.forge.request_review(&f.owner, "r", "agent/a", None, None).unwrap();
        f.note_on(&a, MAIN, "pass", 9, "2026-12-09T11:00:00Z");
        assert_eq!(migrate(&f.bare).unwrap(), 1);
        assert_eq!(list(&f.bare).unwrap()[0].2.branch.as_deref(), Some("refs/heads/agent/a"));
    }

    #[test]
    fn a_reviews_open_thread_count_follows_every_act_and_the_queue_reads_it() {
        let f = fx();
        green(&f, "agent/c", "c");
        let (alex, dev) = (f.owner.clone(), agent("dev"));
        let act = |p: &crate::config::Principal, a: Act| f.forge.review_thread(p, "r", "agent/c", a).unwrap();
        let count = || of_branch(&f.bare, "refs/heads/agent/c").unwrap().map_or(0, |(_, _, d)| d.threads_open);
        let queued = || f.forge.queue(Some("r")).unwrap().as_array().unwrap().iter().find(|b| b["ref"] == "refs/heads/agent/c").unwrap()["threads_open"].clone();
        let open = |body: &str| act(&alex, Act::Open { anchor: None, body: body.into() });
        assert_eq!(queued(), 0, "a branch with no review has none");
        open("one");
        open("two");
        assert_eq!((count(), queued()), (2, serde_json::json!(2)));
        // Addressed still waits on its reviewer; resolved and dismissed don't; reopened does again.
        act(&dev, Act::Addressed { id: "r1".into(), commit: None, body: None });
        assert_eq!(count(), 2, "addressed is still to act on");
        act(&alex, Act::Resolve { id: "r1".into(), body: None });
        assert_eq!(count(), 1);
        act(&alex, Act::Dismiss { id: "r2".into(), body: "fine".into() });
        assert_eq!(count(), 0);
        act(&alex, Act::Reopen { id: "r1".into(), body: None });
        act(&dev, Act::Reply { id: "r1".into(), body: "again".into() });
        assert_eq!(count(), 1);
        // A request and a verdict write review.json too: they keep the count.
        f.forge.request_review(&f.owner, "r", "agent/c", None, None).unwrap();
        assert_eq!(f.forge.review_show("r", "agent/c").unwrap()["requested"], true, "asked for, not yet answered");
        f.forge.review(&f.owner, "r", "agent/c", "approve", None).unwrap();
        assert_eq!(f.forge.review_show("r", "agent/c").unwrap()["requested"], false, "answered");
        assert_eq!((count(), queued()), (1, serde_json::json!(1)));
        // A review from before the count was kept reads as none, and is right after its next act.
        let (n, at, mut doc) = of_branch(&f.bare, "refs/heads/agent/c").unwrap().unwrap();
        doc.threads_open = 0;
        let old = commit(&f.bare, Some(&at), None, &doc, "as before mf-t50.6", "alex", &crate::base::now()).unwrap();
        crate::git::update_ref(&f.bare, &format!("{REVIEWS}{n}"), &old, &at, "test").unwrap();
        let mut c = git(&f.bare);
        c.args(["cat-file", "blob", &format!("{old}:{FILE}")]);
        assert!(!run(c).unwrap().contains("threads_open"), "a review with none doesn't write it");
        assert_eq!(count(), 0);
        open("three");
        assert_eq!(count(), 2, "counted from every thread, not stepped from what was stored");
        // Merged, its review closes: the queue counts no threads for the name used again.
        act(&alex, Act::Resolve { id: "r1".into(), body: None });
        act(&alex, Act::Resolve { id: "r3".into(), body: None });
        f.forge.merge(&f.owner, "r", "agent/c").unwrap();
        let (_, _, d) = list(&f.bare).unwrap().pop().unwrap();
        assert!(d.closed.is_some());
        // A closed review counts for nothing, even with threads left open: the name used again
        // for new work starts at none.
        let mut closed = d.clone();
        closed.threads_open = 5;
        assert!(threads_open_of(&[(9, String::new(), closed)]).is_empty());
        green(&f, "agent/c", "c2");
        assert_eq!(queued(), 0);
    }

/// Runs the migration on a copy of a real repo (MF_REVIEW_MIGRATE_REPO, a `git clone --mirror`),
/// twice, and checks every migrated verdict list against its notes. Not part of the suite: run by
/// hand before a deploy, `cargo test --bin mf migrates_a_real_repo -- --ignored --nocapture`.
#[cfg(test)]
mod real {
    use super::*;

    #[test]
    #[ignore]
    fn migrates_a_real_repo() {
        let Ok(dir) = std::env::var("MF_REVIEW_MIGRATE_REPO") else { return };
        let repo = Path::new(&dir);
        let t0 = std::time::Instant::now();
        let n = migrate(repo).unwrap();
        println!("{dir}: {n} review(s) in {:?}", t0.elapsed());
        assert_eq!(migrate(repo).unwrap(), 0, "once");
        let all = list(repo).unwrap();
        let mut c = git(repo);
        c.args(["notes", &format!("--ref={}", crate::base::REVIEW_NOTES), "list"]);
        let mut checked = 0;
        for l in run(c).unwrap().lines() {
            let sha = l.split_whitespace().nth(1).unwrap();
            let want: Vec<Review> = serde_json::from_str(&crate::git::note_show(repo, crate::base::REVIEW_NOTES, sha).unwrap().unwrap()).unwrap();
            let got: Vec<Review> = all.iter().flat_map(|(_, _, d)| d.verdicts.iter().filter(|r| r.sha == sha).cloned()).collect();
            assert_eq!(got, want, "{sha}");
            checked += 1;
        }
        let open = all.iter().filter(|(_, _, d)| d.closed.is_none()).count();
        let orphan = all.iter().filter(|(_, _, d)| d.branch.is_none()).count();
        println!("{dir}: {checked} reviewed commit(s) match their notes; {} reviews, {open} open, {orphan} with no branch", all.len());
        // What the queue page pays: every review at once, against the notes' batched read.
        let t = std::time::Instant::now();
        let m = by_commit(repo).unwrap().unwrap();
        let refs_took = t.elapsed();
        let shas: Vec<String> = m.keys().cloned().collect();
        let t = std::time::Instant::now();
        let n = crate::git::notes_for(repo, crate::base::REVIEW_NOTES, &shas).unwrap();
        println!("{dir}: all reviews from review refs {refs_took:?}, from notes {:?} ({} commits)", t.elapsed(), n.len());
    }
}

#[cfg(test)]
mod carried_tests {
    use super::*;
    use crate::config::Role;
    use crate::testfx::fx;

    fn verdict(actor: &str, sha: &str, kind: &str) -> Review {
        Review {
            verdict: kind.into(),
            actor: actor.into(),
            role: Role::Owner,
            on_behalf_of: None,
            sha: sha.into(),
            at: "2026-12-18T09:00:00Z".into(),
            comments: None,
            replaces: None,
            carried_from: None,
        }
    }

    #[test]
    fn verdicts_carry_only_with_the_same_patch_and_the_same_actor() {
        let f = fx();
        f.commit_file("main", Some("main"), "x", "base\n");
        let old = f.commit_file("agent/a", Some("main"), "x", "one\n");
        let main2 = f.commit_file("main", Some("main"), "notes", "unrelated\n");
        let same = f.commit_file("agent/a", Some("main"), "x", "one\n");
        let changed = f.commit_file("agent/c", Some("main"), "x", "two\n");
        let indented = f.commit_file("agent/d", Some("main"), "x", "  one\n");
        let old_approve = vec![verdict("alex", &old, "approve")];

        // Carried when the branch's own patch matches.
        let got = carried_verdicts(&f.bare, &same, Some(&main2), vec![], &old_approve).unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].sha.as_str(), got[0].carried_from.as_deref(), got[0].actor.as_str(), got[0].verdict.as_str()), (same.as_str(), Some(old.as_str()), "alex", "approve"), "{got:?}");
        assert!(crate::base::approved(&got, &same), "the carried approval counts on the new head");

        // A fresh verdict on the head from the same actor wins (no mixing old approve in).
        let fresh = vec![verdict("alex", &same, "changes")];
        let got = carried_verdicts(&f.bare, &same, Some(&main2), fresh.clone(), &old_approve).unwrap();
        assert_eq!(got, fresh, "the fresh changes verdict replaces the old approve");
        assert!(!crate::base::approved(&got, &same));

        // A changes verdict carries too, and does not turn into an approval.
        let old_changes = vec![verdict("bob", &old, "changes")];
        let got = carried_verdicts(&f.bare, &same, Some(&main2), vec![], &old_changes).unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].carried_from.as_deref(), got[0].verdict.as_str()), (Some(old.as_str()), "changes"), "{got:?}");
        assert!(!crate::base::approved(&got, &same));

        // Actors stay separate: alex's carried approve and bob's carried changes both count, so
        // the branch is not approved; a fresh approve from bob on the head leaves alex carried.
        let both = vec![verdict("alex", &old, "approve"), verdict("bob", &old, "changes")];
        let got = carried_verdicts(&f.bare, &same, Some(&main2), vec![], &both).unwrap();
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(!crate::base::approved(&got, &same), "bob's carried changes still holds it");
        let got = carried_verdicts(&f.bare, &same, Some(&main2), vec![verdict("bob", &same, "approve")], &both).unwrap();
        let alex = got.iter().find(|r| r.actor == "alex").unwrap();
        let bob = got.iter().find(|r| r.actor == "bob").unwrap();
        assert_eq!((alex.carried_from.as_deref(), bob.carried_from.as_deref()), (Some(old.as_str()), None), "{got:?}");
        assert!(crate::base::approved(&got, &same));

        // A changed branch patch carries nothing, and neither does an indentation-only change
        // (patch-id --verbatim keeps whitespace significant).
        let got = carried_verdicts(&f.bare, &changed, Some(&main2), vec![], &old_approve).unwrap();
        assert!(got.is_empty(), "a changed patch carries nothing: {got:?}");
        let got = carried_verdicts(&f.bare, &indented, Some(&main2), vec![], &old_approve).unwrap();
        assert!(got.is_empty(), "an indentation-only change carries nothing: {got:?}");
    }

    #[test]
    fn a_missing_old_sha_breaks_no_read_and_carries_nothing() {
        // mf-wbi.6 review: a patch-id error (here an old verdict whose commit is gone) means no
        // carry, never a status/review-show error.
        let f = fx();
        f.commit_file("main", Some("main"), "x", "base\n");
        let head = f.commit_file("agent/a", Some("main"), "x", "one\n");
        f.note_on(&head, "refs/heads/agent/a", "pass", 1, "2026-12-18T10:00:00Z");
        let missing = "a".repeat(40);
        crate::review::record(&f.bare, "refs/heads/agent/a", &verdict("alex", &missing, "approve")).unwrap();
        let main = crate::git::resolve(&f.bare, MAIN).unwrap();
        let got = carried_verdicts(&f.bare, &head, main.as_deref(), vec![], &[verdict("alex", &missing, "approve")]).unwrap();
        assert!(got.is_empty(), "a missing old commit carries nothing: {got:?}");
        let st = f.forge.status("r", "agent/a").unwrap();
        assert_eq!(st["approved"], false, "status still works and is uncarried: {st}");
        let show = f.forge.review_show("r", "agent/a").unwrap();
        assert!(show["review"].is_null(), "review show still works and sees no carried review: {show}");
    }

    #[test]
    fn review_refs_carry_only_an_open_doc_of_this_branch() {
        let f = fx();
        f.commit_file("main", Some("main"), "x", "base\n");
        let old = f.commit_file("agent/a", Some("main"), "x", "one\n");
        let main2 = f.commit_file("main", Some("main"), "notes", "unrelated\n");
        let same = f.commit_file("agent/a", Some("main"), "x", "one\n");
        let other = f.commit_file("agent/b", Some("main"), "x", "one\n");
        let changed = f.commit_file("agent/c", Some("main"), "x", "two\n");
        let full = "refs/heads/agent/a";
        crate::review::record(&f.bare, full, &verdict("alex", &old, "approve")).unwrap();

        let got = reviews_for_head(&f.bare, full, &same, Some(&main2)).unwrap().unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].sha.as_str(), got[0].carried_from.as_deref()), (same.as_str(), Some(old.as_str())), "{got:?}");

        // Another branch's review doc carries nothing to this branch.
        let got = reviews_for_head(&f.bare, "refs/heads/agent/b", &other, Some(&main2)).unwrap().unwrap();
        assert!(got.is_empty(), "another branch has no review: {got:?}");

        // A changed patch carries nothing even from the right branch doc.
        let got = reviews_for_head(&f.bare, full, &changed, Some(&main2)).unwrap().unwrap();
        assert!(got.is_empty(), "a changed patch carries nothing: {got:?}");

        // Once the branch's review is closed, its old approval does not carry to a new head.
        crate::review::close(&f.bare, full, &old, "alex").unwrap();
        let got = reviews_for_head(&f.bare, full, &same, Some(&main2)).unwrap().unwrap();
        assert!(got.is_empty(), "a closed review doc carries nothing: {got:?}");
    }
}
