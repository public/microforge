//! mf-hg1.3: spawns whose answer names no run. On 2026-12-24 at 10:16:48Z seven job boxes asked
//! for during wicket's deploy were answered so in one second (wicket's node queues a spawn while
//! its control host is away, and says so with isError false); mf took each as started, none ever
//! fetched its payload, and each job sat out its 1800 s start wait.
use super::*;
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, mpsc};

/// The text wicket's node answers a spawn with while its control host is away (wicket-node's
/// queue_call, read at c2e529c), for request `q`.
fn queued_text(q: &str) -> String {
    format!("queued: spawn needs approval, and wicket's control host is unreachable from your node. It is made as {q} when the control host is back; call await_grant with request_id {q} to follow it.")
}

fn run_id() -> String {
    static N: AtomicUsize = AtomicUsize::new(0);
    format!("run_01lostbox{}", N.fetch_add(1, Ordering::SeqCst))
}

/// What the scripted gateway answers a spawn with.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Says {
    /// Queued, as wicket's node while its control host is away.
    Queued,
    /// An Ok text nobody knows, with no run; no box comes of it.
    Unknown,
    /// An Ok text nobody knows, with no run; its box starts only after mf has asked again.
    UnknownBoxLate,
    /// An Ok text nobody knows, with no run, though the box runs: wicket's children list it.
    UnknownButRunning,
    /// Like UnknownButRunning, but wicket lists it as refused for room once `refuse_first_delay`
    /// has passed since its spawn (mf-hg1.2: the no-run deadline and its state probe fall due
    /// together).
    UnknownThenRefused,
    /// Started: the box runs, and the answer names its run.
    Started,
}

/// What await_grant answers about a queued spawn.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Grant {
    /// "still pending" this many times, then wicket makes the call and starts the box.
    StartsAfter(usize),
    /// wicket makes the call and has no room.
    NoRoom,
    /// Never answered.
    Never,
}

/// One box the gateway started: its spawn's name and secret, its run, whether its process ended
/// and with what exit code.
#[derive(Clone, Debug)]
struct Box_ {
    name: String,
    secret: String,
    run: String,
    done: Arc<AtomicBool>,
    code: Arc<Mutex<Option<i32>>>,
    reported: bool,
    stopped: bool,
    /// A slow box exits its wait loop when this stop marker is written.
    stop_flag: Option<std::path::PathBuf>,
}

#[derive(Default)]
struct Seen {
    /// Every spawn's (name, secret, what it was answered).
    spawns: Vec<(String, String, Says)>,
    /// When each spawn was asked, for tests that check nothing was asked again before a deadline.
    spawn_times: Vec<Instant>,
    boxes: Vec<Box_>,
    /// The runs stop_child was asked to stop.
    stops: Vec<String>,
    grants: usize,
    /// The queued spawn's arguments, which wicket makes later itself (`late`).
    queued_args: Option<(String, Vec<String>)>,
    /// How many more `children` calls fail, as while wicket's control host is away.
    children_down: usize,
    /// How many `children` calls failed.
    children_failed: usize,
    /// How many `children` calls to answer only after a delay past mf's timeout.
    children_late: usize,
    /// How many `children` calls the gateway received.
    children_calls: usize,
    /// Answer `children` with a list whose records can't be mapped (a partial, unreadable answer).
    children_garbled: bool,
    /// For `Says::UnknownThenRefused`: how long after its spawn its box is first listed refused.
    refuse_first_delay: Option<Duration>,
    /// Its spawn time and delay, once spawned.
    refuse_first_at: Option<(Instant, Duration)>,
    /// For `Says::UnknownThenRefused`: only list it refused once the test has set the room wait
    /// and opened this gate, so a loaded machine can't fire the refusal before the wait is set.
    refuse_first_enabled: bool,
}

/// A gateway that answers each spawn as `script` says (the last entry for every later one) and
/// await_grant as `grant`. Boxes run the real bootstrap here. With `late`, a queued spawn that mf
/// gave up on is made anyway once mf has asked again: its box starts with its own (old) secret,
/// as wicket's replay would.
fn scripted_gateway(feed: &Feed, dir: std::path::PathBuf, script: Vec<Says>, grant: Grant, late: bool) -> (String, Arc<Mutex<Seen>>) {
    let feed_port = feed.port;
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let s2 = seen.clone();
    let start = move |seen: &mut Seen, name: &str, cmd: &[String], slow: bool| -> String {
        let run = run_id();
        let mut args = cmd[3..].to_vec();
        let d = dir.join(format!("box{}", seen.boxes.len()));
        args[4] = d.display().to_string();
        let done = Arc::new(AtomicBool::new(false));
        let code = Arc::new(Mutex::new(None));
        // A slow box starts its bootstrap once wicket's children have listed it (an event, not a
        // time: a loaded machine's lookup may come late), so mf's lookup by name finds it unfetched.
        let flag = slow.then(|| d.with_extension("listed"));
        let stop_flag = slow.then(|| d.with_extension("stop"));
        let boot = match (&flag, &stop_flag) {
            (Some(f), Some(stop)) => format!("for i in $(seq 1200); do [ -e '{}' ] && break; [ -e '{}' ] && exit 0; sleep 0.05; done\n{BOOT}", f.display(), stop.display()),
            _ => BOOT.to_string(),
        };
        let mut child = Command::new("bash").arg("-c").arg(boot).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let (d2, c2) = (done.clone(), code.clone());
        std::thread::spawn(move || {
            let st = child.wait().unwrap();
            *c2.lock().unwrap() = st.code();
            d2.store(true, Ordering::SeqCst);
        });
        seen.boxes.push(Box_ { name: name.to_string(), secret: args[3].clone(), run: run.clone(), done, code, reported: false, stopped: false, stop_flag });
        run
    };
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
            let v: Value = serde_json::from_str(&body).unwrap();
            let a = &v["params"]["arguments"];
            let mut g = s2.lock().unwrap();
            let mut error = false;
            let text = match v["params"]["name"].as_str().unwrap() {
                "spawn" => {
                    let name = a["name"].as_str().unwrap().to_string();
                    let cmd: Vec<String> = a["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                    let says = script.get(g.spawns.len()).or(script.last()).copied().unwrap();
                    g.spawns.push((name.clone(), cmd[6].clone(), says));
                    g.spawn_times.push(Instant::now());
                    // wicket makes the queued spawn it was given up on, now that mf asked again.
                    if late && g.spawns.len() == 2 && let Some((n, c)) = g.queued_args.take() {
                        start(&mut g, &n, &c, false);
                    }
                    match says {
                        Says::Queued => {
                            g.queued_args = Some((name, cmd));
                            queued_text(&format!("q-{}", g.spawns.len()))
                        }
                        Says::Unknown => "ok".into(),
                        Says::UnknownBoxLate => {
                            g.queued_args = Some((name, cmd));
                            "ok".into()
                        }
                        Says::UnknownButRunning => {
                            start(&mut g, &name, &cmd, true);
                            "spawned".into()
                        }
                        Says::UnknownThenRefused => {
                            let run = run_id();
                            let secret = cmd[6].clone();
                            g.boxes.push(Box_ { name: name.clone(), secret, run, done: Arc::new(AtomicBool::new(false)), code: Arc::new(Mutex::new(None)), reported: false, stopped: false, stop_flag: None });
                            if let Some(delay) = g.refuse_first_delay {
                                g.refuse_first_at = Some((Instant::now(), delay));
                            }
                            "spawned".into()
                        }
                        Says::Started => format!("started {} on node n1", start(&mut g, &name, &cmd, false)),
                    }
                }
                "await_grant" => {
                    // wicket-node's own answers (nodegw.rs, await_grant, at f7bb46f4).
                    g.grants += 1;
                    let q = a["request_id"].as_str().unwrap().to_string();
                    match grant {
                        Grant::StartsAfter(n) if g.grants > n && g.queued_args.is_some() => {
                            let (name, cmd) = g.queued_args.take().unwrap();
                            let run = start(&mut g, &name, &cmd, false);
                            format!("{q} was made when the control host came back: started program {name} as run {run} on node n1")
                        }
                        Grant::NoRoom if g.queued_args.take().is_some() => {
                            error = true;
                            format!("{q} was made when the control host came back: not started: no node of this tenant may take this box now: n1 (0.0 vCPU, 100 MiB free)")
                        }
                        _ => format!("pending: {q} is queued on your node, and wicket's control host is still unreachable after 3s. Call await_grant again to follow it."),
                    }
                }
                "children" if g.children_late > 0 => {
                    g.children_late -= 1;
                    g.children_calls += 1;
                    drop(g);
                    // Longer than mf's test timeout: its call fails and proves nothing.
                    std::thread::sleep(Duration::from_millis(800));
                    g = s2.lock().unwrap();
                    "slow answer that reaches nobody".into()
                }
                "children" if g.children_garbled => {
                    g.children_calls += 1;
                    r#"{"children":[{"state":"running"}]}"#.into()
                }
                "children" if g.children_down > 0 => {
                    g.children_calls += 1;
                    g.children_down -= 1;
                    g.children_failed += 1;
                    error = true;
                    "the control host is unreachable (the node's control channel to the control host is down)".into()
                }
                "children" => {
                    g.children_calls += 1;
                    let refused = g.refuse_first_enabled && g.refuse_first_at.is_some_and(|(at, delay)| at.elapsed() >= delay);
                    let list: Vec<Value> = g.boxes.iter().enumerate().map(|(i, b)| {
                        let ended = b.done.load(Ordering::SeqCst) || b.stopped;
                        if i == 0 && refused {
                            json!({ "run": b.run, "name": b.name, "kind": "program", "state": "failed", "status": "failed", "cause": "no room on this node for the box: CPU", "refused_for_room": true, "node": "n1", "ended_at": "2026-12-23T17:00:00Z" })
                        } else {
                            json!({ "run": b.run, "name": b.name, "kind": "program", "state": if ended { "ended" } else { "running" }, "ended_at": if ended { json!(1) } else { Value::Null } })
                        }
                    }).collect();
                    json!({ "children": list }).to_string()
                }
                "stop_child" => {
                    let run = a["child"].as_str().unwrap().to_string();
                    g.stops.push(run.clone());
                    if let Some(b) = g.boxes.iter_mut().find(|b| b.run == run) {
                        b.stopped = true;
                        if let Some(f) = &b.stop_flag {
                            std::fs::write(f, "").ok();
                        }
                    }
                    format!("stopped {run}")
                }
                "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                "expose" => format!("exposed {}", a["port"]),
                "await_message" => {
                    drop(g);
                    std::thread::sleep(Duration::from_millis(200));
                    g = s2.lock().unwrap();
                    match g.boxes.iter_mut().find(|b| b.done.load(Ordering::SeqCst) && !b.reported) {
                        Some(b) => {
                            b.reported = true;
                            format!(r#"{{"kind":"run_finished","run":"{}","node":"n1","status":"ok"}}"#, b.run)
                        }
                        None => "no message".into(),
                    }
                }
                other => panic!("unexpected tool {other}"),
            };
            drop(g);
            let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": error, "content": [{ "type": "text", "text": text }] } });
            req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
        }
    });
    (format!("http://127.0.0.1:{port}/mcp"), seen)
}

