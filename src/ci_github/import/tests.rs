use super::*;
use crate::ci_github::Http;
use crate::ci_github::import_poll::poll;
use crate::testfx::{Fx, fx};
use std::io::Write;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct Answer {
    status: u16,
    body: Vec<u8>,
    remaining: Option<u64>,
}

/// A made-up GitHub API: the answers set by path, 404 for the rest; the paths asked, kept.
#[derive(Clone)]
struct Github {
    url: String,
    answers: Arc<Mutex<BTreeMap<String, Answer>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl Github {
    fn new() -> Github {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let g = Github { url, answers: Default::default(), calls: Default::default() };
        let (answers, calls) = (g.answers.clone(), g.calls.clone());
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let path = req.url().to_string();
                calls.lock().unwrap().push(format!("{} {path}", req.method()));
                let ans = answers.lock().unwrap().get(&path).cloned().unwrap_or(Answer { status: 404, body: b"{}".to_vec(), remaining: None });
                let mut resp = tiny_http::Response::from_data(ans.body).with_status_code(ans.status);
                if let Some(left) = ans.remaining {
                    for (k, v) in [("X-RateLimit-Limit", 1000), ("X-RateLimit-Remaining", left), ("X-RateLimit-Reset", 2_000_000_000)] {
                        resp.add_header(tiny_http::Header::from_bytes(k.as_bytes(), v.to_string().as_bytes()).unwrap());
                    }
                }
                let _ = req.respond(resp);
            }
        });
        g
    }

    fn set_bytes(&self, path: &str, body: Vec<u8>) {
        self.answers.lock().unwrap().insert(path.into(), Answer { status: 200, body, remaining: None });
    }

    fn set(&self, path: &str, body: Value) {
        self.set_bytes(path, body.to_string().into_bytes());
    }

    fn http(&self) -> Http {
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(10)).redirects(3).build();
        Http { api: self.url.clone(), git: String::new(), repo: "public/r".into(), ca: None, agent, format: "sha1" }
    }

    /// The runs of the list, and each one's one job, `test`.
    fn runs(&self, runs: &[Value]) {
        let date = DateTime::from_timestamp(SINCE, 0).unwrap().format("%Y-%m-%d");
        for d in [date.to_string(), DateTime::from_timestamp(NOW - FIRST, 0).unwrap().format("%Y-%m-%d").to_string()] {
            self.set(&format!("/repos/public/r/actions/runs?per_page=100&page=1&created=%3E%3D{d}"), json!({ "workflow_runs": runs }));
        }
        for r in runs {
            let (id, n) = (r["id"].as_u64().unwrap(), r["run_attempt"].as_u64().unwrap());
            let c = r["conclusion"].as_str().unwrap_or("");
            self.set(&format!("/repos/public/r/actions/runs/{id}/attempts/{n}/jobs?per_page=100&page=1"), json!({ "jobs": [{
                "id": job_id(id, n), "name": "test", "conclusion": c, "labels": ["ubuntu-24.04"],
                "created_at": "2026-12-29T01:07:39Z", "started_at": "2026-12-29T01:07:45Z", "completed_at": "2026-12-29T01:08:50Z",
                "steps": [{ "name": "Run tests", "conclusion": c, "started_at": "2026-12-29T01:07:45Z", "completed_at": "2026-12-29T01:08:49Z" }]
            }] }));
            self.set_bytes(&format!("/repos/public/r/actions/jobs/{}/logs", job_id(id, n)), format!("log of run {id} attempt {n}\n").into_bytes());
            self.set(&format!("/repos/public/r/check-runs/{}/annotations?per_page=50", job_id(id, n)), json!([]));
            self.set(&format!("/repos/public/r/actions/runs/{id}/artifacts?per_page=100"), json!({ "artifacts": [] }));
        }
    }
}

/// 2026-12-29T12:00:00Z, and the first poll's floor.
const NOW: i64 = 1_798_545_600;
const SINCE: i64 = NOW - 3 * 86_400;

