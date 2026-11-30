//! TLS in front of `mf serve` (mf-7b2.16): `--tls-listen` terminates TLS with a
//! certificate and key from PEM files and relays each connection to mf's own
//! plain listener, which then needs to be on loopback only. mf in a wicket box
//! serves its LAN name this way (home1.local, a self-signed certificate kept
//! on its volume), so tokens never cross the network in the clear and wicket's
//! egress can inject agents' tokens, which it does only over HTTPS.
//!
//! One thread per connection; each relays both ways with short read timeouts,
//! so neither side's silence stalls the other.

use anyhow::{Context, Result, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The server's TLS setup from a PEM certificate chain and a PEM private key.
pub fn config(cert: &Path, key: &Path) -> Result<Arc<rustls::ServerConfig>> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("reading {}", cert.display()))?
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("parsing {}", cert.display()))?;
    if certs.is_empty() {
        bail!("{}: no certificate in it", cert.display());
    }
    let key = PrivateKeyDer::from_pem_file(key).with_context(|| format!("reading the key {}", key.display()))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("the certificate and key don't go together")?;
    Ok(Arc::new(cfg))
}

/// Accept TLS on `listen` and relay each connection to `backend` (mf's plain listener).
pub fn serve(listen: &str, cfg: Arc<rustls::ServerConfig>, backend: SocketAddr) -> Result<()> {
    let l = TcpListener::bind(listen).with_context(|| format!("TLS listening on {listen}"))?;
    eprintln!("mf serve: TLS on {} for http://{backend}", l.local_addr()?);
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { continue };
            // Bounded (mf-gah.4): past MAX_RELAYS a connection is closed at once, not given a thread.
            if LIVE.load(std::sync::atomic::Ordering::SeqCst) >= MAX_RELAYS {
                drop(c);
                continue;
            }
            let cfg = cfg.clone();
            std::thread::spawn(move || {
                LIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Err(e) = relay(c, cfg, backend) {
                    eprintln!("mf tls: {e:#}");
                }
                LIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            });
        }
    });
    Ok(())
}

/// Relays running now, in this process.
pub static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Relays at once. Each holds a thread; mf's own listener bounds the requests behind them.
const MAX_RELAYS: usize = 512;
/// The relay is mf's read and write timeout: a client that goes quiet for IDLE is cut off, and
/// with it the request it held a slot for behind the relay (mf-gah.4).
const TICK: Duration = Duration::from_millis(20);
/// An open connection with nothing moving either way ends after this.
const IDLE: Duration = Duration::from_secs(300);
/// After the client has closed its side: how long mf may still be sending before the relay ends.
const AFTER_CLIENT: Duration = Duration::from_secs(2);