fn job_dir() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(t.path().join("run.sh"), "echo the job ran\n").unwrap();
    t
}

/// Releases a slow box's bootstrap only once mf's job log says its run was adopted ("watching that
/// run"), so a loaded machine can't let the box fetch before mf has learned it (mf-hg1.3 review).
fn release_box_after_adoption(log: &Path, flag: &Path) -> (std::thread::JoinHandle<()>, Arc<AtomicBool>) {
    let (log, flag) = (log.to_path_buf(), flag.to_path_buf());
    let released = Arc::new(AtomicBool::new(false));
    let done = released.clone();
    let h = std::thread::spawn(move || {
        // Wait for its spawn to have been answered before timing out, so a loaded machine that
        // hasn't started the job yet can never release the box early.
        let mut spawned_at: Option<Instant> = None;
        loop {
            let said = std::fs::read_to_string(&log).unwrap_or_default();
            if said.contains("watching that run") {
                std::fs::write(&flag, "").ok();
                done.store(true, Ordering::SeqCst);
                return;
            }
            if said.contains("got room for its") {
                let at = *spawned_at.get_or_insert_with(Instant::now);
                if at.elapsed() >= Duration::from_secs(15) {
                    std::fs::write(&flag, "").ok();
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    (h, released)
}

/// Runs run 7's ci/test through `gw`, its start wait `start_timeout`, its attempts under `root`.
fn run_job(gw: &str, feed: &Feed, root: &Path, start_timeout: Duration) -> (Result<BoxEnd>, Duration, String) {
    let r = SpawnRunner { gateway: gw.to_string(), feed_port: feed.port, start_timeout, fetch: None, git: Default::default(), local_node: None, github_boxes: 0 };
    feed.offer_to_children(&r.gateway).unwrap();
    // Following a queued spawn and asking again take seconds of the job's wait, which a test's own
    // short wait for room would end (production's is hours).
    set_test_room_wait(gw, Duration::from_secs(120));
    let c = Child { name: "mf-ci-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
    let dir = job_dir();
    let log = root.join("job.log");
    let t = Instant::now();
    let end = with_box_job(root, "r", "refs/heads/agent/x", "abc", 7, 1, "ci/test", || run_retrying(&r, feed, &c, dir.path(), &log, Duration::from_secs(120), None, None, root, |e, _| job_infrastructure(e)));
    (end, t.elapsed(), std::fs::read_to_string(&log).unwrap_or_default())
}

fn came_to(root: &Path) -> Vec<String> {
    let c = crate::store::open(root).unwrap();
    crate::store::start_attempts(&c, "r", 7, "ci/test").unwrap().into_iter().map(|a| a.came_to).collect()
}

fn ran(end: &Result<BoxEnd>, log: &str) {
    match end {
        Ok(e) => assert_eq!(e.ended, Ended::Exited(0), "{log}"),
        Err(e) => panic!("the job ran: {e:#}\n{log}"),
    }
    assert!(log.contains("the job ran"), "{log}");
}

#[test]
fn a_queued_spawn_is_followed_until_wicket_starts_it_and_never_asked_twice() {
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::Queued], Grant::StartsAfter(2), false);
    // The no-run limit (3 s here, 60 s in production) is past the answer: the follow alone decides.
    set_test_probe(&gw, Duration::from_secs(3), Duration::from_millis(300));
    let root = tempfile::tempdir().unwrap();
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    ran(&end, &log);
    assert!(took < Duration::from_secs(30), "followed, not left to the start wait: {took:?}");
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 1, "a queued spawn is made by wicket itself: asking again would start a second box");
    assert!(g.grants >= 3, "followed with await_grant: {}", g.grants);
    assert!(log.contains("wicket's answer to the spawn of") && log.contains("queued: spawn needs approval"), "the answer is in the job's log: {log}");
    assert!(log.contains("wicket made its queued spawn q-1"), "{log}");
    assert_eq!(came_to(root.path()).first().map(String::as_str), Some("no-run"), "status shows the answer as what it was");
}

#[test]
fn a_queued_spawn_wicket_refuses_for_room_takes_its_place_in_line_again() {
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::Queued, Says::Started], Grant::NoRoom, false);
    set_test_probe(&gw, Duration::from_secs(3), Duration::from_millis(300));
    let root = tempfile::tempdir().unwrap();
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    ran(&end, &log);
    assert!(took < Duration::from_secs(30), "{took:?}");
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 2, "asked again once wicket said it had no room");
    assert_eq!(g.spawns[0].0, g.spawns[1].0, "no box came of the first: a refusal for room keeps the name, as any");
    assert!(log.contains("had no room") && log.contains("takes its place in line again"), "{log}");
    let a = came_to(root.path());
    assert_eq!(a.iter().take(2).map(String::as_str).collect::<Vec<_>>(), ["no-run", "no-room"], "{a:?}");
}