fn job_id(run: u64, attempt: u64) -> u64 {
    run * 10 + attempt
}

fn gh_run(id: u64, sha: &str, branch: &str, conclusion: &str) -> Value {
    json!({
        "id": id, "run_attempt": 1, "name": "CI", "head_sha": sha, "head_branch": branch,
        "path": ".github/workflows/ci.yml", "event": "push", "status": "completed", "conclusion": conclusion,
        "html_url": "https://evil.example/", "created_at": "2026-12-29T01:07:38Z", "run_started_at": "2026-12-29T01:07:40Z",
        "updated_at": "2026-12-29T01:09:00Z", "head_repository": { "full_name": "public/r" }
    })
}

type Told = Arc<Mutex<Vec<(String, Value)>>>;

fn setup() -> (Fx, Github, Told) {
    let f = fx();
    std::fs::write(f.forge.root.config.with_file_name(crate::ci_github::REPOS_FILE), "[repos]\nr = \"public/r\"\n").unwrap();
    (f, Github::new(), Default::default())
}

fn tick_at(f: &Fx, g: &Github, told: &Told, now: i64) {
    let http = g.http();
    let run_box = |req: &Request| Ok(poll(&http, req));
    let tell = |kind: &str, _: &str, d: Value| told.lock().unwrap().push((kind.to_string(), d));
    tick(&f.forge.root, "r", "public/r", now, &run_box, &tell).unwrap();
}

fn db(f: &Fx) -> Connection {
    crate::store::open(&f.forge.root.dir).unwrap()
}

fn state(f: &Fx) -> State {
    load_state(&db(f), "r").unwrap().unwrap()
}

fn count(f: &Fx) -> i64 {
    db(f).query_row("SELECT COUNT(*) FROM ci_runs WHERE source = 'github'", [], |r| r.get(0)).unwrap()
}

#[test]
fn a_github_run_becomes_an_mf_run_once() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    g.runs(&[gh_run(7, &sha, "agent/x", "failure")]);
    tick_at(&f, &g, &told, NOW);
    tick_at(&f, &g, &told, NOW + POLL_EVERY);
    assert_eq!(count(&f), 1);
    let runs = on_commit(&f.bare, &sha).unwrap();
    assert_eq!(runs.len(), 1);
    let r = &runs[0];
    assert_eq!((r.note.status.as_str(), r.source.as_str(), r.head_repo.as_deref()), ("fail", "github", None));
    assert_eq!(r.link, "https://github.com/public/r/actions/runs/7/attempts/1");
    assert_eq!((r.note.git_ref.as_str(), r.note.started.as_str()), ("refs/heads/agent/x", "2026-12-29T01:07:40Z"));
    assert_eq!((r.note.waited_s, r.note.ran_s, r.note.duration_s), (Some(5), Some(65), Some(70)));
    assert_eq!(r.note.jobs[0].job, "ci/test");
    let log = crate::ci::log_file(&f.forge.root.logs_dir().join("r"), r.note.run, Some("ci/test"));
    assert_eq!(std::fs::read_to_string(log).unwrap(), "log of run 7 attempt 1\n");
    // Its job's log is asked for once, and nothing but GET is.
    let calls = g.calls.lock().unwrap().clone();
    assert_eq!(calls.iter().filter(|c| c.contains("/jobs/71/logs")).count(), 1, "{calls:?}");
    assert!(calls.iter().all(|c| c.starts_with("GET ")), "{calls:?}");
    // The list the pages and the API read.
    let v = recent(&f.forge.root, "r", 10).unwrap();
    assert_eq!((v["github"].as_str(), v["runs"].as_array().unwrap().len()), (Some("public/r"), 1));
    assert_eq!(v["runs"][0]["source"], "github");
    assert_eq!(v["runs"][0]["jobs"][0]["ran_s"], 65);
    assert!(v["runs"][0].get("head_repo").is_none() && v["error"].is_null(), "{v}");
    // Its log reads as any run's does.
    let (mut body, _) = f.forge.run_log_stream("r", r.note.run, Some("ci/test")).unwrap();
    let mut text = String::new();
    body.read_to_string(&mut text).unwrap();
    assert_eq!(text, "log of run 7 attempt 1\n");
}

