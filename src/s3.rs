//! A small S3 client for mf's backups (mf-7b2.8): PUT a file, list keys under a
//! prefix, DELETE a key, each signed with AWS Signature Version 4. Path-style
//! URLs (`<endpoint>/<bucket>/<key>`), which every S3-compatible store takes.
//! mf in a wicket box holds the secret itself (wicket's program.secrets, a file
//! under /run/secrets/), because S3 signs every request with it.
//!
//! **A silent connection is given up, and the request sent again on a new one** (mf-c1nm: some
//! connections from home1 to B2 go silent a few seconds after they open). No request has an overall
//! time limit: what is limited is time without progress ([`Limits`]), so a large file goes on for
//! as long as its bytes move. No connection is ever kept for a second request (no pool), so a try
//! after a failed one is on a new connection for certain.
//!
//! A request given up may still be applied by the store, late. What that does: an LFS chunk or
//! manifest is the same bytes under the same key, so a late PUT only adds (at worst an orphan the
//! sweep takes). A backup's tarballs, manifests, kits and hashed tools have names that are unique
//! or content-addressed, as a CI log's is. Its `RESTORE.md`, `restore*.sh` and `tools/mf` change
//! between runs: an old PUT applied after the next run's would leave an old copy there.
//! `packages/<rel>` and `tools/mf-<sha>` can be used again after a delete: a DELETE applied after
//! the next run has put the file back would leave that run's manifest naming a missing file. Both
//! need a store hours late. The LFS clean-up repeats its reads and listings (mf-757z) but never a
//! DELETE: see [`OneTry`].

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// An object store: `[backup.s3]` or `[lfs.s3]` in mf.toml. Nothing has a default.
/// Its values are the cache key for this process's client (`Client::shared`), so it compares by
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3Config {
    /// `https://host[:port]` (or `http://` for a store on loopback), no path.
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    /// Keys go under this prefix, e.g. `microforge/`.
    pub prefix: String,
    pub access_key_id: String,
    /// The file holding the secret access key (e.g. /run/secrets/<name>), read at each use.
    pub secret_file: PathBuf,
    /// Trust exactly the certificates in this PEM file for the endpoint, instead of the public roots.
    pub ca_file: Option<PathBuf>,
}

/// How long the client waits, and how often it tries. All of it is a parameter so tests need not
/// wait for the real figures.
///
/// What giving up costs with the real ones, measured through a proxy (four tries and their waits;
/// [`OneTry`] one): a silent CONNECT or TLS handshake 68 s, a large PUT's too (`OneTry` 30 s); no
/// answer, or a silent body, 68 s (30 s); a large PUT whose send stalls 248 s, and one that gets
/// no answer 489 s.
#[derive(Debug, Clone)]
pub(crate) struct Limits {
    /// To open the TCP connection (to the proxy, when there is one).
    pub connect: Duration,
    /// Sending a body: the longest a write may make no progress. Longer than `answer`, because
    /// home1's uplink is shared by many uploads and the backup, and a false stall sends a large
    /// file again from the start. A write that got part of the way through its limit returns what it
    /// sent, so giving up can take twice this.
    pub send: Duration,
    /// The longest a read may wait: the proxy's reply, each step of the TLS handshake, the answer
    /// and each part of its body. (Over TLS; a plain `http://` store has `large_answer` for all of
    /// a large PUT's reads.)
    pub answer: Duration,
    /// The same, after the handshake, for a PUT of more than `large_body` bytes, whose last
    /// megabytes may still be in buffers when the last write returns, and whose store has more to
    /// do before it answers.
    /// A guess, not a measurement: nobody has timed B2's answer after a large PUT.
    pub large_answer: Duration,
    pub large_body: u64,
    /// The longest one TLS connection lasts, handshake, headers and bodies, however they move: the
    /// end of one that trickles. A try that took this long isn't followed by another. A plain
    /// `http://` store (loopback) has no such end, and neither has the proxy's reply to CONNECT,
    /// which ureq reads before TLS starts: each of its reads has `answer`, their number no limit
    /// but ureq's on the size of the headers.
    pub try_most: Duration,
    /// The waits between tries: one more try than there are waits.
    pub waits: [Duration; 3],
    /// The longest `Retry-After` that is waited out; a longer one ends the request.
    pub retry_after_most: Duration,
    /// [`OneTry`]'s limit on one request: ureq's overall limit, which covers the proxy's reply,
    /// the answer and its body. The TLS connection has it again, from its own start, so a slow
    /// CONNECT and then a silent handshake can take twice this.
    pub one_try: Duration,
    /// How a wait between tries is waited (a test notes it instead).
    pub sleep: fn(Duration),
}

impl Default for Limits {
    fn default() -> Limits {
        let ms = Duration::from_millis;
        Limits {
            connect: ms(10_000),
            send: ms(30_000),
            answer: ms(15_000),
            large_answer: ms(120_000),
            large_body: 1 << 20,
            try_most: Duration::from_secs(2 * 3600),
            // A test of a store that refuses doesn't sit through the real waits.
            waits: if cfg!(test) { [ms(10), ms(20), ms(40)] } else { [ms(500), ms(2000), ms(5000)] },
            retry_after_most: ms(30_000),
            one_try: ms(30_000),
            sleep: std::thread::sleep,
        }
    }
}

