//! TLS for `mf serve` (mf-7b2.16): `--tls-listen` serves HTTPS with a certificate and key from
//! PEM files, in-process (src/http.rs, mf-gah.9). mf in a wicket box serves its LAN name this way
//! (home1.local, a self-signed certificate kept on its volume), so tokens never cross the network
//! in the clear and wicket's egress can inject agents' tokens, which it does only over HTTPS.

use anyhow::{Context, Result, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::path::Path;
use std::sync::Arc;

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

#[cfg(test)]
mod tests {
    use super::*;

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