#[test]
fn a_forks_run_says_so_and_is_no_history_of_our_branch() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    let mut fork = gh_run(8, &sha, "main", "failure");
    fork["head_repository"] = json!({ "full_name": "stranger/r" });
    let mut gone = gh_run(9, &sha, "main", "failure");
    gone["head_repository"] = Value::Null;
    g.runs(&[fork, gone]);
    tick_at(&f, &g, &told, NOW - 2 * POLL_EVERY);
    g.runs(&[]);
    tick_at(&f, &g, &told, NOW);
    let runs = on_commit(&f.bare, &sha).unwrap();
    assert_eq!(runs.iter().map(|r| r.head_repo.as_deref()).collect::<Vec<_>>(), [Some("stranger/r"), Some("unknown")]);
    assert!(crate::ci_evidence::history_branches(&f.forge.root.dir, "r").unwrap().is_empty());
    assert!(told.lock().unwrap().is_empty());
}

#[test]
fn mfs_own_runs_are_not_imported() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    db(&f)
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS github_jobs (repo TEXT, run_id INTEGER);
             INSERT INTO github_jobs (repo, run_id) VALUES ('r', 11);",
        )
        .unwrap();
    g.runs(&[gh_run(11, &sha, "agent/x", "failure"), gh_run(12, &sha, "mf/r/3/abc", "failure"), gh_run(13, &sha, "agent/x", "success")]);
    tick_at(&f, &g, &told, NOW);
    let ids: Vec<u64> = on_commit(&f.bare, &sha).unwrap().iter().map(|r| r.gh_run_id).collect();
    assert_eq!(ids, [13]);
}

#[test]
fn an_import_stops_short_of_githubs_limit_and_resumes() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    g.runs(&[gh_run(21, &sha, "agent/x", "success"), gh_run(22, &sha, "agent/x", "success")]);
    // The second run's jobs leave only what is kept for mf's own jobs.
    let path = "/repos/public/r/actions/runs/22/attempts/1/jobs?per_page=100&page=1";
    let jobs = g.answers.lock().unwrap()[path].clone();
    g.answers.lock().unwrap().insert(path.into(), Answer { remaining: Some(1), ..jobs.clone() });
    tick_at(&f, &g, &told, NOW);
    assert_eq!(count(&f), 1);
    let st = state(&f);
    assert!(st.last_ok.is_none() && st.next >= NOW + POLL_EVERY && st.error.as_deref().unwrap().contains("hourly limit"), "{st:?}");
    // Not before it is due.
    let before = g.calls.lock().unwrap().len();
    tick_at(&f, &g, &told, st.next - 1);
    assert_eq!(g.calls.lock().unwrap().len(), before);
    g.answers.lock().unwrap().insert(path.into(), jobs);
    tick_at(&f, &g, &told, st.next);
    assert_eq!(count(&f), 2);
    let st = state(&f);
    assert!(st.last_ok.is_some() && st.error.is_none(), "{st:?}");
}

#[test]
fn a_box_that_fails_says_why_and_is_tried_again() {
    let (f, _, told) = setup();
    let tell = |_: &str, _: &str, _: Value| panic!("no news");
    tick(&f.forge.root, "r", "public/r", NOW, &|_| Err("its box didn't run".into()), &tell).unwrap();
    let st = state(&f);
    // The reader is told shortly; the why stays in mf's own log.
    assert_eq!((st.next, st.last_ok), (NOW + RETRY, None));
    let shown = recent(&f.forge.root, "r", 10).unwrap()["error"].as_str().unwrap().to_string();
    assert!(shown.starts_with("Import failed") && !shown.contains("box"), "{shown}");
    assert!(told.lock().unwrap().is_empty());
}

