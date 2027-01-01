use super::*;
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

fn item(id: u64, class: u8, age: u64, since: Instant) -> Item {
    Item { id, class, age, since, size: String::new(), reserve: None, blocked_since: None, last: None, last_at: None, no_room: false, prepared: false, label: None, first: 0 }
}

fn no_room() -> Answer {
    Answer::Refused(Refusal::NoRoom, "no room on this node".into())
}

/// The ids in the order a walk offers them, every one refused for room.
fn offered(o: &mut Order, now: Instant) -> Vec<u64> {
    let mut seen = vec![];
    o.walk(now, &mut |i| {
        seen.push(i.id);
        no_room()
    });
    seen
}

#[test]
fn jobs_are_offered_main_then_queue_then_branch_each_oldest_commit_first() {
    let t = Instant::now();
    let o = Order { items: vec![item(1, 2, 5, t), item(2, 2, 3, t), item(3, 1, 9, t), item(4, 0, 8, t), item(5, 1, 2, t)] };
    // Branches never block, so all are offered.
    let ids = o.sorted(t).iter().map(|i| i.id).collect::<Vec<_>>();
    assert_eq!(ids, [4, 5, 3, 2, 1], "main, queue by commit age, branch by commit age");
}

#[test]
fn a_branch_job_that_has_waited_ten_minutes_goes_ahead_of_branches_never_of_main_or_the_queue() {
    // mf-0qt4: promoted to the queue class, a backlog of old branch jobs (older commits) ran before
    // a fresh candidate. Aging now lifts a branch job above other branch jobs only.
    let t = Instant::now();
    let old = t.checked_sub(AGE_AFTER + Duration::from_millis(10)).unwrap();
    // 1 a queue candidate, 2 an aged branch job with an older commit, 3 main's, 4 a young branch job with an older commit still.
    let o = Order { items: vec![item(1, 1, 5, t), item(2, 2, 7, old), item(3, 0, 9, t), item(4, 2, 1, t)] };
    let ids = o.sorted(t).iter().map(|i| i.id).collect::<Vec<_>>();
    assert_eq!(ids, [3, 1, 2, 4], "main, the candidate, then the aged branch job ahead of the younger branch job with the older commit");
    // A backlog of old branch jobs and a fresh candidate: the candidate is offered first.
    let mut items: Vec<Item> = (10..20).map(|i| item(i, 2, 1, old)).collect();
    items.push(item(99, 1, 500, t));
    let mut o = Order { items };
    let mut first = None;
    o.walk(t, &mut |i| {
        first.get_or_insert(i.id);
        Answer::Refused(Refusal::Cap, "may start at most 8 boxes".into())
    });
    assert_eq!(first, Some(99), "the fresh candidate is admitted before every old branch job");
}

#[test]
fn a_walk_starts_jobs_in_order_and_stops_on_the_cap_or_a_transient_refusal() {
    let t = Instant::now();
    let mk = || Order { items: (1..=4).map(|i| item(i, 2, i, t)).collect() };
    let (mut started, mut o) = (vec![], mk());
    let n = o.walk(t, &mut |i| if i.id <= 2 { started.push(i.id); Answer::Started } else { Answer::Refused(Refusal::Cap, "may start at most 8 boxes".into()) });
    assert_eq!((n, started, o.items.len()), (2, vec![1, 2], 2), "the cap stops the walk, and the rest wait");
    let mut o = mk();
    let mut asked = 0;
    o.walk(t, &mut |_| {
        asked += 1;
        Answer::Refused(Refusal::Transient, "the ledger is busy; try again".into())
    });
    assert_eq!((asked, o.items.len()), (1, 4), "a transient refusal stops the walk and costs nobody their place");
}

#[test]
fn a_branch_job_that_does_not_fit_is_overtaken_by_the_ones_behind_it() {
    let t = Instant::now();
    let mut o = Order { items: vec![item(1, 2, 1, t), item(2, 2, 2, t), item(3, 2, 3, t)] };
    let mut started = vec![];
    o.walk(t, &mut |i| if i.id == 1 { no_room() } else { started.push(i.id); Answer::Started });
    assert_eq!(started, [2, 3], "BestEffortFIFO: the big branch job waits, the small ones go");
    assert_eq!(o.items.len(), 1);
    assert!(o.items[0].blocked_since.is_none(), "a branch job blocks nobody");
}

#[test]
fn a_main_job_that_does_not_fit_holds_the_jobs_behind_it_for_ten_minutes_and_is_still_asked_first() {
    // 2026-12-13: wicket's 7 GB test box with n2 down held every branch job for as long as it waited.
    let t = Instant::now();
    let mut o = Order { items: vec![item(1, 0, 1, t), item(2, 2, 99, t), item(3, 1, 3, t)] };
    assert_eq!(offered(&mut o, t), [1], "main's job, refused: nothing behind it is offered");
    let later = t + BLOCK_MAX - Duration::from_millis(100);
    assert_eq!(offered(&mut o, later), [1], "still within its block");
    let after = t + BLOCK_MAX + Duration::from_millis(100);
    let mut seen = vec![];
    o.walk(after, &mut |i| {
        seen.push(i.id);
        if i.id == 1 { no_room() } else { Answer::Started }
    });
    assert_eq!(seen, [1, 3, 2], "past the block the others are offered, but main's job is asked first every time");
    assert_eq!(o.items.iter().map(|i| i.id).collect::<Vec<_>>(), [1]);
}

