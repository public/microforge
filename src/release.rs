//! CI-signed releases (mf-22u). A job on a repo's main declares files to
//! publish (`publish:` in its workflow); when it passes, mf publishes them as a
//! version of a package and signs the ones `sign:` names with a CI release key
//! that no job ever holds. The signature is wicket's release format:
//!
//!   <file>.sig = {"alg":"ed25519","key":"<public, b64url>","sha256":"<hex>",
//!                 "sig":"<b64url>","payload":"<claims JSON, b64url>"}
//!
//! with the Ed25519 signature over `wicket-ci-release-v1\0` ++ the claims bytes,
//! the claims saying which repo, commit, workflow and run built the file.
//!
//! `[release]` names the key (a PKCS#8 PEM file, e.g. a wicket vault secret mounted into mf's box)
//! and the environment the claims name. It lives in `release.toml` beside mf.toml (Alex,
//! 2026-12-12), so a repo's merge policy can make that one small file human-only and leave the rest
//! of mf.toml to merge on green CI. A `[release]` in mf.toml itself is still read, for older
//! installations; both at once is refused.

use anyhow::{Context, Result, bail};
use base64::Engine;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// What the signature is over, before the claims (wicket's CI_DOMAIN).
pub const DOMAIN: &[u8] = b"wicket-ci-release-v1\0";

/// The file beside mf.toml that holds `[release]`.
pub const FILE: &str = "release.toml";

/// `[release]` in release.toml (or, for older installations, in mf.toml). Every field is required.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseConfig {
    /// The CI release key: a PKCS#8 PEM file ("PRIVATE KEY"), e.g. from `mf release keygen`.
    pub key_file: PathBuf,
    /// The claims' `environment`, e.g. "mf-ci".
    pub environment: String,
}