#[derive(Clone)]
pub struct Client {
    cfg: S3Config,
    limits: Limits,
    agent: ureq::Agent,
    /// For a large PUT: `Limits::large_answer`.
    patient: ureq::Agent,
    /// [`OneTry`]'s: one limit on the whole request.
    once: ureq::Agent,
}

/// The store for the LFS clean-up's DELETEs (mf-c1nm): each is sent **once**, under one overall
/// limit (`Limits::one_try`), because `lfs::guard` holds writers off a key until its one DELETE is
/// answered, and a second send of one that was given up could be answered while the first is
/// still on its way. The clean-up's reads and listings use the normal client, whose retries
/// (mf-757z) let a pass get through a store that fails one read.
pub struct OneTry<'a>(&'a Client);

/// Why one try failed, and whether another may do better.
struct Fail {
    cause: String,
    again: bool,
    after: Option<Duration>,
}

impl Fail {
    /// Something here, not the store or the way to it: a file that can't be read or written.
    fn local(e: impl std::fmt::Display) -> Fail {
        Fail { cause: format!("{e:#}"), again: false, after: None }
    }

    /// The connection gave out in the middle of the answer.
    fn broken(e: std::io::Error) -> Fail {
        Fail { cause: format!("reading the answer: {e}"), again: true, after: None }
    }
}

/// This process's client for `cfg`: one per distinct config, so the CA file and the proxy
/// environment are read once. It keeps no connections: ureq clears the time limits of a pooled
/// connection and doesn't set them again when it uses it, so a silent one would be waited on for
/// ever. (Behind a proxy, as mf's box is, ureq 2.12 never reused one anyway.) mf.toml is re-read per
/// LFS request, so the key is the config's own values: a changed config builds a new client. The
/// secret is read at each use, but a rotated CA file or a changed proxy environment takes a restart.
static CLIENTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<S3Config, Client>>> = std::sync::OnceLock::new();

impl Client {
    /// The process's client for `cfg`, built on first use and kept for later requests.
    pub fn shared(cfg: S3Config) -> Result<Client> {
        let mut clients = CLIENTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = clients.get(&cfg) {
            return Ok(c.clone());
        }
        let c = Client::new(cfg.clone())?;
        clients.insert(cfg, c.clone());
        Ok(c)
    }

    pub fn new(cfg: S3Config) -> Result<Client> {
        Client::with_limits(cfg, Limits::default(), None)
    }

    /// `proxy` is for a test; otherwise the environment's is used.
    pub(crate) fn with_limits(cfg: S3Config, limits: Limits, proxy: Option<&str>) -> Result<Client> {
        if !(cfg.endpoint.starts_with("https://") || cfg.endpoint.starts_with("http://")) || cfg.endpoint.contains('@') {
            bail!("an s3 endpoint must be http(s)://host[:port], with no user info");
        }
        // Both go into the Authorization header: one that a header can't hold would make ureq's
        // error quote the header, signature and all (they never come from here).
        for (what, v) in [("access_key_id", &cfg.access_key_id), ("region", &cfg.region)] {
            if v.chars().any(|c| !c.is_ascii() || c.is_ascii_control()) {
                bail!("the s3 {what} must be ASCII with no control characters");
            }
        }
        // Through the environment's proxy (a wicket box's egress), but never for a store on this
        // machine's loopback, which the proxy can't reach.
        let host = cfg.endpoint.split_once("://").map(|(_, h)| h).unwrap_or_default();
        let local = ["127.0.0.1", "localhost", "[::1]"].iter().any(|l| host.starts_with(l));
        let mut roots = rustls::RootCertStore::empty();
        match &cfg.ca_file {
            Some(ca) => {
                use rustls::pki_types::{CertificateDer, pem::PemObject};
                for c in CertificateDer::pem_file_iter(ca).with_context(|| format!("reading {}", ca.display()))? {
                    roots.add(c?)?;
                }
            }
            // ureq's own default, which it doesn't let another build on.
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?.with_root_certificates(roots).with_no_client_auth();
        let tls = Arc::new(tls);
        let proxy = proxy.map(ureq::Proxy::new).transpose().context("the proxy")?;
        // No pool (above), and no redirects: ureq would follow one with a DELETE as a GET. Every
        // connection gets its limits from [`Tls`], which sets them on the socket itself: ureq's
        // own are lost when a proxy answers CONNECT without a length to its (empty) body.
        let builder = |handshake: Duration, read: Duration, most: Duration| {
            let mut b = ureq::AgentBuilder::new().max_idle_connections(0).redirects(0).timeout_connect(limits.connect);
            b = match &proxy {
                Some(p) => b.proxy(p.clone()),
                None => b.try_proxy_from_env(!local),
            };
            b.tls_connector(Arc::new(Tls { config: tls.clone(), handshake, send: limits.send.min(most), read, most }))
        };
        // ureq's `timeout_read` is what the proxy's reply is read with, so a large PUT's agent has
        // the usual one; [`Tls`] lengthens it after the handshake. With no TLS there is neither.
        let https = cfg.endpoint.starts_with("https://");
        let agent = builder(limits.answer, limits.answer, limits.try_most).timeout_read(limits.answer).timeout_write(limits.send).build();
        let patient = builder(limits.answer, limits.large_answer, limits.try_most)
            .timeout_read(if https { limits.answer } else { limits.large_answer })
            .timeout_write(limits.send)
            .build();
        // `.timeout()` overrides ureq's other two from the connect on.
        let once = builder(limits.one_try, limits.one_try, limits.one_try).timeout(limits.one_try).build();
        Ok(Client { cfg, limits, agent, patient, once })
    }

    /// The `Date` of the endpoint's answer to an unsigned HEAD, whatever its status (clock.rs).
    /// An error is no answer from it: a proxy's refusal of CONNECT is not this request's answer.
    /// A proxy that ends TLS itself (a wicket box's, on a host it inspects) can refuse inside it,
    /// marked `x-wicket`: that is not the endpoint's answer either.
    pub fn server_date(&self) -> Result<chrono::DateTime<chrono::Utc>> {
        let url = format!("{}/", self.cfg.endpoint.trim_end_matches('/'));
        let answer = match self.once.head(&url).call() {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(anyhow::Error::new(e)),
        };
        if let Some(why) = answer.header("x-wicket") {
            bail!("the proxy answered in its place ({why})");
        }
        let date = answer.header("date").context("the answer has no Date")?;
        let at = chrono::DateTime::parse_from_rfc2822(date.trim()).context("the answer's Date can't be read")?;
        Ok(at.with_timezone(&chrono::Utc))
    }

    pub fn once(&self) -> OneTry<'_> {
        OneTry(self)
    }