fn run_log(f: &Fx, run: u64) -> String {
    let (mut body, _) = f.forge.run_log_stream("r", run, None).unwrap();
    let mut text = String::new();
    body.read_to_string(&mut text).unwrap();
    text
}

#[test]
fn a_run_with_no_jobs_still_has_a_log() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    g.runs(&[gh_run(31, &sha, "agent/x", "startup_failure")]);
    g.set("/repos/public/r/actions/runs/31/attempts/1/jobs?per_page=100&page=1", json!({ "jobs": [] }));
    tick_at(&f, &g, &told, NOW);
    let r = &on_commit(&f.bare, &sha).unwrap()[0];
    assert_eq!((r.note.status.as_str(), r.note.jobs.len()), ("error", 0));
    assert_eq!(run_log(&f, r.note.run), "microforge: GitHub import: GitHub ran no job for this run\n");
}

#[test]
fn an_annotation_is_read_in_its_jobs_log() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    g.runs(&[gh_run(32, &sha, "agent/x", "failure")]);
    g.set("/repos/public/r/check-runs/321/annotations?per_page=50", json!([{ "annotation_level": "failure", "title": "a test", "message": "left\nright", "path": "src/a.rs", "start_line": 3 }]));
    tick_at(&f, &g, &told, NOW);
    let text = run_log(&f, on_commit(&f.bare, &sha).unwrap()[0].note.run);
    assert!(text.contains("microforge: GitHub import: annotation: error: src/a.rs:3: a test: left right\n"), "{text}");
}

#[test]
fn a_momentary_failure_is_tried_again_and_an_old_one_is_not_waited_for() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    g.runs(&[gh_run(33, &sha, "agent/x", "failure")]);
    let log = "/repos/public/r/actions/jobs/331/logs";
    let good = g.answers.lock().unwrap()[log].clone();
    g.answers.lock().unwrap().insert(log.into(), Answer { status: 500, body: b"secret detail".to_vec(), remaining: None });
    // Soon after the run ended: nothing is kept yet, and the poll is not complete.
    let soon = DateTime::parse_from_rfc3339("2026-12-29T01:10:00Z").unwrap().timestamp();
    tick_at(&f, &g, &told, soon);
    assert_eq!((count(&f), state(&f).last_ok), (0, None));
    assert!(!state(&f).error.unwrap().contains("secret"));
    g.answers.lock().unwrap().insert(log.into(), good);
    tick_at(&f, &g, &told, soon + POLL_EVERY);
    assert_eq!(run_log(&f, on_commit(&f.bare, &sha).unwrap()[0].note.run), "===== ci/test\nlog of run 33 attempt 1\n");

    // A day on, what GitHub still fails to give is left out and said.
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    g.runs(&[gh_run(33, &sha, "agent/x", "failure")]);
    g.answers.lock().unwrap().insert(log.into(), Answer { status: 500, body: b"secret detail".to_vec(), remaining: None });
    tick_at(&f, &g, &told, soon);
    assert_eq!(count(&f), 0);
    tick_at(&f, &g, &told, soon + RETRY_FOR);
    assert_eq!((count(&f), state(&f).last_ok), (1, Some(soon + RETRY_FOR)));
    let text = run_log(&f, on_commit(&f.bare, &sha).unwrap()[0].note.run);
    assert!(text.contains("its log from GitHub: GET /actions/jobs/331/logs: HTTP 500\n") && !text.contains("secret"), "{text}");
}