#[test]
fn a_queued_spawn_never_made_is_asked_again_and_its_late_box_is_refused_the_job() {
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::Queued, Says::Started], Grant::Never, true);
    let limit = Duration::from_secs(2);
    set_test_probe(&gw, limit, Duration::from_millis(300));
    let root = tempfile::tempdir().unwrap();
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    ran(&end, &log);
    assert!(took >= limit && took < Duration::from_secs(40), "followed till the no-run limit, then asked again: {took:?}");
    assert!(log.contains("(queued as q-1, and not answered by then)") && log.contains("asking for its box again (lost spawn 1 of 3"), "the reason is logged: {log}");
    let (first, second) = {
        let g = seen.lock().unwrap();
        assert_eq!(g.spawns.len(), 2, "{:?}", g.spawns);
        assert_ne!(g.spawns[0].0, g.spawns[1].0, "a new name for the new spawn");
        assert_ne!(g.spawns[0].1, g.spawns[1].1, "and a new secret, not derived from the old");
        assert!(!g.spawns[1].1.starts_with(&g.spawns[0].1), "the old secret doesn't lead to the new");
        assert_eq!(g.boxes.len(), 2, "wicket made the first spawn late, and started the second");
        (g.boxes.iter().find(|b| b.secret == g.spawns[0].1).cloned().unwrap(), g.boxes.iter().find(|b| b.secret == g.spawns[1].1).cloned().unwrap())
    };
    assert_eq!(*second.code.lock().unwrap(), Some(0), "the second box ran the job");
    // The late box: the feed refuses it its payload, so it never runs the job (its bootstrap
    // gives up after a minute of tries, exit 97, and its box ends).
    let fetch = ureq::get(&format!("http://127.0.0.1:{}/job/{}/payload", feed.port, first.secret)).call();
    assert!(matches!(fetch, Err(ureq::Error::Status(404, _))), "the old secret fetches nothing: {:?}", fetch.map(|r| r.status()));
    assert!(!first.done.load(Ordering::SeqCst) || *first.code.lock().unwrap() != Some(0), "the late box never ran the job");
}

#[test]
fn an_unknown_answer_with_no_box_listed_is_asked_again_under_a_new_name() {
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::Unknown, Says::Started], Grant::Never, false);
    let limit = Duration::from_millis(300);
    set_test_probe(&gw, limit, limit);
    let root = tempfile::tempdir().unwrap();
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    ran(&end, &log);
    assert!(took >= limit && took < Duration::from_secs(30), "looked up by name and asked again at its deadline, not left to the start wait: {took:?}");
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 2);
    assert_eq!(g.grants, 0, "no request id to follow");
    assert!(g.spawn_times[1].saturating_duration_since(g.spawn_times[0]) >= limit, "a miss before the deadline proves nothing and asks nothing again yet");
    assert_ne!(g.spawns[0].0, g.spawns[1].0);
    assert!(log.contains("wicket's answer to the spawn of") && log.contains(": ok"), "{log}");
    assert!(log.contains("list no box mf-ci-") && log.contains("asking for its box again"), "{log}");
}

#[test]
fn a_box_that_appears_only_after_mf_asked_again_is_refused_the_job() {
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::UnknownBoxLate, Says::Started], Grant::Never, true);
    let limit = Duration::from_millis(300);
    set_test_probe(&gw, limit, limit);
    let root = tempfile::tempdir().unwrap();
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    ran(&end, &log);
    assert!(took >= limit, "the miss waited for the deadline before asking again: {took:?}");
    assert!(log.contains("list no box mf-ci-") && log.contains("asking for its box again"), "{log}");
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 2, "the first box wasn't listed, so mf asked again");
    assert!(g.spawn_times[1].saturating_duration_since(g.spawn_times[0]) >= limit, "no new spawn before the deadline");
    assert_ne!(g.spawns[0].0, g.spawns[1].0);
    assert_ne!(g.spawns[0].1, g.spawns[1].1);
    assert_eq!(g.boxes.len(), 2, "the first box turned up after mf had asked again");
    let first = g.boxes.iter().find(|b| b.secret == g.spawns[0].1).unwrap();
    let second = g.boxes.iter().find(|b| b.secret == g.spawns[1].1).unwrap();
    assert_eq!(*second.code.lock().unwrap(), Some(0), "only the second box ran the job");
    let fetch = ureq::get(&format!("http://127.0.0.1:{}/job/{}/payload", feed.port, first.secret)).call();
    assert!(matches!(fetch, Err(ureq::Error::Status(404, _))), "the late first box gets no payload: {:?}", fetch.map(|r| r.status()));
    assert!(!first.done.load(Ordering::SeqCst) || *first.code.lock().unwrap() != Some(0), "the first box never ran the job");
}

#[test]
fn an_unknown_answer_whose_box_wicket_lists_is_watched_by_its_run() {
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::UnknownButRunning], Grant::Never, false);
    set_test_probe(&gw, Duration::from_secs(30), Duration::from_millis(200));
    let root = tempfile::tempdir().unwrap();
    let (release, adopted) = release_box_after_adoption(&root.path().join("job.log"), &boxes.path().join("box0.listed"));
    let (end, _, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    release.join().unwrap();
    assert!(adopted.load(Ordering::SeqCst), "the box was released after mf logged its adoption: {log}");
    ran(&end, &log);
    assert!(log.contains("wicket's children list mf-ci-") && log.contains("watching that run"), "found by its name before it fetched: {log}");
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 1, "its box runs: never asked again");
    assert!(g.stops.is_empty(), "{:?}", g.stops);
}