impl ReleaseConfig {
    pub fn load(root: &crate::config::Root) -> Result<Option<ReleaseConfig>> {
        let in_config = crate::config::serve::optional_section(&root.config, "release")?;
        let file = root.config.with_file_name(FILE);
        let in_file = if file.exists() {
            let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let mut doc: toml::Table = toml::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
            if let Some(k) = doc.keys().find(|k| *k != "release") {
                bail!("{}: unknown table [{k}] (only [release])", file.display());
            }
            Some((doc.remove("release").with_context(|| format!("{}: no [release]", file.display()))?, file))
        } else {
            None
        };
        let (v, from) = match (in_config, in_file) {
            (None, None) => return Ok(None),
            (Some(_), Some((_, f))) => bail!("[release] is in both {} and {}: keep it in {} only", root.config.display(), f.display(), FILE),
            (Some(v), None) => (v, root.config.clone()),
            (None, Some((v, f))) => (v, f),
        };
        let c: ReleaseConfig = v.try_into().with_context(|| format!("{}: [release]", from.display()))?;
        if c.environment.is_empty() {
            bail!("{}: [release] environment is empty", from.display());
        }
        Ok(Some(c))
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Refuse a [release] key that CI jobs could read (mf-gah.6): "a key no job holds" holds only
/// when jobs can't see the key file. With sandbox = none jobs run as mf's own user and can read
/// it anywhere; with bwrap they see /etc and /usr and every profile's ro_binds and overlays.
/// Spawn, wicket and off keep jobs away from mf's files.
pub fn check_key_hidden(c: &ReleaseConfig, ci: &crate::ci::Settings) -> Result<()> {
    use crate::ci::Sandbox;
    match &ci.sandbox {
        Sandbox::None => bail!(
            "[release] is set but [ci] sandbox = \"none\": jobs run as mf's own user and could read the signing key {}. Use sandbox = \"bwrap\" (or spawn/wicket), or turn [release] off",
            c.key_file.display()
        ),
        Sandbox::Bwrap => {
            let key = c.key_file.canonicalize().with_context(|| format!("[release] key_file {}", c.key_file.display()))?;
            let mut seen: Vec<(PathBuf, String)> = vec![(PathBuf::from("/etc"), "bwrap's read-only /etc".into()), (PathBuf::from("/usr"), "bwrap's read-only /usr".into())];
            for (name, p) in &ci.profiles {
                for (host, _) in p.ro_binds.iter().chain(&p.overlays) {
                    seen.push((host.clone(), format!("profile {name}'s ro_binds/overlays")));
                }
            }
            for (dir, why) in seen {
                let dir = dir.canonicalize().unwrap_or(dir);
                if key.starts_with(&dir) {
                    bail!("[release] key_file {} is under {} ({why}): every CI job could read it. Keep the key outside what jobs see", key.display(), dir.display());
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// A key from a PKCS#8 PEM file.
pub fn load_key(path: &Path) -> Result<Ed25519KeyPair> {
    let pem = std::fs::read_to_string(path).with_context(|| format!("reading the release key {}", path.display()))?;
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(body.trim()).with_context(|| format!("{}: not a PEM file", path.display()))?;
    Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).map_err(|e| anyhow::anyhow!("{}: not an Ed25519 PKCS#8 key: {e}", path.display()))
}

/// The public key as wicket names it: base64url, and its id (the first 16 hex digits of its sha256).
pub fn public(key: &Ed25519KeyPair) -> (String, String) {
    let raw = key.public_key().as_ref();
    (b64(raw), hex::encode(Sha256::digest(raw))[..16].to_string())
}

/// A new key, written as PKCS#8 PEM to `out` (0600, which must not exist yet).
pub fn keygen(out: &Path) -> Result<Ed25519KeyPair> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let rng = ring::rand::SystemRandom::new();
    let der = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|e| anyhow::anyhow!("generating a key: {e}"))?;
    let body = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
    let mut pem = String::from("-----BEGIN PRIVATE KEY-----\n");
    for chunk in body.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END PRIVATE KEY-----\n");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .with_context(|| format!("creating {} (it must not exist)", out.display()))?;
    f.write_all(pem.as_bytes())?;
    Ed25519KeyPair::from_pkcs8(der.as_ref()).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Who built a file, as the claims say it.
pub struct Provenance<'a> {
    pub repo: &'a str,
    pub commit: &'a str,
    pub git_ref: &'a str,
    pub workflow: &'a str,
    pub run_id: u64,
    pub run_attempt: u32,
    pub environment: &'a str,
}

/// The `.sig` for a file named `artifact` with this sha256: wicket's JSON, its
/// signature over DOMAIN ++ the claims' bytes exactly as `payload` carries them.
pub fn sign(key: &Ed25519KeyPair, artifact: &str, sha256: &str, p: &Provenance, signed_at: u64) -> String {
    let claims = json!({
        "v": 1,
        "artifact": artifact,
        "sha256": sha256,
        "repo": p.repo,
        "commit": p.commit,
        "ref": p.git_ref,
        "workflow": p.workflow,
        "run_id": p.run_id,
        "run_attempt": p.run_attempt,
        "environment": p.environment,
        "signed_at": signed_at,
    })
    .to_string();
    let mut msg = DOMAIN.to_vec();
    msg.extend_from_slice(claims.as_bytes());
    let sig = key.sign(&msg);
    json!({
        "alg": "ed25519",
        "key": public(key).0,
        "sha256": sha256,
        "sig": b64(sig.as_ref()),
        "payload": b64(claims.as_bytes()),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ED25519, UnparsedPublicKey};

    fn unb64(s: &str) -> Vec<u8> {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).unwrap()
    }

    #[test]
    fn a_signature_verifies_as_wicket_reads_it() {
        let d = tempfile::tempdir().unwrap();
        let key = keygen(&d.path().join("k.pem")).unwrap();
        let again = load_key(&d.path().join("k.pem")).unwrap();
        assert_eq!(public(&key), public(&again), "the PEM round-trips");
        let (pubkey, id) = public(&key);
        assert_eq!(id.len(), 16);
        let p = Provenance { repo: "wicket", commit: &"a".repeat(40), git_ref: "refs/heads/main", workflow: ".mf/workflows/build.yml", run_id: 7, run_attempt: 1, environment: "mf-ci" };
        let sig: serde_json::Value = serde_json::from_str(&sign(&key, "w.tar.gz", &"b".repeat(64), &p, 1_800_000_000)).unwrap();
        // Exactly the five fields wicket's Signature has.
        let mut keys: Vec<&str> = sig.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["alg", "key", "payload", "sha256", "sig"]);
        assert_eq!(sig["key"], pubkey);
        assert_eq!(unb64(sig["key"].as_str().unwrap()).len(), 32);
        assert_eq!(unb64(sig["sig"].as_str().unwrap()).len(), 64);
        // Verify over DOMAIN ++ the payload's bytes, never re-serialised.
        let payload = unb64(sig["payload"].as_str().unwrap());
        let mut msg = DOMAIN.to_vec();
        msg.extend_from_slice(&payload);
        UnparsedPublicKey::new(&ED25519, unb64(&pubkey)).verify(&msg, &unb64(sig["sig"].as_str().unwrap())).expect("verifies");
        // The claims: exactly wicket's CiClaims fields.
        let claims: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        let mut ck: Vec<&str> = claims.as_object().unwrap().keys().map(String::as_str).collect();
        ck.sort();
        assert_eq!(ck, ["artifact", "commit", "environment", "ref", "repo", "run_attempt", "run_id", "sha256", "signed_at", "v", "workflow"]);
        assert_eq!((claims["v"].as_u64(), claims["run_id"].as_u64(), claims["sha256"].as_str()), (Some(1), Some(7), Some("b".repeat(64).as_str())));
        // A changed payload doesn't verify.
        let mut bad = msg.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(UnparsedPublicKey::new(&ED25519, unb64(&pubkey)).verify(&bad, &unb64(sig["sig"].as_str().unwrap())).is_err());
    }

    #[test]
    fn keygen_never_overwrites_a_key() {
        let d = tempfile::tempdir().unwrap();
        keygen(&d.path().join("k.pem")).unwrap();
        assert!(keygen(&d.path().join("k.pem")).is_err());
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;

    fn root(dir: &Path, config: &str) -> crate::config::Root {
        std::fs::write(dir.join("mf.toml"), config).unwrap();
        let mut r = crate::config::Root::new(dir);
        r.config = dir.join("mf.toml");
        r
    }

    /// Alex, 2026-12-12: [release] lives in release.toml beside mf.toml, the one file a merge policy
    /// keeps human-only; mf.toml's own [release] still works, and both at once is refused.
    #[test]
    fn release_is_read_from_release_toml_beside_mf_toml() {
        let d = tempfile::tempdir().unwrap();
        let r = root(d.path(), "");
        assert!(ReleaseConfig::load(&r).unwrap().is_none());
        std::fs::write(d.path().join(FILE), "[release]\nkey_file = \"/k\"\nenvironment = \"mf-ci\"\n").unwrap();
        let c = ReleaseConfig::load(&r).unwrap().unwrap();
        assert_eq!((c.key_file, c.environment), (PathBuf::from("/k"), "mf-ci".to_string()));
        let both = root(d.path(), "[release]\nkey_file = \"/k\"\nenvironment = \"mf-ci\"\n");
        assert!(format!("{:#}", ReleaseConfig::load(&both).unwrap_err()).contains("in both"));
        std::fs::remove_file(d.path().join(FILE)).unwrap();
        assert_eq!(ReleaseConfig::load(&both).unwrap().unwrap().environment, "mf-ci", "mf.toml's own [release] still works");
        std::fs::write(d.path().join(FILE), "[release]\nkey_file = \"/k\"\nenvironment = \"mf-ci\"\n[ci]\n").unwrap();
        let r = root(d.path(), "");
        assert!(format!("{:#}", ReleaseConfig::load(&r).unwrap_err()).contains("only [release]"));
    }
}