#[test]
fn a_queue_job_and_an_older_branch_job_of_one_size_do_not_wait_for_each_other() {
    // 2026-12-12: each waited for the other for 50 minutes and no box started. Here the queue job
    // is first whatever the branch job's age, and once room frees it starts and the branch job after it.
    let t = Instant::now();
    let mut o = Order { items: vec![item(1, 2, 1, t), item(2, 1, 9, t)] };
    assert_eq!(offered(&mut o, t), [2], "the queue job is asked, and blocks the older branch job");
    let mut order = vec![];
    o.walk(t, &mut |i| {
        order.push(i.id);
        Answer::Started
    });
    assert_eq!(order, [2, 1]);
    assert!(o.items.is_empty());
}

#[test]
fn a_refused_transient_wake_hold_keeps_its_place_and_is_offered_again() {
    // Run 4650 (2026-12-16) errored on "the room ... is held for waiting wake ... ask again once they
    // have started": here that is a refusal that costs nothing, and the next walk offers it again.
    let t = Instant::now();
    let mut o = Order { items: vec![item(1, 0, 1, t)] };
    o.walk(t, &mut |_| Answer::Refused(Refusal::Transient, "the room that would take this box is held for 2 waiting wake(s): ask again once they have started".into()));
    assert_eq!(o.items.len(), 1);
    assert!(o.items[0].last.as_deref().unwrap().contains("waiting wake"), "the refusal's own text is kept for the list");
    assert!(o.items[0].blocked_since.is_none(), "a transient refusal starts no block");
    assert_eq!(o.walk(t, &mut |_| Answer::Started), 1);
}

#[test]
fn the_order_depends_on_the_jobs_only_not_on_when_they_joined() {
    // A restart rebuilds the list from the spool and the notes: the same jobs give the same order.
    let t = Instant::now();
    let mut rng = StdRng::seed_from_u64(7);
    let items: Vec<Item> = (0..40).map(|i| item(i, rng.gen_range(0..3), rng.gen_range(0..10), t.checked_sub(Duration::from_millis(rng.gen_range(0..600))).unwrap())).collect();
    let want = Order { items: items.clone() }.sorted(t).iter().map(|i| i.order_key(t)).collect::<Vec<_>>();
    for _ in 0..20 {
        let mut shuffled = items.clone();
        shuffled.shuffle(&mut rng);
        let got = Order { items: shuffled }.sorted(t).iter().map(|i| i.order_key(t)).collect::<Vec<_>>();
        assert_eq!(got, want);
    }
}

/// A fake wicket: nodes with room, a cap on boxes, and what each running box holds.
struct Wicket {
    free: Vec<(u32, u32)>,
    cap: usize,
    running: Vec<(u64, usize, (u32, u32))>,
}

impl Wicket {
    fn fits(&self, need: (u32, u32)) -> Option<usize> {
        self.free.iter().position(|f| f.0 >= need.0 && f.1 >= need.1)
    }
    fn offer(&mut self, id: u64, need: (u32, u32)) -> Answer {
        if self.running.len() >= self.cap {
            return Answer::Refused(Refusal::Cap, "may start at most N boxes".into());
        }
        match self.fits(need) {
            Some(n) => {
                self.free[n] = (self.free[n].0 - need.0, self.free[n].1 - need.1);
                self.running.push((id, n, need));
                Answer::Started
            }
            None => no_room(),
        }
    }
    fn end(&mut self, k: usize) {
        let (_, n, need) = self.running.remove(k);
        self.free[n] = (self.free[n].0 + need.0, self.free[n].1 + need.1);
    }
}

#[test]
fn a_property_test_over_a_fake_wicket_nothing_idles_nothing_is_overtaken_and_everything_starts() {
    for seed in 0..60u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let sizes = [(1, 1), (2, 2), (4, 4), (7, 6)];
        let nodes: Vec<(u32, u32)> = (0..rng.gen_range(1..4)).map(|_| (rng.gen_range(8..16), rng.gen_range(6..12))).collect();
        let mut w = Wicket { free: nodes, cap: rng.gen_range(2..9), running: vec![] };
        let mut need = std::collections::HashMap::new();
        let mut o = Order::default();
        let t0 = Instant::now();
        let mut next = 0u64;
        // One step is a second of the walk's clock; a quarter of an hour of arrivals and ends,
        // then no more arrivals until all is drained.
        let (busy, total) = (900u64, 5000u64);
        for step in 0..total {
            let now = t0 + Duration::from_secs(step);
            if step < busy && rng.gen_bool(0.5) {
                next += 1;
                let class = [0u8, 1, 2, 2, 2][rng.gen_range(0..5)];
                need.insert(next, sizes[rng.gen_range(0..sizes.len())]);
                o.items.push(item(next, class, rng.gen_range(0..50), now));
            }
            while !w.running.is_empty() && rng.gen_bool(if step < busy { 0.25 } else { 0.6 }) {
                let k = rng.gen_range(0..w.running.len());
                w.end(k);
            }
            let sorted_before = o.sorted(now);
            let mut started = vec![];
            o.walk(now, &mut |i| {
                let a = w.offer(i.id, need[&i.id]);
                if a == Answer::Started {
                    started.push(i.id);
                }
                a
            });
            let key = |i: &Item| i.order_key(now);
            // A job of main's or a queue's, refused for room within its block, is never overtaken.
            for s in &started {
                let sk = key(sorted_before.iter().find(|i| i.id == *s).unwrap());
                for y in &o.items {
                    let blocked = y.blocked_since.is_some_and(|b| now.saturating_duration_since(b) < BLOCK_MAX);
                    assert!(!(key(y) < sk && y.rank_class(now) <= 1 && blocked), "seed {seed} step {step}: job {} overtook blocked job {}", s, y.id);
                }
            }
            // Nothing idles: a waiting job that fits and isn't held behind a blocked earlier job is a bug.
            if w.running.len() < w.cap {
                let sorted = o.sorted(now);
                for (k, x) in sorted.iter().enumerate() {
                    let held = sorted[..k].iter().any(|y| y.rank_class(now) <= 1 && y.blocked_since.is_some_and(|b| now.saturating_duration_since(b) < BLOCK_MAX));
                    assert!(held || w.fits(need[&x.id]).is_none(), "seed {seed} step {step}: job {} fits and waits with the cap not reached", x.id);
                }
            }
            if step >= busy && o.items.is_empty() && w.running.is_empty() {
                break;
            }
        }
        assert!(o.items.is_empty(), "seed {seed}: every job that fits some node starts: {} left", o.items.len());
    }
}