    fn secret(&self) -> Result<String> {
        let s = std::fs::read_to_string(&self.cfg.secret_file).with_context(|| format!("reading {}", self.cfg.secret_file.display()))?;
        Ok(s.trim().to_string())
    }

    fn host(&self) -> &str {
        self.cfg.endpoint.split_once("://").map(|(_, h)| h.trim_end_matches('/')).unwrap_or_default()
    }

    /// The full key for a name under the prefix.
    pub fn key(&self, name: &str) -> String {
        format!("{}{name}", self.cfg.prefix)
    }

    /// The canonical path and query of a request, and its URL.
    fn target(&self, key: &str, query: &[(&str, &str)]) -> (String, String, String) {
        let path = format!("/{}/{}", uri_encode(&self.cfg.bucket, true), uri_encode(key, false));
        let path = if key.is_empty() { format!("/{}", uri_encode(&self.cfg.bucket, true)) } else { path };
        let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (uri_encode(k, true), uri_encode(v, true))).collect();
        q.sort();
        let query_s = q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let url = format!("{}{path}{}{query_s}", self.cfg.endpoint.trim_end_matches('/'), if query_s.is_empty() { "" } else { "?" });
        (path, query_s, url)
    }

    /// One signed request: each try makes its own.
    fn request(&self, agent: &ureq::Agent, method: &str, key: &str, query: &[(&str, &str)], payload_sha: &str) -> Result<ureq::Request> {
        let (path, query_s, url) = self.target(key, query);
        let amz = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let host = self.host().to_string();
        let auth = authorization(
            &self.cfg.access_key_id,
            &self.secret()?,
            &self.cfg.region,
            method,
            &path,
            &query_s,
            &[("host", &host), ("x-amz-content-sha256", payload_sha), ("x-amz-date", &amz)],
            payload_sha,
            &amz,
        );
        Ok(agent.request(method, &url).set("x-amz-date", &amz).set("x-amz-content-sha256", payload_sha).set("authorization", &auth))
    }

    /// Run `attempt` until it works, fails for good, or has been tried `tries` times. The error
    /// names the request, how often it was tried and the last cause.
    fn run<T>(&self, tries: usize, what: &str, mut attempt: impl FnMut() -> std::result::Result<T, Fail>) -> Result<T> {
        let mut n = 1;
        loop {
            let began = std::time::Instant::now();
            let mut fail = match attempt() {
                Ok(t) => return Ok(t),
                Err(fail) => fail,
            };
            // What trickled for this long once would again: see `Limits::try_most`.
            if fail.again && began.elapsed() >= self.limits.try_most {
                fail.again = false;
                fail.cause = format!("{}; the try took {} s or more, so there is no other", fail.cause, self.limits.try_most.as_secs());
            }
            let tried = if n == 1 { "tried once".to_string() } else { format!("tried {n} times") };
            if !fail.again || n >= tries {
                bail!("{what}: {} ({tried})", fail.cause);
            }
            let mut wait = self.limits.waits[n - 1];
            if let Some(after) = fail.after {
                if after > self.limits.retry_after_most {
                    bail!("{what}: {} ({tried}; the store asks for {} s before another, longer than the {} s mf waits)", fail.cause, after.as_secs(), self.limits.retry_after_most.as_secs());
                }
                wait = wait.max(after);
            }
            eprintln!("mf: s3: {what}: {}; trying again in {:.1} s", fail.cause, wait.as_secs_f64());
            (self.limits.sleep)(wait);
            n += 1;
        }
    }

    /// A request with no body, whose answer `take` reads; a repeat starts `take` again.
    fn call<T>(&self, agent: &ureq::Agent, tries: usize, method: &str, key: &str, query: &[(&str, &str)], mut take: impl FnMut(ureq::Response) -> std::result::Result<T, Fail>) -> Result<T> {
        let what = format!("{method} {}", self.target(key, query).2);
        self.run(tries, &what, || {
            let r = self.request(agent, method, key, query, EMPTY_SHA256).map_err(Fail::local)?;
            take(answer(r.call())?)
        })
    }

    /// The tries of a request that may be repeated.
    fn tries(&self) -> usize {
        self.limits.waits.len() + 1
    }

    /// Hand every part of an answer's body to `part`. A body shorter than the store said is an
    /// error.
    fn body(&self, resp: ureq::Response, mut part: impl FnMut(&[u8]) -> std::result::Result<(), Fail>) -> std::result::Result<u64, Fail> {
        let mut reader = resp.into_reader();
        let mut buf = vec![0u8; 1 << 16];
        let mut size = 0u64;
        loop {
            let n = reader.read(&mut buf).map_err(Fail::broken)?;
            if n == 0 {
                return Ok(size);
            }
            part(&buf[..n])?;
            size += n as u64;
        }
    }

    /// An answer's body as text, for a manifest or a listing.
    fn text(&self, resp: ureq::Response) -> std::result::Result<String, Fail> {
        let mut out = vec![];
        self.body(resp, |p| {
            out.extend_from_slice(p);
            if out.len() > TEXT_MOST { Err(Fail::local(format!("the answer is over {TEXT_MOST} bytes"))) } else { Ok(()) }
        })?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// PUT `len` bytes, which `open` gives from the start as often as asked: a try never carries on
    /// where another left off.
    ///
    /// A store that answers before the body is through (a 403, say) and closes can leave ureq with
    /// a broken pipe and no answer. That can't be told from a connection that broke, so such a PUT
    /// is tried like one: up to four sends, each cut off where the store closed.
    fn put(&self, key: &str, len: u64, sha: &str, open: &dyn Fn() -> Result<Box<dyn Read + Send>>) -> Result<()> {
        let agent = if len > self.limits.large_body { &self.patient } else { &self.agent };
        let what = format!("PUT {}", self.target(key, &[]).2);
        self.run(self.tries(), &what, || {
            let r = self.request(agent, "PUT", key, &[], sha).map_err(Fail::local)?;
            let unread = Arc::new(std::sync::Mutex::new(None));
            let body = Sending { inner: open().map_err(Fail::local)?, unread: unread.clone() };
            let sent = r.set("content-length", &len.to_string()).send(body);
            if let Some(e) = unread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                return Err(Fail::local(format!("reading the bytes to send: {e}")));
            }
            answer(sent).map(drop)
        })
    }

    /// Upload a file to `key` (signed over its sha256, read once to hash and once to send).
    pub fn put_file(&self, key: &str, file: &Path) -> Result<()> {
        let mut h = Sha256::new();
        let mut f = std::fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        self.put_file_hashed(key, file, &hex::encode(h.finalize()))
    }

    /// Upload a file to `key` whose sha256 the caller knows already (`sha`, the hex digest of
    /// exactly these bytes, which SigV4 signs the request over): the file is read once, to send it,
    /// where `put_file` reads it twice (mf-1l2.12). An LFS chunk is named by its own sha256, so an
    /// upload of one reads nothing to find it again.
    pub fn put_file_hashed(&self, key: &str, file: &Path, sha: &str) -> Result<()> {
        let len = std::fs::metadata(file).with_context(|| format!("stat {}", file.display()))?.len();
        self.put(key, len, sha, &|| Ok(Box::new(std::fs::File::open(file).with_context(|| format!("opening {}", file.display()))?)))
    }

    /// Upload to `key` from a reader, with its length and sha256 known: no local path or second read
    /// (mf-chb.6: a backup uploading package files from the package store). `open` gives the bytes
    /// from the start, once for each try.
    pub fn put_reader(&self, key: &str, len: u64, sha: &str, open: impl Fn() -> Result<Box<dyn Read + Send>>) -> Result<()> {
        self.put(key, len, sha, &open)
    }

    /// Download `key`'s bytes as a UTF-8 string (for small files like a backup manifest).
    pub fn get_string(&self, key: &str) -> Result<String> {
        self.call(&self.agent, self.tries(), "GET", key, &[], |r| self.text(r))
    }

    /// Stream `key` into sha256, writing nothing to disk: its size and lowercase hex sha256
    /// (mf-9e8.3's scrub checks the store's files without a scratch copy).
    pub fn get_digest(&self, key: &str) -> Result<(u64, String)> {
        self.call(&self.agent, self.tries(), "GET", key, &[], |r| {
            let mut h = Sha256::new();
            let size = self.body(r, |p| {
                h.update(p);
                Ok(())
            })?;
            Ok((size, hex::encode(h.finalize())))
        })
    }

    /// Download `key` into `dest` (through `<dest>.part`, renamed once complete). Returns its size.
    pub fn get_file(&self, key: &str, dest: &Path) -> Result<u64> {
        self.get_file_by(&self.agent, self.tries(), key, dest)
    }

    fn get_file_by(&self, agent: &ureq::Agent, tries: usize, key: &str, dest: &Path) -> Result<u64> {
        let mut part_name = dest.as_os_str().to_os_string();
        part_name.push(".part");
        let part = PathBuf::from(part_name);
        let res = self.call(agent, tries, "GET", key, &[], |r| {
            if let Some(d) = dest.parent() {
                std::fs::create_dir_all(d).map_err(Fail::local)?;
            }
            let writing = |e: std::io::Error| Fail::local(format!("writing {}: {e}", part.display()));
            // Created anew by each try: nothing of a broken one is kept.
            let mut out = std::fs::File::create(&part).map_err(writing)?;
            let n = self.body(r, |p| std::io::Write::write_all(&mut out, p).map_err(writing))?;
            out.sync_all().map_err(writing)?;
            std::fs::rename(&part, dest).map_err(writing)?;
            Ok(n)
        });
        if res.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        res
    }

    /// Every key under `prefix` (ListObjectsV2, following continuation tokens).
    pub fn list(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self.objects(prefix)?.into_iter().map(|o| o.key).collect())
    }

    /// Every object under `prefix`: key, size and when it was last written.
    pub fn objects(&self, prefix: &str) -> Result<Vec<Object>> {
        self.objects_by(&self.agent, self.tries(), prefix)
    }

    /// A page is taken only once it has all come, so a repeated one is counted once.
    ///
    /// The same fault of ureq's can cut short what `get_string`, `get_digest` and `get_file` give,
    /// if a store sends an object chunked (S3 says its length instead): their callers check the
    /// signature, hash or size of what came.
    fn objects_by(&self, agent: &ureq::Agent, tries: usize, prefix: &str) -> Result<Vec<Object>> {
        let mut keys = vec![];
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![("list-type", "2"), ("prefix", prefix)];
            if let Some(t) = &token {
                q.push(("continuation-token", t));
            }
            let xml = self.call(agent, tries, "GET", "", &q, |r| {
                let xml = self.text(r)?;
                // ureq takes a chunked answer cut inside a chunk, and closed, for a whole one.
                if !xml.trim_end().ends_with("</ListBucketResult>") {
                    return Err(Fail { cause: "the listing ends before </ListBucketResult>".into(), again: true, after: None });
                }
                Ok(xml)
            })?;
            for c in xml_blocks(&xml, "Contents") {
                let one = |t: &str| xml_values(c, t).into_iter().next().unwrap_or_default();
                keys.push(Object { key: one("Key"), size: one("Size").parse().unwrap_or(0), modified: one("LastModified") });
            }
            match (xml_values(&xml, "IsTruncated").first().map(String::as_str), xml_values(&xml, "NextContinuationToken").pop()) {
                (Some("true"), Some(t)) => token = Some(t),
                _ => break,
            }
        }
        Ok(keys)
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        self.call(&self.agent, self.tries(), "DELETE", key, &[], |_| Ok(()))
    }
}