#[test]
fn a_box_name_has_an_id_of_its_own_and_nothing_of_a_secret() {
    let a = spawn_name("mf-ci-ci-test", "0a1b2c");
    assert_eq!(a, "mf-ci-0a1b2c-ci-test");
    assert_eq!(spawn_name("mf-ci-ci-test", "0a1b2c"), a, "the same spawn sent again keeps its name");
    let long = spawn_name("mf-ci-a-very-long-workflow-name-and-job", &name_id());
    assert!(long.len() <= 32 && !long.ends_with('-'), "{long}");
    // ci_workers' sweep reads a first part with `_` as a worker's directory.
    let id = name_id();
    assert!(id.len() == 6 && id.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
    // The feed: a slot's name id is random and changes with its generation, as its secret does.
    let feed = Feed::start(0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(Mutex::new(File::create(dir.path().join("l")).unwrap()));
    feed.slots.lock().unwrap().insert("k3y".into(), Slot { generation: 0, current: None, name_id: name_id(), payload: Arc::new(Payload::File(dir.path().join("p"))), log, over: Default::default(), exit: None, fetched: false, result: None, out: None, node: None, received: Default::default(), stop: None, git: None, origin_fetches: Default::default(), warm: Default::default(), progress: None });
    let (s0, n0) = feed.current_box("k3y");
    assert_eq!(s0, "k3y");
    assert!(feed.revoke_unfetched("k3y"));
    let (s1, n1) = feed.current_box("k3y");
    assert!(s1 != s0 && !s1.contains("k3y") && n1 != n0, "{s1} {n1} {n0}");
    let g = feed.slots.lock().unwrap();
    assert!(find(&g, "k3y").is_none(), "the old secret is refused");
    assert!(find(&g, &s1).is_some());
}

#[test]
fn a_queued_answer_is_told_from_others() {
    assert_eq!(queued_request(&queued_text("q-01abc")), Some("q-01abc".into()));
    assert_eq!(queued_request("ok"), None);
    assert_eq!(queued_request("started run_01x on node n1"), None);
    // wicket-node's await_grant answers (nodegw.rs at f7bb46f4), with their isError.
    assert_eq!(queued_said("pending: q-1 is queued on your node, and wicket's control host is still unreachable after 12s. Call await_grant again.", false), Queued::Pending);
    assert_eq!(queued_said("q-1 was made when the control host came back: started program mf-ci-0a1b2c-ci-test as run run_01x on node n1", false), Queued::Started("run_01x".into()));
    assert!(matches!(queued_said("q-1 was made when the control host came back: not started: no node of this tenant may take this box now: x", true), Queued::NoRoom(_)));
    assert!(matches!(queued_said("q-1 was made when the control host came back: zone refused: forbidden", true), Queued::Gone(_)));
    assert_eq!(queued_said("no request q-1 for this run", true), Queued::Unknown);
    // A children answer maps every record it can, and counts as complete only if it mapped all.
    let whole = children_by_name(r#"{"children":[{"run":"run_1","name":"a","state":"running"}]}"#).unwrap();
    assert!(whole.complete && whole.records.len() == 1 && whole.records[0].0 == "a");
    let partial = children_by_name(r#"{"children":[{"run":"run_1","name":"a","state":"running"},{"run":"run_2","state":"running"}]}"#).unwrap();
    assert!(!partial.complete, "a record without a name means a missing name isn't proof of absence");
    assert_eq!(partial.records.len(), 1, "records it can map are kept");
    assert!(children_by_name("the control host is away").is_none());
}

#[test]
fn a_pending_spawn_is_what_a_queued_runs_summary_says_with_when_it_was_asked() {
    crate::ci_line::set_pending("hg13-repo", 41, "ci/test", Some("wicket queued its box's spawn while its control host was away (q-1); mf follows it"));
    let (said, at) = crate::ci_line::pending("hg13-repo", 41).unwrap();
    assert!(said.contains("q-1"));
    assert!((chrono::Utc::now().timestamp() - at).abs() < 5);
    assert_eq!(crate::ci_line::asked_at(0), "00:00:00Z");
    crate::ci_line::set_pending("hg13-repo", 41, "ci/test", None);
    assert!(crate::ci_line::pending("hg13-repo", 41).is_none());
}

#[test]
fn while_wickets_children_cant_be_asked_nothing_is_asked_again_until_the_deadline_then_once() {
    // The control host away: a new spawn would only be queued too. Before the deadline a failed
    // lookup proves nothing and is tried again every few seconds; at the deadline one decision is
    // made: ask again once, and the old secret is revoked (mf-hg1.3 review).
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::Unknown, Says::Started], Grant::Never, false);
    seen.lock().unwrap().children_down = usize::MAX / 2;
    let limit = Duration::from_secs(1);
    set_test_probe(&gw, limit, Duration::from_millis(200));
    let root = tempfile::tempdir().unwrap();
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    ran(&end, &log);
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 2, "nothing asked again while children failed; exactly one more at the deadline: {log}");
    assert!(g.spawn_times[1].saturating_duration_since(g.spawn_times[0]) >= limit, "no new spawn before the deadline");
    assert_ne!(g.spawns[0].1, g.spawns[1].1, "the new spawn has a new secret");
    assert!(g.children_failed >= 1, "the lookup met wicket's failures");
    assert!(took >= limit && took < Duration::from_secs(30), "asked again at its deadline: {took:?}");
    assert!(log.contains("nothing settled it in") && log.contains("asking for its box again (lost spawn 1 of 3"), "{log}");
}

#[test]
fn a_late_children_answer_proves_nothing_and_never_asks_again() {
    // A children call that times out proves nothing either way: before the deadline the job waits
    // for a complete answer instead of asking for a second box or giving up on a box that may be
    // running. Here the next lookup answers before the deadline and adopts its running box.
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::UnknownButRunning], Grant::Never, false);
    seen.lock().unwrap().children_late = 1;
    let limit = Duration::from_secs(30);
    set_test_probe(&gw, limit, Duration::from_millis(200));
    set_test_children_timeout(&gw, Duration::from_millis(250));
    let root = tempfile::tempdir().unwrap();
    let (release, adopted) = release_box_after_adoption(&root.path().join("job.log"), &boxes.path().join("box0.listed"));
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    release.join().unwrap();
    assert!(adopted.load(Ordering::SeqCst), "the box was released after mf logged its adoption: {log}");
    ran(&end, &log);
    assert!(took < limit, "adopted before the deadline: {took:?}");
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 1, "a timed-out lookup never asks again: {log}");
    assert!(g.children_calls >= 2, "the lookup was tried again after the timeout: {}", g.children_calls);
    assert!(log.contains("children list mf-ci-") && log.contains("watching that run"), "{log}");
    assert!(!log.contains("list no box"), "the timed-out answer was not taken as no box: {log}");
}


#[test]
fn a_box_refused_for_room_at_the_no_run_deadline_keeps_its_place_and_is_not_asked_again() {
    // mf-hg1.2 + mf-hg1.3: a spawn answer names no run, wicket's children first list the box as
    // running (learning its run), and the no-run deadline and the state probe (after 60 s now)
    // fall due together. If the box was refused for room, that end is a refusal for room, not a
    // lost spawn: the job keeps its place, spends no retry, and no second box is asked for.
    let feed: &'static Feed = Box::leak(Box::new(Feed::start(0).unwrap()));
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(feed, boxes.path().into(), vec![Says::UnknownThenRefused, Says::Started], Grant::Never, false);
    let limit = Duration::from_millis(500);
    seen.lock().unwrap().refuse_first_delay = Some(limit);
    set_test_probe(&gw, limit, Duration::from_millis(100));
    let root = tempfile::tempdir().unwrap();
    let r = SpawnRunner { gateway: gw.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(600), fetch: None, git: Default::default(), local_node: None, github_boxes: 0 };
    feed.offer_to_children(&gw).unwrap();
    let job = with_box_job(root.path(), "r", "refs/heads/agent/x", "abc", 7, 1, "ci/test", || park_job_on(&r, feed, root.path(), "ci/test", "mf-ci-deadline", "true"));
    // The wait for room counts from parking: set it only once this attempt has asked for its first
    // box, or on a loaded machine the 1 ms wait is over before the first turn and no box is asked
    // for at all (mf-hg1.2 review round 5). The fake refuses only after the wait is set too, so
    // the refusal can't beat it on a loaded machine.
    let until = Instant::now() + Duration::from_secs(30);
    while seen.lock().unwrap().spawns.is_empty() {
        assert!(Instant::now() < until, "the first spawn was asked for");
        std::thread::sleep(Duration::from_millis(10));
    }
    set_test_room_wait(&gw, Duration::from_millis(1));
    {
        let mut g = seen.lock().unwrap();
        g.refuse_first_at = Some((Instant::now(), Duration::ZERO));
        g.refuse_first_enabled = true;
    }
    let end = job.end.recv_timeout(Duration::from_secs(30)).expect("the job ends at its refusal for room");
    let e = end.expect_err("the job ends with no room, not the job's own result");
    assert!(format!("{e:#}").contains("no node had room for its box"), "{e:#}");
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 1, "a box refused for room at its deadline is not asked again: {:?}", g.spawns);
    assert!(g.stops.is_empty(), "no stop of a box that was already refused: {:?}", g.stops);
    let c = crate::store::open(root.path()).unwrap();
    let a = crate::store::start_attempts(&c, "r", 7, "ci/test").unwrap();
    let brief: Vec<(&str, &str)> = a.iter().map(|x| (x.came_to.as_str(), x.learned.as_str())).collect();
    assert_eq!(brief, [("no-run", "spawn"), ("no-room", "state")], "the spawn answer named no run, then wicket's state said refused for room: {a:?}");
    let last = a.last().unwrap();
    assert_eq!(last.box_run.as_deref(), g.boxes.first().map(|b| b.run.as_str()), "the refusal is for the listed run: {a:?}");
}

