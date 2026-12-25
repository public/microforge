//! A small S3 client for mf's backups (mf-7b2.8): PUT a file, list keys under a
//! prefix, DELETE a key, each signed with AWS Signature Version 4. Path-style
//! URLs (`<endpoint>/<bucket>/<key>`), which every S3-compatible store takes.
//! mf in a wicket box holds the secret itself (wicket's program.secrets, a file
//! under /run/secrets/), because S3 signs every request with it.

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

/// Cloning shares the agent, and so its connection pool: a clone is another handle on the same
/// connections.
#[derive(Clone)]
pub struct Client {
    cfg: S3Config,
    agent: ureq::Agent,
}

/// The idle connections one client keeps per store (mf-1l2.11). ureq's default is one: fine for a
/// single request, but pen's reference upload runs 12 uploads at once, and after a burst of 12 the
/// default would drop 11 of their connections, so the next burst would handshake 11 more times.
/// 32 leaves room for 12 parallel uploads plus a few downloads beside them.
const MAX_IDLE_PER_HOST: usize = 32;

/// This process's client for `cfg`: one per distinct config, so every request through it reuses
/// the same connections (mf-1l2.11). mf.toml is re-read per LFS request, so the key is the
/// config's own values: a changed config builds a new client. The files it names are not part of
/// the key: the secret is read at each use, but a rotated CA file or a changed proxy environment
/// takes a restart. The old client's idle connections stay open until the store or the OS closes
/// them; they cost nothing after that.
static CLIENTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<S3Config, Client>>> = std::sync::OnceLock::new();

impl Client {
    /// The process's client for `cfg`, built on first use and kept for later requests.
    pub fn shared(cfg: S3Config) -> Result<Client> {
        let mut clients = CLIENTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = clients.get(&cfg) {
            return Ok(c.clone());
        }
        // Built under the lock so two requests for a new config wait for one build rather than
        // making two clients, and one of their pools being dropped.
        let c = Client::new(cfg.clone())?;
        clients.insert(cfg, c.clone());
        Ok(c)
    }

    pub fn new(cfg: S3Config) -> Result<Client> {
        if !(cfg.endpoint.starts_with("https://") || cfg.endpoint.starts_with("http://")) || cfg.endpoint.contains('@') {
            bail!("an s3 endpoint must be http(s)://host[:port], with no user info");
        }
        // Through the environment's proxy (a wicket box's egress), but never for a store on this
        // machine's loopback, which the proxy can't reach.
        let host = cfg.endpoint.split_once("://").map(|(_, h)| h).unwrap_or_default();
        let local = ["127.0.0.1", "localhost", "[::1]"].iter().any(|l| host.starts_with(l));
        let mut b = ureq::AgentBuilder::new().timeout(Duration::from_secs(600)).try_proxy_from_env(!local).max_idle_connections_per_host(MAX_IDLE_PER_HOST);
        if let Some(ca) = &cfg.ca_file {
            use rustls::pki_types::{CertificateDer, pem::PemObject};
            let mut roots = rustls::RootCertStore::empty();
            for c in CertificateDer::pem_file_iter(ca).with_context(|| format!("reading {}", ca.display()))? {
                roots.add(c?)?;
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let tls = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
            b = b.tls_config(Arc::new(tls));
        }
        Ok(Client { cfg, agent: b.build() })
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

    fn request(&self, method: &str, key: &str, query: &[(&str, &str)], payload_sha: &str) -> Result<(ureq::Request, String)> {
        let path = format!("/{}/{}", uri_encode(&self.cfg.bucket, true), uri_encode(key, false));
        let path = if key.is_empty() { format!("/{}", uri_encode(&self.cfg.bucket, true)) } else { path };
        let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (uri_encode(k, true), uri_encode(v, true))).collect();
        q.sort();
        let query_s = q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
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
        let url = format!("{}{path}{}{query_s}", self.cfg.endpoint.trim_end_matches('/'), if query_s.is_empty() { "" } else { "?" });
        let r = self.agent.request(method, &url).set("x-amz-date", &amz).set("x-amz-content-sha256", payload_sha).set("authorization", &auth);
        Ok((r, url))
    }

    fn check(res: std::result::Result<ureq::Response, ureq::Error>, what: &str) -> Result<ureq::Response> {
        match res {
            Ok(r) => Ok(r),
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                bail!("{what}: HTTP {code}: {}", body.chars().take(400).collect::<String>())
            }
            Err(e) => Err(e).with_context(|| what.to_string()),
        }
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
        let (r, url) = self.request("PUT", key, &[], sha)?;
        let body = std::fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
        Self::check(r.set("content-length", &len.to_string()).send(body), &format!("PUT {url}"))?;
        Ok(())
    }

    /// Upload a reader to `key` with its length and sha256 known: no local path or second read
    /// (mf-chb.6: a backup uploading package files from the package store).
    pub fn put_reader(&self, key: &str, len: u64, sha: &str, body: Box<dyn Read + Send>) -> Result<()> {
        let (r, url) = self.request("PUT", key, &[], sha)?;
        Self::check(r.set("content-length", &len.to_string()).send(body), &format!("PUT {url}"))?;
        Ok(())
    }

    /// Download `key`'s bytes as a UTF-8 string (for small files like a backup manifest).
    pub fn get_string(&self, key: &str) -> Result<String> {
        let (r, url) = self.request("GET", key, &[], EMPTY_SHA256)?;
        Self::check(r.call(), &format!("GET {url}"))?
            .into_string()
            .with_context(|| format!("reading GET {url}"))
    }

    /// Stream `key` into sha256, writing nothing to disk: its size and lowercase hex sha256
    /// (mf-9e8.3's scrub checks the store's files without a scratch copy).
    pub fn get_digest(&self, key: &str) -> Result<(u64, String)> {
        let (r, url) = self.request("GET", key, &[], EMPTY_SHA256)?;
        let resp = Self::check(r.call(), &format!("GET {url}"))?;
        let mut reader = resp.into_reader();
        let mut h = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut size = 0u64;
        loop {
            let n = reader.read(&mut buf).with_context(|| format!("reading GET {url}"))?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            size += n as u64;
        }
        Ok((size, hex::encode(h.finalize())))
    }

    /// Download `key` into `dest` (through `<dest>.part`, renamed once complete). Returns its size.
    pub fn get_file(&self, key: &str, dest: &Path) -> Result<u64> {
        let (r, url) = self.request("GET", key, &[], EMPTY_SHA256)?;
        let resp = Self::check(r.call(), &format!("GET {url}"))?;
        if let Some(d) = dest.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut part_name = dest.as_os_str().to_os_string();
        part_name.push(".part");
        let part = PathBuf::from(part_name);
        let res = (|| -> Result<u64> {
            let mut out = std::fs::File::create(&part).with_context(|| format!("writing {}", part.display()))?;
            let n = std::io::copy(&mut resp.into_reader(), &mut out).with_context(|| format!("GET {url}"))?;
            out.sync_all()?;
            std::fs::rename(&part, dest)?;
            Ok(n)
        })();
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
        let mut keys = vec![];
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![("list-type", "2"), ("prefix", prefix)];
            if let Some(t) = &token {
                q.push(("continuation-token", t));
            }
            let (r, url) = self.request("GET", "", &q, EMPTY_SHA256)?;
            let xml = Self::check(r.call(), &format!("GET {url}"))?.into_string()?;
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
        let (r, url) = self.request("DELETE", key, &[], EMPTY_SHA256)?;
        Self::check(r.call(), &format!("DELETE {url}"))?;
        Ok(())
    }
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