impl OneTry<'_> {
    #[cfg(test)]
    pub fn list(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self.objects(prefix)?.into_iter().map(|o| o.key).collect())
    }

    #[cfg(test)]
    pub fn objects(&self, prefix: &str) -> Result<Vec<Object>> {
        self.0.objects_by(&self.0.once, 1, prefix)
    }

    #[cfg(test)]
    pub fn get_file(&self, key: &str, dest: &Path) -> Result<u64> {
        self.0.get_file_by(&self.0.once, 1, key, dest)
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        self.0.call(&self.0.once, 1, "DELETE", key, &[], |_| Ok(()))
    }
}

/// The largest answer read into memory.
const TEXT_MOST: usize = 10 << 20;

/// A PUT's body, which notes a failure to read it (ureq reports that like a broken connection).
struct Sending {
    inner: Box<dyn Read + Send>,
    unread: Arc<std::sync::Mutex<Option<String>>>,
}

impl Read for Sending {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf).inspect_err(|e| {
            if e.kind() != std::io::ErrorKind::Interrupted {
                *self.unread.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
            }
        })
    }
}

/// One agent's TLS, which limits each connection (each carries one request). The handshake has
/// `handshake` for each read, what follows `read`, writes `send`; and after `most` nothing more is
/// read or written.
///
/// And a send that stalls ends there. When a write times out, rustls goes on to *read*, waiting
/// the read limit, and its `write` drops the error, so that happens again and again: a 3 s send
/// limit was measured to take 120 s. So the socket's first timed-out write is the connection's
/// last: it fails as `TimedOut`, which rustls passes up, and so does all after it.
struct Tls {
    config: Arc<rustls::ClientConfig>,
    handshake: Duration,
    send: Duration,
    read: Duration,
    most: Duration,
}