#[test]
fn a_known_run_whose_deadline_probe_never_answers_is_asked_for_again_after_90_seconds() {
    // mf-hg1.2 review round 5: if the probing thread panics, probe_in_flight stays true and the
    // known run's deadline would wait for its answer forever (up to the 1800 s start cap). Past
    // DEADLINE_PROBE_GRACE (90 s), the deadline still expires and the box is asked for again.
    let feed = Feed::start(0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(Mutex::new(File::create(dir.path().join("l")).unwrap()));
    feed.slots.lock().unwrap().insert("s-probe".into(), Slot { generation: 0, current: None, name_id: name_id(), payload: Arc::new(Payload::File(dir.path().join("p"))), log: log.clone(), over: Default::default(), exit: None, fetched: false, result: None, out: None, node: None, received: Default::default(), stop: None, git: None, origin_fetches: Default::default(), warm: Default::default(), progress: None });
    let now = Instant::now();
    let mut w = Watch {
        secret: "s-probe".into(), box_secret: "s-probe".into(), record: None, run: Some("run_01stuck".into()),
        name: Some("mf-ci-stuck".into()), lost: None, queued: None, refused: None,
        no_run_by: Some(now - Duration::from_secs(60)), deadline_probe: Some(false), name_said: None,
        pending: None, log, job_box: true, deadline: now + Duration::from_secs(60),
        limit: Duration::from_secs(60), start_by: now + Duration::from_secs(60),
        start_timeout: Duration::from_secs(60), start_said: false, ended_at: None, started: false,
        spawned: Some(now - Duration::from_secs(120)), spawned_unix: 1,
    };
    w.no_run_by = Some(now - Duration::from_secs(90));
    assert!(step(&mut w, &feed, now, &mut || {}).is_none(), "within the 90 s grace past its deadline, the probe answer is still waited for");
    w.no_run_by = Some(now - Duration::from_secs(91));
    match step(&mut w, &feed, now, &mut || {}) {
        Some(Try::Lost(Some(run), _)) => assert_eq!(run, "run_01stuck"),
        _ => panic!("past the 90 s of grace the deadline still expires it as lost"),
    }
    assert_ne!(feed.current_box("s-probe").0, "s-probe", "its old secret is revoked so the job can ask again");
}

/// A box of the concurrent gateway: a name, its secret, its run, and whether it ended.
#[derive(Clone)]
struct CBox {
    name: String,
    run: String,
    done: Arc<AtomicBool>,
    code: Arc<Mutex<Option<i32>>>,
    slow_flag: Option<std::path::PathBuf>,
    reported: bool,
    stopped: bool,
}

#[derive(Default)]
struct CState {
    queued_spawns: usize,
    normal_spawns: usize,
    next_q: usize,
    /// q -> (name, command) for queued spawns wicket hasn't made yet.
    queued: HashMap<String, (String, Vec<String>)>,
    boxes: Vec<CBox>,
    seen_first: HashSet<String>,
    active_first: usize,
    max_active_first: usize,
    parallel_seen: bool,
    normal_done: bool,
    serial_first: bool,
    serial_first_at: usize,
    serial_normal: bool,
    waiting_normal: usize,
    normal_flag: Option<std::path::PathBuf>,
    boxes_started: usize,
    /// How many await_message calls the end-reader made, to prove it kept reading while the
    /// queued follows waited (mf-hg1.3 review).
    await_messages: usize,
}

fn start_cbox(st: &mut CState, dir: &Path, name: &str, cmd: &[String], slow: bool) -> String {
    let run = run_id();
    let mut args = cmd[3..].to_vec();
    let d = dir.join(format!("cbox{}", st.boxes.len()));
    args[4] = d.display().to_string();
    let done = Arc::new(AtomicBool::new(false));
    let code = Arc::new(Mutex::new(None));
    let slow_flag = slow.then(|| d.with_extension("listed"));
    let boot = match &slow_flag {
        Some(f) => format!("for i in $(seq 1200); do [ -e '{}' ] && break; sleep 0.05; done\n{BOOT}", f.display()),
        None => BOOT.to_string(),
    };
    let mut child = Command::new("bash").arg("-c").arg(boot).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let (d2, c2) = (done.clone(), code.clone());
    std::thread::spawn(move || {
        let status = child.wait().unwrap();
        *c2.lock().unwrap() = status.code();
        d2.store(true, Ordering::SeqCst);
    });
    st.boxes.push(CBox { name: name.to_string(), run: run.clone(), done, code, slow_flag, reported: false, stopped: false });
    run
}

/// 20 queued spawns and one ordinary job. Its `await_grant` holds the first round until all 20
/// arrive: a serial follow misses that and marks `serial_first`. The ordinary job's box starts only
/// when `children` lists it, and is ended before the queued spawns are released.
fn concurrent_gateway(feed: &Feed, dir: std::path::PathBuf) -> (String, Arc<(Mutex<CState>, Condvar)>) {
    let feed_port = feed.port;
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let shared: Arc<(Mutex<CState>, Condvar)> = Arc::new((Mutex::new(CState::default()), Condvar::new()));
    let sh = shared.clone();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let shared = sh.clone();
            let dir = dir.clone();
            std::thread::spawn(move || {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let a = &v["params"]["arguments"];
                let (error, text) = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let mut st = shared.0.lock().unwrap();
                        let name = a["name"].as_str().unwrap().to_string();
                        let cmd: Vec<String> = a["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        if name.ends_with("-normal") {
                            st.normal_spawns += 1;
                            let run = start_cbox(&mut st, &dir, &name, &cmd, true);
                            st.normal_flag = st.boxes.last().and_then(|b| b.slow_flag.clone());
                            shared.1.notify_all();
                            (false, format!("started {run} on node n1"))
                        } else {
                            st.queued_spawns += 1;
                            st.next_q += 1;
                            let q = format!("q-{}", st.next_q);
                            st.queued.insert(q.clone(), (name, cmd));
                            shared.1.notify_all();
                            (false, queued_text(&q))
                        }
                    }
                    "await_grant" => {
                        let mut st = shared.0.lock().unwrap();
                        let q = a["request_id"].as_str().unwrap().to_string();
                        if !st.seen_first.contains(&q) {
                            st.active_first += 1;
                            st.max_active_first = st.max_active_first.max(st.active_first);
                            if st.max_active_first >= 2 {
                                st.parallel_seen = true;
                            }
                            shared.1.notify_all();
                            if !st.parallel_seen {
                                let (g, t) = shared.1.wait_timeout_while(st, Duration::from_secs(5), |s| !s.parallel_seen).unwrap();
                                st = g;
                                if t.timed_out() && !st.parallel_seen {
                                    // One at a time: a serial follow would have reached here only once.
                                    st.serial_first = true;
                                    st.serial_first_at = st.active_first;
                                    st.parallel_seen = true;
                                    shared.1.notify_all();
                                }
                            }
                            st.seen_first.insert(q.clone());
                            st.active_first -= 1;
                            shared.1.notify_all();
                            (false, format!("pending: {q} is queued on your node, and wicket's control host is still unreachable after 3s. Call await_grant again to follow it."))
                        } else {
                            if !st.normal_done {
                                st.waiting_normal += 1;
                                shared.1.notify_all();
                                let (g, _) = shared.1.wait_timeout_while(st, Duration::from_secs(30), |s| !s.normal_done).unwrap();
                                st = g;
                                if !st.normal_done {
                                    st.serial_normal = true;
                                }
                            }
                            if let Some((name, cmd)) = st.queued.remove(&q) {
                                let run = start_cbox(&mut st, &dir, &name, &cmd, false);
                                st.boxes_started += 1;
                                (false, format!("{q} was made when the control host came back: started program {name} as run {run} on node n1"))
                            } else {
                                (false, format!("pending: {q} is queued on your node, and wicket's control host is still unreachable after 3s. Call await_grant again to follow it."))
                            }
                        }
                    }
                    "children" => {
                        let st = shared.0.lock().unwrap();
                        let list: Vec<Value> = st
                            .boxes
                            .iter()
                            .map(|b| {
                                let ended = b.done.load(Ordering::SeqCst) || b.stopped;
                                json!({ "run": b.run, "name": b.name, "kind": "program", "state": if ended { "ended" } else { "running" }, "ended_at": if ended { json!(1) } else { Value::Null } })
                            })
                            .collect();
                        (false, json!({ "children": list }).to_string())
                    }
                    "stop_child" => {
                        let mut st = shared.0.lock().unwrap();
                        let run = a["child"].as_str().unwrap().to_string();
                        if let Some(b) = st.boxes.iter_mut().find(|b| b.run == run) {
                            b.stopped = true;
                        }
                        (false, format!("stopped {run}"))
                    }
                    "connect" => (false, format!("linked: parent at 127.0.0.1:{feed_port}")),
                    "expose" => (false, format!("exposed {}", a["port"])),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(100));
                        let mut st = shared.0.lock().unwrap();
                        st.await_messages += 1;
                        let msg = match st.boxes.iter_mut().find(|b| b.done.load(Ordering::SeqCst) && !b.reported) {
                            Some(b) => {
                                b.reported = true;
                                format!(r#"{{"kind":"run_finished","run":"{}","node":"n1","status":"ok"}}"#, b.run)
                            }
                            None => "no message".into(),
                        };
                        (false, msg)
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": error, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            });
        }
    });
    (format!("http://127.0.0.1:{port}/mcp"), shared)
}

