//! mf-c1nm: a store whose connections go silent, are cut short or are refused. The fake is raw
//! TCP, one request per connection, so a test says what each connection does and sees which one
//! carried what. A silent connection stays silent until the test's process ends: a client that
//! doesn't give it up is caught by [`within`], not by a timing assertion.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// One connection to the fake: its number from 1, the request line, its headers and the stream.
struct Conn {
    n: usize,
    line: String,
    headers: std::collections::HashMap<String, String>,
    stream: BufReader<Box<dyn Stream>>,
}

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

impl Conn {
    fn length(&self) -> usize {
        self.headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    fn body(&mut self) -> Vec<u8> {
        let mut b = vec![0; self.length()];
        self.stream.read_exact(&mut b).expect("the request's body");
        b
    }

    fn send(&mut self, bytes: &[u8]) {
        let w = self.stream.get_mut();
        let _ = w.write_all(bytes);
        let _ = w.flush();
    }

    /// A whole answer, then the connection is closed.
    fn answer(mut self, status: &str, headers: &str, body: &[u8]) {
        self.send(format!("HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n", body.len()).as_bytes());
        self.send(body);
    }

    /// The first `sent` bytes of `body`, under headers that promise all of it.
    fn part(&mut self, body: &[u8], sent: usize) {
        self.send(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len()).as_bytes());
        self.send(&body[..sent]);
    }

    /// Never another byte, and never closed.
    fn silent(self) {
        std::mem::forget(self);
    }
}