impl ureq::TlsConnector for Tls {
    fn connect(&self, dns_name: &str, io: Box<dyn ureq::ReadWrite>) -> std::result::Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        let end = std::time::Instant::now() + self.most;
        if let Some(socket) = io.socket() {
            socket.set_read_timeout(Some(self.handshake))?;
            socket.set_write_timeout(Some(self.send))?;
        }
        let stream = self.config.connect(dns_name, Box::new(Limited { io, end, stalled: false }))?;
        if let Some(socket) = stream.socket() {
            socket.set_read_timeout(Some(self.read))?;
        }
        Ok(stream)
    }
}

/// The socket under one TLS connection: see [`Tls`].
#[derive(Debug)]
struct Limited {
    io: Box<dyn ureq::ReadWrite>,
    end: std::time::Instant,
    stalled: bool,
}

fn timed_out(why: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, why.to_string())
}

impl Limited {
    /// Before a read or a write: refused once the time is up, and no wait goes on past it.
    fn check(&self) -> std::io::Result<()> {
        if self.stalled {
            return Err(timed_out("the send made no progress"));
        }
        let left = self.end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(timed_out("the connection's time is up"));
        }
        if let Some(socket) = self.io.socket() {
            if socket.read_timeout()?.is_none_or(|t| t > left) {
                socket.set_read_timeout(Some(left))?;
            }
            if socket.write_timeout()?.is_none_or(|t| t > left) {
                socket.set_write_timeout(Some(left))?;
            }
        }
        Ok(())
    }
}