#[test]
fn a_failure_whose_log_never_comes_is_still_told_once() {
    let at = |t: &str| DateTime::parse_from_rfc3339(t).unwrap().timestamp();
    let (f, g, told) = setup();
    let sha = f.commit("main", None, "a");
    let broken = |g: &Github, job: u64| {
        g.answers.lock().unwrap().insert(format!("/repos/public/r/actions/jobs/{job}/logs"), Answer { status: 500, body: vec![], remaining: None });
    };
    // Ended at 01:09. The import began at 02:00, so this one is the past; its log never comes, so
    // the first poll is not complete.
    g.runs(&[gh_run(41, &sha, "main", "failure")]);
    broken(&g, 411);
    tick_at(&f, &g, &told, at("2026-12-29T02:00:00Z"));
    assert_eq!((count(&f), state(&f).last_ok), (0, None));

    // A failure since is told while the first poll is still held.
    let mut since = gh_run(42, &sha, "main", "startup_failure");
    for k in ["created_at", "run_started_at", "updated_at"] {
        since[k] = json!("2026-12-29T02:30:00Z");
    }
    g.runs(&[gh_run(41, &sha, "main", "failure"), since.clone()]);
    broken(&g, 411);
    g.set("/repos/public/r/actions/runs/42/attempts/1/jobs?per_page=100&page=1", json!({ "jobs": [] }));
    tick_at(&f, &g, &told, at("2026-12-29T02:35:00Z"));
    assert_eq!((count(&f), state(&f).last_ok, told.lock().unwrap().len()), (1, None, 1));

    // One whose log fails from then on is held for six hours, then kept and told once.
    let mut held = gh_run(43, &sha, "main", "failure");
    for k in ["created_at", "run_started_at", "updated_at"] {
        held[k] = json!("2026-12-29T03:00:00Z");
    }
    g.runs(&[gh_run(41, &sha, "main", "failure"), since.clone(), held]);
    broken(&g, 411);
    broken(&g, 431);
    g.set("/repos/public/r/actions/runs/43/attempts/1/jobs?per_page=100&page=1", json!({ "jobs": [{
        "id": 431, "name": "test", "conclusion": "failure", "labels": ["ubuntu-24.04"],
        "created_at": "2026-12-29T03:00:00Z", "started_at": "2026-12-29T03:00:05Z", "completed_at": "2026-12-29T03:01:00Z", "steps": []
    }] }));
    tick_at(&f, &g, &told, at("2026-12-29T03:10:00Z"));
    assert_eq!((count(&f), told.lock().unwrap().len()), (1, 1));
    let late = at("2026-12-29T09:02:00Z");
    tick_at(&f, &g, &told, late);
    tick_at(&f, &g, &told, late + POLL_EVERY);
    // The catch-up's run is kept too by now, and stays quiet.
    assert_eq!(count(&f), 3);
    let told = told.lock().unwrap();
    assert_eq!(told.iter().map(|(k, d)| (k.as_str(), d["jobs"].clone())).collect::<Vec<_>>(), [("github_import_failed", json!([])), ("github_import_failed", json!(["ci/test"]))]);
}

fn zip_of(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
    for (name, mode, data) in entries {
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(*mode);
        if mode & 0o170000 == 0o120000 {
            z.add_symlink(*name, std::str::from_utf8(data).unwrap(), opts).unwrap();
        } else {
            z.start_file(*name, opts).unwrap();
            z.write_all(data).unwrap();
        }
    }
    z.finish().unwrap().into_inner()
}

#[test]
fn two_names_that_reduce_to_one_word_get_distinct_paths() {
    let mut names = BTreeSet::new();
    assert_eq!(unique_word(&mut names, word("a/b", 80), "job", 1), "a-b");
    assert_eq!(unique_word(&mut names, word("a-b-3", 80), "job", 2), "a-b-3");
    assert_eq!(unique_word(&mut names, word("a b", 80), "job", 3), "a-b-3-1");
}

