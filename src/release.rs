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
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// What the signature is over, before the claims (wicket's CI_DOMAIN).
pub const DOMAIN: &[u8] = b"wicket-ci-release-v1\0";

/// The file beside mf.toml that holds `[release]`.
pub const FILE: &str = "release.toml";

/// The CI release public key pinned in this binary (deploy/release-signing.pub), so `mf update`
/// checks a package's mf.sig against the key it shipped with, not one the server names.
pub const PINNED_RELEASE_PUB: &str = include_str!("../deploy/release-signing.pub");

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

fn unb64(s: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).with_context(|| format!("not base64url: {s:?}"))
}

/// DER prefix of an Ed25519 SubjectPublicKeyInfo, before its 32-byte public key.
const ED25519_SPKI_PREFIX: &[u8] = &[0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];

/// An Ed25519 public key as a PEM SubjectPublicKeyInfo (the format `openssl pkey -pubout` writes).
#[cfg(test)]
pub fn public_key_pem(raw: &[u8]) -> Result<String> {
    if raw.len() != 32 {
        bail!("an Ed25519 public key is 32 bytes, this is {}", raw.len());
    }
    let mut der = ED25519_SPKI_PREFIX.to_vec();
    der.extend_from_slice(raw);
    let body = base64::engine::general_purpose::STANDARD.encode(&der);
    let mut pem = String::from("-----BEGIN PUBLIC KEY-----\n");
    for chunk in body.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END PUBLIC KEY-----\n");
    Ok(pem)
}

/// Parses a pinned release public key: a SubjectPublicKeyInfo PEM (as `openssl pkey -pubout`
/// writes it), or one line of base64url raw 32-byte Ed25519 public key (as `mf release pubkey`
/// prints it).
pub fn parse_public_key(text: &str) -> Result<Vec<u8>> {
    let trimmed = text.trim();
    if trimmed.contains("-----BEGIN PUBLIC KEY-----") {
        let body: String = trimmed.lines().filter(|l| !l.trim_start().starts_with("-----")).map(str::trim).collect();
        let der = base64::engine::general_purpose::STANDARD.decode(body.trim()).context("public key: not PEM base64")?;
        if !der.starts_with(ED25519_SPKI_PREFIX) || der.len() != ED25519_SPKI_PREFIX.len() + 32 {
            bail!("public key: not an Ed25519 SubjectPublicKeyInfo PEM");
        }
        return Ok(der[ED25519_SPKI_PREFIX.len()..].to_vec());
    }
    // A single line of base64url raw key (no whitespace inside).
    let line = trimmed.lines().next().unwrap_or("").trim();
    if line.is_empty() || trimmed.lines().count() != 1 {
        bail!("public key: expected a PEM PUBLIC KEY or one base64url line");
    }
    let raw = unb64(line).context("public key: not base64url")?;
    if raw.len() != 32 {
        bail!("public key: an Ed25519 public key is 32 bytes, this is {}", raw.len());
    }
    Ok(raw)
}

/// Verifies `sig_text` (a CI release `.sig` JSON) over `bytes` as `artifact`, against the pinned
/// raw 32-byte Ed25519 key, and returns its claims. Checks the signature's key, artifact sha256,
/// the Ed25519 signature over DOMAIN ++ payload bytes (never re-serialised), and the claims'
/// version, artifact name and sha256. A changed file, wrong key, changed signature or claims that
/// disagree with the file are refused.
pub fn verify(pinned_raw: &[u8], artifact: &str, bytes: &[u8], sig_text: &str) -> Result<serde_json::Value> {
    if pinned_raw.len() != 32 {
        bail!("release verify: an Ed25519 public key is 32 bytes, this is {}", pinned_raw.len());
    }
    let sig: serde_json::Value = serde_json::from_str(sig_text).context("release signature: not JSON")?;
    if sig["alg"].as_str() != Some("ed25519") {
        bail!("release signature: unsupported algorithm {}", sig["alg"]);
    }
    let expected_key = b64(pinned_raw);
    let key = sig["key"].as_str().context("release signature: no key")?;
    if key != expected_key {
        bail!("release signature is by key {key}, not the pinned key {}", hex::encode(&Sha256::digest(pinned_raw)[..8]));
    }
    let actual = hex::encode(Sha256::digest(bytes));
    let said_sum = sig["sha256"].as_str().context("release signature: no sha256")?;
    if said_sum != actual {
        bail!("{artifact}: sha256 {actual}, the release signature says {said_sum}");
    }
    let payload = unb64(sig["payload"].as_str().context("release signature: no payload")?).context("release signature: payload")?;
    let sig_bytes = unb64(sig["sig"].as_str().context("release signature: no sig")?).context("release signature: sig")?;
    let mut msg = DOMAIN.to_vec();
    msg.extend_from_slice(&payload);
    UnparsedPublicKey::new(&ED25519, pinned_raw).verify(&msg, &sig_bytes).map_err(|_| anyhow::anyhow!("release signature: the Ed25519 signature doesn't verify with the pinned key"))?;
    let claims: serde_json::Value = serde_json::from_slice(&payload).context("release signature: bad claims JSON")?;
    if claims["v"].as_u64() != Some(1) {
        bail!("release signature: unsupported claims version {}", claims["v"]);
    }
    if claims["artifact"].as_str() != Some(artifact) {
        bail!("release signature is for artifact {:?}, not {artifact}", claims["artifact"]);
    }
    if claims["sha256"].as_str() != Some(actual.as_str()) {
        bail!("{artifact}: the signature's claims say sha256 {:?}, the file is {actual}", claims["sha256"]);
    }
    Ok(claims)
}