struct ParkedJob {
    end: mpsc::Receiver<Result<BoxEnd>>,
    _dir: tempfile::TempDir,
}

/// Parks a job box on `r`'s gateway, as a job thread does, and returns its end channel at once.
fn park_job_on(r: &SpawnRunner, feed: &'static Feed, root: &Path, job: &str, child: &str, script: &str) -> ParkedJob {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("run.sh"), script).unwrap();
    let log = dir.path().with_extension("log");
    set_current_job("r20", 7, job);
    let (tx, rx) = mpsc::channel();
    let c = Child { name: child, image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
    run_parked(r, feed, &c, dir.path(), &log, Duration::from_secs(60), None, None, root, None, Box::new(move |end, slot| {
        drop(slot);
        tx.send(end).ok();
    }));
    clear_current_job();
    ParkedJob { end: rx, _dir: dir }
}

#[test]
fn twenty_lost_spawns_at_once_do_not_hold_up_other_jobs() {
    // 2026-12-24: wicket's node queued ~20 spawns in one second. Following them must be parallel
    // and outside the line: an ordinary job runs and ends while those follows are still waiting,
    // and all 20 await_grant calls reach the gateway at once rather than one after another.
    const N: usize = 20;
    let feed: &'static Feed = Box::leak(Box::new(Feed::start(0).unwrap()));
    let boxes = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let (gw, shared) = concurrent_gateway(feed, boxes.path().into());
    feed.offer_to_children(&gw).unwrap();
    let r = SpawnRunner { gateway: gw.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 0 };
    set_test_room_wait(&gw, Duration::from_secs(120));
    let queued: Vec<ParkedJob> = (0..N).map(|i| park_job_on(&r, feed, root.path(), &format!("q{i}"), "mf-ci-ticker", "true")).collect();
    let normal = park_job_on(&r, feed, root.path(), "normal", "mf-ci-normal", "true");
    {
        // All 21 spawns are in before the probe times are published, so the 20 queued ones are
        // followed together in one tick.
        let (lock, cv) = &*shared;
        let mut st = lock.lock().unwrap();
        while st.queued_spawns < N || st.normal_spawns < 1 {
            let (g, _) = cv.wait_timeout(st, Duration::from_secs(60)).unwrap();
            st = g;
            assert!(st.queued_spawns <= N && st.normal_spawns <= 1, "only one spawn each");
        }
    }
    // Every box is on the ticker before its follow can be due, so one tick sees all 20 at once.
    let t0 = Instant::now();
    while watched_now(&gw) < N + 1 {
        assert!(t0.elapsed() < Duration::from_secs(60), "all 21 boxes watched: {}", watched_now(&gw));
        std::thread::sleep(Duration::from_millis(10));
    }
    // Following the 20 queued spawns polls every 200 ms; the no-run lookup limit is far off (as
    // production's 60 s is), so a box still queued isn't declared lost while it waits.
    set_test_probe(&gw, Duration::from_secs(30), Duration::from_millis(200));
    // The ordinary job's box waits for the test's flag. Let the queued follows enter their next
    // poll (which holds on normal_done), then start the ordinary box and let it end: its job ends
    // while all 20 queued follows are still waiting.
    let flag = {
        let (lock, cv) = &*shared;
        let mut st = lock.lock().unwrap();
        while st.waiting_normal == 0 {
            let (g, _) = cv.wait_timeout(st, Duration::from_secs(60)).unwrap();
            st = g;
        }
        st.normal_flag.clone().expect("the ordinary box waits for a flag")
    };
    let await_before = shared.0.lock().unwrap().await_messages;
    // The end-reader must keep reading messages while the 20 queued follows wait: within half a
    // minute it calls await_message again (the gateway answers after 100 ms). Wait for that
    // before releasing the ordinary box, with room for a loaded machine's scheduling.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let n = shared.0.lock().unwrap().await_messages;
        if n > await_before {
            break;
        }
        assert!(Instant::now() < until, "the end-reader kept reading messages while 20 queued follows waited: {await_before} then {n}");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::write(&flag, "").unwrap();
    let end = normal.end.recv_timeout(Duration::from_secs(60)).expect("the ordinary job ends while 20 spawns wait").unwrap();
    assert_eq!(end.ended, Ended::Exited(0), "the ordinary job ran");
    assert!(end.fetched, "its box fetched its payload");
    {
        let (lock, cv) = &*shared;
        let mut st = lock.lock().unwrap();
        st.normal_done = true;
        cv.notify_all();
    }
    for (i, job) in queued.into_iter().enumerate() {
        let e = job.end.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| panic!("queued job {i} ended"));
        assert_eq!(e.unwrap().ended, Ended::Exited(0), "queued job {i} ran once its box was made");
    }
    let (lock, _) = &*shared;
    let st = lock.lock().unwrap();
    assert!(!st.serial_first, "the queued follows were parallel: max {} active, timeout at {}", st.max_active_first, st.serial_first_at);
    assert!(st.max_active_first >= 2, "await_grant calls ran at once, not one after another: {}", st.max_active_first);
    assert!(!st.serial_normal, "the ordinary job ended before the queued follows were released");
    assert_eq!(st.boxes_started, N, "each queued spawn made exactly one box");
    assert_eq!(st.queued_spawns, N, "no queued spawn was asked again");
    assert_eq!(st.normal_spawns, 1);
    assert!(st.boxes.iter().all(|b| b.code.lock().unwrap().is_none_or(|c| c == 0)), "no box ran the job with a wrong secret");
}