impl Read for Limited {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.check()?;
        self.io.read(buf)
    }
}

impl std::io::Write for Limited {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.check()?;
        self.io.write(buf).map_err(|e| {
            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) {
                self.stalled = true;
                return timed_out("the send made no progress");
            }
            e
        })
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.io.flush()
    }
}

impl ureq::ReadWrite for Limited {
    fn socket(&self) -> Option<&std::net::TcpStream> {
        self.io.socket()
    }
}

/// A 2xx answer, or why not.
fn answer(res: std::result::Result<ureq::Response, ureq::Error>) -> std::result::Result<ureq::Response, Fail> {
    match res {
        // With redirects off, a 3xx comes back as a success.
        Ok(r) if (200..300).contains(&r.status()) => Ok(r),
        Ok(r) | Err(ureq::Error::Status(_, r)) => Err(refused(r)),
        Err(ureq::Error::Transport(t)) => Err(unreachable(t)),
    }
}

/// The store's answer of a failure. Only its `<Code>` and `<Message>` are quoted: a
/// SignatureDoesNotMatch body also holds the string to sign and the signature.
fn refused(r: ureq::Response) -> Fail {
    let (status, text) = (r.status(), r.status_text().to_string());
    let after = r.header("retry-after").and_then(retry_after);
    let mut body = vec![];
    let _ = r.into_reader().take(16 << 10).read_to_end(&mut body);
    let body = String::from_utf8_lossy(&body);
    let one = |tag: &str| xml_values(&body, tag).into_iter().next().map(|v| v.chars().take(200).collect::<String>());
    let code = one("Code").unwrap_or_default();
    let mut cause = format!("HTTP {status} {text}");
    for v in [one("Code"), one("Message")].into_iter().flatten() {
        cause.push_str(": ");
        cause.push_str(&v);
    }
    let again = matches!(status, 408 | 429 | 500 | 502 | 503 | 504) || (status == 400 && code == "RequestTimeout");
    Fail { cause, again, after }
}

/// `Retry-After`: seconds, or a date.
fn retry_after(v: &str) -> Option<Duration> {
    if let Ok(s) = v.trim().parse() {
        return Some(Duration::from_secs(s));
    }
    let at = chrono::DateTime::parse_from_rfc2822(v.trim()).ok()?;
    Some((at.with_timezone(&chrono::Utc) - chrono::Utc::now()).to_std().unwrap_or_default())
}

/// No answer came.
fn unreachable(t: ureq::Transport) -> Fail {
    use ureq::ErrorKind as K;
    let mut cause = t.kind().to_string();
    // ureq's text for a header it won't send quotes the header, and the Authorization one carries
    // the signature: none of it is kept.
    if t.kind() != K::BadHeader {
        if let Some(m) = t.message() {
            cause = format!("{cause}: {m}");
        }
        if let Some(s) = std::error::Error::source(&t) {
            cause = format!("{cause}: {s}");
        }
    }
    let again = match t.kind() {
        K::Dns | K::ConnectionFailed | K::Io | K::BadStatus | K::BadHeader => !cause.contains("invalid peer certificate"),
        // Behind wicket "the proxy couldn't reach the store" arrives as this, and passes. ureq
        // drops the proxy's status, so a refusal looks the same and is tried again too.
        K::ProxyConnect => {
            cause = format!("the proxy refused the CONNECT or couldn't reach the store (mf can't see which): {cause}");
            true
        }
        _ => false,
    };
    Fail { cause, again, after: None }
}