fn would_block(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

fn relay(client: TcpStream, cfg: Arc<rustls::ServerConfig>, backend: SocketAddr) -> Result<()> {
    client.set_read_timeout(Some(TICK))?;
    client.set_nodelay(true).ok();
    let mut tls = rustls::StreamOwned::new(rustls::ServerConnection::new(cfg)?, client);
    let mut up = TcpStream::connect(backend).context("connecting to mf's plain listener")?;
    up.set_read_timeout(Some(TICK))?;
    up.set_nodelay(true).ok();
    let mut buf = vec![0u8; 64 * 1024];
    let mut client_open = true;
    // Idle connections end after a while; a busy one (a long clone) never does.
    let mut idle = Duration::ZERO;
    loop {
        let mut moved = false;
        if client_open {
            match tls.read(&mut buf) {
                Ok(0) => {
                    client_open = false;
                    up.shutdown(std::net::Shutdown::Write).ok();
                }
                Ok(n) => {
                    up.write_all(&buf[..n])?;
                    moved = true;
                }
                Err(e) if would_block(&e) => {}
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => client_open = false,
                Err(e) => return Err(e).context("reading from the client"),
            }
        }
        match up.read(&mut buf) {
            Ok(0) => {
                // mf answered and closed: done.
                tls.conn.send_close_notify();
                tls.flush().ok();
                break;
            }
            Ok(n) => {
                tls.write_all(&buf[..n])?;
                tls.flush()?;
                moved = true;
            }
            Err(e) if would_block(&e) => {}
            Err(e) => return Err(e).context("reading from mf"),
        }
        idle = if moved { Duration::ZERO } else { idle + TICK };
        // Once the client has gone, finish passing on what mf is still sending, then close: mf's
        // listener keeps a connection open for the next request, so waiting for it to close held
        // a thread and one of its connections per finished request, until a burst stalled (mf-re8).
        let limit = if client_open { IDLE } else { AFTER_CLIENT };
        if idle > limit {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests that start relays run one at a time: one counts LIVE, which the others' change.
    static RELAYS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A self-signed certificate for localhost, made with openssl as mf-start makes its own.
    fn cert(dir: &Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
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
        ok.then_some((c, k))
    }

    #[test]
    fn relays_https_to_the_plain_listener() {
        let _one = RELAYS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let Some((c, k)) = cert(dir.path()) else {
            eprintln!("SKIP: no openssl here");
            return;
        };
        // A stand-in for mf's plain listener: answers one request.
        let plain = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let backend = plain.server_addr().to_ip().unwrap();
        std::thread::spawn(move || {
            for r in plain.incoming_requests() {
                let body = format!("you asked {}", r.url());
                r.respond(tiny_http::Response::from_string(body)).ok();
            }
        });
        let port = serve_on_a_free_port(config(&c, &k).unwrap(), backend);
        std::thread::sleep(Duration::from_millis(100));
        let out = std::process::Command::new("curl")
            .args(["-sS", "--max-time", "10", "--cacert"])
            .arg(&c)
            .arg(format!("https://localhost:{port}/healthz"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "you asked /healthz");
        // Plain HTTP to the TLS port is no request at all.
        let plain = std::process::Command::new("curl").args(["-sS", "--max-time", "5"]).arg(format!("http://localhost:{port}/healthz")).output().unwrap();
        assert!(!String::from_utf8_lossy(&plain.stdout).contains("you asked"));
    }

    /// The relay on a port free a moment ago: another test may take it in between (seen in CI,
    /// "Address already in use"), so pick again then.
    fn serve_on_a_free_port(cfg: Arc<rustls::ServerConfig>, backend: SocketAddr) -> u16 {
        for _ in 0..50 {
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            match serve(&format!("127.0.0.1:{port}"), cfg.clone(), backend) {
                Ok(()) => return port,
                Err(e) if format!("{e:#}").contains("Address already in use") => continue,
                Err(e) => panic!("{e:#}"),
            }
        }
        panic!("no free port for the relay in 50 tries")
    }

    #[test]
    fn a_relay_ends_soon_after_its_client_closes_though_mf_keeps_the_connection_open() {
        let _one = RELAYS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let Some((c, k)) = cert(dir.path()) else {
            eprintln!("SKIP: no openssl here");
            return;
        };
        // A keep-alive backend: it answers, then holds the connection open, half-closed or not.
        let back = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let backend = back.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = back.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            std::thread::sleep(Duration::from_secs(60));
            drop(s);
        });
        let port = serve_on_a_free_port(config(&c, &k).unwrap(), backend);
        std::thread::sleep(Duration::from_millis(100));
        let out = std::process::Command::new("curl").args(["-sS", "--max-time", "10", "--cacert"]).arg(&c).arg(format!("https://localhost:{port}/x")).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok", "{}", String::from_utf8_lossy(&out.stderr));
        // curl has exited: the relay ends within a few seconds, not when mf closes.
        let t0 = std::time::Instant::now();
        while LIVE.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            assert!(t0.elapsed() < AFTER_CLIENT + Duration::from_secs(4), "a relay still runs {:?} after its client left", t0.elapsed());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_key_that_isnt_the_certificates_is_refused() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (Some((c, _)), Some((_, other_key))) = (cert(one.path()), cert(two.path())) else {
            eprintln!("SKIP: no openssl here");
            return;
        };
        assert!(config(&c, &other_key).is_err());
        assert!(config(&one.path().join("nope.pem"), &other_key).is_err());
    }
}