#[test]
fn a_payload_fetch_claims_its_slot_atomically_against_revocation() {
    // mf-hg1.3 review 2: the payload route found the slot, let go of the lock, and only then marked
    // it fetched. A revocation in that gap changed the slot's secret, the mark_fetched then found
    // no current secret leaving fetched false, and the old box still got the payload: two boxes
    // could run the job. The hook holds the request after its atomic claim; revocation must lose.
    let feed = Feed::start(0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let payload = dir.path().join("p.tar");
    std::fs::write(&payload, "the payload").unwrap();
    let log = Arc::new(Mutex::new(File::create(dir.path().join("l")).unwrap()));
    let secret = "s-old".to_string();
    feed.slots.lock().unwrap().insert(
        secret.clone(),
        Slot { generation: 0, current: None, name_id: name_id(), payload: Arc::new(Payload::File(payload)), log, over: Default::default(), exit: None, fetched: false, result: None, out: None, node: None, received: Default::default(), stop: None, git: None, origin_fetches: Default::default(), warm: Default::default(), progress: None },
    );
    let (hit_tx, hit_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    set_payload_claimed_hook(&feed, Box::new(move || {
        hit_tx.send(()).unwrap();
        go_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    }));
    let url = format!("http://127.0.0.1:{}/job/{}/payload", feed.port, secret);
    let h = std::thread::spawn(move || ureq::get(&url).call().map(|r| r.into_string().unwrap()).map_err(Box::new));
    hit_rx.recv_timeout(Duration::from_secs(10)).expect("the payload request reached its claim");
    let revoked = feed.revoke_unfetched(&secret);
    go_tx.send(()).unwrap();
    let body = h.join().unwrap().expect("the claiming request is served its payload");
    assert_eq!(body, "the payload");
    assert!(!revoked, "the payload was already claimed, so revocation must not move the slot");
    assert!(feed.fetched(&secret), "the claim marked the slot fetched");
    assert_eq!(feed.current_box(&secret).0, secret, "its secret stays current: no second box");
}


#[test]
fn a_run_learned_after_its_spawn_is_recorded_under_its_boxs_secret() {
    // mf-hg1.3 review: a queued spawn or a children lookup learned its run after spawn had
    // answered no run, but neither recorded the box: a restart between that and its end found no
    // record, queued the job again, and started a second box. Both paths keep the record.
    let root = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(Mutex::new(File::create(dir.path().join("l")).unwrap()));
    let now = Instant::now();
    let job = BoxJob { root: root.path().to_path_buf(), repo: "r".into(), git_ref: "refs/heads/agent/x".into(), sha: "sha1".into(), run: 7, attempt: Some(1), job: "ci/test".into(), retry_of: None };
    let rec = BoxRecord { job, job_box: true, boxdir: dir.path().to_path_buf(), log: dir.path().join("l"), timeout: Duration::from_secs(60), result: None, out: None, recorded: Arc::default() };
    let watch = |secret: &str, box_secret: &str, name: Option<&str>, queued: Option<&str>, log: Arc<Mutex<File>>| Watch {
        secret: secret.into(), box_secret: box_secret.into(), record: Some(rec.clone()), run: None,
        name: name.map(str::to_string), lost: None, queued: queued.map(str::to_string), refused: None,
        pending: None, no_run_by: Some(now + Duration::from_secs(60)), deadline_probe: None, name_said: None,
        log, job_box: true, deadline: now + Duration::from_secs(60),
        limit: Duration::from_secs(60), start_by: now + Duration::from_secs(60),
        start_timeout: Duration::from_secs(60), start_said: false, ended_at: None, started: false,
        spawned: Some(now), spawned_unix: 1,
    };
    let mut wq = watch("s-queued-slot", "s-queued-box", Some("mf-ci-q1"), Some("q-1"), log.clone());
    follow_queued(&mut wq, Ok("q-1 was made when the control host came back: started program mf-ci-q1 as run run_01queued on node n1".into()), now);
    assert_eq!(wq.run.as_deref(), Some("run_01queued"));
    let mut wl = watch("s-listed-slot", "s-listed-box", Some("mf-ci-l1"), None, log);
    let mut named = HashMap::new();
    named.insert("mf-ci-l1".to_string(), NamedBox::Listed { run: "run_01listed".into(), ended: None });
    apply_named(std::iter::once(&mut wl), &named, now);
    assert_eq!(wl.run.as_deref(), Some("run_01listed"));
    let c = crate::store::open(root.path()).unwrap();
    let boxes = crate::store::spawn_boxes(&c).unwrap();
    let mut got: Vec<(String, String)> = boxes.into_iter().map(|b| (b.secret, b.run_id)).collect();
    got.sort();
    assert_eq!(got, vec![("s-listed-box".into(), "run_01listed".into()), ("s-queued-box".into(), "run_01queued".into())], "a restart finds each box under the secret its box itself knows, not its slot's");
    rec.ended_recorded();
    assert!(crate::store::spawn_boxes(&c).unwrap().is_empty(), "its end forgets both records");
}


#[test]
fn an_unreadable_children_answer_proves_nothing_before_the_deadline_then_asks_again_once() {
    // mf-hg1.3 review: a children response mf can't fully parse used to cause no retry and could
    // wait for the 1800 s start cap. Before the deadline it proves nothing (no early retry, no
    // lost); at the deadline one decision is made and exactly one new spawn is asked for.
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::Unknown, Says::Started], Grant::Never, false);
    seen.lock().unwrap().children_garbled = true;
    let limit = Duration::from_secs(1);
    set_test_probe(&gw, limit, Duration::from_millis(200));
    let root = tempfile::tempdir().unwrap();
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_secs(600));
    ran(&end, &log);
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 2, "one more spawn at the deadline, not before: {log}");
    assert!(g.spawn_times[1].saturating_duration_since(g.spawn_times[0]) >= limit, "no new spawn before the deadline");
    assert!(g.children_calls >= 1, "the answer was looked up and found unreadable");
    assert!(took >= limit && took < Duration::from_secs(30), "decided at its deadline: {took:?}");
    assert!(log.contains("couldn't be read") && log.contains("asking for its box again (lost spawn 1 of 3"), "{log}");
}

#[test]
fn a_zone_box_spawn_naming_no_run_is_asked_again_at_its_deadline() {
    // mf-hg1.3 review: a zone/GitHub box has no name lookup, and an answer naming no run waited
    // for the 1800 s start cap. Its own deadline now decides like any other box.
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::Unknown, Says::Started], Grant::Never, false);
    let limit = Duration::from_millis(400);
    set_test_probe(&gw, limit, Duration::from_millis(100));
    let root = tempfile::tempdir().unwrap();
    let r = SpawnRunner { gateway: gw.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(600), fetch: None, git: Default::default(), local_node: None, github_boxes: 0 };
    feed.offer_to_children(&gw).unwrap();
    set_test_room_wait(&gw, Duration::from_secs(120));
    let zone = json!({});
    let child = Child { name: "mf-ci-zone-box", image: None, memory: "1g", cpus: 1, reach: &[], job_box: false, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: Some(&zone) };
    let dir = job_dir();
    let log_path = root.path().join("job.log");
    let t = Instant::now();
    let end = with_box_job(root.path(), "r", "refs/heads/agent/x", "abc", 7, 1, "ci/test", || {
        run_retrying(&r, &feed, &child, dir.path(), &log_path, Duration::from_secs(120), None, None, root.path(), |e, _| job_infrastructure(e))
    });
    let took = t.elapsed();
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    ran(&end, &log);
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 2, "asked again once at the deadline: {log}");
    assert!(g.spawn_times[1].saturating_duration_since(g.spawn_times[0]) >= limit, "no new spawn before the deadline");
    assert!(took >= limit && took < Duration::from_secs(30), "decided at its deadline, not the start cap: {took:?}");
    assert!(log.contains("asking for its box again (lost spawn 1 of 3"), "{log}");
}