#[test]
fn a_strangers_artifacts_and_names_stay_in_their_place() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    let mut run = gh_run(31, &sha, "agent/x\u{1b}[31m", "failure");
    run["path"] = json!("../../../etc/passwd.yml");
    g.runs(&[run]);
    g.set("/repos/public/r/actions/runs/31/attempts/1/jobs?per_page=100&page=1", json!({ "jobs": [{ "id": 311, "name": "../../..", "conclusion": "failure" }] }));
    g.set(
        "/repos/public/r/actions/runs/31/artifacts?per_page=100",
        json!({ "artifacts": [
            { "id": 1, "name": "good", "size_in_bytes": 100 },
            { "id": 2, "name": "climbs", "size_in_bytes": 100 },
            { "id": 3, "name": "links", "size_in_bytes": 100 },
            { "id": 4, "name": "../../up", "size_in_bytes": 100 },
            { "id": 5, "name": "huge", "size_in_bytes": 100_000_000 },
            { "id": 6, "name": "github-pages", "size_in_bytes": 1 },
        ] }),
    );
    let zips = [zip_of(&[("a/b.txt", 0o644, b"hi")]), zip_of(&[("../../x", 0o644, b"no")]), zip_of(&[("l", 0o120777, b"/etc/passwd")]), zip_of(&[("c", 0o644, b"c")])];
    for (i, z) in zips.into_iter().enumerate() {
        g.set_bytes(&format!("/repos/public/r/actions/artifacts/{}/zip", i + 1), z);
    }
    tick_at(&f, &g, &told, NOW);
    let r = on_commit(&f.bare, &sha).unwrap().remove(0);
    assert_eq!(r.note.git_ref, "refs/heads/agent/x[31m");
    assert_eq!(r.note.jobs[0].job, "passwd/--------");
    let logs = f.forge.root.logs_dir().join("r");
    let log_path = crate::ci::log_file(&logs, r.note.run, Some(&r.note.jobs[0].job));
    let kept = crate::ci::out_dir(&log_path).join("artifacts");
    assert_eq!(std::fs::read_to_string(kept.join("good/a/b.txt")).unwrap(), "hi");
    let mut names: Vec<String> = std::fs::read_dir(&kept).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["------up", "good"]);
    let log = std::fs::read_to_string(log_path).unwrap();
    for want in ["climbs: left out", "links: left out", "huge: 100000000 bytes", "github-pages: GitHub Pages"] {
        assert!(log.contains(want), "{want}: {log}");
    }
    assert!(!g.calls.lock().unwrap().iter().any(|c| c.contains("artifacts/5/") || c.contains("artifacts/6/")));
}

#[test]
fn a_failure_on_main_or_of_a_schedule_is_told_once_and_the_past_is_not() {
    let (f, g, told) = setup();
    let sha = f.commit("main", None, "a");
    // The first poll, at midnight, brings in the past.
    let mut past = gh_run(41, &sha, "main", "failure");
    for k in ["created_at", "run_started_at", "updated_at"] {
        past[k] = json!("2026-12-28T20:00:00Z");
    }
    g.runs(&[past]);
    g.set("/repos/public/r/actions/runs/41/attempts/1/jobs?per_page=100&page=1", json!({ "jobs": [] }));
    tick_at(&f, &g, &told, NOW - FIRST / 2);
    assert_eq!(count(&f), 1);
    assert!(told.lock().unwrap().is_empty());
    let mut schedule = gh_run(44, &sha, "nightly", "startup_failure");
    schedule["event"] = json!("schedule");
    g.runs(&[gh_run(41, &sha, "main", "failure"), gh_run(42, &sha, "main", "failure"), gh_run(43, &sha, "agent/x", "failure"), schedule, gh_run(45, &sha, "main", "cancelled")]);
    tick_at(&f, &g, &told, NOW);
    tick_at(&f, &g, &told, NOW + POLL_EVERY);
    let told = told.lock().unwrap().clone();
    let runs: Vec<u64> = told.iter().map(|(_, d)| d["run"].as_u64().unwrap()).collect();
    let of = |id: u64| on_commit(&f.bare, &sha).unwrap().into_iter().find(|r| r.gh_run_id == id).unwrap().note.run;
    assert_eq!(runs, [of(42), of(44)], "{told:?}");
    assert!(told.iter().all(|(k, d)| k == "github_import_failed" && d["source"] == "github"));
}