/// The claims a caller requires. `None` skips that claim; a claim that is missing or not a
/// string is a mismatch when expected.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExpectedClaims<'a> {
    pub repo: Option<&'a str>,
    pub git_ref: Option<&'a str>,
    pub environment: Option<&'a str>,
    pub commit: Option<&'a str>,
}

/// Compare `claims` with the expected repo, ref, environment and commit, in that order. Names the
/// first mismatch with both values: what the claims say and what was expected. A claim that is
/// absent or not a string is a mismatch.
pub fn check_claims(claims: &serde_json::Value, expected: &ExpectedClaims<'_>) -> Result<()> {
    for (name, want) in [("repo", expected.repo), ("ref", expected.git_ref), ("environment", expected.environment), ("commit", expected.commit)] {
        let Some(want) = want else { continue };
        match claims.get(name) {
            Some(serde_json::Value::String(got)) if got == want => {}
            Some(serde_json::Value::String(got)) => bail!("release claims: {name} is {got:?}, expected {want:?}"),
            Some(got) => bail!("release claims: {name} is {got}, expected {want:?} (not a string)"),
            None => bail!("release claims: {name} is missing, expected {want:?}"),
        }
    }
    Ok(())
}

/// Refuse a [release] key that CI jobs could read (mf-gah.6): "a key no job holds" holds only
/// when jobs can't see the key file. With sandbox = none jobs run as mf's own user and can read
/// it anywhere; with bwrap they see /etc and /usr and every profile's ro_binds and overlays.
/// Spawn, wicket and off keep jobs away from mf's files.
pub fn check_key_hidden(c: &ReleaseConfig, ci: &crate::ci_settings::Settings) -> Result<()> {
    use crate::ci_settings::Sandbox;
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
    let pem = std::fs::read_to_string(path).with_context(|| format!("reading the signing key {}", path.display()))?;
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
    fn release_verify_checks_the_pinned_key_artifact_sha_and_claims() {
        let d = tempfile::tempdir().unwrap();
        let key = keygen(&d.path().join("k.pem")).unwrap();
        let other = keygen(&d.path().join("other.pem")).unwrap();
        let (raw_b64, _) = public(&key);
        let raw = unb64(&raw_b64);
        let bytes = b"#!/bin/sh\necho mf\n";
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes));
        let p = Provenance { repo: "microforge", commit: &"c".repeat(40), git_ref: "refs/heads/main", workflow: ".mf/workflows/build.yml", run_id: 9, run_attempt: 1, environment: "mf-ci" };
        let sig = sign(&key, "mf", &sha, &p, 1_800_000_000);
        let claims = verify(&raw, "mf", bytes, &sig).unwrap();
        assert_eq!((claims["artifact"].as_str(), claims["repo"].as_str(), claims["ref"].as_str(), claims["sha256"].as_str()), (Some("mf"), Some("microforge"), Some("refs/heads/main"), Some(sha.as_str())));
        // A PEM SubjectPublicKeyInfo and a raw base64url line are the same pinned key.
        let pem = public_key_pem(&raw).unwrap();
        assert!(pem.starts_with("-----BEGIN PUBLIC KEY-----\n"));
        assert_eq!(parse_public_key(&pem).unwrap(), raw);
        assert_eq!(parse_public_key(&raw_b64).unwrap(), raw);
        // Another key, changed bytes, another artifact name or changed claims all refuse.
        let (other_b64, _) = public(&other);
        let e = format!("{:#}", verify(&unb64(&other_b64), "mf", bytes, &sig).unwrap_err());
        assert!(e.contains("not the pinned key"), "{e}");
        let e = format!("{:#}", verify(&raw, "mf", b"changed", &sig).unwrap_err());
        assert!(e.contains("sha256"), "{e}");
        let e = format!("{:#}", verify(&raw, "other", bytes, &sig).unwrap_err());
        assert!(e.contains("artifact"), "{e}");
        let mut v: serde_json::Value = serde_json::from_str(&sig).unwrap();
        let payload = String::from_utf8(unb64(v["payload"].as_str().unwrap())).unwrap().replace("microforge", "evilforge");
        v["payload"] = serde_json::Value::String(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload));
        let e = format!("{:#}", verify(&raw, "mf", bytes, &v.to_string()).unwrap_err());
        assert!(e.contains("signature"), "{e}");
    }

    #[test]
    fn claim_checks_refuse_another_repo_ref_environment_or_commit_and_a_missing_one() {
        let d = tempfile::tempdir().unwrap();
        let key = keygen(&d.path().join("k.pem")).unwrap();
        let (raw_b64, _) = public(&key);
        let raw = unb64(&raw_b64);
        let bytes = b"#!/bin/sh\necho mf\n";
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes));
        let commit = "c".repeat(40);
        let other = "d".repeat(40);
        let expected = ExpectedClaims { repo: Some("microforge"), git_ref: Some("refs/heads/main"), environment: Some("mf-ci"), commit: Some(&commit) };
        let claims_for = |repo: &str, git_ref: &str, environment: &str, commit: &str| {
            let p = Provenance { repo, commit, git_ref, workflow: ".mf/workflows/build.yml", run_id: 9, run_attempt: 1, environment };
            let sig = sign(&key, "mf", &sha, &p, 1_800_000_000);
            verify(&raw, "mf", bytes, &sig).unwrap()
        };
        assert!(check_claims(&claims_for("microforge", "refs/heads/main", "mf-ci", &commit), &expected).is_ok(), "the right claims pass");
        for (which, wrong, right, c) in [
            ("repo", "wicket", "microforge", claims_for("wicket", "refs/heads/main", "mf-ci", &commit)),
            ("ref", "refs/heads/other", "refs/heads/main", claims_for("microforge", "refs/heads/other", "mf-ci", &commit)),
            ("environment", "other-ci", "mf-ci", claims_for("microforge", "refs/heads/main", "other-ci", &commit)),
            ("commit", other.as_str(), commit.as_str(), claims_for("microforge", "refs/heads/main", "mf-ci", &other)),
        ] {
            let e = format!("{:#}", check_claims(&c, &expected).unwrap_err());
            assert!(e.contains(which) && e.contains(wrong) && e.contains(right), "wrong {which}: {e}");
        }
        // The first mismatch in repo, ref, environment, commit order is the one named.
        let all_wrong = claims_for("wicket", "refs/heads/other", "other-ci", &other);
        let e = format!("{:#}", check_claims(&all_wrong, &expected).unwrap_err());
        assert!(e.starts_with("release claims: repo") && !e.contains("refs/heads/other"), "{e}");
        // A missing or non-string claim is a mismatch, never fine.
        let mut missing = claims_for("microforge", "refs/heads/main", "mf-ci", &commit);
        missing.as_object_mut().unwrap().remove("environment");
        let e = format!("{:#}", check_claims(&missing, &expected).unwrap_err());
        assert!(e.contains("environment") && e.contains("missing") && e.contains("mf-ci"), "{e}");
        for (name, value) in [("repo", serde_json::json!(42)), ("ref", serde_json::Value::Null), ("environment", serde_json::json!(["mf-ci"])), ("commit", serde_json::json!(true))] {
            let mut bad = claims_for("microforge", "refs/heads/main", "mf-ci", &commit);
            bad[name] = value;
            let e = format!("{:#}", check_claims(&bad, &expected).unwrap_err());
            assert!(e.contains(name) && e.contains("not a string"), "{name}: {e}");
        }
        assert!(check_claims(&serde_json::json!({}), &ExpectedClaims::default()).is_ok(), "no expected claim checks nothing");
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

    #[test]
    fn the_release_public_key_is_pinned_once_and_is_the_ci_key() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let pinned = std::fs::read_to_string(dir.join("deploy/release-signing.pub")).unwrap();
        let raw = parse_public_key(&pinned).unwrap();
        assert_eq!(hex::encode(&Sha256::digest(&raw)[..8]), "f61351c279efc4b6");
        let setup = std::fs::read_to_string(dir.join("deploy/cloud/setup.sh")).unwrap();
        let marker = "<<'EOF_RELEASE_PUBKEY'\n";
        let start = setup.find(marker).unwrap() + marker.len();
        let end = setup[start..].find("EOF_RELEASE_PUBKEY").unwrap() + start;
        assert_eq!(setup[start..end].trim(), pinned.trim(), "the cloud setup script pins the same release public key");
        assert!(!setup.contains("{{RELEASE_PUBKEY_PEM}}"));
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