struct Fake {
    url: String,
    /// The request line of each connection that sent one, in order.
    seen: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

/// `act` does with each connection what it likes, on a thread of its own. With `tls`, each is
/// served over TLS.
fn fake(tls: Option<Arc<rustls::ServerConfig>>, act: impl Fn(Conn) + Send + Sync + 'static) -> Fake {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = if tls.is_some() { format!("https://localhost:{port}") } else { format!("http://127.0.0.1:{port}") };
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (log, act) = (seen.clone(), Arc::new(act));
    std::thread::spawn(move || {
        let count = Arc::new(AtomicUsize::new(0));
        for c in listener.incoming() {
            let c = c.unwrap();
            let (log, act, tls, n) = (log.clone(), act.clone(), tls.clone(), count.fetch_add(1, Ordering::SeqCst) + 1);
            std::thread::spawn(move || {
                let stream: Box<dyn Stream> = match tls {
                    Some(cfg) => Box::new(rustls::StreamOwned::new(rustls::ServerConnection::new(cfg).unwrap(), c)),
                    None => Box::new(c),
                };
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                if !stream.read_line(&mut line).is_ok_and(|n| n > 0) {
                    return;
                }
                let mut headers = std::collections::HashMap::new();
                loop {
                    let mut h = String::new();
                    if !stream.read_line(&mut h).is_ok_and(|n| n > 0) || h == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        headers.insert(k.to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let line = line.trim_end().to_string();
                log.lock().unwrap().push(line.clone());
                act(Conn { n, line, headers, stream });
            });
        }
    });
    Fake { url, seen }
}

/// Stall limits of 5 s: far longer than a loaded machine takes over loopback. A test must still
/// hold if one try is falsely given up, so it asserts what finished and where, and an exact count
/// only where the number is the point.
fn limits() -> Limits {
    let s = Duration::from_secs(5);
    Limits { connect: s, send: s, answer: s, large_answer: s, one_try: s, ..Limits::default() }
}

fn client_with(d: &Path, endpoint: &str, limits: Limits, ca_file: Option<PathBuf>, proxy: Option<&str>) -> Client {
    let secret_file = d.join("secret");
    std::fs::write(&secret_file, "s3cret").unwrap();
    let cfg = S3Config { endpoint: endpoint.into(), bucket: "b".into(), region: "r".into(), prefix: "p/".into(), access_key_id: "k".into(), secret_file, ca_file };
    Client::with_limits(cfg, limits, proxy).unwrap()
}

fn client(d: &Path, f: &Fake) -> Client {
    client_with(d, &f.url, limits(), None, None)
}

/// `f`'s result, or a failure after a minute: what a client that waits on a silent connection does.
fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(Duration::from_secs(60)).expect("the request was still not over after 60 s (or it panicked)")
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// The number of the connection that answered, from a body this fake wrote.
fn answered_by(body: &str) -> usize {
    body.strip_prefix("from connection ").and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{body:?}"))
}

fn say_number(c: Conn) {
    let body = format!("from connection {}", c.n);
    c.answer("200 OK", "", body.as_bytes());
}

#[test]
fn a_request_with_no_answer_is_finished_on_another_connection() {
    let f = fake(None, |c| if c.n == 1 { c.silent() } else { say_number(c) });
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    let got = within(move || c.get_string("p/x")).unwrap();
    assert!(answered_by(&got) >= 2, "{got}");
}

#[test]
fn a_download_that_goes_silent_part_way_starts_again_on_another_connection() {
    let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let served = body.clone();
    let f = fake(None, move |mut c| {
        if c.n % 2 == 1 {
            c.part(&served, 100_000);
            c.silent()
        } else {
            c.answer("200 OK", "", &served)
        }
    });
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    let dest = d.path().join("got");
    let (c2, dest2) = (c.clone(), dest.clone());
    assert_eq!(within(move || c2.get_file("p/x", &dest2)).unwrap(), body.len() as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), body, "the whole object, with nothing of the broken try");
    assert!(!d.path().join("got.part").exists());
    assert_eq!(within(move || c.get_digest("p/x")).unwrap(), (body.len() as u64, sha(&body)), "nor is a half digest kept");
    assert!(f.requests() >= 4);
}

/// Connection 1 takes the request's headers and reads no body; the next ones read it all.
fn stops_reading_first(got: Arc<Mutex<Vec<(usize, String)>>>) -> impl Fn(Conn) + Send + Sync {
    move |mut c| {
        if c.n == 1 {
            c.silent()
        } else {
            let b = c.body();
            got.lock().unwrap().push((c.n, sha(&b)));
            c.answer("200 OK", "", b"")
        }
    }
}

fn a_silent_upload_finishes(tls: Option<(Arc<rustls::ServerConfig>, PathBuf)>) {
    let got: Arc<Mutex<Vec<(usize, String)>>> = Arc::default();
    let (tls, ca) = tls.unzip();
    let f = fake(tls, stops_reading_first(got.clone()));
    let d = tempfile::tempdir().unwrap();
    // The wait for a large PUT's answer is far longer than the send's limit, and than [`within`]:
    // a send that is only given up after that wait fails here.
    let c = client_with(d.path(), &f.url, Limits { large_answer: Duration::from_secs(200), ..limits() }, ca, None);
    // Far more than the two sockets' buffers, so the send itself stops.
    let body = vec![b'u'; 48 << 20];
    let file = d.path().join("up");
    std::fs::write(&file, &body).unwrap();
    within(move || c.put_file("p/x", &file)).unwrap();
    let got = got.lock().unwrap();
    assert!(got.iter().any(|(n, s)| *n >= 2 && *s == sha(&body)), "another connection got the whole body from its start: {got:?}");
}

#[test]
fn an_upload_that_goes_silent_part_way_starts_again_on_another_connection() {
    a_silent_upload_finishes(None);
}

/// The server's TLS setup and its certificate, or None with no openssl here.
fn tls(dir: &Path) -> Option<(Arc<rustls::ServerConfig>, PathBuf)> {
    let (c, k) = (dir.join("cert.pem"), dir.join("key.pem"));
    let ok = std::process::Command::new("openssl")
        .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-days", "1", "-subj", "/CN=localhost"])
        .args(["-addext", "subjectAltName=DNS:localhost", "-addext", "basicConstraints=critical,CA:FALSE"])
        .arg("-keyout")
        .arg(&k)
        .arg("-out")
        .arg(&c)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        crate::testfx::no_openssl();
        return None;
    }
    Some((crate::tls::config(&c, &k).unwrap(), c))
}

#[test]
fn over_tls_too_an_upload_that_goes_silent_starts_again() {
    let d = tempfile::tempdir().unwrap();
    if let Some(t) = tls(d.path()) {
        a_silent_upload_finishes(Some(t));
    }
}

#[test]
fn a_certificate_that_isnt_trusted_is_not_tried_again() {
    let (d, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (Some((server, _)), Some((_, trusted))) = (tls(d.path()), tls(other.path())) else { return };
    let f = fake(Some(server), say_number);
    let c = client_with(d.path(), &f.url, limits(), Some(trusted), None);
    let e = format!("{:#}", within(move || c.get_string("p/x")).unwrap_err());
    assert!(e.contains("invalid peer certificate") && e.contains("tried once"), "{e}");
}

#[test]
fn a_store_that_stays_silent_ends_with_an_error_that_says_what_was_tried() {
    let f = fake(None, |c| c.silent());
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    let e = format!("{:#}", within(move || c.get_string("p/x")).unwrap_err());
    assert!(e.starts_with(&format!("GET {}/b/p/x: ", f.url)), "{e}");
    assert!(e.contains("tried 4 times"), "{e}");
    assert_eq!(f.requests(), 4, "each try on a connection of its own");
}

#[test]
fn a_silent_tls_handshake_is_given_up() {
    // The store takes the connection and says nothing at all.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://localhost:{}", listener.local_addr().unwrap().port());
    let count = Arc::new(AtomicUsize::new(0));
    let n = count.clone();
    std::thread::spawn(move || {
        for c in listener.incoming() {
            n.fetch_add(1, Ordering::SeqCst);
            std::mem::forget(c);
        }
    });
    let d = tempfile::tempdir().unwrap();
    let c = client_with(d.path(), &url, limits(), None, None);
    let e = format!("{:#}", within(move || c.get_string("p/x")).unwrap_err());
    assert!(e.contains("tried 4 times"), "{e}");
    assert_eq!(count.load(Ordering::SeqCst), 4);
}

/// A proxy that answers CONNECT with `reply` and then never says another byte.
fn proxy_then_silent(reply: &'static str) -> Fake {
    fake(None, move |mut c| {
        c.send(reply.as_bytes());
        c.silent()
    })
}

/// For a fake that never answers, where no limit can be falsely met: short ones, to end sooner.
fn short() -> Limits {
    let s = Duration::from_secs(2);
    Limits { connect: s, send: s, answer: s, large_answer: s, one_try: s, ..Limits::default() }
}

/// A client of an https store that is reached through `proxy`.
fn through(d: &Path, proxy: &Fake, limits: Limits) -> Client {
    client_with(d, "https://store.invalid", limits, None, Some(proxy.url.strip_prefix("http://").unwrap()))
}

const CONNECTED: [&str; 2] = ["HTTP/1.1 200 Connection established\r\n\r\n", "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"];

#[test]
fn a_one_try_request_through_a_proxy_gives_up_a_silent_handshake() {
    for reply in CONNECTED {
        let f = proxy_then_silent(reply);
        let d = tempfile::tempdir().unwrap();
        let c = through(d.path(), &f, short());
        let dest = d.path().join("got");
        let errors = within(move || {
            let once = c.once();
            [once.delete("p/x").unwrap_err(), once.list("p/").unwrap_err(), once.get_file("p/x", &dest).unwrap_err()].map(|e| format!("{e:#}"))
        });
        for e in errors {
            assert!(e.contains("tried once"), "{e}");
        }
        assert_eq!(f.requests(), 3);
    }
}

#[test]
fn requests_and_large_puts_through_a_proxy_give_up_a_silent_handshake() {
    for reply in CONNECTED {
        let f = proxy_then_silent(reply);
        let d = tempfile::tempdir().unwrap();
        // The wait for a large PUT's answer is longer than [`within`]: it isn't the handshake's.
        let c = through(d.path(), &f, Limits { large_answer: Duration::from_secs(200), large_body: 0, ..short() });
        let file = d.path().join("up");
        std::fs::write(&file, b"large").unwrap();
        for large in [false, true] {
            let (c, file) = (c.clone(), file.clone());
            let e = within(move || if large { c.put_file("p/x", &file) } else { c.delete("p/x") }).unwrap_err();
            assert!(format!("{e:#}").contains("tried 4 times"), "{e:#}");
        }
        assert_eq!(f.requests(), 8);
    }
}

#[test]
fn a_large_put_through_a_proxy_that_never_answers_connect_is_given_up() {
    let f = fake(None, |c| c.silent());
    let d = tempfile::tempdir().unwrap();
    let c = through(d.path(), &f, Limits { large_answer: Duration::from_secs(200), large_body: 0, ..short() });
    let file = d.path().join("up");
    std::fs::write(&file, b"large").unwrap();
    let e = within(move || c.put_file("p/x", &file)).unwrap_err();
    assert!(format!("{e:#}").contains("tried 4 times"), "{e:#}");
}

#[test]
fn a_large_put_waits_for_its_answer_over_tls() {
    let d = tempfile::tempdir().unwrap();
    let Some((server, ca)) = tls(d.path()) else { return };
    // Answers long after the other requests' limit.
    let f = fake(Some(server), |mut c| {
        c.body();
        std::thread::sleep(Duration::from_secs(6));
        c.answer("200 OK", "", b"")
    });
    let limits = Limits { answer: Duration::from_secs(3), large_answer: Duration::from_secs(40), large_body: 0, ..limits() };
    let c = client_with(d.path(), &f.url, limits, Some(ca), None);
    let file = d.path().join("up");
    std::fs::write(&file, b"large").unwrap();
    within(move || c.put_file("p/x", &file)).unwrap();
    assert_eq!(f.requests(), 1);
}

/// `head`, then a byte every 100 ms until the client has gone.
fn trickle(mut c: Conn, head: &str) {
    c.send(head.as_bytes());
    let w = c.stream.get_mut();
    while w.write_all(b"x").and_then(|()| w.flush()).is_ok() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_trickled_answer_is_ended_and_not_fetched_again() {
    // In the headers, and in the body.
    for head in ["HTTP/1.1 200 OK\r\nx-slow: ", "HTTP/1.1 200 OK\r\ncontent-length: 100000\r\n\r\n"] {
        let d = tempfile::tempdir().unwrap();
        let Some((server, ca)) = tls(d.path()) else { return };
        let f = fake(Some(server), move |c| trickle(c, head));
        let s = Duration::from_secs(8);
        let c = client_with(d.path(), &f.url, Limits { try_most: s, large_body: 0, ..limits() }, Some(ca), None);
        let file = d.path().join("up");
        std::fs::write(&file, b"large").unwrap();
        // The agent's and the large PUT's (which reads no body but an answer's headers).
        let get = c.clone();
        let e = format!("{:#}", within(move || get.get_string("p/x")).unwrap_err());
        assert!(e.contains("tried once"), "{e}");
        assert_eq!(f.requests(), 1);
        if head.ends_with(' ') {
            let e = format!("{:#}", within(move || c.put_file("p/x", &file)).unwrap_err());
            assert!(e.contains("tried once"), "{e}");
            assert_eq!(f.requests(), 2);
        }
    }
}

#[test]
fn a_listing_cut_inside_a_chunk_is_not_a_listing() {
    let whole = "<ListBucketResult><Contents><Key>p/a</Key></Contents><Contents><Key>p/b</Key></Contents><IsTruncated>false</IsTruncated></ListBucketResult>";
    // Chunked, cut after the first key, and closed cleanly.
    let f = fake(None, move |mut c| {
        c.send(format!("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{}", whole.len(), &whole[..whole.find("<Key>p/b").unwrap()]).as_bytes());
    });
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    for e in [c.list("p/").unwrap_err(), c.once().list("p/").unwrap_err()] {
        assert!(format!("{e:#}").contains("ends before </ListBucketResult>"), "{e:#}");
    }
    assert_eq!(f.requests(), 5);
}

#[test]
fn a_body_cut_short_is_an_error_and_is_fetched_again() {
    let body = b"all of the object, every byte of it".to_vec();
    let served = body.clone();
    // Odd connections close part way through what their headers promised.
    let f = fake(None, move |mut c| {
        if c.n % 2 == 1 {
            c.part(&served, 10)
        } else {
            c.answer("200 OK", "", &served)
        }
    });
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    let dest = d.path().join("got");
    assert_eq!(c.get_string("p/x").unwrap().into_bytes(), body);
    assert_eq!(c.get_digest("p/x").unwrap(), (body.len() as u64, sha(&body)));
    c.get_file("p/x", &dest).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert!(!d.path().join("got.part").exists());
    assert_eq!(f.requests(), 6);
}

#[test]
fn a_download_that_is_always_cut_short_leaves_no_file() {
    let f = fake(None, |mut c| c.part(&[7; 1000], 10));
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    let e = format!("{:#}", c.get_file("p/x", &d.path().join("got")).unwrap_err());
    assert!(e.contains("tried 4 times"), "{e}");
    assert!(!d.path().join("got").exists() && !d.path().join("got.part").exists());
    assert!(c.get_digest("p/x").is_err());
    assert!(c.get_string("p/x").is_err());
}

#[test]
fn a_list_whose_second_page_fails_returns_every_key_once() {
    let failed = AtomicUsize::new(0);
    let f = fake(None, move |c| {
        let page = |keys: &str, more: &str| format!("<ListBucketResult>{keys}{more}</ListBucketResult>");
        if !c.line.contains("continuation-token=t2") {
            let body = page("<Contents><Key>p/a</Key></Contents><Contents><Key>p/b</Key></Contents>", "<IsTruncated>true</IsTruncated><NextContinuationToken>t2</NextContinuationToken>");
            return c.answer("200 OK", "", body.as_bytes());
        }
        let body = page("<Contents><Key>p/c</Key></Contents><Contents><Key>p/d</Key></Contents>", "<IsTruncated>false</IsTruncated>");
        match failed.fetch_add(1, Ordering::SeqCst) {
            // Cut after its first key, then refused.
            0 => {
                let mut c = c;
                c.part(body.as_bytes(), body.find("<Key>p/d").unwrap());
            }
            1 => c.answer("503 Service Unavailable", "", b""),
            _ => c.answer("200 OK", "", body.as_bytes()),
        }
    });
    let d = tempfile::tempdir().unwrap();
    assert_eq!(client(d.path(), &f).list("p/").unwrap(), ["p/a", "p/b", "p/c", "p/d"]);
}

#[test]
fn a_busy_store_is_tried_again_after_the_time_it_asks_for() {
    thread_local!(static SLEPT: std::cell::RefCell<Vec<Duration>> = const { std::cell::RefCell::new(vec![]) });
    for status in ["503 Slow Down", "429 Too Many Requests", "500 Internal Server Error"] {
        let f = fake(None, move |c| if c.n == 1 { c.answer(status, "retry-after: 7\r\n", b"") } else { say_number(c) });
        let d = tempfile::tempdir().unwrap();
        let limits = Limits { sleep: |wait| SLEPT.with(|s| s.borrow_mut().push(wait)), ..limits() };
        let c = client_with(d.path(), &f.url, limits, None, None);
        SLEPT.with(|s| s.borrow_mut().clear());
        assert!(answered_by(&c.get_string("p/x").unwrap()) >= 2);
        assert_eq!(SLEPT.with(|s| s.borrow().first().copied()), Some(Duration::from_secs(7)), "{status}");
    }
}

#[test]
fn a_store_that_asks_for_a_longer_wait_than_mf_allows_ends_the_request_at_once() {
    let f = fake(None, |c| c.answer("503 Slow Down", "retry-after: 31\r\n", b""));
    let d = tempfile::tempdir().unwrap();
    let e = format!("{:#}", client(d.path(), &f).delete("p/x").unwrap_err());
    assert!(e.contains("HTTP 503") && e.contains("asks for 31 s") && e.contains("tried once"), "{e}");
    assert_eq!(f.requests(), 1);
}

#[test]
fn a_refusal_is_tried_once_and_quotes_no_signature() {
    let f = fake(None, |mut c| {
        c.body();
        let auth = c.headers["authorization"].clone();
        let signature = auth.rsplit('=').next().unwrap().to_string();
        let body = format!("<Error><Code>SignatureDoesNotMatch</Code><Message>not what we worked out</Message><StringToSign>AWS4-HMAC-SHA256 StringToSign {signature}</StringToSign><SignatureProvided>{signature}</SignatureProvided></Error>");
        c.answer("403 Forbidden", "", body.as_bytes())
    });
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    let file = d.path().join("up");
    std::fs::write(&file, b"bytes").unwrap();
    let errors = [c.get_string("p/x").unwrap_err(), c.put_file("p/x", &file).unwrap_err(), c.delete("p/x").unwrap_err(), c.list("p/").unwrap_err()];
    assert_eq!(f.requests(), 4, "one try each");
    for e in errors {
        let e = format!("{e:#}");
        assert!(e.contains("HTTP 403") && e.contains("SignatureDoesNotMatch") && e.contains("not what we worked out") && e.contains("tried once"), "{e}");
        for secret in ["StringToSign", "AWS4", "Signature=", "s3cret"] {
            assert!(!e.contains(secret), "{secret} in {e}");
        }
        assert!(!e.split(|c: char| !c.is_ascii_hexdigit()).any(|w| w.len() >= 64), "a signature in {e}");
    }
}

#[test]
fn a_redirect_is_an_error_and_is_not_followed() {
    let f = fake(None, |c| c.answer("301 Moved Permanently", "location: /b/elsewhere\r\n", b""));
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    for e in [c.delete("p/x").unwrap_err(), c.get_string("p/x").unwrap_err()] {
        assert!(format!("{e:#}").contains("HTTP 301"), "{e:#}");
    }
    assert_eq!(f.requests(), 2);
}

#[test]
fn a_put_that_timed_out_at_the_store_reads_its_bytes_again_from_the_start() {
    let got: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let into = got.clone();
    let f = fake(None, move |mut c| {
        let b = c.body();
        into.lock().unwrap().push(b);
        if c.n == 1 { c.answer("400 Bad Request", "", b"<Error><Code>RequestTimeout</Code></Error>") } else { c.answer("200 OK", "", b"") }
    });
    let d = tempfile::tempdir().unwrap();
    let body = b"read once by each reader".to_vec();
    let opened = body.clone();
    client(d.path(), &f).put_reader("p/x", body.len() as u64, &sha(&body), move || Ok(Box::new(std::io::Cursor::new(opened.clone())))).unwrap();
    let got = got.lock().unwrap();
    assert!(got.len() >= 2 && got.iter().all(|b| *b == body), "{got:?}");
}

#[test]
fn a_proxy_that_cant_reach_the_store_is_tried_again_and_the_error_says_what_it_cant_tell() {
    for first in ["502 Bad Gateway", "403 Forbidden"] {
        let f = fake(None, move |c| c.answer(first, "", b""));
        let d = tempfile::tempdir().unwrap();
        let proxy = f.url.strip_prefix("http://").unwrap();
        let c = client_with(d.path(), "https://store.invalid", limits(), None, Some(proxy));
        let e = format!("{:#}", c.get_string("p/x").unwrap_err());
        assert!(e.contains("mf can't see which") && e.contains("tried 4 times"), "{e}");
        assert_eq!(f.requests(), 4);
        assert!(f.seen.lock().unwrap().iter().all(|l| l.starts_with("CONNECT store.invalid:443")));
    }
}

#[test]
fn the_one_try_store_sends_each_request_once() {
    let f = fake(None, |c| c.silent());
    let d = tempfile::tempdir().unwrap();
    let c = client(d.path(), &f);
    let dest = d.path().join("got");
    let errors = within(move || {
        let once = c.once();
        [once.delete("p/x").unwrap_err(), once.list("p/").unwrap_err(), once.get_file("p/x", &dest).unwrap_err()].map(|e| format!("{e:#}"))
    });
    for e in errors {
        assert!(e.contains("tried once"), "{e}");
    }
    let seen = f.seen.lock().unwrap();
    assert_eq!(seen.len(), 3, "{seen:?}");
}