#[test]
fn the_import_boxs_zone_only_reads_the_one_repo() {
    let z = box_zone("public/r");
    for r in z["reach"].as_array().unwrap() {
        assert_eq!(r["methods"], json!(["GET"]), "{z}");
        assert_ne!(r["host"], "github.com", "{z}");
    }
    assert_eq!(z["reach"][0]["paths"], json!(["/repos/public/r/**"]));
    assert_eq!(z["inject"].as_array().unwrap().len(), 1);
    assert_eq!(z["inject"][0]["paths"], json!(["/repos/public/r/**"]));
}

// One test for each reader of a commit's result: an imported run, whatever it says, changes none
// of them. `mine` is mf's own verdict of the commit, `theirs` GitHub's conclusion.

fn unchanged_by_an_import(read: &dyn Fn(&Fx, &str) -> String) {
    for (mine, theirs) in [(Some("pass"), "failure"), (Some("fail"), "success"), (None, "success"), (None, "failure")] {
        let (f, g, told) = setup();
        let sha = f.commit("agent/x", Some("main"), "a");
        if let Some(mine) = mine {
            f.note(&sha, mine, 5, "2026-12-29T00:00:00Z");
        }
        // main too: a failure there holds no queue and turns nothing red.
        let main = f.git(&["rev-parse", "main"]);
        g.runs(&[]);
        tick_at(&f, &g, &told, NOW - 2 * POLL_EVERY);
        let before = read(&f, &sha);
        g.runs(&[gh_run(51, &sha, "agent/x", theirs), gh_run(52, &main, "main", theirs)]);
        tick_at(&f, &g, &told, NOW);
        assert_eq!(count(&f), 2);
        assert_eq!(read(&f, &sha), before, "mf {mine:?}, GitHub {theirs}");
    }
}

#[test]
fn an_import_changes_no_status_or_gate_reason() {
    unchanged_by_an_import(&|f, _| {
        let v = f.forge.status("r", "agent/x").unwrap();
        format!("{} {} {}", v["ci"], v["mergeable"], v["reasons"])
    });
}

#[test]
fn an_import_merges_nothing() {
    unchanged_by_an_import(&|f, _| {
        // A commit mf has passed would merge here: that it can is not this test's matter.
        let v = f.forge.status("r", "agent/x").unwrap();
        if v["ci"]["status"] == "pass" {
            return String::new();
        }
        f.forge.merge(&f.owner, "r", "agent/x").unwrap_err().to_string()
    });
}

#[test]
fn an_import_is_not_the_commits_ci() {
    unchanged_by_an_import(&|f, sha| format!("{:?}", f.forge.ci_of("r", sha).unwrap().map(|n| (n.status, n.run, n.jobs.len()))));
}

#[test]
fn an_import_does_not_show_in_the_branch_list() {
    unchanged_by_an_import(&|f, _| f.forge.ci_branches("r").unwrap().to_string());
}

#[test]
fn an_import_does_not_move_the_queue_board() {
    // Build both views now. A cached board can hide a changed verdict and has a ticking age.
    unchanged_by_an_import(&|f, _| f.forge.queue(Some("r")).unwrap().to_string());
}

#[test]
fn an_import_reds_no_main_and_leaves_no_mark_of_it() {
    unchanged_by_an_import(&|f, _| {
        let c = db(f);
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM main_failure", [], |r| r.get(0)).unwrap();
        let meta: Vec<String> = c
            .prepare("SELECT key FROM meta WHERE key NOT LIKE 'github-import:%' AND key != 'next_run' ORDER BY key")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        format!("{rows} {meta:?}")
    });
}

#[test]
fn an_import_quarantines_nothing() {
    unchanged_by_an_import(&|f, _| format!("{}", crate::store::quarantine_list(&db(f), "r").unwrap().len()));
}