/// One object in a listing.
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub key: String,
    pub size: u64,
    /// As the store gave it (RFC 3339).
    pub modified: String,
}

/// Every `<tag>…</tag>` element's inside, as it is (for elements that hold others).
fn xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = vec![];
    let mut rest = xml;
    while let Some(a) = rest.find(&open) {
        let after = &rest[a + open.len()..];
        let Some(b) = after.find(&close) else { break };
        out.push(&after[..b]);
        rest = &after[b + close.len()..];
    }
    out
}

/// Every `<tag>…</tag>` value in a (flat enough) S3 XML answer, unescaped.
fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = vec![];
    let mut rest = xml;
    while let Some(a) = rest.find(&open) {
        let after = &rest[a + open.len()..];
        let Some(b) = after.find(&close) else { break };
        out.push(after[..b].replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&"));
        rest = &after[b + close.len()..];
    }
    out
}

/// SigV4's URI encoding: everything but unreserved characters (and `/` in a path, unless `slash`).
fn uri_encode(s: &str, slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b'/' if !slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn hmac(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(msg);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The `Authorization` header of a SigV4 request: `headers` are lowercase names with their
/// values, all of them signed; `path` and `query` already canonical.
#[allow(clippy::too_many_arguments)]
fn authorization(key_id: &str, secret: &str, region: &str, method: &str, path: &str, query: &str, headers: &[(&str, &str)], payload: &str, amz: &str) -> String {
    let mut hs: Vec<(&str, &str)> = headers.to_vec();
    hs.sort();
    let canon_h: String = hs.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();
    let signed = hs.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(";");
    let creq = format!("{method}\n{path}\n{query}\n{canon_h}\n{signed}\n{payload}");
    let date = &amz[..8];
    let scope = format!("{date}/{region}/s3/aws4_request");
    let sts = format!("AWS4-HMAC-SHA256\n{amz}\n{scope}\n{}", hex::encode(Sha256::digest(creq.as_bytes())));
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, b"s3");
    let k = hmac(&k, b"aws4_request");
    let sig = hex::encode(hmac(&k, sts.as_bytes()));
    format!("AWS4-HMAC-SHA256 Credential={key_id}/{scope}, SignedHeaders={signed}, Signature={sig}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AWS's own worked example (S3 API reference, "Signature Calculations for the Authorization
    /// Header", GET Object): the published signature for the published example credentials.
    #[test]
    fn sigv4_matches_the_published_example() {
        let a = authorization(
            &["AKIAIOSFODNN7", "EXAMPLE"].concat(),
            &["wJalrXUtnFEMI/K7MDENG/bPxRfiCY", "EXAMPLEKEY"].concat(),
            "us-east-1",
            "GET",
            "/test.txt",
            "",
            &[("host", "examplebucket.s3.amazonaws.com"), ("range", "bytes=0-9"), ("x-amz-content-sha256", EMPTY_SHA256), ("x-amz-date", "20130524T000000Z")],
            EMPTY_SHA256,
            "20130524T000000Z",
        );
        assert!(a.ends_with("Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"), "{a}");
        assert!(a.contains("SignedHeaders=host;range;x-amz-content-sha256;x-amz-date"));
    }

    /// A store that checks a PUT the way B2 does: the signature over the request, and the body
    /// against the payload hash that signature names. Answers 200, or 400 and why.
    fn verifying_store(secret: &str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen2 = seen.clone();
        let secret = secret.to_string();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let h = |name: &str| req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str().to_string()).unwrap_or_default();
                let (method, url) = (req.method().as_str().to_string(), req.url().to_string());
                let payload = h("x-amz-content-sha256");
                let (amz, host, auth) = (h("x-amz-date"), h("host"), h("authorization"));
                let mut body = vec![];
                std::io::Read::read_to_end(req.as_reader(), &mut body).unwrap();
                let (path, query) = url.split_once('?').unwrap_or((&url, ""));
                let want = authorization("k", &secret, "r", &method, path, query, &[("host", &host), ("x-amz-content-sha256", &payload), ("x-amz-date", &amz)], &payload, &amz);
                let sum = hex::encode(Sha256::digest(&body));
                let why = if sum != payload {
                    Some(format!("the body hashes to {sum}, not the {payload} signed"))
                } else if auth != want {
                    Some(format!("the signature is not over that payload: {auth}"))
                } else {
                    None
                };
                let (code, said) = match &why {
                    Some(w) => {
                        seen2.lock().unwrap().push(w.clone());
                        (400, w.clone())
                    }
                    None => (200, String::new()),
                };
                let _ = req.respond(tiny_http::Response::from_string(said).with_status_code(code));
            }
        });
        (format!("http://127.0.0.1:{port}"), seen)
    }

    fn a_client(d: &std::path::Path, endpoint: String, secret: &str) -> Client {
        let secret_file = d.join("secret");
        std::fs::write(&secret_file, secret).unwrap();
        Client::new(S3Config { endpoint, bucket: "b".into(), region: "r".into(), prefix: "p/".into(), access_key_id: "k".into(), secret_file, ca_file: None }).unwrap()
    }

    #[test]
    fn a_key_id_or_region_a_header_cant_hold_is_refused_and_bad_header_text_keeps_no_signature() {
        let d = tempfile::tempdir().unwrap();
        let secret = d.path().join("secret");
        std::fs::write(&secret, "s3cret").unwrap();
        let cfg = |key: &str, region: &str| S3Config { endpoint: "https://store.example".into(), bucket: "b".into(), region: region.into(), prefix: "p/".into(), access_key_id: key.into(), secret_file: secret.clone(), ca_file: None };
        for (key, region, what) in [("k\u{1}", "r", "access_key_id"), ("k", "ré", "region"), ("k\n", "r", "access_key_id")] {
            let e = Client::new(cfg(key, region)).err().unwrap_or_else(|| panic!("{key:?} {region:?} refused"));
            assert!(format!("{e:#}").contains(what), "{e:#}");
        }
        assert!(Client::new(cfg("k", "r")).is_ok());
        // ureq's own BadHeader text is dropped, never put in an error (it quotes the header).
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let t = std::thread::spawn(move || {
            for r in server.incoming_requests() {
                let _ = r.respond(tiny_http::Response::from_string("ok"));
            }
        });
        let e = ureq::get(&url).set("authorization", "Credential=abc, Signature=deadbeef\u{1}").call().unwrap_err();
        let ureq::Error::Transport(tr) = e else { panic!("{e:?}") };
        assert_eq!(tr.kind(), ureq::ErrorKind::BadHeader, "{tr:?}");
        let f = unreachable(tr);
        assert!(!f.cause.contains("Signature") && !f.cause.contains("Credential"), "{:?}", f.cause);
        drop(t);
    }

    /// Bytes this process has read so far, from `/proc/self/io`.
    fn rchar() -> Option<u64> {
        std::fs::read_to_string("/proc/self/io").ok()?.lines().find_map(|l| l.strip_prefix("rchar: ").and_then(|v| v.trim().parse().ok()))
    }

    #[test]
    fn a_put_whose_hash_the_caller_knows_is_signed_with_it_and_reads_the_file_once() {
        // mf-1l2.12: put_file read a file once to find its sha256 and again to send it; a chunk of
        // an LFS object is named by its own, so mf passes it. The store then sees a signature over
        // exactly the bytes sent (a wrong hash is refused, so the test proves it is used), and the
        // file is read to send only.
        let d = tempfile::tempdir().unwrap();
        let (endpoint, refused) = verifying_store("s3cret");
        let c = a_client(d.path(), endpoint, "s3cret");
        let file = d.path().join("chunk");
        let body = vec![b'x'; 32 << 20]; // big enough that a second read would show in rchar
        std::fs::write(&file, &body).unwrap();
        let sum = hex::encode(Sha256::digest(&body));
        let before = rchar();
        c.put_file_hashed("p/chunk", &file, &sum).unwrap();
        let read = rchar().zip(before).map(|(after, before)| after - before);
        assert!(refused.lock().unwrap().is_empty(), "{:?}", refused.lock().unwrap());
        if let Some(n) = read {
            assert!(n < (body.len() as u64 * 3) / 2, "read once to send it: {n} bytes for {} (put_file would read it twice)", body.len());
        }
        // A hash that isn't the file's is what signs the PUT: the store refuses it, rather than mf
        // working out the right one for itself.
        let err = c.put_file_hashed("p/chunk", &file, &"0".repeat(64)).unwrap_err().to_string();
        assert!(err.contains("400"), "{err}");
        assert_eq!(refused.lock().unwrap().len(), 1, "the body didn't hash to the sha signed: {:?}", refused.lock().unwrap());
        // put_file, for a caller with nothing known, finds it by reading first and is accepted.
        c.put_file("p/chunk", &file).unwrap();
        assert_eq!(refused.lock().unwrap().len(), 1);
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        assert_eq!(hex::encode(hmac(b"Jefe", b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn list_answers_and_encoding() {
        let x = "<ListBucketResult><IsTruncated>true</IsTruncated><Contents><Key>p/a&amp;b</Key></Contents><Contents><Key>p/c</Key></Contents><NextContinuationToken>t1</NextContinuationToken></ListBucketResult>";
        assert_eq!(xml_values(x, "Key"), ["p/a&b", "p/c"]);
        assert_eq!(xml_values(x, "NextContinuationToken"), ["t1"]);
        assert_eq!(uri_encode("a b/c+d", false), "a%20b/c%2Bd");
        assert_eq!(uri_encode("a/b", true), "a%2Fb");
    }
}

#[cfg(test)]
mod stall_tests;