/// The line with threads: a job that waits on a shared fetch holds no place, so the fetch box's own
/// job gets its turn (2026-12-11: every slot held by a job waiting on a fetch box that waited for one).
#[test]
fn jobs_waiting_on_a_shared_fetch_do_not_keep_the_fetch_box_out_of_the_line() {
    let line = Line::new();
    let fetched = Arc::new((Mutex::new(false), Condvar::new()));
    let (cap, started) = (2usize, Arc::new(Mutex::new(vec![])));
    // Three jobs wait for the fetch (more than the cap): they are not on the line.
    let waiters: Vec<_> = (0..3)
        .map(|_| {
            let f = fetched.clone();
            std::thread::spawn(move || {
                let (m, c) = &*f;
                let mut done = m.lock().unwrap();
                while !*done {
                    done = c.wait(done).unwrap();
                }
            })
        })
        .collect();
    // The job that runs the fetch box takes its turn and starts it, with the cap not reached.
    let id = line.join(2, 1, "4g/4".into(), Instant::now(), None, None);
    let l = line.clone();
    let s = started.clone();
    let fetcher = std::thread::spawn(move || {
        while !l.wait_turn(id, Duration::from_millis(50)) {}
        s.lock().unwrap().push("fetch box");
        l.answer(id, Answer::Started);
    });
    fetcher.join().unwrap();
    assert_eq!(*started.lock().unwrap(), ["fetch box"], "the fetch box started while {cap} would-be slots were waited on");
    *fetched.0.lock().unwrap() = true;
    fetched.1.notify_all();
    for w in waiters {
        w.join().unwrap();
    }
}