#[test]
fn a_box_listed_as_ended_by_children_is_filed_as_ended_not_adopted_running() {
    // mf-hg1.3 review: children_by_name carried `ended` and apply_named dropped it, so an already
    // ended box was only watched as running until something else ended it. The record's end is
    // now filed with its run as soon as it is adopted by name.
    let run = format!("run_01ended{}", std::process::id());
    let said = format!(r#"{{"children":[{{"run":"{run}","name":"mf-ci-ended","state":"ended","exit_status":7,"node":"n2"}}]}}"#);
    let ch = children_by_name(&said).unwrap();
    assert!(ch.complete);
    assert_eq!(ch.records.len(), 1);
    assert!(ch.records[0].2.as_deref().is_some_and(|m| m.contains(&run) && m.contains("\"exit_status\":7")), "{:?}", ch.records);
    let ended = ch.records[0].2.clone();
    let mut named = HashMap::new();
    named.insert("mf-ci-ended".to_string(), NamedBox::Listed { run: run.clone(), ended });
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(Mutex::new(File::create(dir.path().join("l")).unwrap()));
    let now = Instant::now();
    let mut w = Watch {
        secret: "s-ended".into(), box_secret: "s-ended".into(), record: None, run: None,
        name: Some("mf-ci-ended".into()), lost: None, queued: None, refused: None,
        no_run_by: Some(now + Duration::from_secs(60)), deadline_probe: None, name_said: None, pending: None, log,
        job_box: true, deadline: now + Duration::from_secs(60), limit: Duration::from_secs(60),
        start_by: now + Duration::from_secs(60), start_timeout: Duration::from_secs(60),
        start_said: false, ended_at: None, started: false, spawned: Some(now), spawned_unix: 1,
    };
    apply_named(std::iter::once(&mut w), &named, now);
    assert_eq!(w.run.as_deref(), Some(run.as_str()));
    assert!(ended_filed(&run), "the ended record is filed under its run");
    assert!(ended_message(&run).is_some_and(|m| m.contains("\"state\":\"ended\"")), "and says it ended");
}


#[test]
fn a_box_that_fetches_before_its_run_is_learned_is_recorded_and_kept_for_a_restart() {
    // mf-hg1.3 review round 2 finding 1: the box can fetch its payload while its run id is still
    // unknown (children couldn't be read). Its row must already be in spawn_boxes under the
    // secret the box itself knows, with '' for the run, so a restart adopts it by name instead of
    // starting a second box. Here the box runs while we inspect the row before releasing it.
    let feed: &'static Feed = Box::leak(Box::new(Feed::start(0).unwrap()));
    let boxes = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(boxes.path().join("box0.listed"), "").unwrap();
    let go = boxes.path().join("go");
    let before = chrono::Utc::now().timestamp();
    let (gw, seen) = scripted_gateway(feed, boxes.path().into(), vec![Says::UnknownButRunning], Grant::Never, false);
    seen.lock().unwrap().children_garbled = true;
    set_test_probe(&gw, Duration::from_secs(30), Duration::from_millis(200));
    set_test_room_wait(&gw, Duration::from_secs(120));
    feed.offer_to_children(&gw).unwrap();
    let r = SpawnRunner { gateway: gw.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 0 };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("run.sh"),
        format!("echo fetched > \"$MF_BOX/started\"\nwhile [ ! -e {} ]; do sleep 0.05; done\necho the job ran\n", go.display()),
    )
    .unwrap();
    let log = root.path().join("job.log");
    let (tx, rx) = mpsc::channel();
    let child = Child { name: "mf-ci-fetched", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
    set_current_job("r", 7, "ci/test");
    with_box_job(root.path(), "r", "refs/heads/agent/x", "abc", 7, 1, "ci/test", || {
        run_parked(&r, feed, &child, dir.path(), &log, Duration::from_secs(60), None, None, root.path(), None, Box::new(move |end, slot| {
            drop(slot);
            tx.send(end).ok();
        }));
    });
    clear_current_job();
    let until = Instant::now() + Duration::from_secs(30);
    while !boxes.path().join("box0/started").exists() {
        assert!(Instant::now() < until, "the box fetched its payload before its run was learned: {}", std::fs::read_to_string(&log).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(20));
    }
    let (name, secret) = {
        let g = seen.lock().unwrap();
        (g.spawns[0].0.clone(), g.spawns[0].1.clone())
    };
    let row = {
        let c = crate::store::open(root.path()).unwrap();
        crate::store::spawn_boxes(&c).unwrap().into_iter().find(|b| b.secret == secret)
    };
    std::fs::write(&go, "").unwrap();
    let end = rx.recv_timeout(Duration::from_secs(30)).expect("the box's job ends").unwrap();
    assert_eq!(end.ended, Ended::Exited(0));
    let after = chrono::Utc::now().timestamp();
    let row = row.unwrap_or_else(|| panic!("a box that fetched with its run unknown has a spawn_boxes row under its own secret {secret} (name {name})"));
    assert_eq!(row.secret, secret, "the row is under the secret the box itself uses");
    assert_eq!(row.run_id, "", "a run not yet learned is stored as '' (an old mf reads it as no run)");
    assert_eq!(row.name.as_deref(), Some(name.as_str()), "the name wicket's children can find it by");
    assert!(row.fetched, "its payload was claimed before we looked: fetched is stored as 1");
    assert!(row.started >= before && row.started <= after, "started is the spawn time ({}, not {}, seen between {before} and {after})", row.started, after + 5);
    let c = crate::store::open(root.path()).unwrap();
    assert_eq!(crate::store::spawn_box_ends(&c).unwrap()[&secret], (0, true), "the feed's exit stays on the row until CI records the verdict");
}

#[test]
fn a_listed_run_that_never_fetches_is_asked_again_at_the_no_run_deadline() {
    // mf-hg1.3 review round 2 finding 2: learning the run early must not cancel the 60 s
    // deadline while the box still hasn't fetched. At the deadline mf revokes its secret, stops
    // its known run, and asks again within the minute rather than waiting for the start cap.
    let feed = Feed::start(0).unwrap();
    let boxes = tempfile::tempdir().unwrap();
    let (gw, seen) = scripted_gateway(&feed, boxes.path().into(), vec![Says::UnknownButRunning, Says::Started], Grant::Never, false);
    let limit = Duration::from_millis(500);
    set_test_probe(&gw, limit, Duration::from_millis(100));
    let root = tempfile::tempdir().unwrap();
    let (end, took, log) = run_job(&gw, &feed, root.path(), Duration::from_millis(500));
    ran(&end, &log);
    let g = seen.lock().unwrap();
    assert_eq!(g.spawns.len(), 2, "asked again once at the no-run deadline, not left to the start cap: {log}");
    assert!(g.spawn_times[1].saturating_duration_since(g.spawn_times[0]) >= limit, "not before the deadline");
    let gap = g.spawn_times[1].saturating_duration_since(g.spawn_times[0]);
    assert!(gap >= limit && gap < Duration::from_secs(60), "asked again at its deadline, within the minute: {gap:?} (job {took:?}) spawns {:?} log:\n{log}", g.spawn_times.iter().map(|t| t.saturating_duration_since(g.spawn_times[0])).collect::<Vec<_>>());
    assert!(log.contains("wicket's children list") && log.contains("watching that run"), "the run was learned before the deadline: {log}");
    assert!(log.contains("asking for its box again (lost spawn 1 of 3"), "{log}");
    let first_run = g.boxes[0].run.clone();
    drop(g);
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let stopped = seen.lock().unwrap().stops.contains(&first_run);
        if stopped {
            break;
        }
        assert!(Instant::now() < until, "the known old run {first_run} was stopped");
        std::thread::sleep(Duration::from_millis(20));
    }
}
