    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn retry_notice_starts_its_own_line_even_after_partial_or_carriage_return() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("job.log");
        for (before, expected) in [("", ""), ("output\n", "output\n"), ("output", "output\n"), ("progress\r", "progress\r\n")] {
            std::fs::write(&log, before).unwrap();
            append_line(&log, "microforge: retried: box lost\n");
            assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("{expected}microforge: retried: box lost\n"));
        }
    }

    #[test]
    fn a_retry_notice_is_no_part_of_the_retrys_output() {
        // The first box left a partial line: the newline mf adds and the notice are both before
        // where the retry is judged from (mf-9sp4).
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("job.log");
        std::fs::write(&log, "partial").unwrap();
        append_line(&log, &limit_retry_line(Some("n1"), Duration::from_secs(60)));
        new_attempt(&log);
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"second box\n").unwrap();
        assert_eq!(log_since(&log, attempt_start(&log)), "second box\n");
        assert!(std::fs::read_to_string(&log).unwrap().starts_with("partial\nmicroforge: retried on n1: "));
    }

    /// A run id no other test's box answers to. mf files a box's end under the run ids its message
    /// names, in one map for the whole test process, and each job looks for its own: two mocks
    /// naming their boxes alike let one test's box end reach another test's job (mf-j9m, run 2662).
    fn test_run_id() -> String {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        format!("run_01testchild{}", N.fetch_add(1, Ordering::SeqCst))
    }

    /// A stand-in gateway whose `await_message` answers from `replies` in order, then says no
    /// message. Only `await_message` is expected.
    fn replies_gateway(replies: Vec<String>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let mut replies: std::collections::VecDeque<String> = replies.into();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(v["params"]["name"], "await_message");
                let text = replies.pop_front().unwrap_or_else(|| "no message".into());
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        format!("http://127.0.0.1:{port}/mcp")
    }

    /// Makes the next spawned box of commit `sha` stop its mf as a restart does, right after its
    /// record is in the store (mf-vgm's test): the box is already wicket's, and goes on without
    /// its parent. By commit, so another test spawning at the same time isn't stopped.
    static CRASH_AFTER_SPAWN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(crate) fn crash_next_spawn(sha: &str) {
        CRASH_AFTER_SPAWN.lock().unwrap().push(sha.to_string());
    }

    pub(crate) fn crash_after_spawn(sha: &str) -> bool {
        let mut g = CRASH_AFTER_SPAWN.lock().unwrap();
        match g.iter().position(|s| s == sha) {
            Some(i) => {
                g.remove(i);
                true
            }
            None => false,
        }
    }

    /// Makes the next box of commit `sha` whose exit status reached its mf stop it there, before
    /// its job's verdict is written: a box that ended just before the server restarted.
    static CRASH_AFTER_EXIT: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(crate) fn crash_next_exit(sha: &str) {
        CRASH_AFTER_EXIT.lock().unwrap().push(sha.to_string());
    }

    pub(crate) fn crash_after_exit(sha: &str) -> bool {
        let mut g = CRASH_AFTER_EXIT.lock().unwrap();
        match g.iter().position(|s| s == sha) {
            Some(i) => {
                g.remove(i);
                true
            }
            None => false,
        }
    }

    /// How a restart gateway's ended `children` record reports its box's exit.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum RestartEnd {
        /// An older mf's line: ended, no exit mf can read as a job exit.
        Detail,
        /// Today's wicket `state: "succeeded"` with exit JSON string status `succeeded`.
        Succeeded,
        /// Today's wicket `failed (exit status: N)` with null cause.
        Failed(i32),
        /// Killed by a signal outside wicket (137 with a signal 9 cause).
        Killed,
        /// Killed for memory (137, out of memory cause).
        OutOfMemory,
        /// Stopped by wicket past its timeout.
        TimedOut,
        /// Stopped by wicket because its parent asked.
        Stopped,
    }

    /// A `children` record as today's wicket writes it: the exit is a JSON string, and none of
    /// the records has a `node`.
    fn real_end_record(r: &str, state: &str, exit_status: &str, cause: Option<&str>, note: Option<&str>) -> String {
        let exit = serde_json::json!({
            "status": exit_status,
            "cause": cause,
            "note": note,
            "seconds": 0,
            "model_requests": 0,
            "input_tokens": 0,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "input_tokens_total": 0,
            "output_tokens": 0,
            "model_spent": { "requests": 0, "input_tokens": 0, "output_tokens": 0 },
            "pending_requests": []
        })
        .to_string();
        serde_json::json!({
            "run": r,
            "name": "mf-ci-test",
            "kind": "program",
            "state": state,
            "exit": exit,
            "meta": null,
            "started_at": 1797894000,
            "ended_at": 1797894300,
            "adopted_from": null,
            "survive_parent": null
        })
        .to_string()
    }

    /// How the test gateway answers await_message.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum AwaitReply {
        Real,
        None,
        Hang,
        Fail,
    }

    fn real_end_parts(end: RestartEnd) -> (String, Option<&'static str>, Option<&'static str>) {
        match end {
            RestartEnd::Detail => ("ended".into(), None, None),
            RestartEnd::Succeeded => ("succeeded".into(), None, None),
            RestartEnd::Failed(n) => (format!("failed (exit status: {n})"), None, None),
            RestartEnd::Killed => {
                let cause = "killed by signal 9 (SIGKILL), not by wicket and not for memory: from outside the box, or by a process in it";
                (format!("failed (exit status: 137; {cause})"), Some(cause), None)
            }
            RestartEnd::OutOfMemory => {
                let cause = "killed: out of memory (limit 128 MiB)";
                (format!("failed (exit status: 137; {cause})"), Some(cause), None)
            }
            RestartEnd::TimedOut => ("timeout".into(), Some("stopped by wicket: past its timeout (the node's backstop)"), None),
            RestartEnd::Stopped => ("stopped".into(), Some("stopped by wicket: its control host asked it to stop"), Some("stopped by run run_01parent (its parent stopped it)")),
        }
    }

    pub(crate) fn real_end_message(run: &str, name: &str, end: RestartEnd) -> String {
        let (status, cause, note) = real_end_parts(end);
        serde_json::json!({
            "message_id": format!("m-test-{run}"),
            "kind": "run_finished",
            "from": { "agent": name, "zone": "test", "run": run, "id": format!("spiffe://test/a/{name}"), "relation": "child", "kind": "program" },
            "reply_to": serde_json::Value::Null,
            "priority": "next",
            "in_reply_to": serde_json::Value::Null,
            "body": { "status": status, "cause": cause, "output_tail": "", "node": "local" },
            "note": note
        })
        .to_string()
    }

    /// A gateway for a box that outlives its mf (mf-vgm): it runs the real bootstrap here, and
    /// `children` says whether that box still runs. `done` is set when its process exits.
    pub(crate) fn restart_gateway(feed: &Feed, dir: std::path::PathBuf) -> (String, String, Arc<AtomicBool>) {
        restart_gateway_mode(feed, dir, RestartEnd::Detail, true, AwaitReply::Real)
    }

    /// Like `restart_gateway`, with the ended record shaped as `end` says.
    pub(crate) fn restart_gateway_ending(feed: &Feed, dir: std::path::PathBuf, end: RestartEnd) -> (String, String, Arc<AtomicBool>) {
        restart_gateway_mode(feed, dir, end, true, AwaitReply::Real)
    }

    /// Today's wicket: children doesn't list a box that ended before the new run; only the held
    /// run_finished message reports its end.
    pub(crate) fn restart_gateway_message_only(feed: &Feed, dir: std::path::PathBuf, end: RestartEnd) -> (String, String, Arc<AtomicBool>) {
        restart_gateway_mode(feed, dir, end, false, AwaitReply::Real)
    }

    pub(crate) fn restart_gateway_message_problem(feed: &Feed, dir: std::path::PathBuf, end: RestartEnd, reply: AwaitReply) -> (String, String, Arc<AtomicBool>) {
        restart_gateway_mode(feed, dir, end, false, reply)
    }

    pub(crate) fn restart_gateway_mode(feed: &Feed, dir: std::path::PathBuf, end: RestartEnd, children_ended: bool, await_reply: AwaitReply) -> (String, String, Arc<AtomicBool>) {
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let run = test_run_id();
        let done = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicBool::new(false));
        let (r, d, sent2) = (run.clone(), done.clone(), sent.clone());
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let tool = v["params"]["name"].as_str().unwrap();
                if tool == "await_message" {
                    let reply = match await_reply {
                        AwaitReply::Fail => {
                            let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": true, "content": [{ "type": "text", "text": "gateway unavailable" }] } });
                            req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                            continue;
                        }
                        AwaitReply::Hang => {
                            std::thread::sleep(Duration::from_secs(30));
                            "no message"
                        }
                        AwaitReply::None => {
                            std::thread::sleep(Duration::from_millis(50));
                            "no message"
                        }
                        AwaitReply::Real => {
                            std::thread::sleep(Duration::from_millis(50));
                            if d.load(Ordering::SeqCst) && !sent2.swap(true, Ordering::SeqCst) {
                                // Filed messages are one process's: a name of this box's own, so no
                                // other test's box is taken for it by name.
                                let msg = real_end_message(&r, &format!("mf-ci-{r}"), end);
                                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": msg }] } });
                                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                                continue;
                            }
                            "no message"
                        }
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": reply }] } });
                    req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                    continue;
                }
                let text = match tool {
                    "spawn" => {
                        let mut count = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(".spawn-count")).unwrap();
                        std::io::Write::write_all(&mut count, b"spawn\n").unwrap();
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        assert_eq!(&cmd[..3], ["bash", "-c", BOOT]);
                        assert_eq!(v["params"]["arguments"]["survive_parent"], json!({ "grace": "1h" }), "a job's box outlives mf's run, so its next run can adopt it (mf-vgm)");
                        let mut args = cmd[3..].to_vec();
                        args[4] = dir.display().to_string();
                        let mut boot = BOOT.to_string();
                        // `.lose-exit`: this one box's exit post never reaches mf (mf-ykh7).
                        if std::fs::remove_file(dir.join(".lose-exit")).is_ok() {
                            let silent = boot.replace("curl -sSf --max-time 5 --noproxy '*' --data \"$code\" \"$u/exit\" >/dev/null", "true");
                            assert_ne!(silent, boot, "the status post is what this takes out");
                            boot = silent;
                        }
                        let mut child = Command::new("bash").arg("-c").arg(boot).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        let d = d.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d.store(true, Ordering::SeqCst);
                        });
                        format!("started {r} on node local")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "children" => {
                        if d.load(Ordering::SeqCst) {
                            if !children_ended {
                                "{\"children\":[]}".to_string()
                            } else {
                                let rec = match end {
                                    RestartEnd::Detail => format!(r#"{{"run":"{r}","name":"mf-ci-test","kind":"program","state":"ended","detail":"exit status: 0","adopted_from":null}}"#),
                                    _ => {
                                        let (status, cause, note) = real_end_parts(end);
                                        real_end_record(&r, &status, &status, cause, note)
                                    }
                                };
                                format!("[{rec}]")
                            }
                        } else {
                            format!(r#"[{{"run":"{r}","name":"mf-ci-test","kind":"program","state":"running","exit":null,"adopted_from":null}}]"#)
                        }
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), run, done)
    }

    /// A stand-in gateway: `spawn` runs the bootstrap here as a process,
    /// `connect` answers with the feed's loopback address, and `await_message`
    /// reports the child's end once its process has exited and its status is in.
    fn mock_gateway(feed: &Feed, dir: std::path::PathBuf, post_status: bool) -> (String, Arc<AtomicBool>) {
        mock_gateway_with(feed, dir, post_status, false)
    }

    /// `break_stream`: the link drops as the job streams its log (mf-5nu), so the first upload fails.
    /// A box dir with a `.post-url` script sends the exit post where that says (a test's refused or
    /// unanswered first post).
    fn mock_gateway_with(feed: &Feed, dir: std::path::PathBuf, post_status: bool, break_stream: bool) -> (String, Arc<AtomicBool>) {
        let (feed_port, slots) = (feed.port, feed.slots.clone());
        let run = test_run_id();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        assert_eq!(&cmd[..3], ["bash", "-c", BOOT]);
                        assert!(v["params"]["arguments"]["zone"].get("reach").is_none(), "a job's zone has no reach");
                        assert_eq!(v["params"]["arguments"]["placement"], json!({ "any": true }), "a job's box goes wherever there's room (mf-7b2.25)");
                        assert_eq!(v["params"]["arguments"]["files_retention"], "1h", "a job's run files go an hour after it ends");
                        let mut args = cmd[3..].to_vec();
                        args[4] = dir.display().to_string();
                        let mut boot = BOOT.to_string();
                        if !post_status {
                            let silent = boot.replace("curl -sSf --max-time 5 --noproxy '*' --data \"$code\" \"$u/exit\" >/dev/null", "true");
                            assert_ne!(silent, boot, "the status post is what this test takes out");
                            boot = silent;
                        }
                        if dir.join(".post-url").exists() {
                            let routed = boot.replace("\"$u/exit\"", "\"$(bash \"$dir/.post-url\" \"$u\")\"");
                            assert_ne!(routed, boot, "the exit post's URL is where a .post-url test routes it");
                            boot = routed;
                        }
                        if break_stream {
                            let broken = boot.replace("{ curl -sSf --noproxy '*' -H 'Expect:' -T - \"$u/log\" >/dev/null ||", "{ false ||");
                            assert_ne!(broken, boot, "the stream's upload is where the test breaks it");
                            boot = broken;
                        }
                        let d = d.clone();
                        // Its own words stay out of the test's output: a bootstrap's "log stream
                        // broke" (the break this mock makes on purpose) read, in CI's log, as the
                        // job's own stream breaking (mf-ezc).
                        let mut child = Command::new("bash").arg("-c").arg(boot).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d.store(true, Ordering::SeqCst);
                        });
                        format!("started {run} on node local")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => {
                        assert_eq!(v["params"]["arguments"]["to"], "children", "the feed is offered to children only");
                        format!("exposed {}", v["params"]["arguments"]["port"])
                    }
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(300));
                        // wicket reports a box's end when its program exits, and the bootstrap
                        // posts its status before exiting; mf waits only 5 s for the status after
                        // the end (mf-j9m). Reporting the end before the post has reached the feed
                        // is a race between two threads that a box which does post its status
                        // can't have, so this mock doesn't either; a box that never posts one is
                        // over when its process is.
                        let posted = !post_status || slots.lock().unwrap().values().any(|s| s.exit.is_some());
                        if d.load(Ordering::SeqCst) && posted { format!(r#"{{"kind":"run_finished","run":"{run}","node":"local","status":"failed","cause":"oom"}}"#) } else { "no message".into() }
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).unwrap();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), done)
    }

    /// A gateway with room for `cap` boxes at once (mf-26g): a spawn past that is refused for want
    /// of room, as wicket refuses one. Each box runs the bootstrap here, in its own directory.
    /// It counts how many boxes started after the first refusal ran at once, at most.
    pub(crate) struct Capacity {
        running: std::sync::atomic::AtomicUsize,
        refused: AtomicBool,
        late_running: std::sync::atomic::AtomicUsize,
        late_max: std::sync::atomic::AtomicUsize,
        started: std::sync::atomic::AtomicUsize,
    }

    pub(crate) fn capacity_gateway(feed_port: u16, cap: usize, base: std::path::PathBuf) -> (String, Arc<Capacity>) {
        use std::sync::atomic::AtomicUsize;
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let st = Arc::new(Capacity { running: AtomicUsize::new(0), refused: AtomicBool::new(false), late_running: AtomicUsize::new(0), late_max: AtomicUsize::new(0), started: AtomicUsize::new(0) });
        let (srv, st2) = (server.clone(), st.clone());
        std::thread::spawn(move || {
            for mut req in srv.incoming_requests() {
                let (st, base) = (st2.clone(), base.clone());
                std::thread::spawn(move || {
                    let mut body = String::new();
                    std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                    let v: Value = serde_json::from_str(&body).unwrap();
                    let (err, text) = match v["params"]["name"].as_str().unwrap() {
                        "spawn" => {
                            // Taken or refused in one step, as wicket's scheduler does.
                            let took = st.running.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < cap).then_some(n + 1)).is_ok();
                            if !took {
                                st.refused.store(true, Ordering::SeqCst);
                                (true, "not started: no room on this node for the box: memory".to_string())
                            } else {
                                let late = st.refused.load(Ordering::SeqCst);
                                if late {
                                    let now = st.late_running.fetch_add(1, Ordering::SeqCst) + 1;
                                    st.late_max.fetch_max(now, Ordering::SeqCst);
                                }
                                let i = st.started.fetch_add(1, Ordering::SeqCst);
                                let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                                let mut args = cmd[3..].to_vec();
                                let dir = base.join(format!("box{i}"));
                                std::fs::create_dir_all(&dir).unwrap();
                                args[4] = dir.display().to_string();
                                let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                                let st = st.clone();
                                std::thread::spawn(move || {
                                    child.wait().unwrap();
                                    if late {
                                        st.late_running.fetch_sub(1, Ordering::SeqCst);
                                    }
                                    st.running.fetch_sub(1, Ordering::SeqCst);
                                });
                                (false, format!("started run_01cap{i}"))
                            }
                        }
                        "connect" => (false, format!("linked: parent at 127.0.0.1:{feed_port}")),
                        "expose" => (false, format!("exposed {}", v["params"]["arguments"]["port"])),
                        "await_message" => {
                            std::thread::sleep(Duration::from_millis(100));
                            (false, "no message".to_string())
                        }
                        other => panic!("unexpected tool {other}"),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": err, "content": [{ "type": "text", "text": text }] } });
                    req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                });
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), st)
    }

    #[test]
    fn a_warm_report_a_box_posted_before_spawns_answer_was_read_survives_set_warm() {
        // mf-bqti: the box of a spawn that succeeded runs while mf reads spawn's answer. On a loaded
        // node its bootstrap posted its warm report (and fetched its payload) before mf called
        // set_warm, which then replaced the state: the job's warm reading was None, not "cold".
        // Here the report and the start time are in before set_warm, and stay.
        let feed = Feed::shared(0).unwrap();
        let secret = format!("bqti-{}", test_run_id());
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(std::fs::File::create(dir.path().join("log")).unwrap()));
        feed.slots.lock().unwrap().insert(
            secret.clone(),
            Slot { generation: 0, current: None, name_id: name_id(), payload: Arc::new(Payload::File(dir.path().join("p"))), log, over: Default::default(), exit: None, fetched: false, result: None, out: None, node: None, received: Default::default(), stop: None, git: None, origin_fetches: Default::default(), warm: Default::default(), progress: None },
        );
        {
            let mut g = feed.slots.lock().unwrap();
            let w = &mut g.get_mut(&secret).unwrap().warm;
            w.report = Some("microforge: warm: /workspace/target at job start: absent\n".into());
            w.start_s = Some(3.5);
        }
        let asked = [Warm { path: "/workspace/target".into(), key: "k".into(), publish: false }];
        feed.set_warm(&secret, &asked, &asked);
        let w = feed.warm(&secret);
        assert!(w.report.is_some(), "the report posted before set_warm is kept: {w:?}");
        assert_eq!(w.start_s, Some(3.5), "and the start time: {w:?}");
        assert_eq!(w.verdict().0, Some("cold"), "{w:?}");
        // A spawn's retry sets them again: still no loss, and what was asked is the new ask.
        feed.set_warm(&secret, &asked, &[]);
        assert_eq!(feed.warm(&secret).kept, Vec::<String>::new());
        feed.slots.lock().unwrap().remove(&secret);
    }

    #[test]
    fn jobs_of_one_size_use_all_the_room_there_is_even_after_a_refusal() {
        // mf-26g, the property both of 2026-12-05's CI jams broke: a job waiting for room starts
        // as soon as there is room, so with room for K boxes, K run at once, before and after a
        // refusal. (mf-c4s let one box of a size run at a time once one was refused.)
        let (cap, n) = (2, 4);
        let feed = Feed::start(0).unwrap();
        let base = tempfile::tempdir().unwrap();
        let (gw, st) = capacity_gateway(feed.port, cap, base.path().to_path_buf());
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        // A size no other test uses: the room queue is shared by the tests running at once.
        let c = Child { name: "mf-ci-test", image: None, memory: "444m", cpus: 4, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let jobs: Vec<_> = (0..n).map(|_| job_dir("sleep 0.6; exit 0")).collect();
        let logs = tempfile::tempdir().unwrap();
        let ended: Vec<Ended> = std::thread::scope(|sc| {
            let hs: Vec<_> = jobs
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let (r, feed, c, log) = (&r, &feed, &c, logs.path().join(format!("log{i}")));
                    sc.spawn(move || run(r, feed, c, d.path(), &log, Duration::from_secs(30), None, None).unwrap().ended)
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(ended.iter().all(|e| *e == Ended::Exited(0)), "every job ran: {ended:?}");
        assert!(st.refused.load(Ordering::SeqCst), "the test needs a refusal: {n} jobs for room for {cap}");
        assert_eq!(st.late_max.load(Ordering::SeqCst), cap, "after a refusal, the waiting jobs filled all the room at once");
    }

    #[test]
    fn a_job_waiting_for_room_keeps_no_other_job_out_of_its_slot() {
        // mf-26g, the morning of 2026-12-05: jobs waiting for room for big boxes held every CI
        // slot, and small jobs, with room enough, waited behind them. One slot here: the big job
        // never gets room (and gives up after the test's 10 s room wait); the small job must run
        // in the slot meanwhile.
        let feed = Feed::start(0).unwrap();
        let base = tempfile::tempdir().unwrap();
        let (no_room, _) = capacity_gateway(feed.port, 0, base.path().join("big"));
        let (room, _) = capacity_gateway(feed.port, 1, base.path().join("small"));
        feed.offer_to_children(&room).unwrap();
        let big = Child { name: "mf-ci-big", image: None, memory: "666m", cpus: 6, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let small = Child { name: "mf-ci-small", image: None, memory: "222m", cpus: 2, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let (bd, sd, logs) = (job_dir("exit 0"), job_dir("exit 0"), tempfile::tempdir().unwrap());
        let t0 = Instant::now();
        let (big_end, small_end) = std::thread::scope(|sc| {
            let b = sc.spawn(|| {
                let r = SpawnRunner { gateway: no_room.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
                let e = run(&r, &feed, &big, bd.path(), &logs.path().join("big"), Duration::from_secs(30), None, None);
                assert!(format!("{:#}", e.unwrap_err()).contains("not run: no node had room"));
                t0.elapsed()
            });
            std::thread::sleep(Duration::from_millis(300));
            let s = sc.spawn(|| {
                let r = SpawnRunner { gateway: room.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
                assert_eq!(run(&r, &feed, &small, sd.path(), &logs.path().join("small"), Duration::from_secs(30), None, None).unwrap().ended, Ended::Exited(0));
                t0.elapsed()
            });
            (b.join().unwrap(), s.join().unwrap())
        });
        assert!(small_end < big_end, "the small job ran while the big one waited ({small_end:?}), not after it gave up ({big_end:?})");
    }

    /// A stand-in for a link through wicket (2026-12-05): forwards to `to` until cut, then drops
    /// every connection and refuses new ones, as a link does when wicket re-executes.
    fn cuttable_link(to: u16) -> (u16, Arc<AtomicBool>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        l.set_nonblocking(true).unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let c = cut.clone();
        std::thread::spawn(move || {
            let mut open: Vec<std::net::TcpStream> = vec![];
            loop {
                if c.load(Ordering::SeqCst) {
                    for s in &open {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }
                    return; // the listener goes: connecting is refused
                }
                match l.accept() {
                    Ok((a, _)) => {
                        a.set_nonblocking(false).unwrap();
                        let b = std::net::TcpStream::connect(("127.0.0.1", to)).unwrap();
                        open.push(a.try_clone().unwrap());
                        open.push(b.try_clone().unwrap());
                        let (mut a2, mut b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
                        let (mut a, mut b) = (a, b);
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut a, &mut b);
                            let _ = b.shutdown(std::net::Shutdown::Write);
                        });
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut b2, &mut a2);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        (port, cut)
    }

    #[test]
    fn a_job_whose_link_is_cut_links_again_and_its_log_and_status_arrive() {
        // 2026-12-05: a wicket update cut every CI box's link to mf; each ran to its end, then
        // couldn't send the rest of its log or its status, and the run was thrown away.
        let feed = Feed::start(0).unwrap();
        let (link, cut) = cuttable_link(feed.port);
        let boxdir = job_dir("echo before; touch \"$MF_BOX/cut-now\"; sleep 2; for i in $(seq 50); do echo after-$i; done; exit 3");
        let childdir = tempfile::tempdir().unwrap();
        let logdir = tempfile::tempdir().unwrap();
        let logp = logdir.path().join("log");
        // A gateway whose first connect gives the link that will be cut, later ones the feed itself.
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let (feed_port, dir, connects) = (feed.port, childdir.path().to_path_buf(), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let n = connects.clone();
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        let mut args = cmd[3..].to_vec();
                        args[4] = dir.display().to_string();
                        let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        let d = d.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d.store(true, Ordering::SeqCst);
                        });
                        "started run_01relink".to_string()
                    }
                    "connect" => match n.fetch_add(1, Ordering::SeqCst) {
                        0 => format!("linked: parent at 127.0.0.1:{link}"),
                        _ => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    },
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(200));
                        "no message".to_string()
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let ended = std::thread::scope(|sc| {
            sc.spawn(|| {
                let t0 = Instant::now();
                while !childdir.path().join("cut-now").exists() && t0.elapsed() < Duration::from_secs(20) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                cut.store(true, Ordering::SeqCst);
            });
            run(&r, &feed, &c, boxdir.path(), &logp, Duration::from_secs(60), None, None).unwrap()
        });
        let log = std::fs::read_to_string(&logp).unwrap();
        assert_eq!(ended.ended, Ended::Exited(3), "its status arrived over a new link: {log}");
        assert!(log.contains("before") && log.contains("after-50\n"), "its whole log arrived: {log}");
        assert!(connects.load(Ordering::SeqCst) >= 2, "it linked again");
    }

    /// A box running `script` whose first link is cut once the job touches `cut-now`; later
    /// connects answer `later(n)` (the n-th connect, from 1). `watch` goes in $dir/.mf-watch.
    /// Returns whether the job ran to its end (it touches ran-to-its-end), how long the box took,
    /// and how many connects it made. wicket's run_finished comes once the box has ended, as
    /// wicket sends it, so `run` returns then rather than at its timeout and GRACE (mf-q8p8).
    /// With `end_when_decided`, the box is killed as soon as its job's fate is known (the job
    /// touched ran-to-its-end or `stopped`), not left to try posting its log and status to an mf
    /// that is gone for a minute and more: `took` is then the job's end, not the box's.
    fn watched_box(script: &str, watch: &str, stop_on_cut: bool, end_when_decided: bool, later: impl Fn(usize, u16) -> String + Send + 'static) -> (bool, Duration, usize) {
        let feed = Feed::start(0).unwrap();
        let (link, cut) = cuttable_link(feed.port);
        let boxdir = job_dir(script);
        std::fs::write(boxdir.path().join(".mf-watch"), watch).unwrap();
        let childdir = tempfile::tempdir().unwrap();
        let logdir = tempfile::tempdir().unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let (feed_port, dir, connects) = (feed.port, childdir.path().to_path_buf(), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let n = connects.clone();
        let done = Arc::new(Mutex::new(None::<Instant>));
        let d = done.clone();
        // The box's process group, for end_when_decided to kill.
        let pgid = Arc::new(Mutex::new(None::<u32>));
        let pg = pgid.clone();
        let run_id = test_run_id();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        let mut args = cmd[3..].to_vec();
                        args[4] = dir.display().to_string();
                        let mut child = std::os::unix::process::CommandExt::process_group(Command::new("bash").arg("-c").arg(BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()), 0).spawn().unwrap();
                        *pg.lock().unwrap() = Some(child.id());
                        let d = d.clone();
                        std::thread::spawn(move || {
                            child.wait().ok();
                            *d.lock().unwrap() = Some(Instant::now());
                        });
                        format!("started {run_id}")
                    }
                    "connect" => match n.fetch_add(1, Ordering::SeqCst) {
                        0 => format!("linked: parent at 127.0.0.1:{link}"),
                        k => later(k, feed_port),
                    },
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(200));
                        if d.lock().unwrap().is_some() { format!(r#"{{"kind":"run_finished","run":"{run_id}","node":"local","status":"succeeded"}}"#) } else { "no message".to_string() }
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let stop = Arc::new(AtomicBool::new(false));
        set_run_stop(Some(stop.clone()));
        let t0 = Instant::now();
        std::thread::scope(|sc| {
            sc.spawn(|| {
                while !childdir.path().join("cut-now").exists() && t0.elapsed() < Duration::from_secs(20) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                cut.store(true, Ordering::SeqCst);
                if stop_on_cut {
                    stop.store(true, Ordering::SeqCst);
                }
            });
            if end_when_decided {
                sc.spawn(|| {
                    let decided = || ["ran-to-its-end", "stopped"].iter().any(|m| childdir.path().join(m).exists());
                    while !decided() && done.lock().unwrap().is_none() && t0.elapsed() < Duration::from_secs(120) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    if let Some(p) = *pgid.lock().unwrap() {
                        let _ = Command::new("kill").args(["-KILL", "--", &format!("-{p}")]).status();
                    }
                });
            }
            // Its result is not the point (a box mf lost posts nowhere): the box's own end is.
            let _ = run(&r, &feed, &c, boxdir.path(), &logdir.path().join("log"), Duration::from_secs(70), None, None);
        });
        set_run_stop(None);
        while done.lock().unwrap().is_none() && t0.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let took = done.lock().unwrap().map(|t| t.duration_since(t0)).unwrap_or(Duration::MAX);
        // (The box removes its own copy of the job's log as it ends: the job leaves a mark.)
        let ran = childdir.path().join("ran-to-its-end").exists();
        (ran, took, connects.load(Ordering::SeqCst))
    }

    #[test]
    fn a_stopped_jobs_box_whose_link_was_cut_links_again_and_stops() {
        // mf-k6rk (2026-12-21): after mf's restart the box of run 8021 kept asking `alive` on its
        // old link, never heard the restarted mf's 410, and its job ran to its end beside the
        // run's rerun. The watchdog links again, hears the 410 and stops the job.
        let (ran, took, connects) = watched_box("touch \"$MF_BOX/cut-now\"; sleep 45; touch \"$MF_BOX/ran-to-its-end\"; exit 3", "", true, false, |_, feed| format!("linked: parent at 127.0.0.1:{feed}"));
        assert!(!ran && took < Duration::from_secs(44), "stopped well before its 45 s: {took:?}");
        assert!(connects >= 2, "it linked again");
    }

    #[test]
    fn a_box_mf_has_no_record_of_stops_its_job_after_a_while() {
        // mf-k6rk review: a box whose feed answers 404 (mf has no slot for it: a restart queued its
        // run again) ran on beside its rerun. Past gone_max it stops itself.
        let gone = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gone_port = gone.server_addr().to_ip().unwrap().port();
        std::thread::spawn(move || {
            for req in gone.incoming_requests() {
                req.respond(tiny_http::Response::from_string("no such job").with_status_code(404)).ok();
            }
        });
        // (The box itself lives on a while after, trying to post its status somewhere: its job is
        // what must not run on, so the test ends the box once the job has ended either way.) The
        // watchdog asks every second here, not every 10 s, and gives up after 3 s of 404s, not
        // 300 s: the same bound, in seconds a test can wait (mf-q8p8: it took 190 s).
        let job = "trap 'touch \"$MF_BOX/stopped\"; exit 143' TERM; touch \"$MF_BOX/cut-now\"; sleep 50 & wait; touch \"$MF_BOX/ran-to-its-end\"; exit 3";
        let (ran, took, _) = watched_box(job, "gone_max=3 lost_max=600 watch_every=1", false, true, move |_, _| format!("linked: parent at 127.0.0.1:{gone_port}"));
        assert!(!ran, "a box mf has no record of stops its job");
        assert!(took < Duration::from_secs(45), "stopped well before its 50 s, by the watchdog: {took:?}");
    }

    #[test]
    fn only_tests_change_the_watchdogs_bounds() {
        // mf-q8p8: the tests shorten the watchdog's bounds and ask interval through $dir/.mf-watch.
        // Production keeps BOOT's defaults: mf's code never writes that file (only tests do), and
        // BOOT reads it before the job starts, so a job can't set it either.
        assert!(BOOT.contains("gone_max=300 lost_max=1800 watch_every=10\n"), "the defaults");
        let boot_at = BOOT.find(". \"$dir/.mf-watch\"").expect("BOOT reads .mf-watch");
        assert!(boot_at < BOOT.find("setsid bash \"$dir/run.sh\"").unwrap(), "read before the job starts");
        fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() { walk(&p, out) } else if p.extension().is_some_and(|x| x == "rs") { out.push(p) }
            }
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![];
        walk(&src, &mut files);
        for f in files {
            if f.ends_with("ci_spawn/tests.rs") {
                continue;
            }
            // BOOT itself is where it is read: what is left of the file must not name it.
            let text = std::fs::read_to_string(&f).unwrap().replace(BOOT, "");
            assert!(!text.contains(".mf-watch"), "{} names .mf-watch outside BOOT: only BOOT reads it, only tests write it", f.display());
        }
    }

    #[test]
    fn a_blip_shorter_than_its_bound_stops_no_job() {
        // A blip (no address for a while) shorter than lost_max, then mf again: the job runs on.
        let t0 = Instant::now();
        let (ran, _, _) = watched_box("touch \"$MF_BOX/cut-now\"; sleep 30; touch \"$MF_BOX/ran-to-its-end\"; exit 3", "gone_max=20 lost_max=40", false, false, move |_, feed| {
            if t0.elapsed() < Duration::from_secs(18) { "no link now".to_string() } else { format!("linked: parent at 127.0.0.1:{feed}") }
        });
        assert!(ran, "a blip shorter than its bound stops nothing");
    }

    fn job_dir(script: &str) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("work")).unwrap();
        std::fs::write(t.path().join("work/file.txt"), "from the checkout\n").unwrap();
        std::fs::write(t.path().join("run.sh"), format!("cd \"$MF_BOX/work\"\n{script}\n")).unwrap();
        t
    }

    fn go(script: &str, post_status: bool) -> (Ended, String) {
        go_with(script, post_status, false)
    }

    fn go_with(script: &str, post_status: bool, break_stream: bool) -> (Ended, String) {
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir(script);
        let childdir = tempfile::tempdir().unwrap();
        let (gw, _) = mock_gateway_with(&feed, childdir.path().to_path_buf(), post_status, break_stream);
        let logdir = tempfile::tempdir().unwrap();
        let logp = logdir.path().join("log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        feed.offer_to_children(&r.gateway).unwrap();
        let ended = run(&r, &feed, &c, boxdir.path(), &logp, Duration::from_secs(20), None, None).unwrap().ended;
        (ended, std::fs::read_to_string(&logp).unwrap())
    }

    #[test]
    fn a_box_whose_image_never_arrived_is_asked_for_again() {
        assert!(no_room("its box didn't start: getting image sha256:2b77 to node ovh: reading the image archive: the image delivery was cut off"));
        assert!(no_room("no room on this node for the box: memory"));
        assert!(!no_room("its box didn't start: the zone was refused"));
    }

    #[test]
    fn a_job_whose_log_stream_breaks_carries_on_and_its_log_arrives_after() {
        let (ended, log) = go_with("for i in $(seq 200); do echo line-$i; done; exit 4", true, true);
        assert_eq!(ended, Ended::Exited(4), "the job ran to its own end, not SIGPIPE: {log}");
        assert!(log.contains("line-1\n") && log.contains("line-200\n"), "the whole log arrived: {log}");
        assert_eq!(log.matches("line-100\n").count(), 1, "nothing sent twice");
    }

    #[test]
    fn a_job_whose_log_stream_finds_no_slot_still_ends_with_its_own_status() {
        // mf-p6n: a feed with no slot for the job (a restarted mf before adoption made it again)
        // answers the log stream 404. The box goes on draining its output, so the job isn't killed
        // by SIGPIPE (exit 141), and its whole log goes to the feed after it.
        let feed = Feed::start(0).unwrap();
        feed.refuse_next_log_stream();
        // Output after the stream was answered: what met a closed pipe.
        let boxdir = job_dir("for i in $(seq 100); do echo line-$i; done; sleep 1; for i in $(seq 101 200); do echo line-$i; done; exit 3");
        let childdir = tempfile::tempdir().unwrap();
        let (gw, _) = mock_gateway(&feed, childdir.path().to_path_buf(), true);
        let logdir = tempfile::tempdir().unwrap();
        let logp = logdir.path().join("log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        feed.offer_to_children(&r.gateway).unwrap();
        let ended = run(&r, &feed, &c, boxdir.path(), &logp, Duration::from_secs(20), None, None).unwrap().ended;
        let log = std::fs::read_to_string(&logp).unwrap();
        assert_eq!(ended, Ended::Exited(3), "the job's own status, not SIGPIPE's 141: {log}");
        assert!(log.contains("line-1\n") && log.contains("line-200\n"), "the whole log arrived after the job: {log}");
    }

    #[test]
    fn the_boxs_log_stream_answered_404_never_kills_the_job_with_sigpipe() {
        // mf-p6n: the bootstrap's own stream line, against a feed with no slot for the job (a restart
        // before adoption made it again): the stream is answered 404 at once, and the job writes
        // after that. Left undrained, tee died on its next write to a pipe nobody read: the box's
        // copy of the log lost its rest, and a job writing on was killed by SIGPIPE (exit 141). Its
        // status must be its own (3), and the box keeps its whole log to send after the job.
        let feed = Feed::start(0).unwrap();
        let line = BOOT.lines().find(|l| l.starts_with("} 2>&1 | tee \"$joblog\" |")).expect("the bootstrap's stream line");
        let stream = line.trim_start_matches("} 2>&1 ");
        let t = tempfile::tempdir().unwrap();
        let script = format!(
            "say() {{ echo \"mf-ci: $*\" >&2; }}\nu=http://127.0.0.1:{port}/job/no-such-slot\njoblog={log}\n{{ setsid bash -c 'echo before; sleep 1; echo after; sleep 1; echo again; exit 3' & wait $!; exit $?; }} 2>&1 {stream}\necho \"job=${{PIPESTATUS[0]}}\"\n",
            port = feed.port,
            log = t.path().join("job.log").display()
        );
        let out = Command::new("bash").arg("-c").arg(&script).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("job=3"), "the job's own status: {said} {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_to_string(t.path().join("job.log")).unwrap(), "before\nafter\nagain\n", "the box keeps the whole log for after the job");
    }

    #[test]
    fn a_job_that_ends_at_once_still_reports_its_peak_and_mean_memory() {
        // mf-u1lw: the first sample came 2 s in, so a job that ended sooner (or one on a node too
        // loaded to fork the sampler's awk in time) had none: no peak line, "mean memory unknown".
        let (ended, log) = go("exit 0", true);
        assert_eq!(ended, Ended::Exited(0));
        assert!(log.lines().any(|l| l.starts_with("mf-ci: peak memory ") && l.contains(" MiB (")), "{log}");
        assert!(log.lines().any(|l| l.starts_with("mf-ci: mean memory ") && l.contains(" MiB (over ")), "{log}");
    }

    #[test]
    fn a_sampler_killed_at_any_moment_leaves_its_files_whole() {
        // mf-u1lw: the sampler is killed when its job ends; its files were emptied and rewritten
        // (`echo > f`), and a kill between the two left an empty .mf-mean the report read as no
        // sample. The bootstrap's own sample(), run flat out and killed at random moments.
        let start = BOOT.find("mem_now() {").expect("the bootstrap's mem_now() and sample()");
        let from = BOOT[start..].find("sample() {").expect("the bootstrap's sample()");
        let len = from + BOOT[start + from..].find("\n}\n").expect("its end") + 3;
        let f = &BOOT[start..start + len];
        let t = tempfile::tempdir().unwrap();
        let script = format!(
            "peakf={d}/peak; meanf={d}/mean\n{f}bad=0\nfor i in $(seq 300); do echo 0 > \"$peakf\"; echo '0 0' > \"$meanf\"; ( while :; do sample; done ) & p=$!; sleep 0.0$((RANDOM % 9 + 1)); kill -KILL $p; wait $p 2>/dev/null; read -r ms mc < \"$meanf\" && [ \"$mc\" -ge 0 ] 2>/dev/null && [ -n \"$(cat \"$peakf\")\" ] || bad=$((bad + 1)); done\necho bad=$bad\n",
            d = t.path().display()
        );
        let out = Command::new("bash").arg("-c").arg(&script).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("bad=0"), "{said} {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn a_job_long_enough_to_sample_reports_its_peak_memory() {
        let (ended, log) = go("sleep 3; exit 0", true);
        assert_eq!(ended, Ended::Exited(0));
        assert!(log.lines().any(|l| l.starts_with("mf-ci: peak memory ") && l.contains(" MiB (")), "{log}");
        assert!(log.lines().any(|l| l.starts_with("mf-ci: mean memory ") && l.contains(" MiB (over ")), "the mean a later box of the job reserves (mf-a0a): {log}");
    }

    #[test]
    fn a_box_runs_its_prune_script_after_the_job_into_the_log_and_keeps_the_jobs_status() {
        // mf-ca4n: the script ci writes for a publishing warm directory runs once the job is over,
        // and its output is in the job's log; it can't change the status.
        let (ended, log) = go("echo job-ran; echo 'echo pruned-after-job; exit 7' > \"$MF_BOX/.mf-warm-prune\"; exit 3", true);
        assert_eq!(ended, Ended::Exited(3), "{log}");
        let (job, pruned) = (log.find("job-ran"), log.find("pruned-after-job"));
        assert!(job.is_some() && pruned > job, "{log}");
    }

    #[test]
    fn a_job_leaves_its_checkout_but_not_its_build_output() {
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("mkdir -p target/debug \"$MF_BOX/.cargo/registry\" \"$MF_BOX/.tmp\"; touch target/CACHEDIR.TAG target/debug/big; exit 1");
        let childdir = tempfile::tempdir().unwrap();
        let (gw, _) = mock_gateway(&feed, childdir.path().to_path_buf(), true);
        let logdir = tempfile::tempdir().unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        feed.offer_to_children(&r.gateway).unwrap();
        let ended = run(&r, &feed, &c, boxdir.path(), &logdir.path().join("log"), Duration::from_secs(20), None, None).unwrap().ended;
        assert_eq!(ended, Ended::Exited(1), "a failed job is cleaned too, and its status kept");
        let d = childdir.path();
        assert!(d.join("work/file.txt").exists(), "the checkout stays");
        for gone in ["work/target", ".cargo", ".tmp"] {
            assert!(!d.join(gone).exists(), "{gone} is left behind");
        }
    }

    #[test]
    fn a_job_runs_in_its_child_and_its_output_and_status_come_back() {
        let (ended, log) = go("cat file.txt; echo to-stderr >&2; exit 3", true);
        assert_eq!(ended, Ended::Exited(3));
        assert!(log.contains("job box run_01testchild"), "{log}");
        assert!(log.contains("from the checkout"), "{log}");
        assert!(log.contains("to-stderr"), "{log}");
        // The box's peak memory follows the job's output, where the box exposes it (mf-dzc).
        if std::fs::read_to_string("/sys/fs/cgroup/memory.peak").is_ok() {
            assert!(log.contains("mf-ci: peak memory ") && log.contains(" MiB"), "{log}");
        }
    }

    #[test]
    fn a_passing_job_exits_zero() {
        let (ended, _) = go("true", true);
        assert_eq!(ended, Ended::Exited(0));
    }

    /// A link that takes a connection and never answers it, as a half-open one does: the other
    /// end is gone, but nothing closes the socket.
    fn unanswered() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut open: Vec<std::net::TcpStream> = vec![];
            for s in l.incoming() {
                match s {
                    Ok(s) => open.push(s), // held open, unanswered
                    Err(_) => return,
                }
            }
        });
        port
    }

    #[test]
    fn an_exit_post_that_fails_the_first_time_is_tried_again_and_the_status_arrives() {
        // mf-j9m: under load a job's status was lost and the job read as a box failure. The first
        // post here goes into a half-open link, which never answers it: without a bound on each try
        // the box sat there until mf stopped waiting for it.
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("true");
        let childdir = tempfile::tempdir().unwrap();
        // The first exit post goes to the unanswered link, later ones where they should go; each
        // is counted, so a test that never lost one can't pass for the wrong reason.
        std::fs::write(
            childdir.path().join(".post-url"),
            format!(
                "#!/bin/bash\n# $1 is the job feed: the first post is the one lost to the half-open link.\necho post >> \"$MF_BOX/posts\"\nif [ -e \"$MF_BOX/.posted-once\" ]; then echo \"$1/exit\"; else : > \"$MF_BOX/.posted-once\"; echo \"http://127.0.0.1:{}/exit\"; fi\n",
                unanswered()
            ),
        )
        .unwrap();
        let (gw, _) = mock_gateway(&feed, childdir.path().to_path_buf(), true);
        let logdir = tempfile::tempdir().unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        feed.offer_to_children(&r.gateway).unwrap();
        let ended = run(&r, &feed, &c, boxdir.path(), &logdir.path().join("log"), Duration::from_secs(20), None, None).unwrap().ended;
        assert_eq!(ended, Ended::Exited(0), "the status arrived on the post after the one that went unanswered");
        let posts = std::fs::read_to_string(childdir.path().join("posts")).unwrap_or_default();
        assert!(posts.lines().count() >= 2, "the first post failed and another was made: {posts:?}");
    }

    #[test]
    fn a_box_that_ends_without_a_status_is_its_boxs_end() {
        let (ended, log) = go("echo partial", false);
        match ended {
            Ended::Box(why) => assert!(why.contains("oom"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(log.contains("partial"), "{log}");
    }

    /// A data root with one bare repo, `r`, of one commit: its root.
    fn root_with_repo_r() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let git = |args: &[&str], cwd: &std::path::Path| assert!(Command::new("git").args(args).current_dir(cwd).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap().status.success(), "git {args:?}");
        git(&["init", "-q", "-b", "main"], &src);
        std::fs::write(src.join("README"), "r").unwrap();
        git(&["add", "."], &src);
        git(&["commit", "-qm", "a"], &src);
        git(&["clone", "-q", "--bare", src.to_str().unwrap(), root.path().join("repos/r.git").to_str().unwrap()], root.path());
        root
    }

    /// The status the feed answers an origin fetch's first request (`info/refs`) of `secret` with.
    fn origin_refs(feed: &Feed, secret: &str) -> u16 {
        match ureq::get(&format!("http://127.0.0.1:{}/job/{secret}/origin/info/refs?service=git-upload-pack", feed.port)).call() {
            Ok(r) => r.status(),
            Err(ureq::Error::Status(c, _)) => c,
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn a_boxs_origin_fetches_are_a_few_at_once_and_end_with_its_slot() {
        // mf-ggmp review: each origin fetch is a git in mf's box. Past ORIGIN_FETCHES_MAX at once
        // one waits (mf-c5x0); a place is given back when its git ends, and one whose slot is
        // gone is no longer live (its git is killed).
        let feed = Feed::start(0).unwrap();
        let root = root_with_repo_r();
        let fetches: Arc<OriginFetches> = Default::default();
        let logdir = tempfile::tempdir().unwrap();
        feed.slots.lock().unwrap().insert("s3cret".into(), Slot {
            generation: 0,
            current: None,
            name_id: name_id(),
            payload: Arc::new(Payload::File(logdir.path().join("p.tar"))),
            log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
            over: Default::default(),
            exit: None,
            fetched: true,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            git: Some(Arc::new(GitReads { repos_dir: root.path().join("repos"), allowed: vec!["r".into()], origin: Some(root.path().join("repos/r.git")) })),
            stop: None,
            origin_fetches: fetches.clone(),
            warm: Default::default(),
            progress: None,
        });
        let held: Vec<OriginFetch> = (0..ORIGIN_FETCHES_MAX).map(|_| OriginFetch::take(&fetches).unwrap()).collect();
        assert_eq!(origin_refs(&feed, "s3cret"), 200, "the list of refs takes no place");
        // mf-c5x0: one more fetch than the box may have waits for its own, and is refused only
        // past the wait. It holds none of the gate's places meanwhile.
        let gate = Arc::new(crate::clone_gate::CloneGate::new());
        feed.gate.lock().unwrap().gate = gate.clone();
        let head = String::from_utf8(Command::new("git").arg("--git-dir").arg(root.path().join("repos/r.git")).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap();
        let third = post_fetch(&feed, "/job/s3cret/origin", head.trim());
        std::thread::sleep(Duration::from_millis(300));
        third.set_nonblocking(true).unwrap();
        assert!(third.peek(&mut [0]).is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock), "the third fetch waits");
        third.set_nonblocking(false).unwrap();
        assert_eq!(gate.active(), 0);
        // Its git_reads fetches count with them (mf-odon): one box holds two of the feed's places
        // at most.
        let read = post_fetch(&feed, "/job/s3cret/git/r.git", head.trim());
        std::thread::sleep(Duration::from_millis(300));
        read.set_nonblocking(true).unwrap();
        assert!(read.peek(&mut [0]).is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock), "a git_reads fetch waits too");
        read.set_nonblocking(false).unwrap();
        assert_eq!(gate.active(), 0);
        drop(held);
        assert_eq!(status_of(third), "200", "a place given back");
        assert_eq!(status_of(read), "200");
        wait_for("its place comes back", || fetches.running.load(std::sync::atomic::Ordering::SeqCst) == 0);
        let held: Vec<OriginFetch> = (0..ORIGIN_FETCHES_MAX).map(|_| OriginFetch::take(&fetches).unwrap()).collect();
        feed.gate.lock().unwrap().wait = Duration::from_millis(200);
        assert_eq!(status_of(post_fetch(&feed, "/job/s3cret/origin", head.trim())), "503", "past the wait");
        drop(held);
        let deadline = Instant::now() + Duration::from_secs(10);
        while fetches.running.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            assert!(Instant::now() < deadline, "the fetch's place comes back when its git ends");
            std::thread::sleep(Duration::from_millis(50));
        }
        let place = OriginFetch::take(&fetches).unwrap();
        assert!(place.live());
        feed.slots.lock().unwrap().remove("s3cret");
        drop(fetches);
        assert!(!place.live(), "its slot is gone: its git would be killed");
        assert_eq!(origin_refs(&feed, "s3cret"), 404);
    }

    /// A v0 fetch of `want` with no filter, POSTed to `path` of the feed and not yet read.
    fn post_fetch(feed: &Feed, path: &str, want: &str) -> std::net::TcpStream {
        use std::io::Write as _;
        let pkt = |s: &str| format!("{:04x}{s}", s.len() + 4);
        let body = format!("{}0000{}", pkt(&format!("want {want}\n")), pkt("done\n"));
        let mut c = std::net::TcpStream::connect(("127.0.0.1", feed.port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(c, "POST {path}/git-upload-pack HTTP/1.1\r\nHost: feed\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        c
    }

    fn status_of(mut c: std::net::TcpStream) -> String {
        use std::io::Read as _;
        let mut head = [0u8; 12];
        c.read_exact(&mut head).unwrap();
        String::from_utf8_lossy(&head[9..]).into_owned()
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ok() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn all_the_feeds_git_shares_one_bound_and_mfs_memory_settings() {
        use crate::clone_gate::Side;
        // mf-odon: git_reads and origin fetches alike take one of the clone gate's places, which
        // mf's git HTTP takes too, neither side more than four of the six; one more waits, for as
        // long as its box has its slot.
        let feed = Feed::start(0).unwrap();
        let gate = Arc::new(crate::clone_gate::CloneGate::new());
        feed.gate.lock().unwrap().gate = gate.clone();
        let root = root_with_repo_r();
        let repo = root.path().join("repos/r.git");
        let git = |args: &[&str]| {
            let o = Command::new("git").arg("--git-dir").arg(&repo).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            assert!(o.status.success(), "git {args:?}");
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        // Too big for the pipes: its git runs until it is read.
        let mut x: u64 = 0x9e3779b97f4a7c15;
        let big: Vec<u8> = (0..16 << 20).map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        }).collect();
        let file = root.path().join("big");
        std::fs::write(&file, &big).unwrap();
        let blob = git(&["hash-object", "-w", file.to_str().unwrap()]);
        let logdir = tempfile::tempdir().unwrap();
        let slot = |secret: &str| {
            feed.slots.lock().unwrap().insert(secret.into(), Slot {
                generation: 0,
                current: None,
                name_id: name_id(),
                payload: Arc::new(Payload::File(logdir.path().join("p.tar"))),
                log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
                over: Default::default(),
                exit: None,
                fetched: true,
                result: None,
                out: None,
                node: None,
                received: Default::default(),
                git: Some(Arc::new(GitReads { repos_dir: root.path().join("repos"), allowed: vec!["r".into()], origin: Some(repo.clone()) })),
                stop: None,
                origin_fetches: Default::default(),
                warm: Default::default(),
                progress: None,
            });
        };
        slot("reader");
        slot("job");
        let take = |side| gate.acquire(side, Duration::ZERO);
        let fill = |side| std::iter::from_fn(|| take(side)).collect::<Vec<_>>();
        // Neither side can take every place: the other always finds two.
        for (first, other) in [(Side::Http, Side::Feed), (Side::Feed, Side::Http)] {
            let mine = fill(first);
            assert_eq!(mine.len(), crate::clone_gate::CLONE_SIDE_MAX);
            assert_eq!(fill(other).len(), crate::clone_gate::CLONE_SLOTS - crate::clone_gate::CLONE_SIDE_MAX);
        }
        let mut held = fill(Side::Http);
        held.extend(take(Side::Feed));
        // git_reads takes the last place, with the settings.
        let reads = post_fetch(&feed, "/job/reader/git/r.git", &blob);
        wait_for("the fetch takes a place", || gate.active() == crate::clone_gate::CLONE_SLOTS && !working_in(&repo).is_empty());
        let env: Vec<String> = working_in(&repo).iter().filter_map(|p| std::fs::read(format!("/proc/{}/environ", p.split(':').next().unwrap())).ok()).map(|e| String::from_utf8_lossy(&e).replace('\0', "\n")).collect();
        for want in ["=pack.threads\n", "=core.deltaBaseCacheLimit\n", "=16m\n"] {
            assert!(env.iter().any(|e| e.contains(want)), "{want:?} not in {env:?}");
        }
        // An origin fetch waits for a place, and gets the one given back.
        let origin = post_fetch(&feed, "/job/job/origin", &blob);
        wait_for("the origin fetch waits", || gate.waiting() == 1);
        held.pop();
        assert_eq!(status_of(origin.try_clone().unwrap()), "200");
        // Full again (that fetch holds the place until read): a waiter ends with its box's slot,
        // and so does the fetch that was running for that box.
        let waiter = post_fetch(&feed, "/job/reader/git/r.git", &blob);
        wait_for("the second fetch waits", || gate.waiting() == 1);
        feed.slots.lock().unwrap().remove("reader");
        assert_eq!(status_of(waiter), "404");
        wait_for("the gone box's place comes back", || gate.active() == crate::clone_gate::CLONE_SLOTS - 1);
        drop((reads, origin));
        // Past the wait, a 503.
        feed.gate.lock().unwrap().wait = Duration::from_millis(200);
        wait_for("the read-off fetch ends", || gate.active() == held.len());
        held.extend(fill(Side::Http));
        held.extend(fill(Side::Feed));
        assert_eq!(status_of(post_fetch(&feed, "/job/job/origin", &blob)), "503");
    }

    /// The pids of processes working in `repo` (cwd or command line): an origin fetch's git
    /// http-backend, upload-pack and pack-objects.
    fn working_in(repo: &std::path::Path) -> Vec<String> {
        let repo_s = repo.to_string_lossy().to_string();
        std::fs::read_dir("/proc").unwrap().flatten().filter_map(|e| {
            let pid = e.file_name().to_string_lossy().to_string();
            pid.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
            let cwd = std::fs::read_link(e.path().join("cwd")).ok();
            let cmd = std::fs::read(e.path().join("cmdline")).map(|c| String::from_utf8_lossy(&c).replace('\0', " ")).unwrap_or_default();
            (cwd.is_some_and(|c| c.starts_with(repo)) || cmd.contains(&repo_s)).then(|| format!("{pid}: {cmd}"))
        }).collect()
    }

    #[test]
    fn an_origin_fetch_still_streaming_when_its_slot_goes_is_killed_with_its_children() {
        // mf-ggmp review: a fetch of the whole repo (no filter) whose box reads none of it blocks
        // pack-objects on a full pipe. Once its slot goes, git http-backend, upload-pack and
        // pack-objects all end, and the box's connection is closed.
        use std::io::{Read as _, Write as _};
        let feed = Feed::start(0).unwrap();
        let root = root_with_repo_r();
        let repo = root.path().join("repos/r.git");
        // A commit too big for the pipes: 16 MiB that doesn't compress.
        let src = root.path().join("src");
        let mut big = vec![0u8; 16 << 20];
        let mut x: u64 = 0x9e3779b97f4a7c15;
        for b in big.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        std::fs::write(src.join("big"), &big).unwrap();
        let git = |args: &[&str], cwd: &std::path::Path| {
            let o = Command::new("git").args(args).current_dir(cwd).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            assert!(o.status.success(), "git {args:?}");
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        git(&["add", "big"], &src);
        git(&["commit", "-qm", "big"], &src);
        git(&["push", "-q", repo.to_str().unwrap(), "main"], &src);
        let head = git(&["rev-parse", "HEAD"], &src);
        let logdir = tempfile::tempdir().unwrap();
        feed.slots.lock().unwrap().insert("s3cret".into(), Slot {
            generation: 0,
            current: None,
            name_id: name_id(),
            payload: Arc::new(Payload::File(logdir.path().join("p.tar"))),
            log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
            over: Default::default(),
            exit: None,
            fetched: true,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            git: Some(Arc::new(GitReads { repos_dir: root.path().join("repos"), allowed: vec![], origin: Some(repo.clone()) })),
            stop: None,
            origin_fetches: Default::default(),
            warm: Default::default(),
            progress: None,
        });
        // A v0 stateless fetch of the head, with no filter: everything it reaches.
        let pkt = |s: &str| format!("{:04x}{s}", s.len() + 4);
        let body = format!("{}0000{}", pkt(&format!("want {head}\n")), pkt("done\n"));
        let mut c = std::net::TcpStream::connect(("127.0.0.1", feed.port)).unwrap();
        write!(c, "POST /job/s3cret/origin/git-upload-pack HTTP/1.1\r\nHost: feed\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while working_in(&repo).len() < 2 {
            assert!(Instant::now() < deadline, "the fetch's gits start: {:?}", working_in(&repo));
            std::thread::sleep(Duration::from_millis(100));
        }
        // It reads nothing: pack-objects waits on a full pipe. Its box ends.
        std::thread::sleep(Duration::from_millis(500));
        assert!(!working_in(&repo).is_empty(), "still packing while its slot is there");
        feed.slots.lock().unwrap().remove("s3cret");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !working_in(&repo).is_empty() {
            assert!(Instant::now() < deadline, "every git of the fetch is killed once its slot goes: {:?}", working_in(&repo));
            std::thread::sleep(Duration::from_millis(100));
        }
        // What the pipes held may still come, then the connection ends: never the whole pack.
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut got = Vec::new();
        let _ = c.read_to_end(&mut got);
        assert!(got.len() < 16 << 20, "the whole pack was sent: {} bytes", got.len());
    }

    fn feed_slot_with(feed: &Feed, secret: &str, dir: &std::path::Path, result: Option<std::path::PathBuf>, out: Option<std::path::PathBuf>) {
        let log = Arc::new(Mutex::new(std::fs::File::create(dir.join(format!("{secret}.log"))).unwrap()));
        feed.slots.lock().unwrap().insert(
            secret.into(),
            Slot { generation: 0, current: None, name_id: name_id(), payload: Arc::new(Payload::File(dir.join("p"))), log, over: Default::default(), exit: None, fetched: false, result: result.map(upload_slot), out: out.map(upload_slot), node: None, received: Default::default(), stop: None, git: None, origin_fetches: Default::default(), warm: Default::default(), progress: None },
        );
    }

    fn feed_slot(feed: &Feed, secret: &str, dir: &std::path::Path, result: std::path::PathBuf) {
        feed_slot_with(feed, secret, dir, Some(result), None);
    }

    fn put_kind(feed: &Feed, secret: &str, kind: &str, body: &[u8]) -> (u16, String) {
        let url = format!("http://127.0.0.1:{}/job/{secret}/{kind}", feed.port);
        match ureq::put(&url).send_bytes(body) {
            Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
            Err(ureq::Error::Status(c, r)) => (c, r.into_string().unwrap_or_default()),
            Err(e) => panic!("PUT {url}: {e}"),
        }
    }

    fn put_result(feed: &Feed, secret: &str, body: &[u8]) -> (u16, String) {
        put_kind(feed, secret, "result", body)
    }

    /// The files of a destination and its upload temporaries, and their total bytes on disk.
    fn dest_files(dir: &std::path::Path, name: &str) -> Vec<std::path::PathBuf> {
        let mut v: Vec<std::path::PathBuf> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(name))).collect();
        v.sort();
        v
    }

    fn dest_bytes(dir: &std::path::Path, name: &str) -> u64 {
        dest_files(dir, name).into_iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum()
    }

    #[test]
    fn a_result_upload_is_capped_and_leaves_no_part_behind() {
        // The cap is a test-only value: no setting or branch can reach it.
        let cap = 1024u64;
        assert_eq!(limit_text(RESULT_MAX_BYTES), "4 GiB");
        let feed = Feed::test_with_result_cap(0, cap).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("result.tar");
        feed_slot(&feed, "res", dir.path(), dest.clone());
        // At the cap: taken.
        let full = vec![b'x'; cap as usize];
        let (code, body) = put_result(&feed, "res", &full);
        assert_eq!((code, body.as_str()), (200, "ok\n"));
        assert_eq!(std::fs::read(&dest).unwrap(), full);
        assert_eq!(dest_files(dir.path(), "result.tar"), vec![dest.clone()], "no temporary is left");
        // One byte over, on a fresh slot: refused with the limit named, and nothing left on disk.
        let big = dir.path().join("big.tar");
        feed_slot(&feed, "big", dir.path(), big.clone());
        let (code, body) = put_result(&feed, "big", &vec![b'x'; cap as usize + 1]);
        assert_eq!(code, 413);
        assert_eq!(body, "the upload is larger than the 1 KiB mf takes\n");
        assert!(!big.exists() && dest_files(dir.path(), "big.tar").is_empty(), "nothing is left");
        // A failed rename (the destination is a directory) leaves no temporary either.
        let bad = dir.path().join("bad.tar");
        std::fs::create_dir(&bad).unwrap();
        feed_slot(&feed, "bad", dir.path(), bad.clone());
        let (code, _) = put_result(&feed, "bad", b"small");
        assert_eq!(code, 500);
        assert!(!bad.is_file() && dest_files(dir.path(), "bad.tar").len() == 1, "only the directory remains");
        // A broken-off upload (the client closes before Content-Length bytes) leaves no temporary.
        let dest2 = dir.path().join("broken.tar");
        feed_slot(&feed, "broken", dir.path(), dest2.clone());
        {
            use std::io::Write as _;
            let mut s = std::net::TcpStream::connect(("127.0.0.1", feed.port)).unwrap();
            write!(s, "PUT /job/broken/result HTTP/1.1\r\nHost: x\r\nContent-Length: 100000\r\n\r\n").unwrap();
            s.write_all(&vec![b'y'; 500]).unwrap();
            s.flush().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while dest_files(dir.path(), "broken.tar").iter().all(|p| std::fs::metadata(p).is_ok_and(|m| m.len() == 0)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(dest_files(dir.path(), "broken.tar").iter().any(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0)), "the upload had started");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dest_files(dir.path(), "broken.tar").is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(dest_files(dir.path(), "broken.tar").is_empty(), "a broken-off upload leaves no temporary");
        assert!(!dest2.exists(), "nor a result");
        // mf took bytes of it, so the attempt that sent it isn't run again (mf-9sp4).
        assert!(upload_taken(&dest2), "a cut upload still counts as taken");
    }

    #[test]
    fn what_a_box_sends_after_its_attempt_is_over_is_dropped() {
        // mf-9sp4: an old box can run on beside its job's retry.
        use std::io::Write as _;
        let feed = Feed::test_with_caps(0, 1024, 1024).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("late.tar");
        let boxdir = dir.path().join("box");
        std::fs::create_dir(&boxdir).unwrap();
        let path = dir.path().join("late.log");
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let attempt = begin_attempt(&feed, &c, &boxdir, &path, Duration::from_secs(30), Some(&dest), None, None, None).unwrap();
        let secret = attempt.secret.clone();
        let open = |kind: &str| {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", feed.port)).unwrap();
            write!(s, "PUT /job/{secret}/{kind} HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n").unwrap();
            s.flush().unwrap();
            s
        };
        let mut log = open("log");
        let mut upload = open("result");
        log.write_all(b"early").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read(&path).unwrap() != b"early" || dest_files(dir.path(), "late.tar").is_empty() {
            assert!(Instant::now() < deadline, "both streams are being read: {:?}", std::fs::read(&path));
            std::thread::sleep(Duration::from_millis(20));
        }
        end_attempt(&feed, attempt, Ok(Ended::TimedOut), false).unwrap();
        log.write_all(b"later").unwrap();
        upload.write_all(b"0123456789").unwrap();
        for s in [&mut log, &mut upload] {
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut got = [0u8; 12];
            std::io::Read::read_exact(s, &mut got).unwrap();
            assert_eq!(&got, b"HTTP/1.1 200");
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"early");
        assert!(!dest.exists() && dest_files(dir.path(), "late.tar").is_empty(), "{:?}", dest_files(dir.path(), "late"));
        assert!(!upload_taken(&dest), "none of it was taken");
    }

    #[test]
    fn an_upload_slot_has_one_upload_at_a_time_for_result_and_out() {
        let cap = 1024u64;
        let feed = Feed::test_with_caps(0, cap, cap).unwrap();
        let dir = tempfile::tempdir().unwrap();
        for kind in ["result", "out"] {
            for i in 0..3 {
                let secret = format!("{kind}{i}");
                let name = format!("{kind}{i}.tar");
                let dest = dir.path().join(&name);
                if kind == "result" {
                    feed_slot_with(&feed, &secret, dir.path(), Some(dest.clone()), None);
                } else {
                    feed_slot_with(&feed, &secret, dir.path(), None, Some(dest.clone()));
                }
                // A sends its headers and stalls.
                let total = 4 * cap;
                let mut a = std::net::TcpStream::connect(("127.0.0.1", feed.port)).unwrap();
                use std::io::Write as _;
                write!(a, "PUT /job/{secret}/{kind} HTTP/1.1\r\nHost: x\r\nContent-Length: {total}\r\n\r\n").unwrap();
                a.flush().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while dest_files(dir.path(), &name).is_empty() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let old_files = dest_files(dir.path(), &name);
                assert_eq!(old_files.len(), 1, "{kind} {i}: A's temporary is there");
                assert_eq!(std::fs::metadata(&old_files[0]).unwrap().len(), 0);
                // B finishes with its own content.
                let b_body = vec![b'B'; 256];
                let (code, body) = put_kind(&feed, &secret, kind, &b_body);
                assert_eq!((code, body.as_str()), (200, "ok\n"), "{kind} {i}");
                assert_eq!(std::fs::read(&dest).unwrap(), b_body, "{kind} {i}: B's content is accepted");
                assert!(dest_bytes(dir.path(), &name) <= cap, "{kind} {i}: at most one upload's bytes on disk: {:?}", dest_files(dir.path(), &name));
                assert!(dest_files(dir.path(), &name).iter().all(|p| p == &dest), "{kind} {i}: A's temporary is gone: {:?}", dest_files(dir.path(), &name));
                // A sends the rest; all of it is refused and never touches the disk or B's file.
                a.set_write_timeout(Some(Duration::from_millis(500))).unwrap();
                let data = vec![b'A'; 512];
                let mut sent = 0usize;
                while sent < total as usize {
                    match a.write(&data[..512.min(total as usize - sent)]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => sent += n,
                    }
                }
                let _ = a.flush();
                std::thread::sleep(Duration::from_millis(50));
                assert!(dest_bytes(dir.path(), &name) <= cap, "{kind} {i}: bytes still under one cap: {:?}", dest_files(dir.path(), &name));
                assert_eq!(std::fs::read(&dest).unwrap(), b_body, "{kind} {i}: B's accepted content is unchanged");
                assert!(dest_files(dir.path(), &name).iter().all(|p| p == &dest), "{kind} {i}: no temporary is left: {:?}", dest_files(dir.path(), &name));
                // A retry after a lost ok still gets one, and doesn't change the accepted file.
                let (code, body) = put_kind(&feed, &secret, kind, &vec![b'C'; 300]);
                assert_eq!((code, body.as_str()), (200, "ok\n"), "{kind} {i}: retry");
                assert_eq!(std::fs::read(&dest).unwrap(), b_body, "{kind} {i}: accepted file unchanged");
                assert!(dest_files(dir.path(), &name).iter().all(|p| p == &dest), "{kind} {i}: no temporary from the retry");
            }
        }
        // Both kinds keep their cap too.
        let out_big = dir.path().join("outbig.tar");
        feed_slot_with(&feed, "outbig", dir.path(), None, Some(out_big.clone()));
        let (code, body) = put_kind(&feed, "outbig", "out", &vec![b'x'; cap as usize + 1]);
        assert_eq!((code, body.as_str()), (413, "too big\n"));
        assert!(!out_big.exists() && dest_files(dir.path(), "outbig.tar").is_empty(), "nothing of the over-cap out is left");
    }

    #[test]
    fn an_adopted_boxs_result_upload_has_the_same_cap() {
        let feed = Feed::test_with_result_cap(0, 16).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("fetched.tar");
        let logs = dir.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        let b = crate::store::SpawnBox {
            secret: "adopted".into(),
            worker: "old:gone".into(),
            run_id: "run_adopted".into(),
            repo: "r".into(),
            git_ref: "refs/heads/agent/x".into(),
            sha: "0".repeat(40),
            run: 1,
            job: "fetch".into(),
            log: logs.join("adopted.log").display().to_string(),
            timeout_s: 60,
            started: 1,
            dir: logs.join("adopted-dir").display().to_string(),
            tarball: None,
            result: Some(dest.display().to_string()),
            out: None,
            job_box: false,
            name: None,
            fetched: true,
            node: None,
            retry_of: None,
        };
        adopt_slot(&feed, &b, dir.path(), None).unwrap();
        let (code, body) = put_result(&feed, "adopted", &[b'z'; 17]);
        assert_eq!(code, 413);
        assert_eq!(body, "the upload is larger than the 16 bytes mf takes\n");
        assert!(!dest.exists() && dest_files(dir.path(), "fetched.tar").is_empty());
    }

    #[test]
    fn an_adopted_job_box_keeps_its_origin_and_an_adopted_fetch_box_has_none() {
        // mf-ggmp review: after a restart an adopted job box's checkout still fetches its missing
        // blobs; a fetch box never had an origin.
        let feed = Feed::start(0).unwrap();
        let root = root_with_repo_r();
        let logs = tempfile::tempdir().unwrap();
        let b = |secret: &str, job_box: bool| crate::store::SpawnBox {
            secret: secret.into(),
            worker: "old:gone".into(),
            run_id: format!("run_{secret}"),
            repo: "r".into(),
            git_ref: "refs/heads/agent/x".into(),
            sha: "0".repeat(40),
            run: 1,
            job: "ci/test".into(),
            log: logs.path().join(secret).display().to_string(),
            timeout_s: 60,
            started: 1,
            dir: logs.path().join(format!("{secret}-dir")).display().to_string(),
            tarball: None,
            result: None,
            out: None,
            job_box,
            name: None,
            fetched: true,
            node: None,
            retry_of: None,
        };
        adopt_slot(&feed, &b("jobbox", true), root.path(), None).unwrap();
        adopt_slot(&feed, &b("fetchbox", false), root.path(), None).unwrap();
        assert_eq!(origin_refs(&feed, "jobbox"), 200);
        assert_eq!(origin_refs(&feed, "fetchbox"), 403);
    }

    /// mf-zpy: a box fetches the repos its job may read (ma's CI installing pen) through the feed,
    /// with git's own URL for this forge rewritten to it, and nothing else: no other repo, no push.
    #[test]
    fn a_box_fetches_only_the_repos_its_job_may_read_through_the_feed() {
        let feed = Feed::start(0).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let repos = dir.path().join("repos");
        let git = |args: &[&str], cwd: &std::path::Path| {
            let out = Command::new("git").args(args).current_dir(cwd).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        std::fs::create_dir_all(&repos).unwrap();
        for name in ["pen", "secret"] {
            let src = dir.path().join(format!("src-{name}"));
            std::fs::create_dir_all(&src).unwrap();
            assert!(git(&["init", "-q", "-b", "main"], &src).0);
            std::fs::write(src.join("README"), name).unwrap();
            assert!(git(&["add", "."], &src).0 && git(&["commit", "-qm", "a"], &src).0);
            assert!(git(&["clone", "-q", "--bare", src.to_str().unwrap(), repos.join(format!("{name}.git")).to_str().unwrap()], dir.path()).0);
        }
        let logdir = tempfile::tempdir().unwrap();
        feed.slots.lock().unwrap().insert("s3cret".into(), Slot {
            generation: 0,
            current: None,
            name_id: name_id(),
            payload: Arc::new(Payload::File(logdir.path().join("p.tar"))),
            log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
            over: Default::default(),
            exit: None,
            fetched: false,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            git: Some(Arc::new(GitReads { repos_dir: repos.clone(), allowed: vec!["pen".into()], origin: None })),
            stop: None,
            origin_fetches: Default::default(),
            warm: Default::default(),
            progress: None,
        });
        // As a box's run.sh sets it up: the forge's own URL goes to the feed.
        let cfg = GitConfig { urls: vec!["https://home1.local:20000/git/".into()], reads: [("ma".to_string(), vec!["pen".to_string()])].into() };
        let reads = cfg.for_repo("ma", &repos).unwrap();
        assert!(cfg.for_repo("wicket", &repos).is_none(), "a repo not listed fetches nothing");
        let lines = cfg.box_lines(Some(&reads));
        let feed_url = format!("http://127.0.0.1:{}/job/s3cret", feed.port);
        let clone = |url: &str, to: &str| {
            let out = Command::new("bash").arg("-c").arg(format!("{lines}git clone -q {url} {to}")).current_dir(dir.path()).env("MF_FEED", &feed_url).env("GIT_TERMINAL_PROMPT", "0").output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stderr).to_string())
        };
        let (ok, err) = clone("https://home1.local:20000/git/pen.git", "pen");
        assert!(ok, "{err}");
        assert_eq!(std::fs::read_to_string(dir.path().join("pen/README")).unwrap(), "pen");
        let (ok, err) = clone("https://home1.local:20000/git/secret.git", "secret");
        assert!(!ok && err.contains("403"), "another repo is refused: {err}");
        let (ok, _) = clone(&format!("{feed_url}/git/pen.git").replace("s3cret", "wrong"), "wrong");
        assert!(!ok, "another secret gets nothing");
        // No push, whatever the box tries.
        std::fs::write(dir.path().join("pen/x"), "x").unwrap();
        let pen = dir.path().join("pen");
        assert!(git(&["add", "x"], &pen).0 && git(&["commit", "-qm", "x"], &pen).0);
        let (ok, err) = git(&["push", "-q", &format!("{feed_url}/git/pen.git"), "HEAD:refs/heads/main"], &pen);
        assert!(!ok, "a push is refused: {err}");
        assert!(git(&["--git-dir", repos.join("pen.git").to_str().unwrap(), "log", "--oneline"], dir.path()).1.lines().count() == 1, "pen is unchanged");
    }

    #[test]
    fn a_box_reserves_its_jobs_mean_and_keeps_its_memory_as_the_limit() {
        // mf-a0a (Alex 2026-12-13: "reserve mean, limit to worst case").
        let c = Child { name: "j", image: None, memory: "7g", cpus: 4, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: Some(4608), cpus_reserve: None, warm: &[], zone: None };
        assert_eq!(child_limits(&c, Duration::from_secs(60)), json!({ "memory": "7g", "cpus": 4, "timeout": "60s", "memory_reserve": "4608m" }));
        let cold = Child { memory_reserve: None, cpus_reserve: None, ..c };
        assert!(child_limits(&cold, Duration::from_secs(60)).get("memory_reserve").is_none(), "no history: it reserves its limit, as before");
    }

    #[test]
    fn a_waiting_jobs_seat_shows_what_its_node_reserves_beside_its_size() {
        // mf-xpgf: the queue's JSON carries each waiting job's reservation next to its size; a job
        // with none says it reserves its limit; a reserve wicket refused is dropped from it.
        let gw = "http://reservation-test.invalid/mcp";
        let with = Child { name: "j", image: None, memory: "8g", cpus: 4, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: Some(3174), cpus_reserve: Some(0.25), warm: &[], zone: None };
        let none = Child { memory_reserve: None, cpus_reserve: None, ..with };
        let cpus_only = Child { cpus_reserve: Some(3.0), memory_reserve: None, ..with };
        assert_eq!(reservation(&with)["text"], "reserves 3.1g/0.25");
        assert_eq!(reservation(&with)["memory_mb"], 3174);
        assert_eq!(reservation(&with)["cpus"], 0.25);
        assert_eq!(reservation(&none)["text"], "reserves its limit");
        assert!(reservation(&none)["memory_mb"].is_null() && reservation(&none)["cpus"].is_null(), "null: its limit");
        assert_eq!(reservation(&cpus_only)["text"], "reserves 8g/3", "a memory with no reserve is its limit");
        assert_eq!(mb_words(512), "512m");
        assert_eq!(mb_words(4096), "4g");
        let (mut a, mut b) = (Seat::new(gw, &with), Seat::new(gw, &none));
        a.join();
        b.join();
        let snap = crate::ci_line::line_for(gw).snapshot(None);
        let texts: Vec<String> = snap.iter().map(|j| j["reserve"]["text"].as_str().unwrap_or("").to_string()).collect();
        assert!(texts.contains(&"reserves 3.1g/0.25".to_string()) && texts.contains(&"reserves its limit".to_string()), "{snap:?}");
        assert!(snap.iter().all(|j| j["size"] == "8g/4"), "the size is unchanged: {snap:?}");
        // The memory reserve was refused and dropped: the line says what it waits for now.
        a.reserved(&Child { memory_reserve: None, ..with });
        let texts: Vec<String> = crate::ci_line::line_for(gw).snapshot(None).iter().map(|j| j["reserve"]["text"].as_str().unwrap_or("").to_string()).collect();
        assert!(texts.contains(&"reserves 8g/0.25".to_string()), "{texts:?}");
    }

    #[test]
    fn a_box_killed_for_memory_under_its_own_limit_is_the_nodes_not_the_jobs() {
        // mf-a0a review: with boxes reserving below their peak, wicket kills one under node memory
        // pressure; that is infrastructure (run again elsewhere), not the job's own failure.
        let end = |cause: &str| json!({ "status": "failed (exit status: 137)", "cause": cause }).to_string();
        assert!(jobs_own_end(&end("killed: out of memory (limit 3 GiB, peak 3 GiB)")), "at its limit: the job's own");
        assert!(!jobs_own_end(&end("killed: out of memory (limit 7 GiB, peak 4.2 GiB)")), "well under its limit: the node's");
        assert!(jobs_own_end(&end("killed: out of memory")), "no sizes: as before, the job's");
        // wicket's exact words (wicket-home/src/exitcause.rs's own tests, deployed fad557d).
        assert!(!jobs_own_end(&end("killed: out of memory (limit 5 GiB, peak 1.2 GiB): its node ran out of memory, not the box (boxes there may use more than they reserve)")), "wicket's node-pressure wording");
        assert!(jobs_own_end(&end("killed: out of memory (limit 512 MiB, peak 600 MiB)")), "over its limit: the job's");
        assert!(jobs_own_end(&json!({ "status": "timeout" }).to_string()));
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn the_feed_serves_only_the_current_jobs_secret() {
        let feed = Feed::start(0).unwrap();
        let logdir = tempfile::tempdir().unwrap();
        feed.slots.lock().unwrap().insert("s3cret".into(), Slot { generation: 0, current: None, name_id: name_id(),
            payload: Arc::new({
                let p = logdir.path().join("p.tar");
                std::fs::write(&p, "payload").unwrap();
                Payload::File(p)
            }),
            log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
            over: Default::default(),
            exit: None,
            fetched: false,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            stop: None,
            git: None,
            origin_fetches: Default::default(),
            warm: Default::default(),
            progress: None,
        });
        let get = |p: &str| ureq::get(&format!("http://127.0.0.1:{}{p}", feed.port)).call();
        assert_eq!(get("/job/s3cret/payload").unwrap().into_string().unwrap(), "payload");
        assert!(matches!(get("/job/wrong/payload"), Err(ureq::Error::Status(404, _))));
        assert!(matches!(get("/job/s3cre/payload"), Err(ureq::Error::Status(404, _))));
        assert!(matches!(get("/"), Err(ureq::Error::Status(404, _))));
        feed.slots.lock().unwrap().clear();
        assert!(matches!(get("/job/s3cret/payload"), Err(ureq::Error::Status(404, _))));
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn a_box_is_told_its_run_no_longer_wants_it_once_the_run_stops() {
        // mf-b5a: a merge-queue run stops at its first failed job; the boxes of its other jobs ask
        // `alive` every 10 s and stop themselves on a 410.
        let feed = Feed::start(0).unwrap();
        let logdir = tempfile::tempdir().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        feed.slots.lock().unwrap().insert("s3cret".into(), Slot {
            generation: 0,
            current: None,
            name_id: name_id(),
            payload: Arc::new(Payload::File(logdir.path().join("p.tar"))),
            log: Arc::new(Mutex::new(File::create(logdir.path().join("l")).unwrap())),
            over: Default::default(),
            exit: None,
            fetched: false,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            stop: Some(Arc::clone(&stop)),
            git: None,
            origin_fetches: Default::default(),
            warm: Default::default(),
            progress: None,
        });
        let alive = || ureq::get(&format!("http://127.0.0.1:{}/job/s3cret/alive", feed.port)).call();
        assert_eq!(alive().unwrap().status(), 200, "a run that still wants its box");
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(alive(), Err(ureq::Error::Status(410, _))), "a stopped run's box is told to stop");
        // A run that isn't a merge queue's has no stop flag: always alive.
        set_run_stop(None);
        assert!(!run_stopped());
        set_run_stop(Some(Arc::clone(&stop)));
        assert!(run_stopped(), "a job of a stopped run asks for no box");
        set_run_stop(None);
    }

    #[test]
    fn a_warm_key_is_one_wickets_key_prefix_accepts() {
        // mf-b5nw: the prefix mf builds keys under is the one mf.yaml declares, or wicket refuses every box.
        {
            let y: serde_yaml::Value = serde_yaml::from_str(include_str!("../../deploy/wicket/mf.yaml")).unwrap();
            let warm = y["zone"]["warm"].as_sequence().unwrap();
            let entry = warm.iter().find(|w| w["path"].as_str() == Some("/workspace/target")).unwrap();
            assert_eq!(entry["key_prefix"].as_str(), Some(WARM_KEY_PREFIX));
            assert!(warm_key("r", "j", "/workspace/target", None, None).starts_with(WARM_KEY_PREFIX));
        }
        // mf-9yp: wicket refuses the box at start unless the key is under the zone's key_prefix
        // and every '/'-separated segment is non-empty and not '.' or '..' (WarmDir::key_under_prefix).
        // A leading '/' on the path once made "…/tests//workspace/target/…" and stopped all CI.
        for (job, image, tc) in [("ci/test", Some("ci@sha256:ab"), Some("1.90")), ("tests/tests", None, None)] {
            let key = &warm_dirs("microforge", job, image, tc, "refs/heads/main")[0].key;
            assert!(key.starts_with("mf-ci/v2/"), "{key}");
            assert!(key.split('/').all(|s| !s.is_empty() && s != "." && s != ".."), "{key}");
        }
    }

    #[test]
    fn a_job_boxs_warm_directory_is_keyed_per_repo_job_image_and_toolchain_and_main_and_the_queue_alone_publish() {
        // mf-9yp: wicket's zone.warm. A branch reads main's base and discards its writes.
        let on = |git_ref: &str| warm_dirs("wicket", "tests/tests", Some("ci@sha256:ab"), Some("1.90"), git_ref);
        let main = on("refs/heads/main");
        assert_eq!(main, vec![Warm { path: "/workspace/target".into(), key: "mf-ci/v2/wicket/tests/tests/workspace/target/ci@sha256:ab/1.90".into(), publish: true }]);
        // A merge queue candidate publishes too: main keeps the jobs it passed there and never runs them.
        for r in ["refs/mf/queue/7", "refs/mf/queue/1234"] {
            assert_eq!(on(r), main, "{r} publishes main's key");
        }
        for r in ["refs/heads/agent/x", "refs/mf/queue/x", "refs/mf/queue/", "refs/mf/queue/7/x", "refs/mf/queue/7x", "refs/mf/queuex/7", "refs/heads/mf/queue/7", "refs/heads/main2", "refs/heads/main/x", "main", "refs/tags/main"] {
            assert!(!on(r)[0].publish, "{r} never publishes");
            assert_eq!(on(r)[0].key, main[0].key, "one key: {r} starts from main's base");
        }
        let key = |repo, job, image, tc| warm_dirs(repo, job, image, tc, "refs/heads/main")[0].key.clone();
        assert_ne!(main[0].key, key("wicket", "clippy/clippy", Some("ci@sha256:ab"), Some("1.90")), "per job");
        assert_ne!(main[0].key, key("pen", "tests/tests", Some("ci@sha256:ab"), Some("1.90")), "per repo");
        assert_ne!(main[0].key, key("wicket", "tests/tests", Some("ci@sha256:cd"), Some("1.90")), "per image");
        assert_ne!(main[0].key, key("wicket", "tests/tests", Some("ci@sha256:ab"), Some("1.91")), "per toolchain");
        assert_eq!(warm_json(&main), json!([{ "path": "/workspace/target", "key": main[0].key, "publish": true }]));
    }

    #[test]
    fn a_spawn_carries_zone_warm_only_for_a_child_that_has_warm_directories() {
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let plan = || BoxPlan { spawn: None, end: None, fails: false, timeout: false };
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [plan(), plan()]);
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let warm = warm_dirs("r", "j", None, None, "refs/heads/agent/x");
        for (i, w) in [&warm[..], &[][..]].into_iter().enumerate() {
            let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: w, zone: None };
            let dir = job_dir("true");
            let end = run(&r, &feed, &c, dir.path(), &root.path().join(format!("log{i}")), Duration::from_secs(30), None, None).unwrap();
            assert_eq!(end.ended, Ended::Exited(0));
        }
        let a = asks.lock().unwrap();
        assert_eq!(a[0].4, json!([{ "path": "/workspace/target", "key": warm[0].key, "publish": false }]));
        assert!(a[1].4.is_null(), "no warm directories: no zone.warm: {:?}", a[1].4);
        // Each job's log says what it asked for (mf-9yp.2).
        let log = |i: usize| std::fs::read_to_string(root.path().join(format!("log{i}"))).unwrap();
        let (with, without) = (log(0), log(1));
        assert!(with.contains("microforge: warm: asked for /workspace/target (key mf-ci/v2/r/j/workspace/target/") && with.contains("read-only"), "{with}");
        assert!(without.contains("microforge: warm: none asked for"), "{without}");
    }

    #[test]
    fn the_warm_report_says_what_was_asked_what_wicket_refused_and_what_spawn_said() {
        let main = warm_dirs("r", "j", None, None, crate::base::MAIN);
        let r = warm_report(&main, &main, "started run_1");
        assert!(r.contains("asked for /workspace/target (key mf-ci/v2/r/j/workspace/target/default-image/default-toolchain, publishes when the box ends)"), "{r}");
        assert!(!r.contains("spawn's answer"), "spawn said nothing of warm: {r}");
        let branch = warm_dirs("r", "j", None, None, "refs/heads/agent/x");
        assert!(warm_report(&branch, &branch, "").contains("read-only: its writes are discarded"));
        // The fallback of b051875: asked, refused, started without.
        let r = warm_report(&branch, &[], "");
        assert!(r.contains("asked for /workspace/target") && r.contains("wicket refused it") && r.contains("starts cold"), "{r}");
        assert!(warm_report(&[], &[], "").contains("none asked for"));
        let r = warm_report(&main, &main, "run_1 started\nwarm base mounted: 812 MiB, 3h old\nnode ovh");
        assert!(r.ends_with("spawn's answer: warm base mounted: 812 MiB, 3h old"), "{r}");
    }

    #[test]
    fn the_warm_probe_reports_a_directory_at_job_start() {
        let d = tempfile::tempdir().unwrap();
        let full = d.path().join("target");
        std::fs::create_dir_all(full.join("release")).unwrap();
        std::fs::write(full.join("release/a"), vec![b'x'; 4096]).unwrap();
        std::fs::write(full.join("b"), "y").unwrap();
        let empty = d.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let gone = d.path().join("gone");
        let script = warm_probe(&[full.to_str().unwrap(), empty.to_str().unwrap(), gone.to_str().unwrap()]);
        let out = std::process::Command::new("bash").arg("-c").arg(&script).output().unwrap();
        let out = String::from_utf8_lossy(&out.stdout).to_string();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert!(lines[0].starts_with(&format!("microforge: warm: {} at job start: mounted=no, 2 file(s), ", full.display())) && lines[0].ends_with(" KiB"), "{out}");
        assert!(lines[1].contains("mounted=no, 0 file(s)"), "{out}");
        assert_eq!(lines[2], format!("microforge: warm: {} at job start: absent", gone.display()));
        assert_eq!(warm_probe(&[]), "");
        // A path with a quote stays one word.
        assert!(warm_probe(&["/a'b"]).contains(r"'/a'\''b'"));
        // mf-ern9: a path in the box's directory is probed in $MF_BOX, so it reads the box's own
        // directory wherever the box runs, never the machine's /workspace; mf-bjog: its line names
        // the directory as asked for, which is how mf matches the report.
        let boxed = warm_probe(&[WARM_TARGET]);
        assert!(boxed.contains("d=\"$MF_BOX\"/'target' p='/workspace/target'"), "{boxed}");
        let out = std::process::Command::new("bash").arg("-c").arg(&boxed).env("MF_BOX", d.path()).output().unwrap();
        let out = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(out.starts_with("microforge: warm: /workspace/target at job start: mounted=no, 2 file(s), "), "{out}");
    }

    #[test]
    fn a_warm_target_newer_than_the_checkout_still_builds_the_checkout() {
        // mf-hkqy: the checkout is made before the box waits for room; a warm base published
        // meanwhile (built from other code at the same path) has fingerprints newer than the
        // checkout's files, and cargo built nothing (run 8112). warm_fresh_sources' lines, run as
        // run.sh runs them, make cargo build what the checkout holds.
        let d = tempfile::tempdir().unwrap();
        let work = d.path().join("work");
        let target = d.path().join("target");
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::write(work.join("Cargo.toml"), "[package]\nname = \"hkqy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n").unwrap();
        let main_rs = work.join("src/main.rs");
        let cargo = |what: &str| {
            let out = std::process::Command::new("cargo").args([what, "--offline", "--quiet"]).current_dir(&work).env("CARGO_TARGET_DIR", &target).env_remove("RUSTFLAGS").output().unwrap();
            assert!(out.status.success(), "cargo {what}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        // The warm base: another commit's code, built at the checkout's path.
        std::fs::write(&main_rs, "fn main() { println!(\"warm base\"); }\n").unwrap();
        assert_eq!(cargo("run"), "warm base");
        // The checkout, written before that base was built (its files' mtimes are older).
        std::fs::write(&main_rs, "fn main() { println!(\"checkout\"); }\n").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for f in [&main_rs, &work.join("Cargo.toml")] {
            std::fs::File::options().write(true).open(f).unwrap().set_modified(old).unwrap();
        }
        let script = format!("export MF_BOX='{}'\n{}", d.path().display(), warm_fresh_sources());
        let out = std::process::Command::new("bash").arg("-c").arg(&script).output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("touched the checkout's files"), "{out:?}");
        assert_eq!(cargo("run"), "checkout", "the job builds its checkout, not the warm base");
    }

    #[test]
    fn a_refused_offer_fails_with_wickets_answer_and_is_asked_again() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a = asked.clone();
        std::thread::spawn(move || {
            for r in server.incoming_requests() {
                let n = a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (err, text) = if n == 0 { (true, "unknown argument: to") } else { (false, "exposed 0") };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": err, "content": [{ "type": "text", "text": text }] } });
                r.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        let feed = Feed::start(0).unwrap();
        let e = format!("{:#}", feed.offer_to_children(&gw).unwrap_err());
        assert!(e.contains("unknown argument: to") && e.contains("child boxes"), "{e}");
        feed.offer_to_children(&gw).unwrap();
        feed.offer_to_children(&gw).unwrap();
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2, "asked again after a refusal, then not again");
    }

    #[test]
    fn a_real_run_finished_is_filed_by_its_sender_run_and_found_by_sender_name() {
        let run = test_run_id();
        let m = serde_json::json!({
            "message_id": "m-test-real",
            "kind": "run_finished",
            "from": { "agent": "mf-ci-named", "run": run },
            "body": { "status": "failed (exit status: 7)", "cause": null, "output_tail": "run_notthis", "node": "local" }
        })
        .to_string();
        file_ended(&m);
        let (got_run, got) = take_ended_named("mf-ci-named").expect("found by the sender name wicket gives");
        assert_eq!(got_run, run);
        assert_eq!(super::message_verdict(&got), Some(7));
        assert_eq!(ended_message(&run), None, "taken once, not left behind for the same run");
    }

    #[test]
    fn a_childs_end_reaches_its_own_job_whoever_reads_it() {
        file_ended(r#"{"kind":"run_finished","from":{"run":"run_01aaa"},"status":"failed"}"#);
        assert_eq!(ended_message("run_01bbb"), None);
        assert!(ended_message("run_01aaa").unwrap().contains("failed"));
        assert_eq!(ended_message("run_01aaa"), None, "taken once");
    }

    #[test]
    fn a_full_ended_map_evicts_the_oldest_entry_not_every_pending_end() {
        // mf-ni4 review: filling the bound must not clear live job ends that are about to be read.
        let mut ended = EndedMap { entries: HashMap::new(), next: 0 };
        for i in 0..=ENDED_MAX + 1 {
            insert_ended(&mut ended, format!("run_{i:05}"), "ended");
        }
        assert_eq!(ended.entries.len(), ENDED_MAX, "kept bounded");
        assert!(ended.entries.contains_key(&format!("run_{:05}", ENDED_MAX + 1)), "newest kept");
        assert!(ended.entries.contains_key(&format!("run_{:05}", ENDED_MAX - 5)), "recent pending end kept");
        assert!(!ended.entries.contains_key("run_00000"), "oldest evicted");
        assert!(!ended.entries.contains_key("run_00001"), "in insertion order");
    }

    #[test]
    fn only_the_job_boxs_payload_marks_when_the_job_started_running() {
        // mf-og6: a job's fetch box fetches its payload before its job box does, under the same
        // job thread. Only the job box's fetch starts the job's running time; the fetch box and
        // the wait for room are waiting.
        let (repo, run_no, job) = ("mf-og6-box", 99001, "ci/test");
        let feed = Feed::start(0).unwrap();
        let logs = tempfile::tempdir().unwrap();
        let fetch_log = logs.path().join("fetch.log");
        let fetch_dir = job_dir("true");
        let fetch_children = tempfile::tempdir().unwrap();
        let (fetch_gw, _) = mock_gateway(&feed, fetch_children.path().to_path_buf(), true);
        let r = SpawnRunner { gateway: fetch_gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let fetch = Child { name: "mf-ci-test-fetch", image: None, memory: "1g", cpus: 1, reach: &[], job_box: false, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        with_current_job(repo, run_no, job, || {
            run(&r, &feed, &fetch, fetch_dir.path(), &fetch_log, Duration::from_secs(20), None, None).unwrap()
        });
        assert!(running_since(repo, run_no).is_none(), "the fetch box's payload is not the job running");
        let text = std::fs::read_to_string(&fetch_log).unwrap();
        assert!(text.contains("fetch box waiting for room since") && text.contains("got room for its fetch box at") && text.contains("fetch box fetched its payload at"), "{text}");
        assert!(!text.contains("job box"), "a fetch box logs as a fetch box: {text}");

        // The job box, in the same job thread, is what starts it.
        let job_log = logs.path().join("job.log");
        let job_boxdir = job_dir("true");
        let job_children = tempfile::tempdir().unwrap();
        let (job_gw, _) = mock_gateway(&feed, job_children.path().to_path_buf(), true);
        let r = SpawnRunner { gateway: job_gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        let child = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        with_current_job(repo, run_no, job, || {
            run(&r, &feed, &child, job_boxdir.path(), &job_log, Duration::from_secs(20), None, None).unwrap()
        });
        assert!(running_since(repo, run_no).is_some(), "the job box's payload starts the job's running time");
        let text = std::fs::read_to_string(&job_log).unwrap();
        assert!(text.contains("job box waiting for room since") && text.contains("got room for its job box at") && text.contains("job box fetched its payload at"), "{text}");
        box_started_forget_for_test(repo, run_no, job);
    }

    #[test]
    fn children_says_which_boxes_still_run() {
        // wicket's answer as JSON, in either the list or the `children` member, and the older
        // line form: only a run that is running and not ended is one mf can adopt.
        let m = parse_children(r#"[{"run":"run_01a","state":"running"},{"run":"run_01b","state":"ended","detail":"exit status: 0"},{"run":"run_01c","state":"running","ended_at":5}]"#);
        assert_eq!((m.get("run_01a"), m.get("run_01b"), m.get("run_01c")), (Some(&true), Some(&false), Some(&false)));
        let m = parse_children(r#"{"children":[{"run_id":"run_02a","status":"running"}]}"#);
        assert_eq!(m.get("run_02a"), Some(&true));
        let m = parse_children("run_03a: running\nrun_03b: ended with exit 0");
        assert_eq!((m.get("run_03a"), m.get("run_03b")), (Some(&true), Some(&false)));
    }

    #[test]
    fn childrens_answer_as_wicket_gives_it_today_reads_through_the_gateway() {
        // mf-eanc: the answer mf relies on to adopt boxes across a restart, as wicket's gateway
        // sends it (2026-12-21): a JSON-RPC result whose text is `{"children": [...]}`, every
        // field present, nulls included. tools/list's names, and an unknown tool told apart.
        let today = r#"{"children":[{"run":"run_01live","name":"mf-ci-a","kind":"program","state":"running","exit":null,"meta":null,"started_at":1797894346,"ended_at":null,"adopted_from":null,"survive_parent":{"grace":"1h"}},{"run":"run_01done","name":"mf-ci-b","kind":"program","state":"succeeded","exit":"{\"status\":\"succeeded\",\"cause\":null,\"note\":null,\"seconds\":12,\"model_requests\":0,\"input_tokens\":0,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0,\"input_tokens_total\":0,\"output_tokens\":0,\"model_spent\":{\"requests\":0,\"input_tokens\":0,\"output_tokens\":0},\"pending_requests\":[]}","meta":null,"started_at":1797894000,"ended_at":1797894300,"adopted_from":null,"survive_parent":{"grace":"1h"}}]}"#;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let result = match (v["method"].as_str().unwrap(), v["params"]["name"].as_str()) {
                    ("tools/call", Some("children")) => json!({ "content": [{ "type": "text", "text": today }] }),
                    ("tools/call", Some(other)) => json!({ "isError": true, "content": [{ "type": "text", "text": format!("unknown tool {other}") }] }),
                    ("tools/list", _) => json!({ "tools": [{ "name": "spawn", "inputSchema": {} }, { "name": "children", "inputSchema": {} }] }),
                    other => panic!("unexpected {other:?}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": result });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        let m = parse_children(&call(&gw, "children", json!({}), Duration::from_secs(5)).unwrap());
        assert_eq!((m.get("run_01live"), m.get("run_01done")), (Some(&true), Some(&false)), "{m:?}");
        assert_eq!(tools(&gw, Duration::from_secs(5)).unwrap(), ["spawn", "children"]);
        let e = call(&gw, "childs", json!({}), Duration::from_secs(5)).unwrap_err();
        assert!(unknown_tool(&e), "{e:#}");
        assert!(!unknown_tool(&anyhow::anyhow!("gateway children: the control host is unreachable")));
    }

    #[test]
    fn run_ids_are_read_from_spawns_answer() {
        assert_eq!(first_run_id("started program mf-ci-x: run run_01m8abc, zone z").as_deref(), Some("run_01m8abc"));
        assert_eq!(first_run_id("no id"), None);
    }
    /// A gateway whose children never run: `spawn` answers with a run id (and
    /// `first_spawn` for the first one), `await_message` with `message(i, run)` for the i'th and
    /// latest spawn or nothing. Its run ids are its own, as a test's box end must not reach
    /// another test's job (mf-j9m).
    fn idle_gateway(first_spawn: Option<&'static str>, message: fn(usize, &str) -> Option<String>) -> (String, Arc<std::sync::atomic::AtomicUsize>, String) {
        let run = test_run_id();
        let base = run.clone();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = spawns.clone();
        std::thread::spawn(move || {
            let mut last = (0, String::new());
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let (err, text) = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        last = (i, format!("{run}i{i}"));
                        match (i, first_spawn) {
                            (0, Some(t)) => (true, t.to_string()),
                            _ => (false, format!("started {}", last.1)),
                        }
                    }
                    "stop_child" => (false, "stopping".to_string()),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(100));
                        (false, message(last.0, &last.1).unwrap_or_else(|| "no message".into()))
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": err, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (gw, spawns, base)
    }

    fn go_idle_result(gw: String, start_timeout: Duration, timeout: Duration) -> (Result<BoxEnd>, String, Duration) {
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("true");
        let logdir = tempfile::tempdir().unwrap();
        let logp = logdir.path().join("log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout, fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let t0 = Instant::now();
        let ended = run(&r, &feed, &c, boxdir.path(), &logp, timeout, None, None);
        (ended, std::fs::read_to_string(&logp).unwrap(), t0.elapsed())
    }

    #[test]
    fn a_box_wicket_holds_for_room_past_the_start_timeout_goes_back_in_line_when_it_is_refused() {
        // mf-kqun: wicket refused a box for room ten minutes after its spawn, longer than the start
        // timeout; mf had ended the job as "never fetched its payload" and dropped the branch.
        // The start timeout is 1 s here; wicket's refusal (refused_for_room) comes 2 s after the spawn.
        static AWAITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (gw, spawns, _) = idle_gateway(None, |i, run| {
            let n = if i == 0 { AWAITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) } else { 0 };
            (i == 0 && n >= 20).then(|| format!(r#"{{"kind":"run_finished","run":"{run}","status":"failed","cause":"its box didn't start: node local could not start the box","refused_for_room":true}}"#))
        });
        let (ended, log, _) = go_idle_result(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "put back in line: asked for a box again; ended {ended:?}\n{log}");
        assert!(log.contains("may be held for room"), "the log says the start timeout passed with wicket silent: {log}");
        assert!(log.contains("no room on the node for the job's box yet"), "the refusal went the no-room way: {log}");
        if let Ok(e) = &ended {
            // Only the later boxes, which wicket never answers, run out their cap hits.
            assert!(!matches!(&e.ended, Ended::Box(w) if w.contains("never fetched") && !w.contains("twice with no word")), "no dropped branch for a refusal for room: {e:?}");
        }
    }

    #[test]
    fn a_box_that_never_fetches_and_that_wicket_never_ends_goes_back_in_line_at_the_wait_cap() {
        // mf-kqun: no start signal exists, so the wait for wicket's word is capped (START_WAIT_FACTOR
        // start timeouts of its spawn); then the job goes back in line, with a line saying why.
        let (gw, spawns, _) = idle_gateway(None, |_, _| None);
        let (ended, log, took) = go_idle_result(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(took >= Duration::from_secs(6), "waited the cap, not the start timeout: {took:?}");
        assert!(log.contains("may be held for room") && log.contains("no room on the node"), "{log}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "asked for a box again; ended {ended:?}");
        if let Ok(e) = &ended {
            assert!(!matches!(&e.ended, Ended::Box(w) if w.contains("never fetched its payload within 1s")), "{e:?}");
        }
    }

    #[test]
    fn a_refusal_is_the_cap_a_transient_one_or_no_room() {
        use crate::ci_line::Refusal;
        assert_eq!(refusal_kind("this box's parent may start at most 8 boxes at a time"), Refusal::Cap);
        for t in [
            "the ledger is busy: try again",
            "the control host is unreachable. Retry in a minute",
            "the room that would take this box is held for 2 waiting wake(s): ask again once they have started",
        ] {
            assert_eq!(refusal_kind(t), Refusal::Transient, "{t}");
            assert!(no_room(t), "{t}: it is asked about again, not an error");
        }
        assert_eq!(refusal_kind("no room on this node for 7g"), Refusal::NoRoom);
        assert_eq!(refusal_kind("no node of this tenant may take this box now"), Refusal::NoRoom);
    }

    #[test]
    fn no_room_on_the_node_asks_again_instead_of_failing() {
        // The first box's run ends at once for want of room; the second is refused at spawn; the third starts (and never fetches).
        let (gw, spawns, _) = idle_gateway(None, |i, run| {
            (i == 0).then(|| format!(r#"{{"kind":"run_finished","run":"{run}","status":"failed","cause":"its box didn't start: no room on this node for the box: memory"}}"#))
        });
        let (ended, log, _) = go_idle_result(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(log.contains("no room on the node for the job's box yet"), "{log}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "asked for a box again: {ended:?}");

        let (gw, spawns, _) = idle_gateway(Some("no room on this node for the box: memory: its limit is 8192 MiB"), |_, _| None);
        let (_, log, _) = go_idle_result(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(log.contains("no room on the node"), "{log}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "a refusal at spawn is asked again too");

        // All of this box's child slots taken: asked again too, as one frees when a child ends.
        let (gw, spawns, _) = idle_gateway(Some("not started: this box may start at most 4 boxes (theirs included), and has used 4"), |_, _| None);
        let (_, log, _) = go_idle_result(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(log.contains("no room on the node"), "{log}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "a full set of child slots is asked again");
    }

    #[test]
    fn a_wait_for_room_is_one_line_per_reason_and_says_how_long_it_was() {
        // mf-7n5: wicket refused the box for want of room every 30 s, and each refusal was a line
        // in the job's log. Now the phase is one line carrying the reason, said again only when the
        // reason changes (a node's free memory, a revoked node) or ten minutes pass; the line that
        // says it got room says how long it waited.
        let gateway = |run: String, refusals: Vec<&'static str>| {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
            let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let n = spawns.clone();
            std::thread::spawn(move || {
                for mut req in server.incoming_requests() {
                    let mut body = String::new();
                    std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                    let v: Value = serde_json::from_str(&body).unwrap();
                    let (err, text) = match v["params"]["name"].as_str().unwrap() {
                        "spawn" => {
                            let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            match refusals.get(i) {
                                Some(why) => (true, format!("error: {why}")),
                                None => (false, format!("started {run}i{i}")),
                            }
                        }
                        "await_message" => {
                            std::thread::sleep(Duration::from_millis(100));
                            (false, "no message".to_string())
                        }
                        other => panic!("unexpected tool {other}"),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": err, "content": [{ "type": "text", "text": text }] } });
                    req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                }
            });
            (gw, spawns)
        };
        // The reason changing says a second line, with each refusal's own detail.
        let (gw, spawns) = gateway(test_run_id(), vec!["no room on this node wicket-n2 for a 1g box: 2 GB free", "no room on this node wicket-n3 for a 1g box: the build nodes were revoked"]);
        let (_, log, _) = go_idle_result(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 3, "the test needs two refusals before room");
        assert_eq!(log.lines().filter(|l| l.contains("no room on the node for the job's box yet") && l.contains("gateway spawn")).count(), 2, "one line per reason, not one per refusal: {log}");
        assert!(log.contains("2 GB free") && log.contains("the build nodes were revoked"), "each refusal's detail is visible: {log}");
        assert!(log.contains("got room for its job box at ") && log.contains("after waiting "), "the line that says it got room says how long it waited: {log}");
        // The same refusal again is not a new line.
        let same = "no room on this node wicket-n2 for a 1g box: 2 GB free";
        let (gw, spawns) = gateway(test_run_id(), vec![same, same, same]);
        let (_, log, _) = go_idle_result(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 4, "the test needs three refusals before room");
        assert_eq!(log.lines().filter(|l| l.contains("no room on the node for the job's box yet") && l.contains("gateway spawn")).count(), 1, "one line while the reason is unchanged: {log}");
        assert!(log.contains("2 GB free"), "the unchanged reason is still visible: {log}");
    }

    #[test]
    fn no_room_is_seen_however_long_the_end_message() {
        // As wicket sends it: the cause after a long "from" block.
        let (gw, spawns, _) = idle_gateway(None, |i, run| {
            (i == 0).then(|| {
                let pad = "x".repeat(900);
                format!(r#"{{"message_id":"m-1","kind":"run_finished","from":{{"agent":"mf-ci-ci-rust","run":"{run}","pad":"{pad}"}},"status":"failed","cause":"its box didn't start: no room on this node for the box: memory"}}"#)
            })
        });
        let (_, log, _) = go_idle_result(gw, Duration::from_secs(1), Duration::from_secs(600));
        assert!(log.contains("no room on the node for the job's box yet"), "{log}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "asked for a box again");
    }

    #[test]
    fn the_schedulers_refusal_is_no_room_too() {
        // As wicket answers a spawn with {"any": true} when no node may take the box (run 1307).
        assert!(no_room("starting the job's box: gateway spawn: not started: no node of this tenant may take this box now: local (5.0 vCPU, 6477 MiB free), ovh (no label ci (wanted ci=true))"));
        assert!(!no_room("starting the job's box: gateway spawn: not started: image not allowed"));
        assert!(no_room("starting the job's box: gateway spawn: not started: the ledger is busy: another wicket process (wicketd, the console, the reconciler or a run) held its write lock for longer than this one waits (5 s); try again (sqlite: database is locked)"), "wicket's busy ledger is asked again, not a failure");
        assert!(no_room("starting the job's box: gateway spawn: the control host is unreachable (the control host is unreachable): this needs it. Retry this call in a minute; if it was a wait (await_grant, await_message), call it again."), "wicket's unreachable control host is asked again, not a failure (run 4384)");
    }

    #[test]
    fn no_room_when_the_room_is_held_for_waiting_wakes() {
        // As wicket refused run 4650's box: the room is held for wakes that asked first, and
        // asks again once they have started.
        let refusal = "starting the job's box: gateway spawn: not started: the room that would take this box is held for 2 waiting wake(s) that asked for it first (...): ask again once they have started";
        assert!(no_room(refusal), "wicket's room held for waiting wakes is no room, not a job failure: {refusal}");
    }

    #[test]
    fn no_room_takes_none_of_the_jobs_time_and_too_long_a_wait_is_not_run_not_a_failure() {
        // mf-1t0: a 1 s job whose node never has room keeps asking (its time starts with its box),
        // and past the room wait (10 s in tests; 2 s was too short for a busy CI box, run 2308) it ends as an error, never as the job failing.
        let (gw, spawns, _) = idle_gateway(None, |_, run| {
            Some(format!(r#"{{"kind":"run_finished","run":"{run}","status":"failed","cause":"no room on this node for the box"}}"#))
        });
        let feed = Feed::start(0).unwrap();
        let boxdir = job_dir("true");
        let logdir = tempfile::tempdir().unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(200), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        // A size of its own: jobs of one size queue for room together, and other tests use 1g/1.
        let c = Child { name: "mf-ci-test", image: None, memory: "999m", cpus: 9, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let e = run(&r, &feed, &c, boxdir.path(), &logdir.path().join("log"), Duration::from_secs(1), None, None).unwrap_err();
        assert!(format!("{e:#}").contains("not run: no node had room"), "{e:#}");
        assert!(spawns.load(std::sync::atomic::Ordering::SeqCst) >= 2, "it asked again past its own 1 s timeout");
    }

    /// What one spawn of a test's gateway does: the node its answer names (None: an older
    /// wicket, naming none), the node its run_finished names, and whether its box ends without
    /// posting a status (an infrastructure failure, mf-30k).
    type BoxAsk = (Vec<String>, Vec<String>, Vec<String>, Option<String>, Value, Option<f64>, Value);

    #[derive(Clone, Copy)]
    pub(crate) struct BoxPlan {
        pub(crate) spawn: Option<&'static str>,
        pub(crate) end: Option<&'static str>,
        pub(crate) fails: bool,
        /// A failing box's end says wicket stopped it at its time limit.
        pub(crate) timeout: bool,
    }

    /// A gateway for the boxes one run starts: each spawn runs the bootstrap here, in a directory
    /// of its own, as its plan says. Every spawn's `avoid` and `only` are kept, so a test sees
    /// what mf asked for.
    pub(crate) fn box_gateway<const N: usize>(feed: &Feed, base: std::path::PathBuf, plans: [BoxPlan; N]) -> (String, Arc<Mutex<Vec<BoxAsk>>>) {
        box_gateway_refusing(feed, base, plans, None)
    }

    /// `box_gateway`, with its first spawn refused with `refusal` (mf-a0a's reserve fallback test).
    fn box_gateway_refusing<const N: usize>(feed: &Feed, base: std::path::PathBuf, plans: [BoxPlan; N], refusal: Option<&'static str>) -> (String, Arc<Mutex<Vec<BoxAsk>>>) {
        let mut refusal = refusal;
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let asks: Arc<Mutex<Vec<BoxAsk>>> = Arc::new(Mutex::new(vec![]));
        let a = asks.clone();
        let run_base = test_run_id();
        std::thread::spawn(move || {
            let (mut i, mut last, mut done) = (0usize, String::new(), Arc::new(AtomicBool::new(false)));
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let args = &v["params"]["arguments"];
                        let names = |k: &str| -> Vec<String> { args[k].as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(str::to_string).collect() };
                        a.lock().unwrap().push((names("avoid"), names("only"), names("prefer"), args["zone"]["limits"]["memory_reserve"].as_str().map(str::to_string), args["zone"]["warm"].clone(), args["zone"]["limits"]["cpus_reserve"].as_f64(), args["zone"]["reach"].clone()));
                        if let Some(why) = refusal.take() {
                            let text = format!("error: {why}");
                            let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": true, "content": [{ "type": "text", "text": text }] } });
                            req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
                            continue;
                        }
                        let run = format!("{run_base}b{i}");
                        last = run.clone();
                        let cmd: Vec<String> = args["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        let mut boot = BOOT.to_string();
                        if plans[i].fails {
                            let silent = boot.replace("curl -sSf --max-time 5 --noproxy '*' --data \"$code\" \"$u/exit\" >/dev/null", "true");
                            assert_ne!(silent, boot, "the status post is what a failing box leaves out");
                            boot = silent;
                        }
                        let mut argv = cmd[3..].to_vec();
                        let dir = base.join(format!("box{i}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        argv[4] = dir.display().to_string();
                        let mut child = Command::new("bash").arg("-c").arg(boot).args(&argv).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                        let d = Arc::new(AtomicBool::new(false));
                        let d2 = d.clone();
                        std::thread::spawn(move || {
                            child.wait().unwrap();
                            d2.store(true, Ordering::SeqCst);
                        });
                        done = d;
                        let on = plans[i].spawn.map(|n| format!(" on node {n}")).unwrap_or_default();
                        i += 1;
                        format!("started {run}{on}")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(300));
                        let at = i.saturating_sub(1);
                        if plans[at].fails && done.load(Ordering::SeqCst) {
                            let node = plans[at].end.map(|n| format!(",\"node\":\"{n}\"")).unwrap_or_default();
                            let (status, cause) = if plans[at].timeout { ("timeout", "stopped by wicket: past its timeout") } else { ("failed", "its box didn't start: node lost") };
                            format!(r#"{{"kind":"run_finished","run":"{last}"{node},"status":"{status}","cause":"{cause}"}}"#)
                        } else {
                            "no message".into()
                        }
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), asks)
    }

    #[test]
    fn a_spawn_call_that_times_out_reading_its_answer_is_a_box_that_never_started() {
        // mf-gdya (Oval, runs 9329 and 9333): wicket's gateway took the spawn and never answered
        // ("timed out reading response"). No box ran, so it is infra, not-started: the queue runs
        // it again and never searches or drops for it.
        let feed = Feed::start(0).unwrap();
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let spawns = Arc::new(Mutex::new(0u32));
        let s2 = spawns.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let answer = |text: String| tiny_http::Response::from_string(json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } }).to_string());
                let text = match v["params"]["name"].as_str().unwrap_or_default() {
                    "spawn" => {
                        *s2.lock().unwrap() += 1;
                        // Held past mf's wait, then answered too late.
                        std::thread::spawn(move || {
                            std::thread::sleep(SPAWN_CALL_TIMEOUT + Duration::from_secs(5));
                            req.respond(answer("started run_late".into())).ok();
                        });
                        continue;
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    _ => "no message".into(),
                };
                req.respond(answer(text)).ok();
            }
        });
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let r = SpawnRunner { gateway: format!("http://127.0.0.1:{port}/mcp"), feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let dir = job_dir("true");
        let log = base.path().join("job.log");
        let e = run_retrying(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None, root.path(), |e, _| job_infrastructure(e)).unwrap_err();
        let said = format!("{e:#}");
        assert!(said.starts_with("starting the job's box: gateway spawn") && said.contains("timed out"), "{said}");
        assert_eq!(job_infra(&e), Some("not-started"), "{said}");
        assert_eq!(*spawns.lock().unwrap(), 1, "asked once");
    }

    /// What a silent gateway's `children` says of the boxes it spawned (mf-pxkb).
    #[derive(Clone, Copy)]
    pub(crate) enum Children {
        /// Each ended, failed, with this cause.
        Ended(&'static str),
        /// `children` errors: wicket can't be asked.
        Down,
        /// The first box ended at once refused for room (wicket's `refused_for_room`, as run
        /// 10458's ci/checks box: "no room: CPU" the second it was started), every later one
        /// ended failed with this cause (mf-hg1.2).
        RefusedForRoom(&'static str),
        /// Each still running, never having fetched its payload (a live box, slow to start).
        Running,
    }

    /// A gateway whose spawned boxes never run and whose end no message ever says (mf-pxkb): only its
    /// `children` answer says what became of them. Returns its URL and how many spawns it took.
    pub(crate) fn silent_gateway(feed: &Feed, children: Children) -> (String, Arc<Mutex<Vec<String>>>) {
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let runs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let r2 = runs.clone();
        let base = test_run_id();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let (text, error) = match v["params"]["name"].as_str().unwrap_or_default() {
                    "spawn" => {
                        let mut g = r2.lock().unwrap();
                        let run = format!("{base}s{}", g.len());
                        g.push(run.clone());
                        (format!("started {run} on node n1"), false)
                    }
                    "connect" => (format!("linked: parent at 127.0.0.1:{feed_port}"), false),
                    "expose" => (format!("exposed {}", v["params"]["arguments"]["port"]), false),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(300));
                        ("no message".into(), false)
                    }
                    "children" => match children {
                        Children::Ended(cause) => {
                            let list: Vec<Value> = r2.lock().unwrap().iter().map(|r| json!({ "run": r, "state": "failed", "status": "failed", "cause": cause, "node": "n1", "ended_at": "2026-12-23T17:00:00Z" })).collect();
                            (json!({ "children": list }).to_string(), false)
                        }
                        Children::Down => ("gateway children: the control host is away".into(), true),
                        Children::RefusedForRoom(cause) => {
                            let list: Vec<Value> = r2.lock().unwrap().iter().enumerate().map(|(i, r)| match i {
                                0 => json!({ "run": r, "state": "failed", "status": "failed", "cause": "no room on this node for the box: CPU", "refused_for_room": true, "node": "n1", "ended_at": "2026-12-23T17:00:00Z" }),
                                _ => json!({ "run": r, "state": "failed", "status": "failed", "cause": cause, "node": "n1", "ended_at": "2026-12-23T17:00:01Z" }),
                            }).collect();
                            (json!({ "children": list }).to_string(), false)
                        }
                        Children::Running => {
                            let list: Vec<Value> = r2.lock().unwrap().iter().map(|r| json!({ "run": r, "state": "running", "status": "running", "node": "n1" })).collect();
                            (json!({ "children": list }).to_string(), false)
                        }
                    },
                    _ => ("ok".into(), false),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": error, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), runs)
    }

    /// Runs one job's box (and its retry) through `gw` as a job of run 7's ci/test, recording its
    /// start attempts under `root`. Its end, and how long it took.
    fn run_silent(gw: &str, feed: &Feed, root: &Path, start_timeout: Duration) -> (Result<BoxEnd>, Duration) {
        let r = SpawnRunner { gateway: gw.to_string(), feed_port: feed.port, start_timeout, fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let dir = job_dir("true");
        let log = root.join("job.log");
        let t = Instant::now();
        let end = with_box_job(root, "r", "refs/heads/agent/x", "abc", 7, 1, "ci/test", || run_retrying(&r, feed, &c, dir.path(), &log, Duration::from_secs(600), None, None, root, |e, _| job_infrastructure(e)));
        (end, t.elapsed())
    }

    #[test]
    fn a_box_wicket_ended_before_it_fetched_its_payload_is_known_from_wickets_state_in_seconds() {
        // mf-pxkb (Oval, 23 Dec): wicket ended boxes it couldn't start in 120 s (its warm copy on
        // a busy disk) within 2 to 3 minutes, and mf, no run_finished reaching it, waited up to
        // 1800 s. Asked for its runs' state, wicket says the run ended: the job ends at once as
        // never started (infra not-started: run again, never dropped), each start recorded.
        let feed = Feed::start(0).unwrap();
        let (gw, runs) = silent_gateway(&feed, Children::Ended("did not start the box within 120 s"));
        set_test_probe(&gw, Duration::from_secs(1), Duration::from_secs(1));
        let root = tempfile::tempdir().unwrap();
        // A start wait of 10 min, as in production: only wicket's state can end it sooner.
        let (end, took) = run_silent(&gw, &feed, root.path(), Duration::from_secs(600));
        let e = end.unwrap_err();
        assert!(took < Duration::from_secs(60), "known from wicket's state, not the start wait: {took:?}");
        assert_eq!(job_infra(&e), Some("not-started"), "{e:#}");
        let said = format!("{e:#}");
        assert!(said.contains("before it fetched its payload") && said.contains("did not start the box within 120 s"), "{said}");
        assert_eq!(runs.lock().unwrap().len(), 2, "one retry on another node, then the error");
        let c = crate::store::open(root.path()).unwrap();
        let a = crate::store::start_attempts(&c, "r", 7, "ci/test").unwrap();
        assert_eq!(a.len(), 2, "{a:?}");
        for (i, x) in a.iter().enumerate() {
            assert_eq!((x.seq, x.came_to.as_str(), x.learned.as_str(), x.fetched), (i as i64 + 1, "ended", "state", false), "{x:?}");
            assert_eq!((x.status.as_deref(), x.cause.as_deref(), x.node.as_deref()), (Some("failed"), Some("did not start the box within 120 s"), Some("n1")), "{x:?}");
            assert_eq!(x.box_run.as_deref(), Some(runs.lock().unwrap()[i].as_str()));
        }
    }

    #[test]
    fn a_box_refused_at_start_for_cpu_is_never_started_the_same_way() {
        // mf-pxkb (Footprint's runs 9285, 9302, 9307): the CPU reserved for the box was gone when
        // it came to start. Not a refusal for room at spawn: wicket's state says it failed.
        let feed = Feed::start(0).unwrap();
        let (gw, _) = silent_gateway(&feed, Children::Ended("refused at start: its cpus reservation is no longer free on n1"));
        set_test_probe(&gw, Duration::from_secs(1), Duration::from_secs(1));
        let root = tempfile::tempdir().unwrap();
        let (end, took) = run_silent(&gw, &feed, root.path(), Duration::from_secs(600));
        let e = end.unwrap_err();
        assert!(took < Duration::from_secs(60), "{took:?}");
        assert_eq!(job_infra(&e), Some("not-started"), "{e:#}");
        assert!(format!("{e:#}").contains("cpus reservation"), "{e:#}");
    }

    #[test]
    fn the_state_probe_starts_within_a_minute_not_at_wichets_120s_start_limit() {
        // mf-hg1.2: undoing PROBE_AFTER back to 120 s made no existing test fail, because each
        // test drives its own probe times. Pin the production delay without waiting a minute.
        assert!(PROBE_AFTER <= Duration::from_secs(60), "PROBE_AFTER is {PROBE_AFTER:?}, not within the minute wicket loses end notices in");
    }

    #[test]
    fn a_box_wickets_state_says_was_refused_for_room_keeps_its_place_and_is_asked_for_again() {
        // mf-hg1.2 (run 10458, ci/checks): wicket refused the box for room a second after it
        // answered the spawn, and its run_finished never reached mf (wicket's wk-pbo1d). Asked for
        // its runs' state, wicket says it ended with `refused_for_room`: that is a refusal for room,
        // as its message would be, not an infrastructure end, so the job keeps its place and asks
        // again at once; the next box's end (here a plain failure) is the infrastructure's.
        let feed = Feed::start(0).unwrap();
        let (gw, runs) = silent_gateway(&feed, Children::RefusedForRoom("did not start the box within 120 s"));
        set_test_probe(&gw, Duration::from_secs(1), Duration::from_secs(1));
        let root = tempfile::tempdir().unwrap();
        let (end, took) = run_silent(&gw, &feed, root.path(), Duration::from_secs(600));
        let e = end.unwrap_err();
        assert!(took < Duration::from_secs(60), "known from wicket's state, not the start wait: {took:?}");
        assert_eq!(job_infra(&e), Some("not-started"), "{e:#}");
        let c = crate::store::open(root.path()).unwrap();
        let a = crate::store::start_attempts(&c, "r", 7, "ci/test").unwrap();
        let brief: Vec<(&str, &str)> = a.iter().map(|x| (x.came_to.as_str(), x.learned.as_str())).collect();
        assert_eq!(brief.first(), Some(&("no-room", "state")), "the first box: a refusal for room, learned from wicket's state: {a:#?}");
        assert!(brief[1..].iter().all(|b| *b == ("ended", "state")), "the later ones: ended, the infrastructure's: {a:#?}");
        assert_eq!(runs.lock().unwrap().len(), 3, "a refusal for room spends no retry: the room box, then one and its retry");
    }

    #[test]
    fn a_live_box_that_hasnt_fetched_its_payload_is_left_to_its_start_wait() {
        // mf-hg1.2: wicket's state says the box still runs (slow to start, or held for room):
        // asking changes nothing, and it ends by mf's own start wait, as with no answer at all.
        let feed = Feed::start(0).unwrap();
        let (gw, _) = silent_gateway(&feed, Children::Running);
        set_test_probe(&gw, Duration::from_millis(500), Duration::from_millis(500));
        let root = tempfile::tempdir().unwrap();
        let (end, took) = run_silent(&gw, &feed, root.path(), Duration::from_secs(1));
        let cap = Duration::from_secs(START_WAIT_FACTOR as u64);
        assert!(took >= cap, "not ended sooner than its start wait: {took:?}");
        let said = match &end {
            Ok(b) => format!("{:?}", b.ended),
            Err(e) => format!("{e:#}"),
        };
        assert!(said.contains("never fetched its payload"), "mf's own start wait ended it: {said}");
        let c = crate::store::open(root.path()).unwrap();
        let a = crate::store::start_attempts(&c, "r", 7, "ci/test").unwrap();
        assert!(!a.is_empty() && a.iter().all(|x| x.learned == "wait" && !x.fetched), "never from wicket's state: {a:?}");
    }

    #[test]
    fn a_state_lookup_wicket_doesnt_answer_leaves_the_start_wait_as_it_was() {
        // mf-pxkb: with wicket's state out of reach, a box that never fetched its payload still
        // ends by mf's own start wait (here 1 s, so 6 s a box), as before.
        let feed = Feed::start(0).unwrap();
        let (gw, _) = silent_gateway(&feed, Children::Down);
        set_test_probe(&gw, Duration::from_millis(500), Duration::from_millis(500));
        let root = tempfile::tempdir().unwrap();
        let (end, took) = run_silent(&gw, &feed, root.path(), Duration::from_secs(1));
        let cap = Duration::from_secs(START_WAIT_FACTOR as u64);
        assert!(took >= cap, "not ended sooner than its start wait: {took:?}");
        let said = match &end {
            Ok(b) => format!("{:?}", b.ended),
            Err(e) => format!("{e:#}"),
        };
        assert!(said.contains("never fetched its payload"), "{said}");
        let c = crate::store::open(root.path()).unwrap();
        let a = crate::store::start_attempts(&c, "r", 7, "ci/test").unwrap();
        assert!(!a.is_empty() && a.iter().all(|x| x.learned == "wait" && !x.fetched), "{a:?}");
    }

    #[test]
    fn a_jobs_start_attempts_are_kept_across_a_refusal_for_room_a_start_timeout_and_a_start_and_shown() {
        // mf-pg06.17 (Alex: "why has this job not started?"): its first spawn is refused for room
        // (which resource, how much asked, how much free), its second box wicket ends before it
        // fetches its payload (its 120 s start limit), its third runs. Each is a start attempt,
        // shown with the job by the API (`mf ci status --json`, the run page) and in words.
        let feed = Feed::start(0).unwrap();
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let silent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let (s2, base) = (silent.clone(), test_run_id());
        let boxes = tempfile::tempdir().unwrap();
        let bdir = boxes.path().to_path_buf();
        std::thread::spawn(move || {
            let mut i = 0;
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let (error, text) = match v["params"]["name"].as_str().unwrap_or_default() {
                    "spawn" => {
                        i += 1;
                        let run = format!("{base}p{i}");
                        match i {
                            1 => (true, "error: no room on this node for the box: CPU: it asks for 3.0 vCPU, and 0.2 of the node's 16.0 are free (15.8 given to running and starting boxes)".to_string()),
                            2 => {
                                s2.lock().unwrap().push(run.clone());
                                (false, format!("started {run} on node n1"))
                            }
                            _ => {
                                let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                                let mut args = cmd[3..].to_vec();
                                let dir = bdir.join(format!("box{i}"));
                                std::fs::create_dir_all(&dir).unwrap();
                                args[4] = dir.display().to_string();
                                let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                                std::thread::spawn(move || child.wait());
                                (false, format!("started {run} on node n2"))
                            }
                        }
                    }
                    "children" => {
                        let list: Vec<Value> = s2.lock().unwrap().iter().map(|r| json!({ "run": r, "state": "failed", "status": "failed", "cause": "did not start the box within 120 s", "node": "n1", "ended_at": "2026-12-23T17:00:00Z" })).collect();
                        (false, json!({ "children": list }).to_string())
                    }
                    "connect" => (false, format!("linked: parent at 127.0.0.1:{feed_port}")),
                    "expose" => (false, format!("exposed {}", v["params"]["arguments"]["port"])),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(300));
                        (false, "no message".into())
                    }
                    _ => (false, "ok".into()),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": error, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        set_test_probe(&gw, Duration::from_secs(1), Duration::from_secs(1));
        let root = tempfile::tempdir().unwrap();
        let (end, _) = run_silent(&gw, &feed, root.path(), Duration::from_secs(600));
        let end = end.unwrap();
        assert!(matches!(end.ended, Ended::Exited(0)), "the third box ran: {:?}", end.ended);
        let a = crate::ci_attempts::attempts_json(root.path(), "r", 7, "ci/test", None);
        let brief: Vec<(&str, &str, bool)> = a.iter().map(|x| (x["came_to"].as_str().unwrap(), x["learned"].as_str().unwrap(), x["fetched"].as_bool().unwrap())).collect();
        assert_eq!(brief, [("no-room", "spawn", false), ("ended", "state", false), ("ended", "status", true)], "{a:#?}");
        assert_eq!(a[0]["fields"]["room"], json!({ "resource": "CPU", "asked": "3.0 vCPU", "free": "0.2", "of": "16.0" }), "{}", a[0]);
        assert!(a[0]["said"].as_str().unwrap().starts_with("no room: ") && a[0]["said"].as_str().unwrap().contains("it asks for 3.0 vCPU"), "{}", a[0]["said"]);
        assert_eq!(a[1]["said"], "ended before it started: did not start the box within 120 s (wicket's state, asked)");
        assert_eq!((a[1]["node"].as_str(), a[1]["cause"].as_str(), a[1]["status"].as_str()), (Some("n1"), Some("did not start the box within 120 s"), Some("failed")));
        assert_eq!((a[2]["said"].as_str(), a[2]["node"].as_str()), (Some("started: ran to its own end"), Some("n2")));
        assert!(a.iter().all(|x| x["at"].as_str().is_some_and(|t| t.ends_with('Z'))), "{a:?}");
        // As `mf ci status --json` and the run page get it: on the job, by the API.
        let mut ci = json!({ "run": 7, "jobs": [{ "job": "ci/test", "status": "pass" }, { "job": "ci/lint", "status": "pass" }] });
        crate::ci_attempts::with_starts(root.path(), None, "r", &mut ci);
        assert_eq!(ci["jobs"][0]["attempts"].as_array().map(Vec::len), Some(3), "{ci}");
        assert!(ci["jobs"][1].get("attempts").is_none(), "a job with no attempts recorded has none: {ci}");
    }

    #[test]
    fn a_jobs_timeout_starts_when_its_box_fetches_its_payload_not_when_it_got_room() {
        // mf-9ghe (footprint, run 10056): "got room" at 18:31:20Z, wicket held the box and then
        // refused it for room, mf put the job back in line ("its timeout starts with its box"), yet
        // the run ended "timed out after 1200s" with no step run: the clock ran from the spawn.
        // Here the timeout is 10 s; wicket holds the first box 14 s, then refuses it for room; the
        // second box starts, boots 12 s after its spawn, and runs: the job is no time-out. A clock
        // from the first box's spawn, or from the second's ("got room"), times it out. (mf-8clm: it
        // was a 2 s timeout and a 4 s hold, and a loaded CI box took more than 2 s from the second
        // box's fetch to its status: runs 10553 and 10555.)
        let feed = Feed::start(0).unwrap();
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let gw = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
        let base = test_run_id();
        let boxes = tempfile::tempdir().unwrap();
        let bdir = boxes.path().to_path_buf();
        std::thread::spawn(move || {
            let (mut i, mut first_at, mut refused) = (0, None::<Instant>, false);
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap_or_default() {
                    "spawn" => {
                        i += 1;
                        if i == 1 {
                            first_at = Some(Instant::now());
                            format!("started {base}h1 on node n1")
                        } else {
                            let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                            let mut args = cmd[3..].to_vec();
                            let dir = bdir.join(format!("box{i}"));
                            std::fs::create_dir_all(&dir).unwrap();
                            args[4] = dir.display().to_string();
                            // Started, and its warm copy takes 12 s before it boots: still no time of its job's.
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_secs(12));
                                let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                                child.wait()
                            });
                            format!("started {base}h{i} on node n2")
                        }
                    }
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(200));
                        match first_at {
                            Some(t) if !refused && t.elapsed() >= Duration::from_secs(14) => {
                                refused = true;
                                format!(r#"{{"kind":"run_finished","run":"{base}h1","status":"failed","cause":"its box didn't start: no room for the box: CPU: it asks for 3.0 vCPU, and 0.0 of the node's 16.0 are free","refused_for_room":true}}"#)
                            }
                            _ => "no message".into(),
                        }
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "children" => json!({ "children": [] }).to_string(),
                    _ => "ok".into(),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "isError": false, "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        set_test_grace(&gw, Duration::ZERO);
        // The first box is held past the tests' 10 s wait for room: this job waits as a real one does.
        set_test_room_wait(&gw, Duration::from_secs(120));
        let r = SpawnRunner { gateway: gw.clone(), feed_port: feed.port, start_timeout: Duration::from_secs(20), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let dir = job_dir("true");
        let logdir = tempfile::tempdir().unwrap();
        let logp = logdir.path().join("log");
        let ended = run(&r, &feed, &c, dir.path(), &logp, Duration::from_secs(10), None, None);
        let log = std::fs::read_to_string(&logp).unwrap_or_default();
        let ended = ended.unwrap_or_else(|e| panic!("{e:#}\n{log}"));
        assert!(log.contains("no room on the node for the job's box yet"), "the refusal put it back in line: {log}");
        assert!(matches!(ended.ended, Ended::Exited(0)), "its second box ran it, no time-out: {:?}\n{log}", ended.ended);
    }

    #[test]
    fn only_a_run_wickets_state_says_ended_is_ended() {
        // mf-pxkb, mf-kqun: a box wicket holds for room can show "starting" or "waiting" for ten
        // minutes and more; a run it doesn't name is unknown. Only a named end counts.
        let said = json!({ "children": [
            { "run": "run_a", "state": "starting" },
            { "run": "run_b", "state": "waiting" },
            { "run": "run_c", "state": "running" },
            { "run": "run_d", "state": "failed", "cause": "did not start the box within 120 s", "node": "n2" },
            { "run": "run_e", "state": "running", "exit_status": 1 },
        ] })
        .to_string();
        let ended = ended_children(&said);
        assert_eq!(ended.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(), ["run_d", "run_e"]);
        let m: Value = serde_json::from_str(&ended[0].1).unwrap();
        assert_eq!((m["kind"].as_str(), m["cause"].as_str(), m["node"].as_str(), m["via"].as_str()), (Some("run_finished"), Some("did not start the box within 120 s"), Some("n2"), Some("children")));
        assert_eq!(ended_children("run_x: running\nrun_y: ended (failed)\n").iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(), ["run_y"]);
        // Marked as before its fetch, its end is the infrastructure's and never started.
        let end = Ended::Box(unfetched_end(&ended[0].1));
        assert!(ended_unfetched(match &end { Ended::Box(w) => w, _ => unreachable!() }));
        assert!(job_infrastructure(&end).is_some_and(|w| w.contains("before it fetched its payload")), "{:?}", job_infrastructure(&end));
        // A box that had fetched its payload and ended so is not marked.
        assert!(!ended_unfetched(&ended[0].1));
    }

    fn run_job(gw: String, feed: &Feed, root: &Path, dir: &Path, log: &Path) -> BoxEnd {
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        run_retrying(&r, feed, &c, dir, log, Duration::from_secs(30), None, None, root, |e, _| job_infrastructure(e)).unwrap()
    }

    /// One box, with no retry after it: how a box alone records its node (mf-30k).
    fn run_one(gw: String, feed: &Feed, dir: &Path, log: &Path) -> BoxEnd {
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        run(&r, feed, &c, dir, log, Duration::from_secs(30), None, None).unwrap()
    }

    #[test]
    fn a_boxs_node_is_kept_from_spawns_answer_or_its_end() {
        // spawn's answer names it (and then its run_finished need not).
        let feed = Feed::start(0).unwrap();
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n2"), end: None, fails: true, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let end = run_one(gw, &feed, dir.path(), &log);
        assert_eq!(end.node.as_deref(), Some("n2"));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("job box ") && text.contains(" on node n2"), "{text}");

        // An answer that names none (an older wicket): its run_finished does.
        let feed = Feed::start(0).unwrap();
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: Some("n3"), fails: true, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let end = run_one(gw, &feed, dir.path(), &log);
        assert_eq!(end.node.as_deref(), Some("n3"));

        // Neither does: mf has no node to score or avoid.
        let feed = Feed::start(0).unwrap();
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: true, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        let end = run_one(gw, &feed, dir.path(), &root.path().join("job.log"));
        assert_eq!(end.node, None);
    }

    #[test]
    fn a_fetch_that_exited_0_and_sent_its_crates_is_no_failure_whatever_cargo_retried() {
        // 2026-12-10 07:39: cargo retried past a "spurious network error", exited 0 and sent its
        // crates, and the box was counted against its node and run again.
        let out = "warning: spurious network error (3 tries remaining): connection reset\n  Downloaded serde v1";
        assert_eq!(fetch_infrastructure(&Ended::Exited(0), out, true), None);
        assert!(fetch_infrastructure(&Ended::Exited(101), out, true).unwrap().contains("network errors"));
    }

    #[test]
    fn an_attempt_is_judged_on_what_it_wrote_not_the_attempt_before() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("job.log");
        std::fs::write(&log, "microforge: fetching\nerror: failed to download: connection refused\n").unwrap();
        let from = log_len(&log);
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"error: lockfile needs updating\n").unwrap();
        let second = log_since(&log, from);
        assert_eq!(second, "error: lockfile needs updating\n");
        assert_eq!(fetch_infrastructure(&Ended::Exited(101), &second, false).filter(|w| w.contains("network")), None, "the first attempt's network error isn't the second's");
    }

    #[test]
    fn a_run_finished_is_read_from_its_body_as_wicket_sends_it() {
        let m = |body: &str| format!(r#"{{"message_id":"m-01","kind":"run_finished","from":{{"agent":"mf-ci-x","zone":"mf.mf-ci-x.01","run":"run_01abc","id":"spiffe://wicket/t/t0/z/mf.mf-ci-x.01/{}"}},"body":{body}}}"#, "a".repeat(200));
        let oom = m(r#"{"status":"failed","cause":"oom","node":"n2"}"#);
        assert_eq!(job_infrastructure(&Ended::Box(oom.clone())), None, "an OOM under body is the job's own");
        assert_eq!(node_of_end(&oom).as_deref(), Some("n2"));
        assert_eq!(job_infrastructure(&Ended::Box(m(r#"{"status":"timeout","cause":null,"node":"n2"}"#))), None);
        let lost = m(r#"{"status":"failed","cause":"its box didn't start: node lost","node":"n2"}"#);
        let why = job_infrastructure(&Ended::Box(lost)).unwrap();
        assert_eq!(why, "its box ended without a status: status failed, cause its box didn't start: node lost", "the log line names the status and cause, not the sender's record");
    }

    #[test]
    fn only_a_boxs_own_end_is_infrastructure_a_failing_step_is_the_jobs() {
        assert_eq!(job_infrastructure(&Ended::Exited(3)), None, "a real exit code is the job's own");
        assert_eq!(job_infrastructure(&Ended::TimedOut), None, "the job's own timeout");
        assert_eq!(job_infrastructure(&Ended::Exited(97)), None, "a posted 97 is the job's own (a step's `exit 97`): mf's bootstrap's posts nothing (mf-gdya review)");
        assert_eq!(job_infrastructure(&Ended::Box("its box (run_01x) never fetched its payload within 30s of starting".into())).as_deref(), Some("its box never fetched its payload"));
        assert!(job_infrastructure(&Ended::Box("lost".into())).unwrap().contains("without a status"));
        // The job's own memory or time: the same anywhere, and not the node's fault.
        assert_eq!(job_infrastructure(&Ended::Box(r#"{"status":"failed","cause":"oom","exit_status":137}"#.into())), None);
        assert_eq!(job_infrastructure(&Ended::Box(r#"{"kind":"run_finished","node":"n1","status":"timeout","cause":null}"#.into())), None);
        assert!(job_infrastructure(&Ended::Box(r#"{"status":"failed","cause":"its box didn't start: no image"}"#.into())).is_some());

        assert_eq!(fetch_infrastructure(&Ended::Exited(0), "", true), None, "its crates came back");
        assert!(fetch_infrastructure(&Ended::Exited(0), "", false).unwrap().contains("sent no output"));
        let net = "error: failed to download from `https://index.crates.io/in/de/index`: spurious network error (2 tries)";
        assert!(fetch_infrastructure(&Ended::Exited(1), net, false).unwrap().contains("network errors"));
        assert_eq!(fetch_infrastructure(&Ended::Exited(101), "error: the lock file at Cargo.lock needs to be updated", false), None, "a bad lockfile is the checkout's");
        assert_eq!(fetch_infrastructure(&Ended::TimedOut, "connection timed out", false), None, "its own timeout, not an end without a status");
        assert!(fetch_infrastructure(&Ended::Box("lost".into()), "", false).unwrap().contains("without a status"));
        assert_eq!(fetch_infrastructure(&Ended::Box(r#"{"status":"failed","cause":"oom"}"#.into()), "", false), None);
    }

    #[test]
    fn an_infrastructure_failure_runs_the_job_once_more_on_another_node() {
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true, timeout: false }, BoxPlan { spawn: Some("n2"), end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        // What the failed box (or a test) left where its outputs go isn't the retry's.
        let (sent, out) = (root.path().join("publish.tar"), root.path().join("out.tar"));
        std::fs::write(&sent, "from the failed box").unwrap();
        std::fs::write(out.with_extension("toobig"), "").unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let end = run_retrying(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), Some(&sent), Some(&out), root.path(), |e, _| job_infrastructure(e)).unwrap();
        assert!(attempt_start(&log) > 0, "the second box's part of the log is noted (mf-9sp4)");
        assert_eq!(end.ended, Ended::Exited(0), "the retry ran, and its status came back");
        assert!(!sent.exists() && !out.with_extension("toobig").exists(), "the failed box's outputs and marks went before the retry");
        assert_eq!(end.node.as_deref(), Some("n2"));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("retried on n1: its box ended without a status"), "{text}");
        assert!(text.contains(" on node n1") && text.contains(" on node n2"), "both boxes' nodes are in the log: {text}");
        let a = asks.lock().unwrap();
        assert_eq!(a.len(), 2, "one retry, not more");
        assert!(a[0].0.is_empty(), "the first box had nothing to avoid: {:?}", a[0]);
        assert!(a[1].0.iter().any(|n| n == "n1"), "the retry avoids the node it failed on: {:?}", a[1]);
        assert!(crate::ci_nodes::suspects(root.path()).unwrap().is_empty(), "one failure isn't a suspect node");
    }

    #[test]
    fn a_jobs_own_exit_97_is_its_failure_never_a_box_that_never_started() {
        // mf-gdya review: Ended::Exited(c) is the status the job posted, so a step's `exit 97` was
        // read as "couldn't reach mf's job feed", retried, and twice was "not-started": infra for
        // ever, never searched. Whether the job started is the feed's record of its fetch.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let dir = job_dir("exit 97");
        let log = root.path().join("job.log");
        let end = run_job(gw, &feed, root.path(), dir.path(), &log);
        assert_eq!(end.ended, Ended::Exited(97), "the job's own exit");
        assert!(end.fetched, "its box fetched its payload: it started");
        assert_eq!(asks.lock().unwrap().len(), 1, "not retried on another node");
        assert!(!std::fs::read_to_string(&log).unwrap().contains("microforge: retried"));
    }

    #[test]
    fn a_job_that_waited_out_its_wait_for_room_is_a_box_that_never_started() {
        // mf-gdya review: "not run: no node had room ..." (ROOM_WAIT_MAX) ran none of the branch's
        // code: infra, not-started, never dropped or searched for.
        let e = not_run(Instant::now(), "no room on this node for a 1g box");
        assert_eq!(job_infra(&e), Some("not-started"));
        assert!(format!("{e:#}").starts_with("not run: no node had room for its box"), "{e:#}");
    }

    #[test]
    fn a_packing_failure_is_mfs_own_setup_so_the_job_is_retried_once_and_then_runs() {
        // mf-cgr: "packing the job: tar: ./.mf-fetched.tar: file changed as we read it" ended the
        // job as its own failure, and the merge queue dropped 69 wicket candidates on it. Packing
        // is mf's setup, before the box starts: it is tried once more, and the log says so.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        fail_packing(dir.path(), 1, "tar: ./.mf-fetched.tar: file changed as we read it");
        let log = root.path().join("job.log");
        let end = run_job(gw, &feed, root.path(), dir.path(), &log);
        assert_eq!(end.ended, Ended::Exited(0), "the job ran on the retry, and passed");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("microforge: retried: mf's own setup failed: packing the job: tar: ./.mf-fetched.tar: file changed as we read it"), "{text}");
        assert_eq!(text.matches("microforge: retried").count(), 1, "retried once: {text}");
        assert_eq!(asks.lock().unwrap().len(), 1, "the one box that started was the retry's");
    }

    #[test]
    fn a_second_setup_failure_is_mfs_and_no_box_ever_starts() {
        // Its one retry went on mf's setup: a second failure is still mf's (mf-cgr), not the job's,
        // and is reported as it is. No box ever started, so there is no job to have failed.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        fail_packing(dir.path(), 2, "tar: ./.mf-fetched.tar: file changed as we read it");
        let log = root.path().join("job.log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let e = run_retrying(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None, root.path(), |e, _| job_infrastructure(e)).unwrap_err();
        assert!(is_setup_failure(&e), "mf's own, not the job's: {e:#}");
        assert!(format!("{e:#}").starts_with("packing the job: tar: "), "{e:#}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.matches("microforge: retried: mf's own setup failed").count(), 1, "retried once, then reported: {text}");
        assert!(asks.lock().unwrap().is_empty(), "no box was ever spawned");
    }

    #[test]
    fn a_retry_with_no_node_to_avoid_says_so_and_a_second_infrastructure_end_is_an_error_naming_both() {
        // An older wicket names no node: the retry can't avoid one, and says just why.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: None, end: None, fails: true, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let end = run_job(gw, &feed, root.path(), dir.path(), &log);
        assert_eq!(end.ended, Ended::Exited(0));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("microforge: retried: its box ended without a status"), "{text}");
        assert!(!text.contains("retried on"), "{text}");
        assert!(asks.lock().unwrap()[1].0.is_empty(), "nothing to avoid without a node");

        // Its second box fails the same way: after one retry only, the job ends as an error naming
        // both ends (mf-gdya: infrastructure twice is never the job's failure).
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true, timeout: false }, BoxPlan { spawn: Some("n2"), end: Some("n2"), fails: true, timeout: false }]);
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let e = run_retrying(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None, root.path(), |e, _| job_infrastructure(e)).unwrap_err();
        assert!(is_infra_twice(&e) && !is_setup_failure(&e), "{e:#}");
        let said = format!("{e:#}");
        assert!(said.starts_with("its box ended for the infrastructure's sake twice: first its box ended without a status") && said.contains("then, retried, its box ended without a status"), "both ends named: {said}");
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.matches("microforge: retried").count(), 1, "retried once, then reported: {text}");
        assert!(text.contains("retried on n1:"), "{text}");
    }

    #[test]
    fn a_profiles_prefer_and_only_go_with_the_job_box_and_its_retry() {
        // A heavy job on the fast node (mf's own tests on home1, Alex 2026-12-10): wicket is asked
        // for it on the first box and on the retry after an infrastructure failure.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: Some("n1"), fails: true, timeout: false }, BoxPlan { spawn: Some("local"), end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let (prefer, only) = (vec!["local".to_string()], vec!["local".to_string(), "ovh".to_string()]);
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes { prefer: &prefer, only: &only, ..Default::default() }, git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let end = run_retrying(&r, &feed, &c, dir.path(), &root.path().join("job.log"), Duration::from_secs(30), None, None, root.path(), |e, _| job_infrastructure(e)).unwrap();
        assert_eq!(end.ended, Ended::Exited(0));
        let asks = asks.lock().unwrap().clone();
        assert_eq!(asks.len(), 2, "{asks:?}");
        for (avoid, o, p, _, _, _, _) in &asks {
            assert_eq!((o, p), (&only, &prefer), "{asks:?}");
            let _ = avoid;
        }
        assert_eq!(asks[1].0, ["n1"], "the retry still avoids the node that failed");
    }

    #[test]
    fn a_fetch_boxes_reach_allows_the_npm_registrys_scoped_packages_and_falls_back_without_them() {
        // npm names scoped packages /@scope%2fname; the fetch box's own zone must allow the encoded
        // slash at the first path segment too. An older mf.yaml without that rule refuses the
        // child's zone: the fetch box asks again once without the encoded slash, saying so, and
        // still fetches crates and unscoped packages (a rollback works).
        let reach: Vec<Reach> = vec!["index.crates.io".into(), "registry.npmjs.org".into()];
        let c = Child { name: "mf-ci-fetch", image: None, memory: "1g", cpus: 1, reach: &reach, job_box: false, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let args = spawn_args("http://gw", 1, &c, "s", Duration::from_secs(60));
        assert_eq!(args["zone"]["reach"][0], json!({ "host": "index.crates.io", "methods": ["GET", "HEAD"] }));
        assert_eq!(args["zone"]["reach"][1], json!({ "host": "registry.npmjs.org", "methods": ["GET", "HEAD"], "decode_slash": [1] }));

        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let refusal = "starting the job's box: gateway spawn: not started: this zone is not within yours:\n- reach rule 0: decode_slash segment 1 for registry.npmjs.org: this zone doesn't decide an encoded slash there\nNarrow it, or call spawn again with escalate: true to ask for exactly this zone to be approved.";
        let (gw, asks) = box_gateway_refusing(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }], Some(refusal));
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let end = run(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None).unwrap();
        assert_eq!(end.ended, Ended::Exited(0), "the fetch box ran without the encoded slash");
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.len(), 2, "the refused spawn then the retry: {a:?}");
        assert_eq!(a[0].6[1]["decode_slash"], json!([1]), "the first spawn asked for decoded slashes: {a:?}");
        assert!(a[1].6[1].get("decode_slash").is_none(), "the retry carried none: {a:?}");
        let text = std::fs::read_to_string(&log).unwrap();
        let said: Vec<&str> = text.lines().filter(|l| l.contains("decode_slash")).collect();
        assert_eq!(said.len(), 1, "one log line for the refusal: {text}");
        assert!(said[0].contains("without it") && said[0].contains("scoped"), "{text}");
    }

    #[test]
    fn a_fetch_boxes_reach_to_codeload_is_its_paths_and_an_mf_yaml_without_it_still_fetches_the_rest() {
        // mf-zumk. An mf.yaml from before codeload refuses the fetch box's whole zone: it is asked
        // for again without that rule (and, from one older still, without the decoded slash too).
        let codeload = Reach { host: "codeload.github.com".into(), paths: vec!["/public/*/tar.gz/**".into()] };
        let reach: Vec<Reach> = vec!["registry.npmjs.org".into(), codeload];
        let c = Child { name: "mf-ci-fetch", image: None, memory: "1g", cpus: 1, reach: &reach, job_box: false, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        let args = spawn_args("http://gw", 1, &c, "s", Duration::from_secs(60));
        assert_eq!(args["zone"]["reach"][1], json!({ "host": "codeload.github.com", "methods": ["GET", "HEAD"], "paths": ["/public/*/tar.gz/**"] }));

        let head = "starting the job's box: gateway spawn: not started: this zone is not within yours:\n";
        for (refusal, decode) in [
            (format!("{head}- reach rule 1: codeload.github.com: this host is beyond what your zone allows"), true),
            (format!("{head}- reach rule 0: decode_slash segment 1 for registry.npmjs.org: not decided there\n- reach rule 1: codeload.github.com: beyond yours"), false),
        ] {
            let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let feed = Feed::start(0).unwrap();
            // The refusal comes once: the second of two faults in it is met by the next ask's answer.
            let (gw, asks) = box_gateway_refusing(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }], Some(Box::leak(refusal.into_boxed_str())));
            let dir = job_dir("true");
            let log = root.path().join("job.log");
            let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
            feed.offer_to_children(&r.gateway).unwrap();
            let end = run(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None).unwrap();
            assert_eq!(end.ended, Ended::Exited(0));
            let a = asks.lock().unwrap().clone();
            let last = &a.last().unwrap().6;
            assert_eq!(a[0].6.as_array().unwrap().len(), 2, "{a:?}");
            let text = std::fs::read_to_string(&log).unwrap();
            if decode {
                assert_eq!(a.len(), 2, "{a:?}");
                assert_eq!(*last, json!([{ "host": "registry.npmjs.org", "methods": ["GET", "HEAD"], "decode_slash": [1] }]));
                let said: Vec<&str> = text.lines().filter(|l| l.starts_with(REACH_REFUSED)).collect();
                assert!(said.len() == 1 && said[0].contains("codeload.github.com") && said[0].contains("until mf's zone (mf.yaml) allows it"), "{text}");
            } else {
                assert!(last[0].get("decode_slash").is_none(), "{a:?}");
            }
        }
    }

    #[test]
    fn another_refusal_of_a_fetch_box_keeps_its_decode_slash_and_writes_no_such_line() {
        // Nor is its rule with paths (codeload's, mf-zumk) dropped: the refusal names another.
        let codeload = Reach { host: "codeload.github.com".into(), paths: vec!["/public/*/tar.gz/**".into()] };
        let reach: Vec<Reach> = vec!["index.crates.io".into(), "registry.npmjs.org".into(), codeload];
        let c = Child { name: "mf-ci-fetch", image: None, memory: "1g", cpus: 1, reach: &reach, job_box: false, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        for refusal in [
            "starting the job's box: gateway spawn: not started: this zone is not within yours:\n- reach rule 0: index.crates.io: this host is beyond what your zone allows\nit is not allowed",
            "starting the job's box: gateway spawn: not started: no room on any node: exceeds what is free",
        ] {
            let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let feed = Feed::start(0).unwrap();
            let (gw, asks) = box_gateway_refusing(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }], Some(refusal));
            let dir = job_dir("true");
            let log = root.path().join("job.log");
            let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
            feed.offer_to_children(&r.gateway).unwrap();
            let _ = run(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None);
            for a in asks.lock().unwrap().iter() {
                assert_eq!(a.6[1]["decode_slash"], json!([1]), "{refusal}: every ask keeps decode_slash: {a:?}");
                assert_eq!(a.6.as_array().unwrap().len(), 3, "{refusal}: every ask keeps codeload: {a:?}");
            }
            assert!(!std::fs::read_to_string(&log).unwrap().contains(REACH_REFUSED), "{refusal}");
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(!text.contains("decode_slash"), "{refusal}: {text}");
        }
    }

    #[test]
    fn a_refused_memory_reserve_spawns_again_once_without_a_reserve() {
        // mf-a0a: run 4418's text. If mf's zone reserves more than a job's remembered mean, wicket
        // refuses the child before it starts. One line in the job log, then the box starts without
        // a reserve; a second refusal is not swallowed.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let refusal = "starting the job's box: gateway spawn: not started: survive_parent is only for a child within your zone, and this one isn't: - memory_reserve 512m: less than this zone's 8g (a child reserves at least what its parent does, up to its own memory)";
        let (gw, asks) = box_gateway_refusing(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }], Some(refusal));
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: Some(512), cpus_reserve: None, warm: &[], zone: None };
        let end = run(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None).unwrap();
        assert_eq!(end.ended, Ended::Exited(0));
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.len(), 2, "the refused spawn then the retry: {a:?}");
        assert_eq!(a[0].3.as_deref(), Some("512m"), "the first spawn asked for the job's reserve: {a:?}");
        assert_eq!(a[1].3, None, "the retry carried no memory_reserve: {a:?}");
        let text = std::fs::read_to_string(&log).unwrap();
        let said: Vec<&str> = text.lines().filter(|l| l.contains("memory_reserve")).collect();
        assert_eq!(said.len(), 1, "one log line for the refusal: {text}");
        assert!(said[0].contains("less than this zone's 8g") && said[0].contains("without a reserve"), "{text}");
    }

    #[test]
    fn a_box_asks_to_reserve_its_cpus_and_keeps_its_cpus_as_the_limit() {
        // mf-v3lw: the spawn JSON carries limits.cpus_reserve; limits.cpus is unchanged.
        let c = Child { name: "j", image: None, memory: "7g", cpus: 4, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: Some(3.5), warm: &[], zone: None };
        assert_eq!(child_limits(&c, Duration::from_secs(60)), json!({ "memory": "7g", "cpus": 4, "timeout": "60s", "cpus_reserve": 3.5 }));
        let off = Child { cpus_reserve: None, ..c };
        assert!(child_limits(&off, Duration::from_secs(60)).get("cpus_reserve").is_none(), "off: none sent (wicket reserves the whole limit)");
    }

    #[test]
    fn a_refused_cpus_reserve_spawns_again_once_without_a_reserve() {
        // mf-v3lw: a wrong reserve never fails CI.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let refusal = "starting the job's box: gateway spawn: not started: survive_parent is only for a child within your zone, and this one isn't: - cpus_reserve 0.5: less than this zone's 1 (a child reserves at least what its parent does, up to its own cpus)";
        let (gw, asks) = box_gateway_refusing(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }], Some(refusal));
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: Some(0.5), warm: &[], zone: None };
        let end = run(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None).unwrap();
        assert_eq!(end.ended, Ended::Exited(0));
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.len(), 2, "the refused spawn then the retry: {a:?}");
        assert_eq!(a[0].5, Some(0.5), "{a:?}");
        assert_eq!(a[1].5, None, "the retry carried no cpus_reserve: {a:?}");
        let text = std::fs::read_to_string(&log).unwrap();
        let said: Vec<&str> = text.lines().filter(|l| l.contains("cpus_reserve")).collect();
        assert_eq!(said.len(), 1, "one log line for the refusal: {text}");
    }

    #[test]
    fn a_refused_warm_directory_spawns_again_once_without_one_and_says_so() {
        // mf-9yp: the refusal that stopped every CI job on 2026-12-19 (a key wicket's prefix rule
        // took for an empty segment, and a zone declaration the nodes didn't speak). A cache is an
        // optimisation: one line in the job log, then the box starts cold; a second refusal isn't swallowed.
        let (base, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let refusal = "starting the job's box: gateway spawn: not started: this zone can't be started, with or without approval:\n- warm directory /workspace/target (key \"mf-ci/v2/microforge/ci/test//workspace/target\"): not one this zone declares, so its box would start a new cache";
        let (gw, asks) = box_gateway_refusing(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }], Some(refusal));
        let dir = job_dir("true");
        let log = root.path().join("job.log");
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let warm = warm_dirs("microforge", "ci/test", None, None, "refs/heads/agent/x");
        let c = Child { name: "mf-ci-test", image: None, memory: "1g", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &warm, zone: None };
        let end = run(&r, &feed, &c, dir.path(), &log, Duration::from_secs(30), None, None).unwrap();
        assert_eq!(end.ended, Ended::Exited(0), "the job ran, cold");
        let a = asks.lock().unwrap().clone();
        assert_eq!(a.len(), 2, "the refused spawn then the retry: {a:?}");
        assert!(a[0].4.is_array(), "the first spawn asked for the warm directory: {a:?}");
        assert!(a[1].4.is_null(), "the retry carried none: {a:?}");
        let text = std::fs::read_to_string(&log).unwrap();
        let said: Vec<&str> = text.lines().filter(|l| l.contains("warm directory")).collect();
        assert_eq!(said.len(), 1, "one log line for the refusal: {text}");
        assert!(said[0].contains("not one this zone declares") && said[0].contains("starts cold"), "{text}");
    }

    #[test]
    fn every_spawn_avoids_the_nodes_that_are_suspect() {
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        for i in 0..3 {
            crate::ci_nodes::record_failure(root.path(), "n7", now - i).unwrap();
        }
        let (base, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n1"), end: None, fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let dir = job_dir("true");
        let end = run_job(gw, &feed, root.path(), dir.path(), &logs.path().join("job.log"));
        assert_eq!(end.ended, Ended::Exited(0));
        assert!(asks.lock().unwrap()[0].0.iter().any(|n| n == "n7"), "the suspect node is avoided");
    }

    #[test]
    fn a_canary_asks_only_for_its_node_and_a_pass_clears_it() {
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        for (node, i) in [("n2", 0), ("m2", 1)] {
            for k in 0..3 {
                crate::ci_nodes::record_failure(root.path(), node, now - i - k).unwrap();
            }
        }
        let (base, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        let (gw, asks) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n2"), end: Some("n2"), fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        assert!(canary(&r, &feed, "n2", None, "1g", 1, root.path()).unwrap(), "the canary passed on n2");
        let left = crate::ci_nodes::suspects(root.path()).unwrap();
        assert!(left.iter().all(|s| s.node != "n2"), "n2 is back in CI: {left:?}");
        assert!(left.iter().any(|s| s.node == "m2"), "the other suspect is still avoided: {left:?}");
        let a = asks.lock().unwrap();
        assert_eq!(a[0].1, ["n2"], "the box may only be placed on the node under test");
        assert!(a[0].0.iter().any(|n| n == "m2") && !a[0].0.iter().any(|n| n == "n2"), "the others are avoided, not its own: {:?}", a[0]);
        let _ = logs;
    }

    #[test]
    fn a_canary_waits_its_own_time_for_room_not_a_jobs() {
        // A node with no room refuses every spawn; a canary mustn't then wait a job's room time
        // (12 hours on a server) before the next suspect is tried.
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        for i in 0..3 {
            crate::ci_nodes::record_failure(root.path(), "n2", now - i).unwrap();
        }
        let base = tempfile::tempdir().unwrap();
        let feed = Feed::start(0).unwrap();
        let (gw, _) = capacity_gateway(feed.port, 0, base.path().to_path_buf());
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        feed.offer_to_children(&r.gateway).unwrap();
        let t0 = Instant::now();
        let e = canary(&r, &feed, "n2", None, "1g", 1, root.path()).unwrap_err();
        assert!(format!("{e:#}").contains("not run: no node had room"), "{e:#}");
        assert!(t0.elapsed() < Duration::from_secs(6), "a canary's wait for room is its own, not a job's: {:?}", t0.elapsed());
        assert_eq!(crate::ci_nodes::suspects(root.path()).unwrap().len(), 1, "a canary that never started doesn't clear the node");
    }

    #[test]
    fn a_canary_that_lands_on_another_node_does_not_clear_it() {
        let root = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        for i in 0..3 {
            crate::ci_nodes::record_failure(root.path(), "n2", now - i).unwrap();
        }
        let (base, _logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let feed = Feed::start(0).unwrap();
        // An older wicket (it ignores `only`) placed it on n3, and says so.
        let (gw, _) = box_gateway(&feed, base.path().to_path_buf(), [BoxPlan { spawn: Some("n3"), end: Some("n3"), fails: false, timeout: false }, BoxPlan { spawn: None, end: None, fails: false, timeout: false }]);
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout: Duration::from_secs(30), fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        assert!(!canary(&r, &feed, "n2", None, "1g", 1, root.path()).unwrap(), "a box on n3 didn't test n2");
        assert_eq!(crate::ci_nodes::suspects(root.path()).unwrap().len(), 1, "n2 is still avoided");
    }

    /// A gate a test opens to hold a spawned box's answer: the spawn is recorded, then waits until
    /// the test has the other job where it wants it (mf-3i7's shared-fetch tests).
    pub(crate) struct SpawnGate {
        open: Mutex<bool>,
        opened: std::sync::Condvar,
    }

    impl SpawnGate {
        pub(crate) fn shut() -> SpawnGate {
            SpawnGate { open: Mutex::new(false), opened: std::sync::Condvar::new() }
        }
        pub(crate) fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }
        fn wait(&self) {
            let mut o = self.open.lock().unwrap();
            while !*o {
                o = self.opened.wait(o).unwrap();
            }
        }
    }

    /// A gateway for boxes that pass, each spawn counted: the real bootstrap runs as the box, with
    /// `bin` first on its PATH (a test's stand-ins for cargo or npm), so what comes back is what its
    /// script sends. `gate`, when a test gives one, holds each spawn's answer until it opens it.
    pub(crate) fn passing_gateway(feed: &Feed, base: std::path::PathBuf, bin: &Path, gate: Option<Arc<SpawnGate>>) -> (String, Arc<Mutex<Vec<String>>>) {
        let feed_port = feed.port;
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let spawns: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
        let s = spawns.clone();
        let run_base = test_run_id();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        std::thread::spawn(move || {
            let mut i = 0usize;
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let args = &v["params"]["arguments"];
                        let run = format!("{run_base}b{i}");
                        s.lock().unwrap().push(run.clone());
                        let cmd: Vec<String> = args["command"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
                        let mut argv = cmd[3..].to_vec();
                        let dir = base.join(format!("box{i}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        argv[4] = dir.display().to_string();
                        // Started off this thread, so another spawn can be answered while a gate
                        // holds this box: a second box a test didn't want shows up as a second spawn.
                        let (path, gate) = (path.clone(), gate.clone());
                        std::thread::spawn(move || {
                            if let Some(g) = &gate {
                                g.wait();
                            }
                            let mut child = Command::new("bash").arg("-c").arg(BOOT).args(&argv).env("PATH", &path).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
                            child.wait().unwrap();
                        });
                        i += 1;
                        format!("started {run} on node n1")
                    }
                    "connect" => format!("linked: parent at 127.0.0.1:{feed_port}"),
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "await_message" => {
                        std::thread::sleep(Duration::from_millis(300));
                        "no message".into()
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), spawns)
    }

    /// Box directories whose packing a test makes fail, with how many times and why (mf-cgr): no
    /// test can make tar say "file changed as we read it" on purpose, so this stands in for it.
    static PACK_FAILS: Mutex<Vec<(std::path::PathBuf, usize, String)>> = Mutex::new(Vec::new());

    /// Makes packing fail the next `times` times for a box directory under `under` (a test's box,
    /// or the data root's work directory a job's box is made under).
    pub(crate) fn fail_packing(under: &std::path::Path, times: usize, why: &str) {
        PACK_FAILS.lock().unwrap().push((under.to_path_buf(), times, why.to_string()));
    }

    /// Box directories whose payload stream a test makes fail late: tar writes a whole archive, then
    /// exits 2, as one that couldn't read a file does (mf-fzj1 review).
    static STREAM_FAILS: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

    pub(crate) fn stream_fails_late(boxdir: &std::path::Path) -> bool {
        STREAM_FAILS.lock().unwrap().iter().any(|d| boxdir.starts_with(d))
    }

    /// Whether a test made this box directory's packing fail, and why (mf-cgr).
    pub(crate) fn pack_refused(boxdir: &std::path::Path) -> Option<String> {
        let mut g = PACK_FAILS.lock().unwrap();
        let i = g.iter().position(|(under, n, _)| *n > 0 && boxdir.starts_with(under))?;
        g[i].1 -= 1;
        Some(g[i].2.clone())
    }

    #[test]
    fn a_payload_streams_the_fetched_archive_from_its_file_then_tars_the_rest_as_one_archive() {
        // mf-fzj1: no box.tar on disk, and FETCHED never read by tar (wk-gaox4).
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("box");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("job.sh"), "echo hi\n").unwrap();
        std::fs::write(dir.join("sub/x"), "x").unwrap();
        std::os::unix::fs::symlink("job.sh", dir.join("link")).unwrap();
        // Links tar packs as links, never reading a target: a dangling one, one to a file mf
        // can't read (review 2: find's -readable follows links).
        std::os::unix::fs::symlink("nowhere", dir.join("dangling")).unwrap();
        std::fs::write(t.path().join("closed"), "x").unwrap();
        std::fs::set_permissions(t.path().join("closed"), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        std::os::unix::fs::symlink(t.path().join("closed"), dir.join("toclosed")).unwrap();
        assert!(pack(&dir).is_ok(), "links pack whatever their targets");
        let crates: Vec<u8> = (0..1_000_003u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join(FETCHED), &crates).unwrap();
        let unpack = |dir: &Path, into: &Path| {
            std::fs::create_dir_all(into).unwrap();
            let mut tar = Command::new("tar").arg("-xf").arg("-").arg("-C").arg(into).stdin(std::process::Stdio::piped()).spawn().unwrap();
            std::io::copy(&mut pack_stream(dir).unwrap(), tar.stdin.as_mut().unwrap()).unwrap();
            drop(tar.stdin.take());
            assert!(tar.wait().unwrap().success());
        };
        let got = t.path().join("got");
        unpack(&dir, &got);
        assert_eq!(std::fs::read(got.join(FETCHED)).unwrap(), crates, "the fetched archive, whole");
        assert_eq!(std::fs::read_to_string(got.join("job.sh")).unwrap(), "echo hi\n");
        assert_eq!(std::fs::read_to_string(got.join("sub/x")).unwrap(), "x");
        assert_eq!(std::fs::read_link(got.join("link")).unwrap(), Path::new("job.sh"));
        assert_eq!(std::fs::read_link(got.join("dangling")).unwrap(), Path::new("nowhere"));
        assert_eq!(std::fs::read_link(got.join("toclosed")).unwrap(), t.path().join("closed"));
        // Once in the payload: mf's entry, and tar leaves it out of its own.
        let packed = t.path().join("packed.tar");
        std::io::copy(&mut pack_stream(&dir).unwrap(), &mut File::create(&packed).unwrap()).unwrap();
        let listed = Command::new("tar").arg("-tf").arg(&packed).output().unwrap();
        assert!(listed.status.success());
        assert_eq!(String::from_utf8_lossy(&listed.stdout).lines().filter(|l| l.trim_start_matches("./") == FETCHED).count(), 1, "{}", String::from_utf8_lossy(&listed.stdout));
        assert!(!dir.with_extension("tar").exists(), "nothing written beside the box directory");
        // No fetched archive: tar's alone.
        std::fs::remove_file(dir.join(FETCHED)).unwrap();
        let got2 = t.path().join("got2");
        unpack(&dir, &got2);
        assert!(got2.join("job.sh").is_file() && !got2.join(FETCHED).exists());
        // tar failing is an error, not a short archive that looks whole.
        let mut s = pack_stream(&t.path().join("gone")).unwrap();
        assert!(std::io::copy(&mut s, &mut std::io::sink()).is_err());
        // The header: GNU tar reads its sizes, octal and past 8 GiB.
        let h = ustar_header("./a", 8u64.pow(11) + 5, 0o644, None).unwrap();
        assert_eq!((h[124], u64::from_be_bytes(h[128..136].try_into().unwrap())), (0x80, 8u64.pow(11) + 5));
        let sum: u64 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { b' ' as u64 } else { b as u64 }).sum();
        assert_eq!(std::str::from_utf8(&h[148..154]).unwrap(), format!("{sum:06o}"));
        assert!(ustar_header(&"n".repeat(101), 1, 0o644, None).is_err());
    }

    /// The bootstrap's payload fetch alone (from making the directory to unpacking), two tries.
    fn boot_fetch(u: &str, dir: &Path) -> (i32, String) {
        let a = BOOT.find("mkdir -p \"$dir\"").unwrap();
        let b = BOOT.find("rm -f \"$dir/.payload.tar\"").unwrap();
        assert!(BOOT[a..b].contains(&format!("seq {PAYLOAD_TRIES}")), "PAYLOAD_TRIES is BOOT's");
        let fetch = BOOT[a..b].replace("seq 60", "seq 2");
        assert_ne!(fetch, BOOT[a..b], "the tries are what this takes down");
        let script = format!("say() {{ echo \"mf-ci: $*\" >&2; }}\nu=$1 dir=$2\n{fetch}");
        let out = Command::new("bash").arg("-c").arg(script).arg("boot").arg(u).arg(dir).output().unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).to_string())
    }

    #[test]
    fn a_payload_whose_tar_fails_late_is_never_unpacked_and_its_box_exits_97() {
        // mf-fzj1 review: tar that can't read a file still writes a whole archive, then fails; the
        // stream ends short (curl 18), and the bootstrap mustn't unpack what curl left behind.
        let t = tempfile::tempdir().unwrap();
        let feed = Feed::start(0).unwrap();
        let slot = |dir: &Path, log: &Path| Slot {
            generation: 0,
            current: None,
            name_id: name_id(),
            payload: Arc::new(Payload::pack(dir)),
            log: Arc::new(Mutex::new(File::create(log).unwrap())),
            over: Default::default(),
            exit: None,
            fetched: false,
            result: None,
            out: None,
            node: None,
            received: Default::default(),
            stop: None,
            git: None,
            origin_fetches: Default::default(),
            warm: Default::default(),
            progress: None,
        };
        let make = |name: &str| {
            let d = t.path().join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("run.sh"), "echo hi\n").unwrap();
            d
        };
        // A real one: a file mf's tar can't read (mode 000; not as root, which reads anything).
        let real = make("real");
        std::fs::write(real.join("secret"), "x").unwrap();
        std::fs::set_permissions(real.join("secret"), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        let unreadable = File::open(real.join("secret")).is_err();
        // One made so: the whole archive, then exit 2.
        let late = make("late");
        STREAM_FAILS.lock().unwrap().push(late.clone());
        let ok_dir = make("fine");
        for (name, dir) in [("real", &real), ("late", &late), ("fine", &ok_dir)] {
            if name == "real" && !unreadable {
                continue;
            }
            feed.slots.lock().unwrap().insert(format!("s-{name}"), slot(dir, &t.path().join(format!("{name}.log"))));
            let into = t.path().join(format!("{name}-box"));
            let (code, said) = boot_fetch(&format!("http://127.0.0.1:{}/job/s-{name}", feed.port), &into);
            if name == "fine" {
                assert_eq!(code, 0, "{said}");
                assert!(into.join("run.sh").is_file());
                continue;
            }
            assert_eq!(code, 97, "{name}: {said}");
            assert!(said.contains("no payload from"), "{name}: {said}");
            assert!(!into.join("run.sh").exists(), "{name}: nothing unpacked from a payload cut short");
            let log = std::fs::read_to_string(t.path().join(format!("{name}.log"))).unwrap();
            assert!(log.contains("microforge: sending the job's payload: packing the job: tar"), "{name}: the job's log says why: {log}");
            assert_eq!(log.matches("sending the job's payload").count(), 1, "{name}: the first of its two failed sends only: {log}");
        }
        // The box's last try is said too: two more sends, the 59th and the 60th.
        let late_slot = feed.slots.lock().unwrap().get("s-late").map(|s| s.payload.clone()).unwrap();
        let Payload::Pack(_, failed) = late_slot.as_ref() else { panic!("a packed payload") };
        failed.store(PAYLOAD_TRIES - 2, std::sync::atomic::Ordering::SeqCst);
        let (code, _) = boot_fetch(&format!("http://127.0.0.1:{}/job/s-late", feed.port), &t.path().join("late-box-2"));
        assert_eq!(code, 97);
        let log = std::fs::read_to_string(t.path().join("late.log")).unwrap();
        assert_eq!(log.matches("sending the job's payload").count(), 2, "{log}");
        assert!(log.contains("its box's last try"), "{log}");
        // And pack(), before any box, refuses the unreadable file as mf's setup failing.
        if unreadable {
            let e = pack(&real).err().unwrap();
            assert!(format!("{e:#}").contains("secret: can't be read"), "{e:#}");
            std::fs::set_permissions(real.join("secret"), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            assert!(pack(&real).is_ok());
        }
        STREAM_FAILS.lock().unwrap().retain(|d| d != &late);
        feed.slots.lock().unwrap().clear();
    }

    #[test]
    fn ci_spawn_does_not_depend_on_ci() {
        let src = include_str!("../ci_spawn.rs");
        let needle = concat!("crate::ci", "::");
        assert!(!src.contains(needle), "ci_spawn.rs must not reach back into ci.rs (mf-3s4)");
    }

    /// A gateway whose boxes are the test's own (mf-8o9.3.5): `spawn` only records the box's run id
    /// and secret, `await_message` hands out the ends a test queued, and the test plays each box
    /// against the feed (`Script::fetch`, `Script::exit`).
    pub(crate) struct Script {
        spawns: Mutex<Vec<(String, String)>>,
        ends: Mutex<std::collections::VecDeque<String>>,
        feed_port: u16,
        /// Each spawn's `avoid`, in order.
        avoids: Mutex<Vec<Vec<String>>>,
        /// The runs mf asked wicket to stop (mf-kqun).
        stopped: Mutex<Vec<String>>,
        /// While set, every box spawned ends at once for want of room on its node, as a node whose
        /// reservations are full ends a box wicket's scheduler placed there (mf-bbfh).
        no_room: std::sync::atomic::AtomicBool,
    }

    impl Script {
        /// The (run id, secret) of the box spawned `i`th, once it has been.
        fn spawned(&self, i: usize) -> Option<(String, String)> {
            self.spawns.lock().unwrap().get(i).cloned()
        }

        fn count(&self) -> usize {
            self.spawns.lock().unwrap().len()
        }

        /// The box fetches its payload, as its bootstrap does.
        fn fetch(&self, secret: &str) {
            let mut body = vec![];
            use std::io::Read as _;
            ureq::get(&format!("http://127.0.0.1:{}/job/{secret}/payload", self.feed_port)).call().unwrap().into_reader().read_to_end(&mut body).unwrap();
            assert!(!body.is_empty(), "a payload");
        }

        /// The box posts its exit status.
        fn exit(&self, secret: &str, code: i32) {
            ureq::post(&format!("http://127.0.0.1:{}/job/{secret}/exit", self.feed_port)).send_string(&code.to_string()).unwrap();
        }

        /// wicket says the box ended, with `cause`.
        fn ended(&self, run: &str, cause: &str) {
            self.ends.lock().unwrap().push_back(format!(r#"{{"kind":"run_finished","run":"{run}","node":"n1","status":"failed","cause":"{cause}"}}"#));
        }
    }

    fn script_gateway(feed: &Feed) -> (String, Arc<Script>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let s = Arc::new(Script { spawns: Mutex::new(vec![]), ends: Mutex::new(Default::default()), feed_port: feed.port, avoids: Mutex::new(vec![]), stopped: Mutex::new(vec![]), no_room: Default::default() });
        let s2 = s.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                let v: Value = serde_json::from_str(&body).unwrap();
                let text = match v["params"]["name"].as_str().unwrap() {
                    "spawn" => {
                        let cmd: Vec<String> = v["params"]["arguments"]["command"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
                        let run = test_run_id();
                        s2.spawns.lock().unwrap().push((run.clone(), cmd[6].clone()));
                        let avoid = v["params"]["arguments"]["avoid"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(str::to_string).collect();
                        s2.avoids.lock().unwrap().push(avoid);
                        if s2.no_room.load(Ordering::SeqCst) {
                            s2.ended(&run, "its box didn't start: no room on this node for the box: memory: it reserves 1024 MiB, and 739 MiB can be given");
                        }
                        format!("started {run} on node n1")
                    }
                    "expose" => format!("exposed {}", v["params"]["arguments"]["port"]),
                    "stop_child" => {
                        s2.stopped.lock().unwrap().push(v["params"]["arguments"]["child"].as_str().unwrap_or("").to_string());
                        "stopping".to_string()
                    }
                    "await_message" => {
                        let m = s2.ends.lock().unwrap().pop_front();
                        if m.is_none() {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        m.unwrap_or_else(|| "no message".into())
                    }
                    other => panic!("unexpected tool {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": text }] } });
                req.respond(tiny_http::Response::from_string(resp.to_string())).ok();
            }
        });
        (format!("http://127.0.0.1:{port}/mcp"), s)
    }

    /// Waits up to a minute for `ok`, however loaded the machine.
    fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let t0 = Instant::now();
        while !ok() {
            assert!(t0.elapsed() < Duration::from_secs(60), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A parked job box of a test (mf-8o9.3.5): its end, once it has one, and how often its run heard
    /// that its box started.
    struct ParkedJob {
        end: std::sync::mpsc::Receiver<Result<BoxEnd>>,
        started: Arc<std::sync::atomic::AtomicUsize>,
        _dir: tempfile::TempDir,
    }

    /// Parks job `name`'s box on `r`'s gateway as a granted job's thread does, and returns at once.
    fn park_job(r: &SpawnRunner, feed: &'static Feed, root: &Path, name: &str, timeout: Duration) -> ParkedJob {
        let dir = job_dir("true");
        let log = dir.path().with_extension("log");
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let s = started.clone();
        set_current_job("r-ticker", 1, name);
        set_box_hook(Some(Arc::new(move || {
            s.fetch_add(1, Ordering::SeqCst);
        })));
        let (tx, rx) = std::sync::mpsc::channel();
        // A size of these tests' own: nothing else asks this gateway's line for room.
        let c = Child { name: "mf-ci-ticker", image: None, memory: "321m", cpus: 1, reach: &[], job_box: true, nodes: Nodes::default(), git: None, memory_reserve: None, cpus_reserve: None, warm: &[], zone: None };
        run_parked(r, feed, &c, dir.path(), &log, timeout, None, None, root, None, Box::new(move |end, slot| {
            drop(slot);
            tx.send(end).ok();
        }));
        set_box_hook(None);
        clear_current_job();
        ParkedJob { end: rx, started, _dir: dir }
    }

    impl ParkedJob {
        fn ended(&self) -> Result<BoxEnd> {
            self.end.recv_timeout(Duration::from_secs(60)).expect("the job's box to end")
        }
    }

    fn ticker_runner(start_timeout: Duration) -> (SpawnRunner, &'static Feed, Arc<Script>) {
        let feed: &'static Feed = Box::leak(Box::new(Feed::start(0).unwrap()));
        let (gw, script) = script_gateway(feed);
        feed.offer_to_children(&gw).unwrap();
        let r = SpawnRunner { gateway: gw, feed_port: feed.port, start_timeout, fetch: None, git: Default::default(), local_node: None, github_boxes: 6 };
        (r, feed, script)
    }

    #[test]
    fn the_ticker_ends_a_running_box_by_its_status_and_no_thread_waits_for_it() {
        // mf-8o9.3.5: a job box that runs is a record its gateway's ticker watches. It fetches its
        // payload (its run hears it started), posts its status, and the job ends with it.
        let (r, feed, script) = ticker_runner(Duration::from_secs(30));
        let root = tempfile::tempdir().unwrap();
        for (i, code) in [0, 1].into_iter().enumerate() {
            let job = park_job(&r, feed, root.path(), &format!("exit-{code}"), Duration::from_secs(60));
            until("its box to be spawned", || script.count() > i);
            let (_, secret) = script.spawned(i).unwrap();
            until("the ticker to watch it", || ticker_for(&r.gateway).watching() == 1);
            script.fetch(&secret);
            until("its run to hear its box started", || job.started.load(Ordering::SeqCst) == 1);
            script.exit(&secret, code);
            let end = job.ended().unwrap();
            assert_eq!((end.ended, end.node.as_deref()), (Ended::Exited(code), Some("n1")));
            assert_eq!(job.started.load(Ordering::SeqCst), 1, "once");
            assert!(feed.slots.lock().unwrap().get(&secret).is_none(), "its slot in the feed goes with it");
        }
        until("the ticker to watch nothing", || ticker_for(&r.gateway).watching() == 0);
    }

    #[test]
    fn the_ticker_times_out_a_box_past_its_deadline() {
        let (r, feed, script) = ticker_runner(Duration::from_secs(30));
        set_test_grace(&r.gateway, Duration::from_millis(500));
        let root = tempfile::tempdir().unwrap();
        let job = park_job(&r, feed, root.path(), "deadline", Duration::from_secs(1));
        until("its box to be spawned", || script.count() == 1);
        script.fetch(&script.spawned(0).unwrap().1);
        // A busy node can do that, so it runs once more (mf-9sp4); the second time is the job's own.
        until("its retry to be spawned", || script.count() == 2);
        script.fetch(&script.spawned(1).unwrap().1);
        let end = job.ended().unwrap();
        assert_eq!(end.ended, Ended::TimedOut);
        assert_eq!(script.count(), 2);
    }

    #[test]
    fn the_ticker_stops_a_box_at_the_wait_cap_puts_it_back_in_line_once_and_errors_the_second() {
        // mf-kqun: a box neither fetched nor ended at the cap (6 start timeouts) is stopped, so it
        // holds no room, and its job goes back in line; the job's second such box fails it as
        // "never fetched its payload (waited N min twice ...)" instead of looping.
        let (r, feed, script) = ticker_runner(Duration::from_secs(1));
        let root = tempfile::tempdir().unwrap();
        let job = park_job(&r, feed, root.path(), "never", Duration::from_secs(60));
        until("a second box to be asked for", || script.count() == 2);
        assert_eq!(script.stopped.lock().unwrap().clone(), vec![script.spawned(0).unwrap().0], "the first box was stopped");
        // The ticker's job-level retry (mf-30k: a box that never fetched is the infrastructure's)
        // runs the job once more, with its own count: two more boxes, then it is reported, as an
        // error naming both ends (mf-gdya), never the job's failure. Each box was stopped, and
        // none loops on.
        let e = job.ended().map(|end| end.ended).unwrap_err();
        let said = format!("{e:#}");
        assert!(is_infra_twice(&e), "{said}");
        assert!(said.contains("infrastructure's sake twice: first its box never fetched its payload") && said.contains("then, retried, its box never fetched its payload"), "{said}");
        assert_eq!(script.count(), 4, "two boxes per attempt, then reported");
        assert_eq!(script.stopped.lock().unwrap().len(), 4, "every capped box was stopped");
    }

    #[test]
    fn a_box_that_fetches_after_one_cap_hit_runs_the_job() {
        // mf-kqun: only a job's second cap hit fails it; a box that fetches ends the count's worry.
        let (r, feed, script) = ticker_runner(Duration::from_secs(1));
        let root = tempfile::tempdir().unwrap();
        let job = park_job(&r, feed, root.path(), "slow", Duration::from_secs(60));
        until("a second box to be asked for", || script.count() == 2);
        let (_, second) = script.spawned(1).unwrap();
        script.fetch(&second);
        script.exit(&second, 0);
        assert_eq!(job.ended().unwrap().ended, Ended::Exited(0));
    }

    #[test]
    fn the_ticker_ends_a_box_wicket_says_ended_without_a_status() {
        let (r, feed, script) = ticker_runner(Duration::from_secs(30));
        let root = tempfile::tempdir().unwrap();
        let job = park_job(&r, feed, root.path(), "lost", Duration::from_secs(60));
        until("its box to be spawned", || script.count() == 1);
        let (run, secret) = script.spawned(0).unwrap();
        script.fetch(&secret);
        script.ended(&run, "node lost");
        // Its end, five seconds on, is the infrastructure's: a second box, which passes.
        until("its second box to be spawned", || script.count() == 2);
        let (_, second) = script.spawned(1).unwrap();
        script.fetch(&second);
        script.exit(&second, 0);
        assert_eq!(job.ended().unwrap().ended, Ended::Exited(0));
    }

    #[test]
    fn a_box_that_ends_for_want_of_room_before_it_fetches_waits_in_line_again() {
        // mf-8o9.3.5: its payload and place are kept, and its next turn asks for a box again.
        let (r, feed, script) = ticker_runner(Duration::from_secs(30));
        let root = tempfile::tempdir().unwrap();
        let job = park_job(&r, feed, root.path(), "no-room", Duration::from_secs(60));
        until("its box to be spawned", || script.count() == 1);
        let (run, _) = script.spawned(0).unwrap();
        script.ended(&run, "its box didn't start: no room on this node");
        until("a box to be asked for again", || script.count() == 2);
        let (_, secret) = script.spawned(1).unwrap();
        script.fetch(&secret);
        script.exit(&secret, 0);
        assert_eq!(job.ended().unwrap().ended, Ended::Exited(0));
        assert_eq!(job.started.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_node_that_ends_each_box_for_want_of_room_is_not_asked_again_at_once() {
        // mf-bbfh: wicket's scheduler placed box after box on node local, whose reservations were
        // full, and the node ended each at once ("no room on this node"). Each end parked the job
        // again, whose park woke the line at once: 13 boxes in 16 s (runs 8112, 8113) before one
        // landed elsewhere. The job now waits for another box's end or the line's next offer, and
        // its next box avoids the node that had no room.
        let (r, feed, script) = ticker_runner(Duration::from_secs(30));
        script.no_room.store(true, Ordering::SeqCst);
        let root = tempfile::tempdir().unwrap();
        let job = park_job(&r, feed, root.path(), "churn", Duration::from_secs(60));
        until("its box to be spawned", || script.count() == 1);
        let t0 = Instant::now();
        std::thread::sleep(crate::ci_line::OFFER_EVERY * 4);
        let (asked, took) = (script.count(), t0.elapsed());
        // One more ask per offer at most (and one for a walk already under way), not one per end.
        let most = 2 + (took.as_millis() / crate::ci_line::OFFER_EVERY.as_millis()) as usize;
        assert!(asked <= most, "{asked} boxes asked for in {took:?}: at most {most}");
        assert!(asked >= 2, "it is asked again: {asked}");
        let avoids = script.avoids.lock().unwrap().clone();
        assert!(avoids[0].is_empty(), "{avoids:?}");
        assert!(avoids[1..].iter().all(|a| a.iter().any(|n| n == "n1")), "the next boxes avoid the node that had no room: {avoids:?}");
        // One line for the wait, with wicket's reason, not one per box (each end's message differs).
        let log = std::fs::read_to_string(job._dir.path().with_extension("log")).unwrap();
        assert_eq!(log.matches("no room on the node for the job's box yet").count(), 1, "{log}");
        assert!(log.contains("cause its box didn't start: no room on this node for the box: memory: it reserves 1024 MiB"), "{log}");
        // Room again: its next box runs.
        script.no_room.store(false, Ordering::SeqCst);
        let n = script.count();
        until("a box with room", || script.count() > n);
        let (_, secret) = script.spawned(n).unwrap();
        script.fetch(&secret);
        script.exit(&secret, 0);
        assert_eq!(job.ended().unwrap().ended, Ended::Exited(0));
    }

    #[test]
    fn twenty_running_boxes_hold_no_job_thread() {
        // mf-8o9.3.5's bound: the threads that watch N running boxes don't grow with N. Every one of
        // the twenty has fetched its payload and runs; none has a job thread (other tests' jobs may
        // hold some for a moment, so the count is read until it is low, not once).
        const N: usize = 20;
        let (r, feed, script) = ticker_runner(Duration::from_secs(60));
        let root = tempfile::tempdir().unwrap();
        let jobs: Vec<ParkedJob> = (0..N).map(|i| park_job(&r, feed, root.path(), &format!("many-{i}"), Duration::from_secs(120))).collect();
        until("every box to be spawned", || script.count() == N);
        for i in 0..N {
            script.fetch(&script.spawned(i).unwrap().1);
        }
        until("every box to run", || jobs.iter().all(|j| j.started.load(Ordering::SeqCst) == 1));
        let ticker = ticker_for(&r.gateway);
        until("the twenty running boxes to hold no job thread", || ticker.watching() == N && job_threads_now() <= 2);
        assert!(jobs.iter().all(|j| j.end.try_recv().is_err()), "every box still runs");
        for i in 0..N {
            script.exit(&script.spawned(i).unwrap().1, 0);
        }
        for j in &jobs {
            assert_eq!(j.ended().unwrap().ended, Ended::Exited(0));
        }
    }

#[test]
fn a_freed_local_job_slot_goes_to_the_first_waiting_job_in_the_lines_order() {
    // mf-8o9.3.4: with no worker pool, every run in flight may wait for one of [ci] jobs' slots. A
    // freed slot goes to main's job first, then a merge-queue candidate's, then a branch's, each
    // oldest first, not to whichever thread wakes first.
    let slots: &'static Slots = Box::leak(Box::new(Slots::new(1)));
    let held = slots.take(CLASS_BRANCH, 1);
    let order = Arc::new(Mutex::new(Vec::new()));
    let waiters = [("branch, older", CLASS_BRANCH, 5), ("queue", 1, 9), ("branch, newer", CLASS_BRANCH, 7), ("main", 0, 20)];
    let threads: Vec<_> = waiters
        .iter()
        .map(|&(name, class, age)| {
            let order = Arc::clone(&order);
            let t = std::thread::spawn(move || {
                let g = slots.take(class, age);
                order.lock().unwrap().push(name);
                std::thread::sleep(Duration::from_millis(20));
                drop(g);
            });
            // Each waits before the next arrives.
            while slots.st.lock().unwrap().waiting.iter().all(|w| (w.0, w.1) != (class, age)) {
                std::thread::sleep(Duration::from_millis(2));
            }
            t
        })
        .collect();
    drop(held);
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(*order.lock().unwrap(), vec!["main", "queue", "branch, older", "branch, newer"]);
}

#[test]
fn an_adopted_boxs_deadline_counts_from_its_recorded_start() {
    // mf-0uzg: a restart doesn't give an adopted box its whole timeout again.
    let now = Instant::now();
    let limit = Duration::from_secs(60);
    assert_eq!(adopted_deadline(1_000, limit, 1_020, now), now + Duration::from_secs(40), "20s of its 60 were used before the restart");
    assert_eq!(adopted_deadline(1_000, limit, 5_000, now), now, "started long ago: its time is up at once");
    assert_eq!(adopted_deadline(0, limit, 5_000, now), now + limit, "no start recorded: the old rule, from now");
    assert_eq!(adopted_deadline(6_000, limit, 5_000, now), now + limit, "a start in the future (the clock moved back): from now");
}

#[test]
fn no_more_than_checkouts_max_check_out_at_once() {
    // mf-my1p: twelve jobs asking at once get CHECKOUTS_MAX places, the rest wait. The places are a
    // `Slots`, so a freed one goes in the line's order (a_freed_local_job_slot_goes_to_the_first_waiting_job_in_the_lines_order).
    let now = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let order = Arc::new(Mutex::new(Vec::new()));
    let threads: Vec<_> = (0..12)
        .map(|i| {
            let (now, most, order) = (Arc::clone(&now), Arc::clone(&most), Arc::clone(&order));
            let t = std::thread::spawn(move || {
                set_job_class(CLASS_BRANCH);
                set_job_age(i);
                let _p = checkout_place();
                order.lock().unwrap().push(i);
                let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(n, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(30));
                now.fetch_sub(1, Ordering::SeqCst);
            });
            std::thread::sleep(Duration::from_millis(5));
            t
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let most = most.load(Ordering::SeqCst);
    assert!(most <= CHECKOUTS_MAX, "{most} at once, bound {CHECKOUTS_MAX}");
    assert_eq!(order.lock().unwrap().len(), 12, "every job got a place in the end");
}

#[test]
fn a_refusal_for_room_is_read_from_wickets_field_and_else_from_its_phrases() {
    // mf-fw1r: wicket's `refused_for_room: true` (a child's run_finished) says it, whatever the
    // cause's words; only text with no such field is read by phrase.
    let fin = |cause: &str, flag: &str| format!(r#"{{"kind":"run_finished","body":{{"status":"failed","cause":"{cause}"{flag}}}}}"#);
    assert!(super::no_room(&fin("its box didn't start: some new wording nobody matched", r#","refused_for_room":true"#)), "the field alone");
    assert!(super::no_room(&fin("x", r#", "refused_for_room" : true"#)), "spacing doesn't matter");
    assert!(super::no_room(&format!("wicket said: {} afterwards", fin("x", r#","refused_for_room":true"#))), "inside other text");
    assert!(!super::no_room(&fin("its box didn't start: image pull denied", r#","refused_for_room":false"#)), "false is not room");
    assert!(super::no_room(&fin("its box didn't start: no room on this node for the box", r#","refused_for_room":false"#)), "a false flag still leaves the phrases");
    assert!(!super::no_room(&fin("out of memory", "")), "no field, no phrase");
    // No field: the phrases, as before.
    assert!(super::no_room("no room on this node for the box: CPU"));
    assert!(super::no_room("the ledger is busy; try again"));
    assert!(super::no_room("no node of this tenant may take this box now: x"));
    assert!(!super::no_room("zone refused: forbidden"));
    assert_eq!(super::refused_for_room_field(r#"{"a":[{"refused_for_room":true}]}"#), Some(true), "nested");
    assert_eq!(super::refused_for_room_field("no room on this node"), None);
}

#[test]
fn a_child_exit_is_only_the_exact_job_end_status_not_a_word_in_the_record() {
    let code = |v: &Value| super::child_exit(v);
    let real = |state: &str, status: &str, cause: Option<&str>, note: Option<&str>| {
        let exit = serde_json::json!({
            "status": status,
            "cause": cause,
            "note": note,
            "seconds": 0,
            "model_requests": 0,
            "input_tokens": 0,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "input_tokens_total": 0,
            "output_tokens": 0,
            "model_spent": { "requests": 0, "input_tokens": 0, "output_tokens": 0 },
            "pending_requests": []
        })
        .to_string();
        serde_json::json!({
            "run": "run_01x",
            "name": "room-bloom-fix-timeout",
            "kind": "program",
            "state": state,
            "exit": exit,
            "meta": null,
            "started_at": 1,
            "ended_at": 2,
            "adopted_from": null,
            "survive_parent": null
        })
    };
    assert_eq!(code(&real("succeeded", "succeeded", None, Some("note about room, oom and timeout"))), Some(0), "succeeded, words in name/note don't block");
    assert_eq!(code(&real("failed (exit status: 7)", "failed (exit status: 7)", None, None)), Some(7), "exact failed exit 7");
    assert_eq!(code(&real("failed (exit status: 129)", "failed (exit status: 129)", None, None)), Some(129), "exact failed exit 129");
    assert_eq!(code(&real("failed (exit status: 7)", "failed (exit status: 7)", Some("x"), None)), None, "a cause proves no job end");
    assert_eq!(code(&real("succeeded", "succeeded", Some("killed"), None)), None, "a cause on success proves no job end");
    assert_eq!(code(&real("failed (exit status: 7)", "failed (exit status: 8)", None, None)), None, "state and exit disagree");
    assert_eq!(code(&real("failed (exit status: 7) extra", "failed (exit status: 7) extra", None, None)), None, "nothing may follow N");
    for (state, cause) in [
        ("failed (exit status: 137; killed by signal 9 (SIGKILL), not by wicket and not for memory: from outside the box, or by a process in it)", Some("killed by signal 9 (SIGKILL), not by wicket and not for memory: from outside the box, or by a process in it")),
        ("failed (exit status: 137; killed: out of memory (limit 128 MiB))", Some("killed: out of memory (limit 128 MiB)")),
        ("timeout", Some("stopped by wicket: past its timeout (the node's backstop)")),
        ("stopped", Some("stopped by wicket: its control host asked it to stop")),
    ] {
        assert_eq!(code(&real(state, state, cause, None)), None, "{state}");
    }
    for n in [96, 97, 137, 143] {
        let status = format!("failed (exit status: {n})");
        assert_eq!(code(&real(&status, &status, None, None)), None, "{n} is not a job verdict");
    }
    // `state` alone is today's word (exit isn't always JSON); output words are never read.
    assert_eq!(code(&serde_json::json!({"state":"succeeded","exit":"not json","name":"room-bloom-fix-timeout"})), Some(0), "state succeeds without JSON exit");
    // Wicket never gave an exit object with a code or a flat exit_status: neither is read.
    for legacy in [
        serde_json::json!({"state":"succeeded","exit":{"status":"succeeded","code":0}}),
        serde_json::json!({"state":"ended","exit":{"status":"ok","code":0}}),
        serde_json::json!({"state":"ended","exit":{"status":"failed","code":7}}),
        serde_json::json!({"state":"ended","exit_status":0}),
        serde_json::json!({"state":"ended","exit_status":3}),
        serde_json::json!({"state":"ended","exit_status":"0"}),
    ] {
        assert_eq!(code(&legacy), None, "legacy shape not read: {legacy}");
    }
    // A held run_finished: only top-level kind run_finished, and only body.status/body.cause;
    // never output_tail, top-level fields or the sender's words.
    let msg = |status: &str, cause: Option<&str>, tail: &str| serde_json::json!({
        "kind": "run_finished",
        "from": { "agent": "room-bloom-fix-timeout", "run": "run_01x" },
        "body": { "status": status, "cause": cause, "output_tail": tail, "node": "local" }
    }).to_string();
    assert_eq!(super::message_verdict(&msg("succeeded", None, "room killed out of memory timeout failed (exit status: 7)")), Some(0), "message succeeds, tail words ignored");
    assert_eq!(super::message_verdict(&msg("failed (exit status: 7)", None, "")), Some(7), "message failed 7");
    assert_eq!(super::message_verdict(&msg("failed (exit status: 7)", Some("x"), "")), None, "message cause proves none");
    assert_eq!(super::message_verdict(&msg("failed (exit status: 137; killed: out of memory)", Some("killed: out of memory"), "")), None, "message OOM none");
    for n in [96, 97, 137, 143] {
        let s = format!("failed (exit status: {n})");
        assert_eq!(super::message_verdict(&msg(&s, None, "")), None, "message {n}");
    }
    let body_only = serde_json::json!({
        "kind": "run_finished",
        "from": { "agent": "mf-ci-child", "run": "run_01x" },
        "status": "failed (exit status: 8)",
        "cause": "killed: out of memory",
        "body": { "status": "failed (exit status: 7)", "cause": null }
    }).to_string();
    assert_eq!(super::message_verdict(&body_only), Some(7), "status and cause only from body");
    assert_eq!(super::message_verdict(&serde_json::json!({"kind":"run_finished","from":{"agent":"x","run":"run_01x"},"status":"succeeded","cause":null}).to_string()), None, "no body.status proves nothing");
    let peer = serde_json::json!({
        "kind": "message",
        "from": { "agent": "mf-ci-child", "run": "run_01x" },
        "body": { "kind": "run_finished", "run": "run_01x", "status": "succeeded", "cause": null }
    }).to_string();
    assert_eq!(super::message_verdict(&peer), None, "a peer message is not wicket's end");
    for bad in [
        serde_json::json!({"state":"ended","exit":null,"cause":"killed: signal 9","ended_at":1}),
        serde_json::json!({"state":"ended","exit":"not json"}),
        serde_json::json!({"state":"ended","exit":{"status":"ok","code":0},"cause":"out of memory (limit 1 GiB)"}),
        serde_json::json!({"state":"ended","exit":{"status":"ok","code":0},"cause":"stopped by wicket"}),
        serde_json::json!({"state":"ended","exit":{"status":"ok","code":0},"cause":"timeout after 60s"}),
        serde_json::json!({"state":"ended","exit":{"status":"ok","code":0},"cause":"refused_for_room: no room"}),
        serde_json::json!({"state":"ended","exit":{"status":"strange","code":0}}),
        serde_json::json!({"state":"ended","exit":{"status":"ok"}}),
    ] {
        assert_eq!(code(&bad), None, "{bad}");
    }
}

#[test]
fn only_a_top_level_run_finished_kind_is_filed_with_wickets_run_id_and_sender_name() {
    let own = test_run_id();
    let other = test_run_id();
    let spoof = |kind: &str, body_run: &str| {
        serde_json::json!({
            "message_id": "m-spoof",
            "kind": kind,
            "from": { "agent": "mf-ci-child", "run": own },
            "body": { "kind": "run_finished", "run": body_run, "status": "succeeded", "cause": null }
        })
        .to_string()
    };
    // A peer message or a report whose body holds another box's (or its own) run_finished is
    // not wicket's run_finished: nothing is filed for either run or by its sender name.
    for (kind, body_run) in [("message", other.as_str()), ("message", own.as_str()), ("report", other.as_str())] {
        let m = spoof(kind, body_run);
        assert!(m.contains("run_finished"));
        super::file_ended(&m);
        assert!(take_ended_message(&other).is_none(), "{kind} about {body_run} filed the other run");
        assert!(take_ended_message(&own).is_none(), "{kind} about {body_run} filed its sender's run");
        assert!(take_ended_named("mf-ci-child").is_none(), "{kind} filed by name");
    }
    // A real kind still names runs only from from.run or top-level run, never body.run.
    let real = serde_json::json!({
        "message_id": "m-real",
        "kind": "run_finished",
        "from": { "agent": "mf-ci-child", "run": own },
        "body": { "run": other, "status": "failed (exit status: 7)", "cause": null }
    })
    .to_string();
    super::file_ended(&real);
    assert!(take_ended_message(&other).is_none(), "body.run is never a run id");
    let got = take_ended_message(&own).expect("from.run is filed");
    assert_eq!(super::message_verdict(&got), Some(7));
    super::file_ended(&serde_json::json!({"kind":"run_finished","from":{"agent":"mf-ci-child"},"body":{"run":other,"status":"failed (exit status: 7)","cause":null}}).to_string());
    assert!(take_ended_message(&other).is_none(), "a body.run alone files nothing");
    // A sender name is only from from.agent.
    let named = test_run_id();
    super::file_ended(&serde_json::json!({
        "kind": "run_finished",
        "agent": "mf-ci-top",
        "from": { "name": "mf-ci-name", "agent": "mf-ci-agent", "run": named },
        "body": { "status": "failed (exit status: 7)", "cause": null }
    }).to_string());
    assert!(take_ended_named("mf-ci-top").is_none(), "top-level agent is not the sender name");
    assert!(take_ended_named("mf-ci-name").is_none(), "from.name is not the sender name");
    assert_eq!(take_ended_named("mf-ci-agent").expect("from.agent is the sender name").0, named);
}

#[test]
fn one_gateway_reader_dispatches_interleaved_ends_and_untrusted_reports() {
    for end_between_reports in [true, false] {
        let run = test_run_id();
        let report = |id: &str, relation: &str| json!({
            "message_id": id, "kind": "report",
            "from": { "id": "untrusted", "run": "run_agent", "relation": relation, "kind": "agent" },
            "body": { "report": "not a CI end", "run": run }
        }).to_string();
        let first = report("m-first", "your child");
        let second = report("m-second", "a peer agent");
        let end = json!({ "message_id": "m-end", "kind": "run_finished", "from": { "run": run }, "body": { "status": "failed (exit status: 7)" } }).to_string();
        let other_run = test_run_id();
        let other_end = json!({ "message_id": "m-end-2", "kind": "run_finished", "from": { "run": other_run }, "body": { "status": "failed (exit status: 8)" } }).to_string();
        let messages = if end_between_reports { vec![first.clone(), end.clone(), second.clone(), other_end] } else { vec![end.clone(), first.clone(), other_end, second.clone()] };
        let gateway = replies_gateway(messages.clone());
        let others = Arc::new(Mutex::new(Vec::new()));
        let copy = others.clone();
        super::install_gateway_sink(&gateway, Arc::new(move |m| copy.lock().unwrap().push(m.to_owned()))).unwrap();
        assert!(super::install_gateway_sink(&gateway, Arc::new(|_| {})).is_err(), "a live consumer cannot be replaced");
        for _ in 0..4 {
            super::read_ends(&gateway, "test", None).unwrap();
        }
        assert_eq!(*others.lock().unwrap(), messages, "every whole message reaches the other consumer in order, without treating sender text as authority");
        assert_eq!(super::message_verdict(&take_ended_message(&run).expect("first CI end filed")), Some(7));
        assert_eq!(super::message_verdict(&take_ended_message(&other_run).expect("second CI end filed")), Some(8));
        assert!(take_ended_message("run_agent").is_none(), "an unknown sender's report cannot end a CI box");
    }
    let run = test_run_id();
    let report = json!({"message_id":"m-held-report","kind":"report","body":{"run":run}}).to_string();
    let end = json!({"kind":"run_finished","from":{"run":run},"body":{"status":"failed (exit status: 7)"}}).to_string();
    let gateway = replies_gateway(vec![report.clone(), end.clone()]);
    let held = Arc::new(Mutex::new(Vec::new()));
    let copy = held.clone();
    super::install_gateway_sink(&gateway, Arc::new(move |m| copy.lock().unwrap().push(m.to_owned()))).unwrap();
    assert_eq!(super::drain_ended_messages(&gateway, "restart"), 2);
    assert_eq!(*held.lock().unwrap(), vec![report, end], "restart draining uses the same consumer");
    assert_eq!(super::message_verdict(&take_ended_message(&run).unwrap()), Some(7));
}

#[test]
fn reviewer_failure_or_conflicting_id_never_strands_a_later_ci_end() {
    let root = tempfile::tempdir().unwrap();
    let sink = crate::auto_review::gateway_sink(root.path()).unwrap();
    let first = json!({"message_id":"m-same", "kind":"report", "body":{"report":"first"}}).to_string();
    let conflict = json!({"message_id":"m-same", "kind":"report", "body":{"report":"second"}}).to_string();
    let broken = json!({"message_id":"m-broken", "kind":"report"}).to_string();
    let panicky = json!({"message_id":"m-panic", "kind":"report"}).to_string();
    let run = test_run_id();
    let reviewer = test_run_id();
    let reviewer_end = json!({"kind":"run_finished", "message_id":"m-review-end",
        "from":{"run":reviewer,"kind":"agent","verified_by":"wicket"}, "body":{"status":"failed"}}).to_string();
    let end = json!({"kind":"run_finished", "message_id":"m-end", "from":{"run":run}, "body":{"status":"failed (exit status: 7)"}}).to_string();
    let gateway = replies_gateway(vec![first.clone(), conflict, broken, panicky, reviewer_end, end]);
    let c = crate::store::open(root.path()).unwrap();
    c.execute_batch("CREATE TRIGGER broken_reviewer BEFORE INSERT ON auto_review_inbox WHEN NEW.message_id = 'm-broken' BEGIN SELECT RAISE(FAIL, 'broken'); END;").unwrap();
    super::install_durable_gateway_sink(&gateway, Arc::new(move |raw| {
        if raw.contains("m-panic") {
            Ok(crate::auto_review::persist_or_pass(raw, || panic!("synthetic reviewer panic")))
        } else {
            sink(raw)
        }
    })).unwrap();
    super::install_gateway_sink(&gateway, Arc::new(|_| {})).unwrap();
    assert_eq!(super::drain_ended_messages(&gateway, "restart"), 6);
    assert!(take_ended_message(&reviewer).is_none(), "a verified reviewer end does not occupy the CI cache");
    assert_eq!(super::message_verdict(&take_ended_message(&run).unwrap()), Some(7));
    let saved: String = c.query_row("SELECT raw FROM auto_review_inbox WHERE message_id = 'm-same'", [], |r| r.get(0)).unwrap();
    assert_eq!(saved, first);
    let lost: i64 = c.query_row("SELECT count(*) FROM auto_review_inbox WHERE message_id IN ('m-broken','m-panic')", [], |r| r.get(0)).unwrap();
    assert_eq!(lost, 0);
}

#[test]
fn durable_gateway_retries_before_restart_drain_or_next_read() {
    for panics in [false, true] {
        let run = test_run_id();
        let report = json!({"kind":"report", "message_id":"first", "body":{"report":"untrusted-canary"}}).to_string();
        let end = json!({"kind":"run_finished", "message_id":"second", "from":{"run":run}, "body":{"status":"failed (exit status: 7)"}}).to_string();
        let gateway = replies_gateway(vec![report, end]);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        super::install_durable_gateway_sink(&gateway, Arc::new(move |raw| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                if panics { panic!("untrusted-canary"); }
                return Err(());
            }
            Ok(raw.replace("untrusted-canary", "withheld"))
        })).unwrap();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let copy = delivered.clone();
        super::install_gateway_sink(&gateway, Arc::new(move |m| copy.lock().unwrap().push(m.to_owned()))).unwrap();
        assert!(super::read_ends(&gateway, "test", None).is_err());
        assert!(delivered.lock().unwrap().is_empty());
        assert!(take_ended_message(&run).is_none());
        assert_eq!(super::drain_ended_messages(&gateway, "restart"), 2);
        let messages = delivered.lock().unwrap();
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("withheld") && !messages[0].contains("untrusted-canary"));
        assert!(messages[1].contains("second"));
        assert_eq!(super::message_verdict(&take_ended_message(&run).unwrap()), Some(7));
        assert!(take_ended_message(&run).is_none());
        assert!(super::install_durable_gateway_sink(&gateway, Arc::new(|raw| Ok(raw.to_owned()))).is_err());
        assert!(calls.load(Ordering::SeqCst) >= 3);
    }
}

#[test]
fn reviewer_gateway_pump_reads_without_any_ci_boxes_and_stops() {
    let report = json!({"kind":"report", "message_id":"pump-event"}).to_string();
    let gateway = replies_gateway(vec![report.clone()]);
    assert!(super::start_gateway_pump(&gateway).is_err(), "a durable sink is required before reading");
    super::install_durable_gateway_sink(&gateway, Arc::new(|raw| Ok(raw.to_owned()))).unwrap();
    let (send, received) = std::sync::mpsc::channel();
    super::install_gateway_sink(&gateway, Arc::new(move |m| { let _ = send.send(m.to_owned()); })).unwrap();
    let pump = super::start_gateway_pump(&gateway).unwrap();
    assert!(super::start_gateway_pump(&gateway).is_err(), "one pump per gateway");
    assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), report);
    drop(pump);
    let reader = super::ticker_for(&gateway);
    assert!(!reader.st.lock().unwrap().pumping, "drop joins and releases the reader");
    let pump = super::start_gateway_pump(&gateway).unwrap();
    drop(pump);
}

#[test]
fn reviewer_gateway_pump_stops_after_an_inflight_gateway_answer() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let gateway = format!("http://127.0.0.1:{}/mcp", server.server_addr().to_ip().unwrap().port());
    let (started, incoming) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let server_thread = std::thread::spawn(move || {
        let req = server.recv().unwrap();
        started.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let response = json!({"jsonrpc":"2.0", "id":1, "result":{"content":[{"type":"text", "text":"no message"}]}});
        let _ = req.respond(tiny_http::Response::from_string(response.to_string()));
    });
    super::install_durable_gateway_sink(&gateway, Arc::new(|raw| Ok(raw.to_owned()))).unwrap();
    let pump = super::start_gateway_pump(&gateway).unwrap();
    incoming.recv_timeout(Duration::from_secs(2)).unwrap();
    let (joined, done) = std::sync::mpsc::channel();
    let stopper = std::thread::spawn(move || { drop(pump); joined.send(()).unwrap(); });
    release.send(()).unwrap();
    done.recv_timeout(Duration::from_secs(5)).unwrap();
    stopper.join().unwrap();
    server_thread.join().unwrap();
    assert!(!super::ticker_for(&gateway).st.lock().unwrap().pumping);
}

#[test]
fn reviewer_gateway_pump_and_restart_drain_keep_one_dispatch_order() {
    let first = json!({"kind":"report", "message_id":"pump-first"}).to_string();
    let second = json!({"kind":"report", "message_id":"drain-second"}).to_string();
    let gateway = replies_gateway(vec![first.clone(), second.clone()]);
    let (started, in_sink) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    super::install_durable_gateway_sink(&gateway, Arc::new(move |raw| {
        if raw.contains("pump-first") {
            started.send(()).unwrap();
            wait.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
        }
        Ok(raw.to_owned())
    })).unwrap();
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let copy = delivered.clone();
    super::install_gateway_sink(&gateway, Arc::new(move |m| copy.lock().unwrap().push(m.to_owned()))).unwrap();
    let pump = super::start_gateway_pump(&gateway).unwrap();
    in_sink.recv_timeout(Duration::from_secs(2)).unwrap();
    let gateway_b = gateway.clone();
    let drain = std::thread::spawn(move || super::drain_ended_messages(&gateway_b, "restart"));
    let reader = super::ticker_for(&gateway);
    {
        let state = reader.reader.state.lock().unwrap();
        let (state, result) = reader.reader.changed.wait_timeout_while(state, Duration::from_secs(1), |s| s.drains_waiting == 0).unwrap();
        assert!(!result.timed_out() && state.drains_waiting > 0);
    }
    release.send(()).unwrap();
    assert_eq!(drain.join().unwrap(), 1);
    drop(pump);
    assert_eq!(*delivered.lock().unwrap(), vec![first, second]);
}

#[test]
fn reviewer_gateway_pump_retries_persistence_before_reading_again() {
    let first = json!({"kind":"report", "message_id":"pump-first"}).to_string();
    let second = json!({"kind":"report", "message_id":"pump-second"}).to_string();
    let gateway = replies_gateway(vec![first.clone(), second.clone()]);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let seen = attempts.clone();
    super::install_durable_gateway_sink(&gateway, Arc::new(move |raw| {
        let mut seen = seen.lock().unwrap();
        seen.push(raw.to_owned());
        if seen.len() == 1 { return Err(()); }
        Ok(raw.to_owned())
    })).unwrap();
    let (send, received) = std::sync::mpsc::channel();
    super::install_gateway_sink(&gateway, Arc::new(move |m| { let _ = send.send(m.to_owned()); })).unwrap();
    let pump = super::start_gateway_pump(&gateway).unwrap();
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), first);
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), second);
    drop(pump);
    let attempts = attempts.lock().unwrap();
    assert_eq!(&attempts[..3], &[first.clone(), first, second]);
}

#[test]
fn durable_gateway_skips_only_exact_empty_answers() {
    let gateway = replies_gateway(vec!["no message after 2s".into(), "no message after 2s untrusted-canary".into()]);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let copy = calls.clone();
    super::install_durable_gateway_sink(&gateway, Arc::new(move |raw| {
        copy.lock().unwrap().push(raw.to_owned());
        Ok(raw.replace("untrusted-canary", "withheld"))
    })).unwrap();
    super::read_ends(&gateway, "test", None).unwrap();
    assert!(calls.lock().unwrap().is_empty(), "an exact empty protocol answer is not persisted");
    super::read_ends(&gateway, "test", None).unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "a prefix with a suffix is not trusted as an empty answer");
    assert!(calls[0].contains("untrusted-canary"));
}

#[test]
fn durable_gateway_sqlite_failure_never_holds_back_ci_and_redacts_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let durable = crate::auto_review::gateway_sink(root.path()).unwrap();
    let c = crate::store::open(root.path()).unwrap();
    let secret = hex::encode(rand::random::<[u8; 32]>());
    c.execute("INSERT INTO auto_review_feed_hashes (feed_hash) VALUES (?1)", [crate::config::hash_token(&secret)]).unwrap();
    c.execute_batch("CREATE TRIGGER stop_gateway_inbox BEFORE INSERT ON auto_review_inbox BEGIN SELECT RAISE(FAIL, 'simulated'); END;").unwrap();
    let ran = [test_run_id(), test_run_id()];
    let end = |id: &str, run: &str| json!({"kind":"run_finished", "message_id":id, "from":{"run":run}, "body":{"status":"failed (exit status: 7)", "untrusted":secret}}).to_string();
    let gateway = replies_gateway(vec![end("unsaved", &ran[0]), end("event", &ran[1])]);
    super::install_durable_gateway_sink(&gateway, durable).unwrap();
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let copy = delivered.clone();
    super::install_gateway_sink(&gateway, Arc::new(move |m| copy.lock().unwrap().push(m.to_owned()))).unwrap();
    // Not saved: CI still gets its end, without the secret.
    super::read_ends(&gateway, "test", None).unwrap();
    assert_eq!(c.query_row("SELECT count(*) FROM auto_review_inbox", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    c.execute_batch("DROP TRIGGER stop_gateway_inbox;").unwrap();
    super::read_ends(&gateway, "test", None).unwrap();
    let saved: String = c.query_row("SELECT raw FROM auto_review_inbox WHERE message_id = 'event'", [], |r| r.get(0)).unwrap();
    assert!(!saved.contains(&secret) && saved.contains("[feed secret removed]"));
    assert_eq!(delivered.lock().unwrap().len(), 2);
    assert!(delivered.lock().unwrap()[1] == saved);
    for run in ran {
        let ended = take_ended_message(&run).unwrap();
        assert!(!ended.contains(&secret) && ended.contains("[feed secret removed]"));
        assert_eq!(super::message_verdict(&ended), Some(7));
    }
}

#[test]
fn durable_gateway_recovers_a_panic_after_sqlite_commit() {
    let root = tempfile::tempdir().unwrap();
    let durable = crate::auto_review::gateway_sink(root.path()).unwrap();
    let c = crate::store::open(root.path()).unwrap();
    let run = test_run_id();
    let end = json!({"kind":"run_finished", "message_id":"commit-then-panic", "from":{"run":run}, "body":{"status":"failed (exit status: 7)"}}).to_string();
    let gateway = replies_gateway(vec![end]);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    super::install_durable_gateway_sink(&gateway, Arc::new(move |raw| {
        let safe = durable(raw)?;
        if count.fetch_add(1, Ordering::SeqCst) == 0 { panic!("simulated after durable save"); }
        Ok(safe)
    })).unwrap();
    assert!(super::read_ends(&gateway, "test", None).is_err());
    assert_eq!(c.query_row("SELECT count(*) FROM auto_review_inbox WHERE message_id = 'commit-then-panic'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert!(take_ended_message(&run).is_none());
    super::read_ends(&gateway, "test", None).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(c.query_row("SELECT count(*) FROM auto_review_inbox WHERE message_id = 'commit-then-panic'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(super::message_verdict(&take_ended_message(&run).unwrap()), Some(7));
    assert!(take_ended_message(&run).is_none());
}

#[test]
fn durable_gateway_serializes_a_blocked_reader_with_restart_drain() {
    let run = test_run_id();
    let first = json!({"kind":"report", "message_id":"first"}).to_string();
    let second = json!({"kind":"run_finished", "message_id":"second", "from":{"run":run}, "body":{"status":"failed (exit status: 7)"}}).to_string();
    let gateway = replies_gateway(vec![first.clone(), second.clone()]);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let (started, in_sink) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    super::install_durable_gateway_sink(&gateway, Arc::new(move |raw| {
        let count = { let mut values = seen.lock().unwrap(); values.push(raw.to_owned()); values.len() };
        if count == 1 {
            started.send(()).unwrap();
            wait.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
            return Err(());
        }
        Ok(raw.to_owned())
    })).unwrap();
    let gateway_a = gateway.clone();
    let ordinary = std::thread::spawn(move || super::read_ends(&gateway_a, "ordinary", None));
    in_sink.recv_timeout(Duration::from_secs(2)).unwrap();
    let gateway_b = gateway.clone();
    let drain = std::thread::spawn(move || super::drain_ended_messages(&gateway_b, "restart"));
    let reader = super::ticker_for(&gateway);
    {
        let state = reader.reader.state.lock().unwrap();
        let (state, result) = reader.reader.changed.wait_timeout_while(state, Duration::from_secs(1), |s| s.drains_waiting == 0).unwrap();
        assert!(!result.timed_out() && state.drains_waiting > 0);
    }
    assert_eq!(calls.lock().unwrap().len(), 1, "the drain cannot dequeue while persistence is blocked");
    release.send(()).unwrap();
    assert!(ordinary.join().unwrap().is_err());
    assert_eq!(drain.join().unwrap(), 2);
    let values = calls.lock().unwrap();
    assert_eq!(&values[..3], &[first.clone(), first, second], "the same answer is retried before another dequeue");
    assert_eq!(super::message_verdict(&take_ended_message(&run).unwrap()), Some(7));
    assert!(take_ended_message(&run).is_none());
}

#[test]
fn durable_gateway_hides_read_errors_and_cannot_install_after_reading() {
    let gateway = replies_gateway(vec!["no message".into()]);
    let reader = super::ticker_for(&gateway);
    super::install_durable_gateway_sink(&gateway, Arc::new(|raw| Ok(raw.to_owned()))).unwrap();
    let _turn = reader.reader.enter(None, false).unwrap();
    let error = super::next_gateway_answer(&reader, || anyhow::bail!("untrusted-canary")).unwrap_err().to_string();
    assert_eq!(error, "gateway read failed");
    drop(_turn);
    let other = replies_gateway(vec!["no message".into()]);
    super::read_ends(&other, "test", None).unwrap();
    assert!(super::install_durable_gateway_sink(&other, Arc::new(|raw| Ok(raw.to_owned()))).is_err());
}

#[test]
fn a_busy_gateway_reader_does_not_block_a_watch_past_its_budget() {
    let gateway = replies_gateway(vec![json!({ "kind": "report", "message_id": "must-not-be-consumed" }).to_string()]);
    let reader = super::ticker_for(&gateway);
    let _held = reader.reader.enter(None, false).unwrap();
    let start = Instant::now();
    let outcome = super::read_gateway_message(&gateway, "test", Some(Duration::from_millis(20)), |_| panic!("another reader owns the gateway")).unwrap();
    assert_eq!(outcome, super::ReadOutcome::NotRead);
    assert!(start.elapsed() < Duration::from_secs(1));
    {
        let mut st = reader.st.lock().unwrap();
        st.failures = 3;
        st.events = 9;
    }
    reader.read_outcome(outcome);
    let st = reader.st.lock().unwrap();
    assert_eq!((st.failures, st.events), (3, 9), "a skipped read is not a successful gateway answer");
}

#[test]
fn a_long_deadline_does_not_stop_a_watch_checking_its_box() {
    let gateway = replies_gateway(vec![json!({ "kind": "report", "message_id": "must-not-be-consumed" }).to_string()]);
    let reader = super::ticker_for(&gateway);
    let _held = reader.reader.enter(None, false).unwrap();
    let start = Instant::now();
    let outcome = super::read_gateway_message(&gateway, "test", Some(Duration::from_secs(5)), |_| panic!("another reader owns the gateway")).unwrap();
    assert_eq!(outcome, super::ReadOutcome::NotRead);
    assert!(start.elapsed() < Duration::from_secs(4), "a long no-run deadline must not hide feed and name checks");
}

#[test]
fn a_waiting_drain_has_priority_even_when_the_reader_is_free() {
    let state = super::ReaderState { busy: false, waiting: 1, drains_waiting: 1 };
    assert!(!state.allows(false), "ordinary reads must yield to the waiting drain");
    assert!(state.allows(true));
    assert!(!super::ReaderState { busy: true, waiting: 1, drains_waiting: 1 }.allows(true));
}

#[test]
fn restart_drain_gets_the_next_turn_before_waiting_readers() {
    let run = test_run_id();
    let end = json!({"kind":"run_finished", "from":{"run":run}, "body":{"status":"failed (exit status: 7)"}}).to_string();
    let gateway = replies_gateway(vec![end]);
    let reader = super::ticker_for(&gateway);
    let held = reader.reader.enter(None, false).unwrap();
    let g = gateway.clone();
    let drain = std::thread::spawn(move || super::drain_ended_messages(&g, "restart"));
    {
        let st = reader.reader.state.lock().unwrap();
        let (st, result) = reader.reader.changed.wait_timeout_while(st, Duration::from_secs(1), |s| s.drains_waiting == 0).unwrap();
        assert!(!result.timed_out() && st.drains_waiting > 0, "drain registered its priority");
    }
    let g = gateway.clone();
    let ordinary = std::thread::spawn(move || super::read_ends(&g, "ordinary", None).unwrap());
    {
        let st = reader.reader.state.lock().unwrap();
        let (st, result) = reader.reader.changed.wait_timeout_while(st, Duration::from_secs(1), |s| s.waiting < 2).unwrap();
        assert!(!result.timed_out() && st.waiting >= 2, "both readers are waiting");
    }
    drop(held);
    assert_eq!(drain.join().unwrap(), 1, "the drain, not the ordinary reader, gets the held end");
    assert_eq!(ordinary.join().unwrap(), super::ReadOutcome::Read);
    assert_eq!(super::message_verdict(&take_ended_message(&run).unwrap()), Some(7));
}

#[test]
fn a_panicking_sink_does_not_strand_the_reader_or_its_turn() {
    let first = json!({"kind":"report", "message_id":"first"}).to_string();
    let second = json!({"kind":"report", "message_id":"second"}).to_string();
    let gateway = replies_gateway(vec![first, second]);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let copy = calls.clone();
    super::install_gateway_sink(&gateway, Arc::new(move |_| {
        assert_ne!(copy.fetch_add(1, Ordering::SeqCst), 0, "simulated consumer panic");
    })).unwrap();
    let reader = super::ticker_for(&gateway);
    {
        let mut st = reader.st.lock().unwrap();
        st.reading = true;
        st.stepping = true;
    }
    let copy = reader.clone();
    assert!(std::thread::spawn(move || copy.read()).join().is_err());
    assert!(!reader.st.lock().unwrap().reading, "a later kick can start another reader");
    assert_eq!(super::read_ends(&gateway, "after panic", Some(Duration::from_secs(1))).unwrap(), super::ReadOutcome::Read);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn concurrent_readers_dispatch_before_the_next_gateway_read() {
    let first = json!({"kind":"report", "message_id":"first"}).to_string();
    let second = json!({"kind":"report", "message_id":"second"}).to_string();
    let gateway = replies_gateway(vec![first.clone(), second.clone()]);
    let order = Arc::new(Mutex::new(Vec::new()));
    let output = order.clone();
    let (started, in_callback) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    super::install_gateway_sink(&gateway, Arc::new(move |m| {
        if m.contains("first") {
            started.send(()).unwrap();
            wait.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
        }
        output.lock().unwrap().push(m.to_string());
    })).unwrap();
    let g = gateway.clone();
    let a = std::thread::spawn(move || super::read_ends(&g, "first", None).unwrap());
    in_callback.recv_timeout(Duration::from_secs(2)).unwrap();
    let g = gateway.clone();
    let b = std::thread::spawn(move || super::read_ends(&g, "second", None).unwrap());
    let reader = super::ticker_for(&gateway);
    {
        let st = reader.reader.state.lock().unwrap();
        let (st, result) = reader.reader.changed.wait_timeout_while(st, Duration::from_secs(1), |s| s.waiting == 0).unwrap();
        assert!(!result.timed_out() && st.waiting > 0, "the second caller waits for dispatch");
    }
    release.send(()).unwrap();
    assert_eq!(a.join().unwrap(), super::ReadOutcome::Read);
    assert_eq!(b.join().unwrap(), super::ReadOutcome::Read);
    assert_eq!(*order.lock().unwrap(), vec![first, second]);
}

#[test]
fn a_peer_message_about_a_boxes_end_is_ignored_before_its_real_exit_7() {
    let own = test_run_id();
    let other = test_run_id();
    let spoof = |run: &str| {
        serde_json::json!({
            "message_id": "m-spoof",
            "kind": "message",
            "from": { "agent": "mf-ci-child", "run": own },
            "body": { "kind": "run_finished", "run": run, "status": "succeeded", "cause": null }
        })
        .to_string()
    };
    let real = serde_json::json!({
        "message_id": "m-real",
        "kind": "run_finished",
        "from": { "agent": "mf-ci-child", "run": own },
        "body": { "status": "failed (exit status: 7)", "cause": null }
    })
    .to_string();
    let gw = replies_gateway(vec![spoof(&other), spoof(&own), real.clone()]);
    super::read_ends(&gw, "test", None).unwrap();
    assert!(take_ended_message(&other).is_none(), "another box's spoof filed nothing");
    assert!(take_ended_message(&own).is_none(), "its own spoof filed nothing");
    super::read_ends(&gw, "test", None).unwrap();
    assert!(take_ended_message(&other).is_none());
    assert!(take_ended_message(&own).is_none());
    super::read_ends(&gw, "test", None).unwrap();
    let got = take_ended_message(&own).expect("the real exit 7 is filed");
    assert_eq!(super::message_verdict(&got), Some(7));

    let drain_own = test_run_id();
    let drain_other = test_run_id();
    let drain_real = serde_json::json!({
        "message_id": "m-real-drain",
        "kind": "run_finished",
        "from": { "agent": "mf-ci-child", "run": drain_own },
        "body": { "status": "failed (exit status: 7)", "cause": null }
    })
    .to_string();
    let drain_gw = replies_gateway(vec![
        serde_json::json!({"message_id":"m-s1","kind":"message","from":{"agent":"mf-ci-child","run":drain_own},"body":{"kind":"run_finished","run":drain_other,"status":"succeeded","cause":null}}).to_string(),
        serde_json::json!({"message_id":"m-s2","kind":"message","from":{"agent":"mf-ci-child","run":drain_own},"body":{"kind":"run_finished","run":drain_own,"status":"succeeded","cause":null}}).to_string(),
        drain_real,
    ]);
    assert_eq!(super::drain_ended_messages(&drain_gw, "test"), 3, "the peer messages are read and logged, and the real end filed");
    assert!(take_ended_message(&drain_other).is_none(), "drain filed nothing for the other run");
    let got = take_ended_message(&drain_own).expect("drain filed the real end");
    assert_eq!(super::message_verdict(&got), Some(7));
}

#[test]
fn a_peer_message_about_a_running_boxes_end_does_not_end_its_watch() {
    let run = test_run_id();
    let spoof = serde_json::json!({
        "message_id": "m-spoof",
        "kind": "message",
        "from": { "agent": "mf-ci-child", "run": run },
        "body": { "kind": "run_finished", "run": run, "status": "succeeded", "cause": null }
    })
    .to_string();
    let real = serde_json::json!({
        "message_id": "m-real",
        "kind": "run_finished",
        "from": { "agent": "mf-ci-child", "run": run },
        "body": { "status": "failed (exit status: 7)", "cause": null }
    })
    .to_string();
    let gw = replies_gateway(vec![spoof, real]);
    super::read_ends(&gw, "its box", None).unwrap();
    let feed = Feed::start(0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(Mutex::new(std::fs::File::create(dir.path().join("log")).unwrap()));
    let now = Instant::now();
    let mut w = Watch {
        secret: "box-secret".into(),
        box_secret: "box-secret".into(),
        record: None,
        name: Some("mf-ci-child".into()),
        lost: None,
        queued: None,
        refused: None,
        no_run_by: None,
        deadline_probe: None,
        name_said: None,
        pending: None,
        run: Some(run.clone()),
        log,
        job_box: true,
        deadline: now + Duration::from_secs(600),
        limit: Duration::from_secs(600),
        start_by: now + Duration::from_secs(600),
        start_timeout: Duration::from_secs(60),
        start_said: false,
        ended_at: None,
        started: true,
        spawned: Some(now),
        spawned_unix: 0,
    };
    assert!(step(&mut w, &feed, now, &mut || {}).is_none());
    assert!(w.ended_at.is_none(), "a peer message does not end a running box's watch");
    assert!(ended_message(&run).is_none(), "and nothing was filed for it");
    super::read_ends(&gw, "its box", None).unwrap();
    assert!(step(&mut w, &feed, now, &mut || {}).is_none(), "its real end waits for the status it may still post");
    let (_, m) = w.ended_at.as_ref().expect("its real end reaches the watch");
    assert_eq!(super::message_verdict(m), Some(7));
}

#[test]
fn an_unusual_wait_answer_is_reported_cut_to_300_but_the_empty_answer_is_silent() {
    for empty in ["no message", "no message after 2s", "no message after 1 second"] {
        assert!(super::no_message_answer(empty), "{empty:?}");
        assert_eq!(super::odd_wait_answer(empty), None, "{empty:?}");
    }
    for message in [r#"{"message_id":"m-1"}"#, r#"{"kind":"message","body":{}}"#, r#"{"kind":"run_finished"}"#] {
        assert_eq!(super::odd_wait_answer(message), None, "{message:?}");
    }
    assert_eq!(super::odd_wait_answer("something\nelse").as_deref(), Some("something else"));
    let long = "x".repeat(400);
    assert_eq!(super::odd_wait_answer(&long).unwrap().chars().count(), 300);
}

#[test]
fn a_watch_with_no_run_takes_a_filed_end_by_its_sender_name() {
    let run = test_run_id();
    let name = format!("mf-ci-child-{}", &run[4..]);
    let m = serde_json::json!({
        "message_id": "m-real",
        "kind": "run_finished",
        "from": { "agent": name, "run": run },
        "body": { "status": "failed (exit status: 7)", "cause": null }
    })
    .to_string();
    super::file_ended(&m);
    let feed = Feed::start(0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(Mutex::new(std::fs::File::create(dir.path().join("log")).unwrap()));
    let now = Instant::now();
    let mut w = Watch {
        secret: "box-secret".into(),
        box_secret: "box-secret".into(),
        record: None,
        name: Some(name),
        lost: None,
        queued: None,
        refused: None,
        no_run_by: None,
        deadline_probe: None,
        name_said: None,
        pending: None,
        run: None,
        log,
        job_box: true,
        deadline: now + Duration::from_secs(600),
        limit: Duration::from_secs(600),
        start_by: now + Duration::from_secs(600),
        start_timeout: Duration::from_secs(60),
        start_said: false,
        ended_at: None,
        started: true,
        spawned: Some(now),
        spawned_unix: 0,
    };
    assert!(step(&mut w, &feed, now, &mut || {}).is_none());
    let (_, got) = w.ended_at.as_ref().expect("an unknown-run watch finds a filed end by from.agent");
    assert_eq!(super::message_verdict(got), Some(7));
    assert_eq!(w.run.as_deref(), Some(run.as_str()), "the watch learns its run from the message");
    assert!(ended_message(&run).is_none(), "taken from ENDED by name");
}