#[test]
fn the_line_hands_each_job_its_turn_in_order_and_a_started_box_leaves_it() {
    // The line walks once every job has joined (mf-1a9): a walk between the joins would offer the
    // branch job first, as the only one there.
    static HELD: AtomicBool = AtomicBool::new(true);
    fn held() -> bool {
        HELD.load(SeqCst)
    }
    let line = Line::with_draining(held);
    let order = Arc::new(Mutex::new(vec![]));
    let t = Instant::now();
    // Joined branch, queue, main: they are offered main, queue, branch.
    let ids: Vec<(u64, &str)> = [("branch", 2u8), ("queue", 1), ("main", 0)].iter().map(|(n, c)| (line.join(*c, 1, "1g/1".into(), t, None, None), *n)).collect();
    HELD.store(false, SeqCst);
    line.kick();
    let hs: Vec<_> = ids
        .into_iter()
        .map(|(id, name)| {
            let (l, o) = (line.clone(), order.clone());
            std::thread::spawn(move || {
                while !l.wait_turn(id, Duration::from_millis(50)) {}
                o.lock().unwrap().push(name);
                l.answer(id, Answer::Started);
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(*order.lock().unwrap(), ["main", "queue", "branch"]);
    let until = Instant::now() + Duration::from_secs(5);
    while !line.snapshot(None).is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(line.snapshot(None).is_empty(), "started boxes left the line");
}

#[test]
fn a_walk_does_not_offer_a_stale_order_after_the_drain_clears() {
    // mf-wkqc: the offering thread stops inside draining() after taking (on the old code) its
    // snapshot, while the test joins main and clears the drain. The drain was on for the stamp,
    // so this walk must not offer the stale branch/queue order; main goes first.
    static STATE: Mutex<(bool, bool, bool)> = Mutex::new((true, false, false));
    static MEET: Condvar = Condvar::new();
    fn draining() -> bool {
        let mut s = STATE.lock().unwrap();
        if !s.1 {
            s.1 = true;
            MEET.notify_all();
            while !s.2 {
                s = MEET.wait(s).unwrap();
            }
        }
        s.0
    }
    let line = Line::with_draining(draining);
    line.st.lock().unwrap().running = true;
    let t = Instant::now();
    let branch = line.join(2, 1, "1g/1".into(), t, None, None);
    let queue = line.join(1, 1, "1g/1".into(), t, None, None);
    let serving = {
        let line = line.clone();
        std::thread::spawn(move || line.offering(0))
    };
    {
        let mut s = STATE.lock().unwrap();
        while !s.1 {
            s = MEET.wait(s).unwrap();
        }
    }
    let main = line.join(0, 1, "1g/1".into(), t, None, None);
    let order = Arc::new(Mutex::new(vec![]));
    let hs: Vec<_> = [(main, "main"), (queue, "queue"), (branch, "branch")]
        .into_iter()
        .map(|(id, name)| {
            let (l, o) = (line.clone(), order.clone());
            std::thread::spawn(move || {
                while !l.wait_turn(id, Duration::from_millis(50)) {}
                o.lock().unwrap().push(name);
                l.answer(id, Answer::Started);
            })
        })
        .collect();
    {
        let mut s = STATE.lock().unwrap();
        s.0 = false;
        s.2 = true;
        MEET.notify_all();
    }
    for h in hs {
        h.join().unwrap();
    }
    serving.join().unwrap();
    assert_eq!(*order.lock().unwrap(), ["main", "queue", "branch"]);
    assert!(line.snapshot(None).is_empty(), "started boxes left the line");
}

#[test]
fn a_walk_does_not_offer_a_stale_order_when_the_drain_clears_while_holds_is_asked() {
    // mf-wkqc: production's holds (drain_holds) answers false once the drain has cleared. The
    // drain was on for the snapshot, then clears while this walk asks holds for the first job;
    // this walk must offer nothing from its stale branch/queue order, and the fresh walk puts
    // main first.
    static STATE: Mutex<(bool, bool, bool)> = Mutex::new((true, false, false));
    static MEET: Condvar = Condvar::new();
    fn draining() -> bool {
        STATE.lock().unwrap().0
    }
    fn holds(_: Option<&(String, u64, String)>) -> bool {
        let mut s = STATE.lock().unwrap();
        if !s.1 {
            s.1 = true;
            MEET.notify_all();
            while !s.2 {
                s = MEET.wait(s).unwrap();
            }
        }
        s.0
    }
    let line = Arc::new(Line { st: Mutex::new(State::default()), cv: Condvar::new(), draining, holds });
    line.st.lock().unwrap().running = true;
    let t = Instant::now();
    let branch = line.join(2, 1, "1g/1".into(), t, None, None);
    let queue = line.join(1, 1, "1g/1".into(), t, None, None);
    let serving = {
        let line = line.clone();
        std::thread::spawn(move || line.offering(0))
    };
    {
        let mut s = STATE.lock().unwrap();
        while !s.1 {
            s = MEET.wait(s).unwrap();
        }
    }
    let main = line.join(0, 1, "1g/1".into(), t, None, None);
    let order = Arc::new(Mutex::new(vec![]));
    let hs: Vec<_> = [(main, "main"), (queue, "queue"), (branch, "branch")]
        .into_iter()
        .map(|(id, name)| {
            let (l, o) = (line.clone(), order.clone());
            std::thread::spawn(move || {
                while !l.wait_turn(id, Duration::from_millis(50)) {}
                o.lock().unwrap().push(name);
                l.answer(id, Answer::Started);
            })
        })
        .collect();
    {
        let mut s = STATE.lock().unwrap();
        s.0 = false;
        s.2 = true;
        MEET.notify_all();
    }
    for h in hs {
        h.join().unwrap();
    }
    serving.join().unwrap();
    assert_eq!(*order.lock().unwrap(), ["main", "queue", "branch"]);
    assert!(line.snapshot(None).is_empty(), "started boxes left the line");
}

static MIX_DRAIN: AtomicBool = AtomicBool::new(true);
fn mix_draining() -> bool {
    MIX_DRAIN.load(SeqCst)
}
fn mix_holds(label: Option<&(String, u64, String)>) -> bool {
    label.is_none_or(|(repo, run, _)| repo == "r" && *run == 1)
}

#[test]
fn a_drain_holds_the_jobs_it_holds_and_offers_those_it_lets_through() {
    // mf-wkqc: while draining, a let-through run's job is offered though a held job is in the
    // line; the held job is refused for the drain and waits for the next walk after it clears.
    MIX_DRAIN.store(true, SeqCst);
    let line = Arc::new(Line { st: Mutex::new(State::default()), cv: Condvar::new(), draining: mix_draining, holds: mix_holds });
    line.st.lock().unwrap().running = true;
    let t = Instant::now();
    let held = line.join(2, 1, "1g/1".into(), t, None, Some(("r".into(), 1, "ci/held".into())));
    let through = line.join(0, 1, "1g/1".into(), t, None, Some(("r".into(), 2, "ci/through".into())));
    let serving = {
        let line = line.clone();
        std::thread::spawn(move || line.offering(0))
    };
    let order = Arc::new(Mutex::new(vec![]));
    let (l, o) = (line.clone(), order.clone());
    let h = std::thread::spawn(move || {
        while !l.wait_turn(through, Duration::from_millis(50)) {}
        o.lock().unwrap().push("through");
        l.answer(through, Answer::Started);
    });
    h.join().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while line.snapshot(None).iter().all(|s| s["job"] != "ci/held" || s["refused"].is_null()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let snap = line.snapshot(None);
    assert_eq!(snap.len(), 1, "{snap:?}");
    assert_eq!(snap[0]["job"].as_str(), Some("ci/held"), "{snap:?}");
    assert!(snap[0]["refused"].as_str().unwrap_or_default().contains("CI is draining"), "{snap:?}");
    MIX_DRAIN.store(false, SeqCst);
    line.kick();
    let (l, o) = (line.clone(), order.clone());
    let h = std::thread::spawn(move || {
        while !l.wait_turn(held, Duration::from_millis(50)) {}
        o.lock().unwrap().push("held");
        l.answer(held, Answer::Started);
    });
    h.join().unwrap();
    serving.join().unwrap();
    assert_eq!(*order.lock().unwrap(), ["through", "held"]);
    assert!(line.snapshot(None).is_empty(), "started boxes left the line");
}

#[test]
fn the_list_shows_each_jobs_class_wait_size_and_last_refusal_in_order() {
    // As above (mf-1a9): a walk before the main job joined would offer the branch job a turn nobody
    // answers, and the main job's would wait for the answer's timeout.
    static HELD: AtomicBool = AtomicBool::new(true);
    fn held() -> bool {
        HELD.load(SeqCst)
    }
    let line = Line::with_draining(held);
    let a = line.join(2, 1, "2g/2".into(), Instant::now(), None, None);
    let b = line.join(0, 2, "7g/6".into(), Instant::now(), None, None);
    HELD.store(false, SeqCst);
    line.kick();
    let l = line.clone();
    // The main job is asked first and refused: the loop keeps its text.
    let h = std::thread::spawn(move || {
        assert!(l.wait_turn(b, Duration::from_secs(5)));
        l.answer(b, Answer::Refused(Refusal::NoRoom, "no node of this tenant may take this box now".into()));
    });
    h.join().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let shown = loop {
        let s = line.snapshot(None);
        if s[0]["refused"].is_string() || Instant::now() > until {
            break s;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!((shown[0]["class"].as_str(), shown[0]["size"].as_str()), (Some("main"), Some("7g/6")), "{shown:?}");
    assert_eq!(shown[0]["refused"].as_str(), Some("no node of this tenant may take this box now"));
    assert_eq!(shown[1]["class"].as_str(), Some("branch"));
    line.leave(a);
    line.leave(b);
}

#[test]
fn a_drain_pauses_offering_even_when_room_frees_until_it_is_turned_off() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    static PAUSED: AtomicBool = AtomicBool::new(true);
    fn paused() -> bool {
        PAUSED.load(SeqCst)
    }
    let line = Line::with_draining(paused);
    let offered = Arc::new(Mutex::new(false));
    let id = line.join(2, 1, "2g/2".into(), Instant::now(), None, None);
    let (l, o) = (line.clone(), offered.clone());
    let h = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(5);
        while !l.wait_turn(id, Duration::from_millis(20)) {
            if Instant::now() >= until {
                return false;
            }
        }
        *o.lock().unwrap() = true;
        l.answer(id, Answer::Started);
        true
    });
    // Longer than OFFER_EVERY: a line that ignored the drain would have offered and started it.
    std::thread::sleep(OFFER_EVERY + Duration::from_millis(100));
    assert!(!*offered.lock().unwrap(), "a waiting job is not offered while CI is draining");
    // Room frees (a box ends and kicks the line): still nothing is offered while draining.
    line.kick();
    std::thread::sleep(Duration::from_millis(100));
    assert!(!*offered.lock().unwrap(), "freeing room does not offer a job while draining");
    // Turning the drain off wakes the line: the waiting job is offered once.
    PAUSED.store(false, SeqCst);
    line.kick();
    assert!(h.join().unwrap(), "the waiting job was offered once the drain was off");
    assert!(*offered.lock().unwrap());
    let until = Instant::now() + Duration::from_secs(5);
    while !line.snapshot(None).is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(line.snapshot(None).is_empty(), "the started job left the line");
}

#[test]
fn only_the_first_jobs_may_prepare_and_the_next_one_when_a_box_starts() {
    // mf-8o9.3: a flood of waiting runs doesn't fill the disk with checkouts: the first PREPARE_AHEAD
    // jobs, in the line's order, prepare, and a job's box starting lets the next one.
    let line = Line::new();
    assert_eq!(PREPARE_AHEAD, 2, "the tests' window");
    // A branch job first, then another, then main's: main's goes ahead of the second branch job.
    let a = line.take_ticket(2, 10, None);
    let b = line.take_ticket(2, 11, None);
    let m = line.take_ticket(0, 12, None);
    let poll = Duration::from_millis(20);
    assert!(line.wait_prepare(m, poll), "main's job is among the first two");
    assert!(line.wait_prepare(a, poll), "so is the older branch job");
    assert!(!line.wait_prepare(b, poll), "the third waits with nothing on disk");
    line.release_ticket(m);
    assert!(line.wait_prepare(b, poll), "its turn comes when a box starts");
    // Woken by the release, not only by its poll.
    let l = line.clone();
    let c = line.take_ticket(2, 13, None);
    let h = std::thread::spawn(move || l.wait_prepare(c, Duration::from_secs(10)));
    std::thread::sleep(Duration::from_millis(100));
    line.release_ticket(a);
    assert!(h.join().unwrap());
}

#[test]
fn a_ticket_asked_by_callback_is_granted_without_a_thread_waiting_for_it() {
    // mf-8o9.3.2: the first PREPARE_AHEAD tickets are granted at once, in the line's order, the next
    // when a place is given back; a ticket given up before its grant never runs it.
    let line = Line::new();
    let granted = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let ask = |name: &'static str, class: u8, age: u64| {
        let g = granted.clone();
        line.take_ticket_cb(class, age, None, Box::new(move || g.lock().unwrap().push(name)))
    };
    let a = ask("a", 2, 10);
    let b = ask("b", 2, 11);
    let c = ask("c", 2, 12);
    let d = ask("d", 2, 13);
    assert_eq!(*granted.lock().unwrap(), ["a", "b"], "the window is two, oldest first");
    // Main's job arrives behind them: the two prepared keep their places.
    let m = ask("m", 0, 14);
    assert_eq!(*granted.lock().unwrap(), ["a", "b"]);
    line.release_ticket(a);
    assert_eq!(*granted.lock().unwrap(), ["a", "b", "m"], "the freed place goes to main's job, ahead of c and d");
    line.release_ticket(c);
    line.release_ticket(b);
    assert_eq!(*granted.lock().unwrap(), ["a", "b", "m", "d"], "c gave up before its grant: it never runs");
    line.release_ticket(d);
    line.release_ticket(m);
    assert_eq!(granted.lock().unwrap().len(), 4);
}

#[test]
fn jobs_refused_for_room_give_up_their_window_place_but_keep_their_checkout_up_to_a_bound() {
    // mf-8o9.3 review: prepared jobs that wicket keeps refusing for room must not fill the window and
    // stop a smaller job behind them from preparing and being offered a box.
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let line = Line::new();
    let stop = Arc::new(AtomicBool::new(false));
    let label = |n: u64| Some(("r".to_string(), n, "j".to_string()));
    let poll = Duration::from_millis(20);
    let prepare = |n: u64| {
        let t = line.take_ticket(2, n, label(n));
        let until = Instant::now() + Duration::from_secs(5);
        while !line.wait_prepare(t, poll) {
            assert!(Instant::now() < until, "job {n} could not prepare");
        }
        t
    };
    let mut hs = vec![];
    // A big job prepares, gets a seat and is refused for room by the fake wicket (until `stop`).
    let mut big = |n: u64| {
        prepare(n);
        let (l, stop) = (line.clone(), stop.clone());
        let id = line.join(2, n, "7g/6".into(), Instant::now(), None, label(n));
        hs.push(std::thread::spawn(move || {
            while !stop.load(SeqCst) {
                if l.wait_turn(id, Duration::from_millis(20)) {
                    l.answer(id, Answer::Refused(Refusal::NoRoom, "no node has room".into()));
                }
            }
            l.leave(id);
        }));
        // Its refusal is seen by the line before the next job asks.
        let until = Instant::now() + Duration::from_secs(5);
        while !line.snapshot(None).iter().any(|s| s["run"] == n && s["refused"].is_string()) {
            assert!(Instant::now() < until, "big job {n} was never refused");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // More big jobs than the window (2) hold checkouts: each is refused, so the next may prepare.
    for n in 0..PREPARE_TOTAL as u64 - 1 {
        big(n);
    }
    // A smaller job behind them all gets its ticket, a seat and a box.
    let t = prepare(100);
    let id = line.join(2, 100, "1g/1".into(), Instant::now(), None, label(100));
    assert!(line.wait_turn(id, Duration::from_secs(5)), "the small job is offered a box");
    line.answer(id, Answer::Started);
    line.release_ticket(t);
    // One more refused job reaches the bound: PREPARE_TOTAL checkouts. A further job makes no checkout.
    big(PREPARE_TOTAL as u64);
    let extra = line.take_ticket(2, 1000, label(1000));
    assert!(!line.wait_prepare(extra, Duration::from_millis(200)), "no checkout beyond PREPARE_TOTAL");
    stop.store(true, SeqCst);
    for h in hs {
        h.join().unwrap();
    }
}

#[test]
fn a_job_that_prepared_keeps_its_place_when_a_better_ranked_job_arrives() {
    // mf-8o9.3 review: the window bounds checkouts held, so a job already prepared is not pushed out of
    // it by a later arrival that ranks first; the newcomer waits for a box to start.
    let line = Line::new();
    let poll = Duration::from_millis(20);
    let a = line.take_ticket(2, 10, None);
    let b = line.take_ticket(2, 11, None);
    assert!(line.wait_prepare(a, poll) && line.wait_prepare(b, poll));
    let m = line.take_ticket(0, 12, None);
    assert!(!line.wait_prepare(m, poll), "main's job waits: two checkouts are held already");
    assert!(line.wait_prepare(a, poll) && line.wait_prepare(b, poll), "those prepared stay prepared");
    line.release_ticket(a);
    assert!(line.wait_prepare(m, poll), "its turn comes when a box starts");
}

/// A test waiter: its turn is answered by a thread of its own (refused for room `refuse` times, then
/// started), or it gives up once `over` is set; what happened goes to `said`.
struct TestWaiter {
    line: Arc<Line>,
    id: u64,
    refuse: usize,
    over: Arc<std::sync::atomic::AtomicBool>,
    said: Arc<Mutex<Vec<String>>>,
}

impl Waiter for TestWaiter {
    fn turn(self: Box<Self>) {
        std::thread::spawn(move || {
            let mut w = *self;
            w.said.lock().unwrap().push(format!("turn {}", w.id));
            if w.refuse == 0 {
                w.line.answer(w.id, Answer::Started);
                w.line.leave(w.id);
                return;
            }
            w.refuse -= 1;
            let (line, id) = (Arc::clone(&w.line), w.id);
            line.answer(id, no_room());
            line.park(id, Box::new(w));
        });
    }

    fn expired(&self) -> bool {
        self.over.load(SeqCst)
    }

    fn give_up(self: Box<Self>) {
        self.said.lock().unwrap().push(format!("gave up {}", self.id));
        self.line.leave(self.id);
    }
}

#[test]
fn a_parked_job_is_offered_its_turn_with_no_thread_waiting_and_gives_up_when_its_wait_is_over() {
    // mf-8o9.3.2: a job that waits for its turn as a parked waiter is offered it as a waiting thread
    // would be: refused for room it parks again and is offered again; started, it leaves the line. One
    // whose wait is over gives up at the next walk, never offered a turn.
    let line = Line::with_draining(|| false);
    let said: Arc<Mutex<Vec<String>>> = Default::default();
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let a = line.join(0, 1, "1g/1".into(), Instant::now(), None, None);
    line.park(a, Box::new(TestWaiter { line: Arc::clone(&line), id: a, refuse: 2, over: Arc::new(Default::default()), said: said.clone() }));
    let until = Instant::now() + Duration::from_secs(30);
    while !line.snapshot(None).is_empty() {
        assert!(Instant::now() < until, "the parked job never started: {:?}", said.lock().unwrap());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*said.lock().unwrap(), vec![format!("turn {a}"), format!("turn {a}"), format!("turn {a}")], "refused twice, then started");
    said.lock().unwrap().clear();
    // A job that is never offered a turn (it waits behind one whose turn is answered by nobody) gives
    // up when its wait is over.
    let blocker = line.join(0, 1, "1g/1".into(), Instant::now(), None, None);
    let b = line.join(2, 2, "1g/1".into(), Instant::now(), None, None);
    line.park(b, Box::new(TestWaiter { line: Arc::clone(&line), id: b, refuse: usize::MAX, over: over.clone(), said: said.clone() }));
    assert!(line.wait_turn(blocker, Duration::from_secs(5)));
    over.store(true, SeqCst);
    line.kick();
    let until = Instant::now() + Duration::from_secs(30);
    while !said.lock().unwrap().contains(&format!("gave up {b}")) {
        assert!(Instant::now() < until, "the job whose wait was over never gave up: {:?}", said.lock().unwrap());
        std::thread::sleep(Duration::from_millis(10));
    }
    line.answer(blocker, Answer::Started);
    line.leave(blocker);
}

#[test]
fn a_job_parked_while_its_turn_is_open_takes_it_at_once() {
    // mf-8o9.3.2: the turn may come while the job's last thread is ending (it answered, and parks
    // again): parking then takes the turn at once, rather than leaving it unanswered.
    let line = Line::with_draining(|| false);
    let said: Arc<Mutex<Vec<String>>> = Default::default();
    let a = line.join(0, 1, "1g/1".into(), Instant::now(), None, None);
    assert!(line.wait_turn(a, Duration::from_secs(5)), "its turn opens while no waiter is parked");
    line.park(a, Box::new(TestWaiter { line: Arc::clone(&line), id: a, refuse: 0, over: Arc::new(Default::default()), said: said.clone() }));
    let until = Instant::now() + Duration::from_secs(10);
    while !line.snapshot(None).is_empty() {
        assert!(Instant::now() < until, "the open turn was never taken: {:?}", said.lock().unwrap());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*said.lock().unwrap(), vec![format!("turn {a}")]);
}

#[test]
fn a_line_whose_lock_was_poisoned_still_takes_leaves_answers_and_tickets() {
    // mf-w82b: a seat's and a ticket's drop take the line's lock. Poisoned by a panic, its unwrap
    // panicked, and a panic in a drop during an unwind aborts the whole server.
    let line = Line::with_draining(|| true);
    let id = line.join(2, 1, String::new(), Instant::now(), None, None);
    let ticket = line.take_ticket(2, 1, None);
    let l = Arc::clone(&line);
    let _ = std::thread::spawn(move || {
        let _g = l.st.lock().unwrap();
        panic!("test: a holder of the line's lock panics");
    })
    .join();
    assert!(line.st.is_poisoned(), "the lock is poisoned");
    line.answer(id, Answer::Left);
    line.leave(id);
    line.release_ticket(ticket);
    line.kick();
    assert!(line.snapshot(None).is_empty(), "the line still works: {:?}", line.snapshot(None));
}

#[test]
fn a_line_with_no_thread_for_its_offering_says_so_and_the_next_join_starts_it() {
    // mf-w82b: std::thread::spawn panics when the OS refuses a thread, and the line started its
    // offering thread that way, under its lock.
    let line = Line::with_draining(|| true);
    let refused = crate::ci_spawn::refuse_spawn(&["a line's offering"]);
    let first = line.join(2, 1, String::new(), Instant::now(), None, None);
    drop(refused);
    assert!(!line.st.lock().unwrap().running, "no offering thread is said to run");
    let second = line.join(2, 2, String::new(), Instant::now(), None, None);
    assert!(line.st.lock().unwrap().running, "the next join starts it");
    line.leave(first);
    line.leave(second);
}

#[test]
fn a_run_waiting_for_room_moves_to_the_front_behind_main_and_ahead_of_queue_and_branch_jobs() {
    // mf-9fz6: `mf ci run --first` on a run whose jobs already wait for a box.
    let line = Line::with_draining(|| true);
    let t = Instant::now();
    let label = |n: u64, j: &str| Some(("r".to_string(), n, j.to_string()));
    let m = line.join(0, 90, "1g/1".into(), t, None, label(1, "main-job"));
    let q = line.join(1, 50, "1g/1".into(), t, None, label(2, "queue-job"));
    let b1 = line.join(2, 1, "1g/1".into(), t, None, label(3, "older-branch"));
    let b2 = line.join(2, 80, "1g/1".into(), t, None, label(4, "build"));
    let b3 = line.join(2, 81, "2g/2".into(), t, None, label(4, "test"));
    let ids = |l: &Line| l.st.lock().unwrap().order.sorted(Instant::now()).iter().map(|i| i.id).collect::<Vec<_>>();
    assert_eq!(ids(&line), [m, q, b1, b2, b3], "before: main, queue, branches by commit age");
    assert!(line.move_first("r", 9, 1).is_empty(), "a run with nothing waiting moves nothing");
    let moved = line.move_first("r", 4, 1);
    assert_eq!(moved, ["build", "test"], "it says which jobs it moved");
    assert_eq!(ids(&line), [m, b2, b3, q, b1], "main's job stays first, then the moved run's jobs, then the queue's and the rest");
    // A later job of the moved run is first too, and a later move goes ahead of an earlier one.
    let late = line.join(2, 80, "1g/1".into(), t, None, label(4, "later"));
    assert_eq!(ids(&line)[..4], [m, b2, late, b3], "{:?}", ids(&line));
    assert_eq!(line.move_first("r", 3, 2), ["older-branch"]);
    assert_eq!(ids(&line)[..2], [m, b1], "the latest move is nearest the front");
    // Once the run ends its mark goes: the per-run record never outlives the run.
    line.forget_run("r", 4);
    assert!(!line.st.lock().unwrap().firsts.contains_key(&("r".to_string(), 4)));
    let after = line.join(2, 80, "1g/1".into(), t, None, label(4, "after"));
    assert_eq!(*ids(&line).last().unwrap(), after, "a job joining after its run's mark is gone isn't first: {:?}", ids(&line));
}

#[test]
fn a_list_of_nodes_each_refusing_for_a_lasting_reason_is_told_from_one_with_room_to_wait_for() {
    // mf-200p: wicket-placement's own reasons. Room: "<n> vCPU, <n> MiB free", "its disk is below
    // the floor"; one node's reasons joined with "; ".
    use super::words::lasting_everywhere as l;
    let n = |list: &str| format!("gateway spawn: no node of this tenant may take this box now: {list}");
    let ca = "wicket-n2 (its CA doesn't cover github.com, *.blob.core.windows.net and its policy keeps them out)";
    assert!(l(&n(ca)));
    assert!(l(&n(&format!("{ca}, ovh (no label ci (wanted ci=true)), b (label zone=eu, not us), c (tainted gpu, not tolerated), d (talks protocol 3), e (not in only: x), f (runs isolation process), g (runs no isolation tier vm)"))));
    // A node with room and a lasting reason never takes it.
    assert!(l(&n(&format!("local (1.8 vCPU, 8125 MiB free; no label ci (wanted ci=true)), {ca}"))));
    // Any node short only of room: wait.
    assert!(!l(&n(&format!("local (1.8 vCPU, 8125 MiB free), {ca}"))));
    assert!(!l(&n(&format!("local (its disk is below the floor), {ca}"))));
    assert!(!l(&n("local (0.0 vCPU, 100 MiB free), ovh (0.1 vCPU, 64 MiB free)")));
    // Unknown, or passing by itself: not lasting.
    assert!(!l(&n(&format!("x (its protocol isn't known yet, so it may), {ca}"))));
    assert!(!l(&n(&format!("x (something new), {ca}"))));
    // Revoked nodes after ";" are no node to wait for; anything but the list is not one.
    assert!(l(&n(&format!("{ca}; node build10 is revoked"))));
    assert!(!l("gateway spawn: no room on this node for the box"));
}


#[test]
fn a_new_refusal_advances_when_it_was_asked() {
    // mf-hg1.3 review: the "(asked HH:MM:SSZ)" in a refusal must be the new refusal's time, not
    // the one before it.
    let t = Instant::now();
    let mut o = Order { items: vec![item(1, 0, 1, t)] };
    o.items[0].last_at = Some(0);
    o.note(1, "no room on this node", true);
    let first = o.items[0].last_at.unwrap();
    assert!(first > 0, "noting a refusal records when it was asked");
    o.items[0].last_at = Some(first - 60);
    o.note(1, "no room on this node again", true);
    let second = o.items[0].last_at.unwrap();
    assert!(second > first - 60, "a new refusal takes the new time");
    assert_eq!(asked_at(first), chrono::DateTime::from_timestamp(first, 0).map(|t| t.format("%H:%M:%SZ").to_string()).unwrap_or_default());
    assert_eq!(o.items[0].last.as_deref(), Some("no room on this node again"));
}