#[test]
fn an_import_is_no_usual_job_time() {
    unchanged_by_an_import(&|f, _| {
        let c = db(f);
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM job_times", [], |r| r.get(0)).unwrap();
        format!("{rows} {:?}", crate::store::job_times_usual(&c, "r").unwrap())
    });
}

#[test]
fn an_import_is_no_prior_failure() {
    unchanged_by_an_import(&|f, sha| {
        let h = crate::prior_failures::for_job(&f.forge.root.dir, "r", "refs/heads/agent/x", sha, false, 1000, "ci/test", true).unwrap();
        let rows: i64 = db(f).query_row("SELECT COUNT(*) FROM job_failures", [], |r| r.get(0)).unwrap();
        format!("{rows} {} {:?}", h.tests.len(), h.from_run)
    });
}

#[test]
fn an_import_cannot_supply_or_replace_a_kept_job() {
    for (mine, theirs) in [("pass", "failure"), ("fail", "success")] {
        let (f, g, told) = setup();
        let sha = f.commit_file("agent/x", Some("main"), ".mf/workflows/ci.yml", "jobs:\n  test:\n    runs-on: default\n    steps:\n      - run: 'true'\n");
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/agent/x".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        f.note(&sha, mine, 1000, "2026-12-29T00:00:00Z");
        assert_eq!(crate::ci::would_run(&f.forge, &job), mine == "fail");
        g.runs(&[gh_run(60, &sha, "agent/x", theirs)]);
        tick_at(&f, &g, &told, NOW);
        assert_eq!(count(&f), 1);
        assert_eq!(crate::ci::would_run(&f.forge, &job), mine == "fail");
    }
}

#[test]
fn an_import_stands_beside_mfs_run_in_the_outcome_and_replaces_nothing() {
    for (mine, theirs, gh) in [("pass", "failure", "fail"), ("fail", "success", "pass")] {
        let (f, g, told) = setup();
        let sha = f.commit("agent/x", Some("main"), "a");
        f.note(&sha, mine, 1000, "2026-12-29T00:00:00Z");
        g.runs(&[gh_run(61, &sha, "agent/x", theirs)]);
        tick_at(&f, &g, &told, NOW);
        let v = f.forge.outcome("r", Some("agent/x"), None).unwrap().to_string();
        let v: Value = serde_json::from_str(&v).unwrap();
        let mut runs = vec![];
        find_runs(&v, &mut runs);
        let got: Vec<(&str, &str)> = runs.iter().map(|r| (r["source"].as_str().unwrap(), r["status"].as_str().unwrap())).collect();
        assert_eq!(got, [("mf", mine), ("github", gh)], "{v}");
        assert_eq!(runs[1]["imported_at"], "2026-12-29T12:00:00Z");
    }
}

#[test]
fn outcome_does_not_coalesce_runs_from_different_sources_after_a_counter_reset() {
    let (f, g, told) = setup();
    let sha = f.commit("agent/x", Some("main"), "a");
    f.note(&sha, "pass", 1, "2026-12-29T01:07:40Z");
    g.runs(&[gh_run(62, &sha, "agent/x", "failure")]);
    tick_at(&f, &g, &told, NOW);
    assert_eq!(on_commit(&f.bare, &sha).unwrap()[0].note.run, 1);
    let v = f.forge.outcome("r", Some("agent/x"), None).unwrap();
    let mut runs = vec![];
    find_runs(&v, &mut runs);
    assert_eq!(runs.len(), 2, "{v}");
    assert!(runs.iter().any(|r| r["source"] == "mf" && r["status"] == "pass" && r["link"].is_null()), "{v}");
    assert!(runs.iter().any(|r| r["source"] == "github" && r["status"] == "fail"), "{v}");
}

fn find_runs(v: &Value, into: &mut Vec<Value>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                match x {
                    Value::Array(a) if k == "runs" => into.extend(a.clone()),
                    x => find_runs(x, into),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| find_runs(x, into)),
        _ => {}
    }
}
