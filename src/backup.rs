//! Backups to S3 (mf-7b2.8), for an mf that can't reach another machine by ssh
//! (mf in a wicket box): `[backup]` in mf.toml. mf runs deploy/backup.sh (the
//! same tarball as on a host, restored by deploy/restore.sh), compresses the tarball
//! with zstd in-process (a wicket box has no zstd(1)), uploads any package files and
//! finished CI logs the store lacks (each log once, zstd-compressed, under `logs/`;
//! a log deleted locally leaves the store), and keeps the newest `keep` tarballs
//! there. No `[backup]`: mf backs nothing up itself (a host runs backup.sh from its
//! own timer).
//!
//! A backup that fails tells mf's owner (mf-5y9, from 2026-12-09: backups failed every five minutes
//! for four days with only a line on stderr): the first failure of a streak, then once a day while
//! none succeeds, and the backup that ends one. `[wake] owners` in mf.toml names them; with none,
//! a failure stays a line on stderr.

use crate::config::Root;
use chrono::{DateTime, NaiveTime, TimeZone, Utc};
use crate::package_store::{LocalPackageStore, PackageStore};
use crate::s3::{Client, S3Config};
use anyhow::{Context, Result, bail};
use base64::Engine;
use ring::signature::{Ed25519KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// What a backup manifest's signature is over, before its payload (mf-9e8.1).
pub const MANIFEST_DOMAIN: &[u8] = b"mf-backup-manifest-v1\0";
/// The committed public half of the backup signing key.
const PINNED_PUBLIC: &str = include_str!("../deploy/backup-signing.pub");

/// `[backup]` in mf.toml. Every field is required.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    /// How often mf serve makes one. With `at`, must be 24.
    pub every_hours: u64,
    /// A time of day in UTC (`HH:MM`, e.g. "22:00") at which mf serve makes one; unset, every
    /// `every_hours` counted from the last that succeeded (mf-g6fs).
    #[serde(default)]
    pub at: Option<String>,
    /// deploy/backup.sh (shipped beside mf in a box).
    pub script: PathBuf,
    /// Where tarballs are made, on the data root's disk.
    pub dir: PathBuf,
    /// Tarballs kept in `dir`.
    pub keep_local: u32,
    /// Tarballs kept in the store.
    pub keep: usize,
    /// The backup signing key (mf-9e8.1): an Ed25519 PKCS#8 PEM file, e.g. the wicket vault secret
    /// mounted at /run/secrets/mf-backup-signing-key. Optional: without it (or with one that is
    /// missing, unreadable or not the pinned key) backups still upload, unsigned, and the run fails
    /// loudly rather than losing the data.
    #[serde(default)]
    pub signing_key_file: Option<PathBuf>,
    /// The public key the signing key must match: the committed deploy/backup-signing.pub when
    /// absent. Set only by tests or an installation pinning its own backup key.
    #[serde(default)]
    pub signing_public_key_file: Option<PathBuf>,
    pub s3: S3Config,
}

impl BackupConfig {
    /// `[backup]`, or None when the file has none.
    pub fn load(root: &Root) -> Result<Option<BackupConfig>> {
        match crate::config::serve::optional_section(&root.config, "backup")? {
            None => Ok(None),
            Some(v) => {
                let c: BackupConfig = v.try_into().with_context(|| format!("{}: [backup]", root.config.display()))?;
                if c.every_hours == 0 || c.keep == 0 {
                    bail!("{}: [backup] every_hours and keep must be at least 1", root.config.display());
                }
                if let Some(at) = &c.at {
                    parse_at(at).map_err(|e| anyhow::anyhow!("{}: [backup] at = {at:?}: {e}", root.config.display()))?;
                    if c.every_hours != 24 {
                        bail!(
                            "{}: [backup] at sets a daily time of day, so every_hours beside it must be 24, not {}",
                            root.config.display(),
                            c.every_hours
                        );
                    }
                }
                if c.signing_key_file.is_none() {
                    eprintln!("mf backup: {}: [backup] signing_key_file is not set: backups will upload without a signed manifest", root.config.display());
                }
                Ok(Some(c))
            }
        }
    }
}

/// `[backup] at`: a time of day in UTC, `HH:MM` (00:00 to 23:59).
fn parse_at(s: &str) -> Result<NaiveTime> {
    let b = s.as_bytes();
    let shape = b.len() == 5 && b[0].is_ascii_digit() && b[1].is_ascii_digit() && b[2] == b':' && b[3].is_ascii_digit() && b[4].is_ascii_digit();
    if !shape {
        bail!("not a time of day in UTC as HH:MM");
    }
    let t = NaiveTime::parse_from_str(s, "%H:%M").map_err(|_| anyhow::anyhow!("not a time of day in UTC as HH:MM"))?;
    Ok(t)
}

/// The backup signing public key: its base64url raw Ed25519 bytes (as mf's release keys are named),
/// its display key id (the first 16 hex digits of the raw key's sha256), and the raw bytes whose
/// full 64-hex sha256 is the --key-fingerprint trust anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey {
    pub key: String,
    pub key_id: String,
    pub raw: Vec<u8>,
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(s: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).with_context(|| format!("not base64url: {s:?}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The DER prefix of an Ed25519 SubjectPublicKeyInfo, before its 32-byte public key.
const ED25519_SPKI_PREFIX: &[u8] = &[0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];

/// An Ed25519 public key as a PEM SubjectPublicKeyInfo, as `openssl pkey -pubout` writes it.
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

/// Parses the pinned public key file: an Ed25519 SubjectPublicKeyInfo PEM (deploy/backup-signing.pub).
/// Its fingerprint is the first 16 hex digits of the raw public key's sha256.
pub fn parse_public_key(text: &str) -> Result<PublicKey> {
    if !text.contains("-----BEGIN PUBLIC KEY-----") || !text.contains("-----END PUBLIC KEY-----") {
        bail!("public key: not a PEM PUBLIC KEY");
    }
    let body: String = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("-----")).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(body).context("public key: PEM is not base64")?;
    if der.len() != ED25519_SPKI_PREFIX.len() + 32 || !der.starts_with(ED25519_SPKI_PREFIX) {
        bail!("public key: not an Ed25519 SubjectPublicKeyInfo");
    }
    let raw = der[ED25519_SPKI_PREFIX.len()..].to_vec();
    let key_id = sha256_hex(&raw)[..16].to_string();
    Ok(PublicKey { key: b64(&raw), key_id, raw })
}

/// The committed deploy/backup-signing.pub.
pub fn pinned_public_key() -> PublicKey {
    parse_public_key(PINNED_PUBLIC).expect("deploy/backup-signing.pub parses")
}

fn expected_public_key(c: &BackupConfig) -> Result<PublicKey> {
    match &c.signing_public_key_file {
        Some(p) => parse_public_key(&std::fs::read_to_string(p).with_context(|| format!("reading backup public key {}", p.display()))?),
        None => Ok(pinned_public_key()),
    }
}

struct SigningKey {
    key: Ed25519KeyPair,
    expected: PublicKey,
    id: String,
}

/// The signing key this config names, checked against the pinned public key. An error here means
/// backups still upload but write no manifest and fail the run loudly (mf-9e8.1 review).
fn signing_key_for(c: &BackupConfig) -> Result<SigningKey> {
    let Some(path) = &c.signing_key_file else {
        bail!("[backup] signing_key_file is not set (install the vault secret mf-backup-signing-key)");
    };
    let key = crate::release::load_key(path).with_context(|| format!("[backup] signing_key_file {} (the backup signing key)", path.display()))?;
    let expected = expected_public_key(c)?;
    let (public, id) = crate::release::public(&key);
    if public != expected.key || id != expected.key_id {
        bail!(
            "[backup] signing_key_file {} is key {id}, but the pinned backup public key is {}: they must be the same key",
            path.display(),
            expected.key_id
        );
    }
    Ok(SigningKey { key, expected, id })
}

/// Why this config cannot sign a manifest, for `mf config check` (None when the key is usable).
pub fn signing_key_problem(c: &BackupConfig) -> Option<String> {
    signing_key_for(c).err().map(|e| format!("{e:#}; backups will upload without a signed manifest"))
}

/// One file a backup manifest names: its store key, size and sha256.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ManifestFile {
    pub key: String,
    pub size: u64,
    pub sha256: String,
}

/// The signed payload of `<backup>.manifest` (mf-9e8.1): the backup's tarball, every package file
/// in the store, and the restore kit (RESTORE.md, restore.sh, restore-beads.sh, tools/mf and
/// tools/mf.sha256).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub v: u32,
    pub kind: String,
    pub backup: String,
    pub created: String,
    /// The backup this one continues: its repo bundles are incrementals on this backup's refs.
    /// None for a full backup (the weekly full, or a store from before incremental backups).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub files: Vec<ManifestFile>,
}

/// Signs `m`: the manifest file is a small JSON wrapper carrying the encoded payload bytes, their
/// sha256, the signing key's id, and the Ed25519 signature over `MANIFEST_DOMAIN` ++ payload.
pub fn sign_manifest(key: &Ed25519KeyPair, m: &Manifest) -> Result<String> {
    let payload = serde_json::to_vec(m)?;
    let mut msg = MANIFEST_DOMAIN.to_vec();
    msg.extend_from_slice(&payload);
    let sig = key.sign(&msg);
    let (public, id) = crate::release::public(key);
    let wrap = serde_json::json!({
        "alg": "ed25519",
        "domain": "mf-backup-manifest-v1",
        "key_id": id,
        "key": public,
        "sha256": sha256_hex(&payload),
        "sig": b64(sig.as_ref()),
        "payload": b64(&payload),
    });
    Ok(format!("{}\n", serde_json::to_string_pretty(&wrap)?))
}

/// Checks `text` is a manifest signed by `expected` and returns its payload. Any other key, a
/// changed payload, or a signature that doesn't verify is refused.
pub fn verify_manifest(text: &str, expected: &PublicKey) -> Result<Manifest> {
    let wrap: serde_json::Value = serde_json::from_str(text).context("manifest: not JSON")?;
    if wrap["alg"].as_str() != Some("ed25519") {
        bail!("manifest: unsupported algorithm {}", wrap["alg"]);
    }
    if wrap["domain"].as_str() != Some("mf-backup-manifest-v1") {
        bail!("manifest: unsupported domain {}", wrap["domain"]);
    }
    let key = wrap["key"].as_str().context("manifest: no key")?;
    let key_id = wrap["key_id"].as_str().context("manifest: no key_id")?;
    if key_id != expected.key_id || key != expected.key {
        bail!("manifest is signed by key {key_id}, not the pinned key {}", expected.key_id);
    }
    let payload = unb64(wrap["payload"].as_str().context("manifest: no payload")?).context("manifest: payload")?;
    let sig = unb64(wrap["sig"].as_str().context("manifest: no sig")?).context("manifest: sig")?;
    let sum = wrap["sha256"].as_str().context("manifest: no sha256")?;
    if sha256_hex(&payload) != sum {
        bail!("manifest: the payload's sha256 is not {sum}");
    }
    let mut msg = MANIFEST_DOMAIN.to_vec();
    msg.extend_from_slice(&payload);
    UnparsedPublicKey::new(&ED25519, &expected.raw)
        .verify(&msg, &sig)
        .map_err(|_| anyhow::anyhow!("manifest: signature doesn't verify with key {}", expected.key_id))?;
    let m: Manifest = serde_json::from_slice(&payload).context("manifest: bad payload")?;
    if m.v != 1 || m.kind != "mf-backup-manifest" {
        bail!("manifest: unsupported version {} or kind {:?}", m.v, m.kind);
    }
    Ok(m)
}

/// The public key a manifest is checked against: the committed pinned key, or when a key
/// fingerprint was given on the command line, the manifest's own key only if its full fingerprint is
/// that one (never just whatever key the bucket's manifest names).
fn expected_key_for(manifest_text: &str, fingerprint: Option<&str>) -> Result<PublicKey> {
    let Some(fp) = fingerprint else { return Ok(pinned_public_key()) };
    let fp = fp.trim().to_ascii_lowercase();
    if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(
            "--key-fingerprint must be the full 64 hex digits of the sha256 of the key's raw 32 bytes (e.g. the pinned key's is {})",
            sha256_hex(&pinned_public_key().raw)
        );
    }
    let wrap: serde_json::Value = serde_json::from_str(manifest_text).context("manifest: not JSON")?;
    let key = wrap["key"].as_str().context("manifest: no key")?;
    let raw = unb64(key).context("manifest: key")?;
    if raw.len() != 32 {
        bail!("manifest: its key is not a 32-byte Ed25519 public key");
    }
    let full = sha256_hex(&raw);
    let id = full[..16].to_string();
    let said = wrap["key_id"].as_str().unwrap_or("");
    if full != fp || id != said {
        bail!("manifest is signed by key {said} (fingerprint {full}), not the fingerprint given on the command line ({fp})");
    }
    Ok(PublicKey { key: key.to_string(), key_id: id, raw })
}

/// The store prefix a manifest's keys share, worked out from its tarball entry: the keys are
/// relative to it (`packages/...`, `tools/mf`, ...).
fn manifest_prefix(m: &Manifest) -> Result<String> {
    if m.backup.is_empty() || m.backup.contains('/') {
        bail!("manifest: bad backup name {:?}", m.backup);
    }
    let tail = format!("/{}", m.backup);
    let entry = m
        .files
        .iter()
        .find(|f| f.key == m.backup || f.key.ends_with(&tail))
        .with_context(|| format!("manifest: it does not list its own tarball {}", m.backup))?;
    let cut = entry.key.len() - m.backup.len();
    if cut == 0 {
        return Ok(String::new());
    }
    if !entry.key[..cut].ends_with('/') {
        bail!("manifest: tarball key {} is not under a prefix", entry.key);
    }
    Ok(entry.key[..cut].to_string())
}

/// A manifest key's path under the backup's directory, refused if it could escape it.
fn relative_key<'a>(key: &'a str, prefix: &str) -> Result<&'a str> {
    let rel = key.strip_prefix(prefix).with_context(|| format!("manifest lists {key}, outside its prefix {prefix:?}"))?;
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
        bail!("manifest lists an unsafe path {key:?}");
    }
    Ok(rel)
}

/// Checks one file against its manifest entry: size and sha256, naming what differs.
fn check_file(path: &Path, f: &ManifestFile) -> Result<()> {
    if !path.is_file() {
        bail!("{}: missing (the manifest expects {} bytes, sha256 {})", f.key, f.size, f.sha256);
    }
    let (size, sha256) = digest_file(path)?;
    if size != f.size || sha256 != f.sha256 {
        bail!(
            "{}: size {size} (the manifest says {}), sha256 {sha256} (the manifest says {})",
            f.key, f.size, f.sha256
        );
    }
    Ok(())
}

/// The manifest entry for the backup tarball itself (`m.backup` under `prefix`).
fn tarball_entry<'a>(m: &'a Manifest, prefix: &str) -> Result<&'a ManifestFile> {
    let mut found = None;
    for f in &m.files {
        let rel = relative_key(&f.key, prefix)?;
        if rel == m.backup {
            if found.is_some() {
                bail!("manifest lists its tarball {} twice", f.key);
            }
            found = Some(f);
        }
    }
    found.with_context(|| format!("manifest: it does not list its own tarball {}", m.backup))
}

/// Follows `base` links from `manifest_path` in `dir`, verifying every manifest's signature with
/// `expected`, and returns the chain oldest first (the weekly full first, this backup last).
fn chain_in_dir(manifest_path: &Path, dir: &Path, expected: &PublicKey) -> Result<Vec<(PathBuf, Manifest)>> {
    let mut out: Vec<(PathBuf, Manifest)> = Vec::new();
    let mut path = manifest_path.to_path_buf();
    let mut want_name: Option<String> = None;
    let mut seen = std::collections::HashSet::new();
    loop {
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let m = verify_manifest(&text, expected).with_context(|| format!("verifying {}", path.display()))?;
        if let Some(n) = &want_name
            && &m.backup != n
        {
            bail!("{}: its manifest names {} it is for {n}", path.display(), m.backup);
        }
        if !seen.insert(m.backup.clone()) {
            bail!("backup chain loops at {}", m.backup);
        }
        manifest_prefix(&m)?;
        let base = m.base.clone();
        out.push((path.clone(), m));
        match base {
            None => break,
            Some(base) => {
                if base == out.last().unwrap().1.backup || seen.contains(&base) {
                    bail!("backup chain loops at {base}");
                }
                if !is_bare_tarball_name(&base) {
                    bail!("{}: base {base:?} is not a bare backup tarball file name", path.display());
                }
                want_name = Some(base.clone());
                path = dir.join(format!("{base}.manifest"));
            }
        }
    }
    out.reverse();
    Ok(out)
}

/// Checks the CI logs present under `backup_dir`: a log that is there must match its signed zstd
/// object and, when its plain copy is there, decompress to it. A log not fetched (whether `logs/`
/// is absent or only partly filled) is returned as its plain relative name in `missing`; a plain
/// copy with no signed object beside it is refused because it cannot be checked. Returns how many
/// logs were fully verified and the names of those missing. Shared by `verify_files` and
/// `verify_restore`.
fn verify_logs(backup_dir: &Path, logs: &[(String, &ManifestFile)]) -> Result<(u64, Vec<String>)> {
    let mut log_n = 0;
    let mut missing_logs: Vec<String> = Vec::new();
    for (rel, f) in logs {
        let compressed = backup_dir.join(rel);
        let plain_rel = rel.strip_suffix(".zst").unwrap_or(rel);
        let plain = backup_dir.join(plain_rel);
        if compressed.exists() {
            // The key has a sha256 in its name that the file here hasn't: name the file too.
            check_file(&compressed, f).with_context(|| compressed.display().to_string())?;
            if plain.exists() {
                verify_decompressed_matches(&compressed, &plain)?;
                log_n += 1;
            } else {
                missing_logs.push(plain_rel.to_string());
            }
        } else if plain.exists() {
            bail!(
                "{}: the signed log object {} is missing while its decompressed copy {} is there unchecked",
                plain.display(),
                compressed.display(),
                plain.display()
            );
        } else {
            missing_logs.push(plain_rel.to_string());
        }
    }
    Ok((log_n, missing_logs))
}

/// The notes appended to a check result for verified and missing logs: a count of the logs that
/// were fully checked, and the missing ones. With no log present at all only the count is shown;
/// when some are present at most the first ten missing names are listed, then "and N more".
fn logs_notes(log_n: u64, missing_logs: &[String]) -> (String, String) {
    let logs_note = if log_n > 0 { format!(", {log_n} log(s)") } else { String::new() };
    let missing_note = if missing_logs.is_empty() {
        String::new()
    } else if log_n == 0 {
        format!("; {} log(s) missing", missing_logs.len())
    } else {
        let shown = missing_logs.iter().take(10).cloned().collect::<Vec<_>>().join(", ");
        let more = missing_logs.len().saturating_sub(10);
        if more > 0 {
            format!("; {} log(s) missing: {shown}, and {more} more", missing_logs.len())
        } else {
            format!("; {} log(s) missing: {shown}", missing_logs.len())
        }
    };
    (logs_note, missing_note)
}

/// Verifies `manifest_path`'s signature (against the pinned key, or `key_fingerprint` when given)
/// and every file it lists under `dir`, relative to the backup's store prefix. With `backup`,
/// the manifest must be for that tarball's file name. A daily manifest's chain is followed too:
/// every base manifest beside it must verify and its tarball must match its signed size/sha256.
/// CI logs are checked like `verify_restore`: present ones must match, missing ones are counted.
pub fn verify_files(manifest_path: &Path, dir: &Path, key_fingerprint: Option<&str>, backup: Option<&str>) -> Result<String> {
    let text = std::fs::read_to_string(manifest_path).with_context(|| format!("reading {}", manifest_path.display()))?;
    let expected = expected_key_for(&text, key_fingerprint)?;
    let m = verify_manifest(&text, &expected)?;
    if let Some(b) = backup
        && m.backup != b
    {
        bail!("{}: this manifest is for {}, not {b}", manifest_path.display(), m.backup);
    }
    let prefix = manifest_prefix(&m)?;
    let shared = shared_names(&m.files, &prefix);
    let mut n = 0;
    let mut logs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for f in &m.files {
        if !seen.insert(f.key.as_str()) {
            bail!("manifest lists {} twice", f.key);
        }
        let rel = relative_key(&f.key, &prefix)?;
        if rel.starts_with("logs/") && rel.ends_with(".zst") {
            logs.push((fetched_path(rel, &shared), f));
            continue;
        }
        check_file(&dir.join(rel), f)?;
        n += 1;
    }
    let (log_n, missing_logs) = verify_logs(dir, &logs)?;
    let (logs_note, missing_note) = logs_notes(log_n, &missing_logs);
    let mut chain_note = String::new();
    if m.base.is_some() {
        let chain = chain_in_dir(manifest_path, dir, &expected)?;
        for (_, cm) in chain.iter().take(chain.len().saturating_sub(1)) {
            let cp = manifest_prefix(cm)?;
            let t = tarball_entry(cm, &cp)?;
            let rel = relative_key(&t.key, &cp)?;
            check_file(&dir.join(rel), t).with_context(|| format!("verifying chain backup {}", cm.backup))?;
            n += 1;
        }
        if chain.len() > 1 {
            chain_note = format!("; chain of {} backup(s) verified", chain.len());
        }
    }
    Ok(format!("manifest verified with key {}; {n} file(s){logs_note} match sha256 and size in {}{chain_note}{missing_note}", expected.key_id, dir.display()))
}

/// Verifies just what restore.sh is about to use: the manifest's signature, the tarball in
/// `backup_dir`, its base chain's manifests and tarballs, and (when `packages_dir` is given) the
/// package files the newest manifest lists under `packages/`, by their paths below `packages/`
/// relative to `packages_dir`. The restore kit files listed in the manifest need not sit beside
/// the tarball (they were verified when first fetched), and a restore with no packages argument
/// verifies only the tarballs it uses. Any extra file in `packages_dir` isn't in the signed
/// manifest and is refused too.
pub fn verify_restore(
    manifest_path: &Path,
    backup_dir: &Path,
    key_fingerprint: Option<&str>,
    backup: Option<&str>,
    packages_dir: Option<&Path>,
) -> Result<String> {
    let text = std::fs::read_to_string(manifest_path).with_context(|| format!("reading {}", manifest_path.display()))?;
    let expected = expected_key_for(&text, key_fingerprint)?;
    let m = verify_manifest(&text, &expected)?;
    if let Some(b) = backup
        && m.backup != b
    {
        bail!("{}: this manifest is for {}, not {b}", manifest_path.display(), m.backup);
    }
    let prefix = manifest_prefix(&m)?;
    let chain = chain_in_dir(manifest_path, backup_dir, &expected)?;
    let mut seen = std::collections::HashSet::new();
    let mut packages = vec![];
    let mut logs = vec![];
    let shared = shared_names(&m.files, &prefix);
    for f in &m.files {
        if !seen.insert(f.key.as_str()) {
            bail!("manifest lists {} twice", f.key);
        }
        let rel = relative_key(&f.key, &prefix)?;
        if rel == m.backup {
            continue;
        }
        if let Some(p) = rel.strip_prefix("packages/") {
            packages.push((p.to_string(), f));
        } else if rel.starts_with("logs/") && rel.ends_with(".zst") {
            logs.push((fetched_path(rel, &shared), f));
        }
    }
    // Every backup in the chain has its own tarball beside the newest one, checked against its manifest.
    for (_, cm) in &chain {
        let cp = manifest_prefix(cm)?;
        let t = tarball_entry(cm, &cp)?;
        let rel = relative_key(&t.key, &cp)?;
        check_file(&backup_dir.join(rel), t).with_context(|| format!("verifying chain backup {}", cm.backup))?;
    }
    let mut n = 0;
    if let Some(pd) = packages_dir {
        let mut listed = std::collections::HashSet::new();
        for (rel, f) in &packages {
            check_file(&pd.join(rel), f)?;
            listed.insert(rel.clone());
            n += 1;
        }
        for (rel, path) in package_files(pd)? {
            if !listed.contains(&rel) {
                bail!(
                    "{}: extra package file is not in the signed manifest {} (restore passes --unverified for a local copy with no manifest)",
                    path.display(),
                    manifest_path.display()
                );
            }
        }
    }
    // CI logs fetched beside the tarball (mf-o1a): a log that is there must match both its signed
    // zstd object and its decompressed copy. Logs not fetched (whether logs/ is absent or only
    // partly filled, as an interrupted `mf backup fetch --logs` leaves it) are counted as missing,
    // not an error: restoring the core backup without every log still works.
    let (log_n, missing_logs) = verify_logs(backup_dir, &logs)?;
    let (logs_note, missing_note) = logs_notes(log_n, &missing_logs);
    let chain_note = if chain.len() > 1 { format!("; chain of {} backup(s) verified", chain.len()) } else { String::new() };
    Ok(format!(
        "manifest verified with key {}; tarball {}, {n} package file(s){logs_note} match sha256 and size{chain_note}{missing_note}",
        expected.key_id, m.backup
    ))
}

/// The names in a manifest's chain, oldest first (the weekly full first, `manifest` last), each
/// manifest verified with the pinned key or `key_fingerprint` and read from `dir` (default: the
/// manifest's directory).
pub fn chain_names(manifest_path: &Path, dir: Option<&Path>, key_fingerprint: Option<&str>) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(manifest_path).with_context(|| format!("reading {}", manifest_path.display()))?;
    let expected = expected_key_for(&text, key_fingerprint)?;
    let dir = dir.map(Path::to_path_buf).unwrap_or_else(|| manifest_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new(".")).to_path_buf());
    let chain = chain_in_dir(manifest_path, &dir, &expected)?;
    Ok(chain.into_iter().map(|(_, m)| m.backup).collect())
}

/// Every published file under a packages directory (relative path, full path), skipping uploads
/// in progress (used by verify_restore on a local restore directory).
fn package_files(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let n = e.file_name().to_string_lossy().to_string();
            // mf's own working files beside the packages: uploads in progress, locks, imported counters.
            if n.starts_with('.') || n.ends_with(".tmp") || n.ends_with(".imported") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(dir) {
                out.push((rel.to_string_lossy().to_string(), p));
            }
        }
    }
    out.sort();
    Ok(out)
}

fn digest_file(path: &Path) -> Result<(u64, String)> {
    let mut f = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut n = 0u64;
    loop {
        let got = std::io::Read::read(&mut f, &mut buf)?;
        if got == 0 {
            break;
        }
        h.update(&buf[..got]);
        n += got as u64;
    }
    Ok((n, hex::encode(h.finalize())))
}

/// zstd compression level for tarballs and CI logs: written in-process by mf because a wicket
/// box's image has no zstd(1).
const ZSTD_LEVEL: i32 = 9;

/// Compresses `from` to `to` with zstd in-process (a partial file is renamed into place).
fn zstd_compress_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    let mut part = to.as_os_str().to_os_string();
    part.push(".part");
    let part = PathBuf::from(part);
    let res = (|| -> Result<()> {
        let r = std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
        let w = std::fs::File::create(&part)?;
        let mut e = zstd::stream::Encoder::new(w, ZSTD_LEVEL)?;
        std::io::copy(&mut { r }, &mut e)?;
        e.finish()?.sync_all()?;
        std::fs::rename(&part, to)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    res
}

/// Decompresses zstd `from` to `to` in-process (through `<to>.unzst.part`, renamed once
/// complete, so an interrupted fetch never leaves a half-written log under its final name).
fn zstd_decompress_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    let part = PathBuf::from(format!("{}.unzst.part", to.display()));
    let res = (|| -> Result<()> {
        let r = std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
        let mut w = std::fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
        zstd::stream::copy_decode(r, &mut w).with_context(|| format!("decompressing {} to {}", from.display(), to.display()))?;
        w.sync_all()?;
        std::fs::rename(&part, to)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    res
}

/// Checks that `plain` is exactly the zstd decompression of `compressed`.
fn verify_decompressed_matches(compressed: &Path, plain: &Path) -> Result<()> {
    let r = std::fs::File::open(compressed).with_context(|| format!("opening {}", compressed.display()))?;
    let mut dec = zstd::stream::read::Decoder::new(r).with_context(|| format!("reading zstd {}", compressed.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut n = 0u64;
    loop {
        let got = std::io::Read::read(&mut dec, &mut buf).with_context(|| format!("decompressing {}", compressed.display()))?;
        if got == 0 {
            break;
        }
        h.update(&buf[..got]);
        n += got as u64;
    }
    let want = hex::encode(h.finalize());
    let (got_n, got_sha) = digest_file(plain)?;
    if got_n != n || got_sha != want {
        bail!(
            "{}: decompressed log does not match the verified {} (size {got_n}, sha256 {got_sha}; expected size {n}, sha256 {want})",
            plain.display(),
            compressed.display()
        );
    }
    Ok(())
}

/// Extracts a backup tarball into `dir` (zstd, gzip or plain). zstd is decompressed in-process, so
/// restore.sh does not need zstd(1) in the box or on a host restoring a box's backup.
pub fn unpack(tarball: &Path, dir: &Path) -> Result<String> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = tarball.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.ends_with(".zst") {
        let tmp = dir.join(format!(".mf-unpack-{}.tar", std::process::id()));
        if let Err(e) = zstd_decompress_file(tarball, &tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        let status = Command::new("tar").arg("-xf").arg(&tmp).arg("-C").arg(dir).status();
        let _ = std::fs::remove_file(&tmp);
        let status = status.with_context(|| format!("running tar on {}", tarball.display()))?;
        if !status.success() {
            bail!("tar failed extracting {}", tarball.display());
        }
    } else {
        let mut cmd = Command::new("tar");
        if name.ends_with(".gz") {
            cmd.arg("-xzf");
        } else {
            cmd.arg("-xf");
        }
        let status = cmd.arg(tarball).arg("-C").arg(dir).status().with_context(|| format!("running tar on {}", tarball.display()))?;
        if !status.success() {
            bail!("tar failed extracting {}", tarball.display());
        }
    }
    Ok(format!("unpacked {} into {}", tarball.display(), dir.display()))
}

/// A backup tarball's key in the store, not a `.manifest` beside it.
pub(crate) fn is_tarball_key(key: &str) -> bool {
    let name = key.rsplit('/').next().unwrap_or(key);
    is_bare_tarball_name(name)
}

/// Whether `name` is a bare backup tarball file name (no directory part or `..`), as every
/// manifest's `base` and a tarball key's last component must be before it is joined to a path or
/// store key.
fn is_bare_tarball_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && name != "."
        && name != ".."
        && name.starts_with("mf-backup-")
        && (name.ends_with(".tar.gz") || name.ends_with(".tar.zst"))
}

/// A weekly full backup every seven days; the daily backups in between are incrementals relative
/// to the previous successful backup (Alex, 2026-12-05).
const FULL_EVERY_HOURS: i64 = 7 * 24;
/// The last successful signed backup's chain state, beside the local tarballs.
const CHAIN_STATE: &str = ".backup-state";
/// The refs listings of successful backups, by backup file name (`<dir>/repos/<repo>.refs`).
const REFS_DIR: &str = ".backup-refs";
/// What CI logs mf has uploaded once and their compressed size/sha256 (mf-o1a).
const LOGS_STATE: &str = ".backup-logs";
/// Records that left LOGS_STATE, one JSON line each, only ever appended to (mf-qfhu): logs gone
/// locally, and names used again with other content. Their objects stay in the store. A log that
/// comes back (a restore) is recorded or uploaded again, so a line here may name a log that is
/// present.
const LOGS_GONE: &str = ".backup-logs-gone";
/// The last log pass's warnings, shown by `mf backup status` (mf-o1a review).
const LOGS_STATUS: &str = ".backup-logs-status";
/// A log still changing (its job running) waits for a later backup before going up.
const LOG_SETTLED: Duration = Duration::from_secs(30 * 60);
/// At most this many new log objects in one backup; the first run after this feature lands
/// spreads a large backlog over later backups instead of uploading everything at once.
const LOG_UPLOAD_CAP: usize = 5000;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LogRecord {
    /// The local file's size and mtime when uploaded, to skip an unchanged log next time.
    local_size: u64,
    #[serde(default)]
    local_mtime: u64,
    /// Its object key in the store: [`log_key`], or `logs/<rel>.zst` under the prefix if older.
    key: String,
    /// The zstd object's size and sha256 (the manifest lists these).
    size: u64,
    sha256: String,
}

/// A line of LOGS_GONE.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct GoneLog {
    rel: String,
    key: String,
    size: u64,
    sha256: String,
    /// Unix seconds when a backup first saw the log gone, or its content replaced.
    noticed: i64,
}

fn mtime_nanos(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct LogIndex {
    /// The data root these log records belong to: a different/empty root sharing the backup
    /// directory never takes logs it knows nothing about for gone.
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    logs: std::collections::BTreeMap<String, LogRecord>,
}

fn read_log_index(c: &BackupConfig) -> LogIndex {
    std::fs::read_to_string(c.dir.join(LOGS_STATE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_log_index(c: &BackupConfig, idx: &LogIndex) -> Result<()> {
    let tmp = c.dir.join(format!(".backup-logs-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(idx)?)?;
    std::fs::rename(&tmp, c.dir.join(LOGS_STATE))?;
    Ok(())
}

/// Appends to LOGS_GONE, synced, the records it doesn't hold yet by name and key. Call it before
/// saving an index without them: a process that dies between the two appends nothing twice the
/// next time, and a line it left half written is closed off and written again.
fn record_gone(c: &BackupConfig, records: &[(&str, &LogRecord)], noticed: i64) -> Result<()> {
    use std::io::{Read, Write};
    if records.is_empty() {
        return Ok(());
    }
    let path = c.dir.join(LOGS_GONE);
    let mut file = std::fs::OpenOptions::new().read(true).append(true).create(true).open(&path).with_context(|| format!("opening {}", path.display()))?;
    let mut old = Vec::new();
    file.read_to_end(&mut old)?;
    let have: std::collections::HashSet<(String, String)> = old.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<GoneLog>(l).ok()).map(|g| (g.rel, g.key)).collect();
    let mut new = Vec::new();
    if old.last().is_some_and(|b| *b != b'\n') {
        new.push(b'\n');
    }
    for (rel, r) in records {
        if have.contains(&(rel.to_string(), r.key.clone())) {
            continue;
        }
        serde_json::to_writer(&mut new, &GoneLog { rel: rel.to_string(), key: r.key.clone(), size: r.size, sha256: r.sha256.clone(), noticed })?;
        new.push(b'\n');
    }
    file.write_all(&new)?;
    file.sync_data()?;
    Ok(())
}

fn save_logs_status(c: &BackupConfig, warnings: &[String]) -> Result<()> {
    let p = c.dir.join(LOGS_STATUS);
    if warnings.is_empty() {
        std::fs::remove_file(&p).ok();
        Ok(())
    } else {
        let tmp = c.dir.join(format!(".backup-logs-status-{}", std::process::id()));
        std::fs::write(&tmp, warnings.join("\n"))?;
        std::fs::rename(&tmp, p)?;
        Ok(())
    }
}

fn safe_log_rel(rel: &str) -> bool {
    !rel.is_empty() && !rel.contains('\\') && rel.split('/').all(|p| !p.is_empty() && p != "." && p != "..")
}

/// Every file key listed by any manifest currently in the store (the store keeps manifests only
/// while their tarball is kept). A read/verify error is returned as an error so the caller skips
/// deletions loudly rather than deleting a file an old manifest needs.
fn keys_in_existing_manifests(c: &BackupConfig, s3: &Client) -> Result<std::collections::HashSet<String>> {
    let expected = expected_public_key(c)?;
    let mut keys = std::collections::HashSet::new();
    for mk in s3.list(&s3.key("mf-backup-"))? {
        if !mk.ends_with(".manifest") {
            continue;
        }
        let text = s3.get_string(&mk).with_context(|| format!("reading {mk}"))?;
        let m = verify_manifest(&text, &expected).with_context(|| format!("verifying {mk}"))?;
        for f in m.files {
            keys.insert(f.key);
        }
    }
    Ok(keys)
}

/// What came of `key` is all of it, by the size the store lists: ureq can take a cut answer for a
/// whole one, and its hash would go into a signed manifest.
fn whole(key: &str, got: u64, listed: Option<u64>) -> Result<()> {
    match listed {
        Some(listed) if listed != got => bail!("{key}: got {got} bytes, but the store lists {listed}"),
        _ => Ok(()),
    }
}

/// What a log pass did and any warnings (unsafe/unreadable logs skipped, a stopped log pass on an
/// S3 error, a missing logs/). Warnings go in the backup summary and `.backup-logs-status`.
#[derive(Debug, Clone, Default)]
struct LogSync {
    sent: usize,
    files: Vec<ManifestFile>,
    warnings: Vec<String>,
}

fn log_warn(warnings: &mut Vec<String>, msg: String) {
    eprintln!("mf backup: {msg}");
    warnings.push(msg);
}

fn sync_logs(root: &Root, c: &BackupConfig, s3: &Client) -> Result<LogSync> {
    sync_logs_at(root, c, s3, chrono::Utc::now())
}

/// The object for this content of `logs/<rel>`: the sha256 is in the name, so a name used again
/// with other content (run numbers repeat after a restore) never overwrites an older object. It
/// comes last, so that listing `logs/<repo>/<run>-` still finds a run.
fn log_key(s3: &Client, rel: &str, sha256: &str) -> String {
    s3.key(&format!("logs/{rel}.~{sha256}.zst"))
}

/// Where a manifest's log object goes beside the tarball: `logs/<rel>.zst`, without the
/// `.~<sha256>` of [`log_key`]. Objects named before that have none and go as they are.
fn stripped_path(rel: &str) -> String {
    if let Some(stem) = rel.strip_suffix(".zst")
        && let Some((log, sha)) = stem.rsplit_once(".~")
        && sha.len() == 64
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return format!("{log}.zst");
    }
    rel.to_string()
}

/// The stripped names that more than one of a manifest's objects would take. mf itself lists one
/// object per log; an older mf, run after a rollback, lists `<rel>.zst` beside `<rel>.~<sha256>.zst`.
fn shared_names(files: &[ManifestFile], prefix: &str) -> std::collections::HashSet<String> {
    let mut once = std::collections::HashSet::new();
    let logs = files.iter().filter_map(|f| f.key.strip_prefix(prefix)).filter(|rel| rel.starts_with("logs/"));
    logs.map(stripped_path).filter(|p| !once.insert(p.clone())).collect()
}

/// Where the log object `rel` is fetched to: [`stripped_path`], or its full name where that one is
/// shared, so that no two objects are written to the same file.
fn fetched_path(rel: &str, shared: &std::collections::HashSet<String>) -> String {
    let p = stripped_path(rel);
    if shared.contains(&p) { rel.to_string() } else { p }
}

/// Uploads each finished CI log under `root/logs` once, zstd-compressed, to [`log_key`], and
/// returns the manifest entries for what the index holds and the listing confirms. A log whose
/// mtime is within LOG_SETTLED is still being written and waits for a later backup. No object
/// under logs/ is ever deleted (mf-qfhu) or fetched. A log gone locally, or replaced, moves from
/// the index to LOGS_GONE; a gone one only for the data root that uploaded it, and never while
/// logs/ is missing or empty, so that such a backup still lists what was there. Unsafe/unreadable
/// files are skipped with a warning; an S3 error stops the log pass, keeps what went up, and still
/// lets the backup write its manifest.
fn sync_logs_at(root: &Root, c: &BackupConfig, s3: &Client, now: chrono::DateTime<chrono::Utc>) -> Result<LogSync> {
    let mut out = LogSync::default();
    let log_root = root.dir.join("logs");
    let mut safe_local: Vec<(String, PathBuf)> = Vec::new();
    let mut local_set = std::collections::HashSet::new();
    for (rel, path) in package_files(&log_root)? {
        if !safe_log_rel(&rel) {
            log_warn(&mut out.warnings, format!("skipping CI log with an unsafe path {rel:?}"));
            continue;
        }
        local_set.insert(rel.clone());
        safe_local.push((rel, path));
    }
    let mut index = read_log_index(c);
    let root_key = std::fs::canonicalize(&root.dir).unwrap_or_else(|_| root.dir.clone()).to_string_lossy().to_string();
    let same_root = index.root.as_deref() == Some(root_key.as_str());
    if safe_local.is_empty() {
        log_warn(&mut out.warnings, match index.logs.len() {
            0 => "logs/ is missing or empty and no CI log was uploaded from this backup directory: this backup's manifest lists none".to_string(),
            n => format!("logs/ is missing or empty, though {n} CI logs were uploaded: this backup's manifest lists those"),
        });
    }
    // What the store holds, with sizes; an object of another size than its record's counts as not
    // there. Without the listing nothing is uploaded, and the manifest lists the index's records.
    let mut stored: Option<std::collections::HashMap<String, u64>> = match s3.objects(&s3.key("logs/")) {
        Ok(v) => Some(v.into_iter().map(|o| (o.key, o.size)).collect()),
        Err(e) => {
            log_warn(&mut out.warnings, format!("stopped the CI log pass: listing logs/ failed: {e:#}"));
            None
        }
    };
    if let Some(stored) = &mut stored {
        let tmp = c.dir.join(format!(".backup-log-{}.zst", std::process::id()));
        let mut capped = false;
        for (rel, path) in &safe_local {
            let meta = match std::fs::metadata(path) {
                Ok(m) => m,
                Err(e) => {
                    log_warn(&mut out.warnings, format!("skipping unreadable CI log {rel}: {e:#}"));
                    continue;
                }
            };
            let mtime = mtime_nanos(&meta);
            let old = index.logs.get(rel).cloned();
            if let Some(rec) = &old
                && rec.local_size == meta.len()
                && rec.local_mtime == mtime
                && stored.get(&rec.key) == Some(&rec.size)
            {
                continue;
            }
            let settled = meta.modified().ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age >= LOG_SETTLED);
            if !settled {
                continue;
            }
            let digest = zstd_compress_file(path, &tmp).and_then(|()| digest_file(&tmp));
            let (size, sha256) = match digest {
                Ok(d) => d,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    log_warn(&mut out.warnings, format!("skipping unreadable CI log {rel}: {e:#}"));
                    continue;
                }
            };
            // The same content as before keeps its object, whatever its name.
            let key = match &old {
                Some(rec) if rec.sha256 == sha256 && stored.get(&rec.key) == Some(&size) => rec.key.clone(),
                _ => log_key(s3, rel, &sha256),
            };
            if stored.get(&key) != Some(&size) {
                if out.sent >= LOG_UPLOAD_CAP {
                    if !capped {
                        log_warn(&mut out.warnings, format!("uploaded {LOG_UPLOAD_CAP} CI logs this run: leaving the rest for later backups"));
                        capped = true;
                    }
                    let _ = std::fs::remove_file(&tmp);
                    continue;
                }
                if let Err(e) = s3.put_file(&key, &tmp) {
                    let _ = std::fs::remove_file(&tmp);
                    log_warn(&mut out.warnings, format!("stopped the CI log pass at {rel}: uploading {key} failed: {e:#}"));
                    break;
                }
                stored.insert(key.clone(), size);
                out.sent += 1;
            }
            let _ = std::fs::remove_file(&tmp);
            if let Some(rec) = old.filter(|r| r.key != key) {
                record_gone(c, &[(rel, &rec)], now.timestamp())?;
            }
            index.logs.insert(rel.clone(), LogRecord { local_size: meta.len(), local_mtime: mtime, key, size, sha256 });
            save_log_index(c, &index)?;
        }
    }
    if same_root && !safe_local.is_empty() {
        let gone: Vec<(&str, &LogRecord)> = index.logs.iter().filter(|(rel, _)| !local_set.contains(*rel)).map(|(rel, r)| (rel.as_str(), r)).collect();
        record_gone(c, &gone, now.timestamp())?;
        index.logs.retain(|rel, _| local_set.contains(rel));
    }
    if same_root || !safe_local.is_empty() {
        index.root = Some(root_key);
    }
    save_log_index(c, &index)?;
    // Every record left is a log that is here, or one this run can't tell is gone.
    for rec in index.logs.values() {
        if stored.as_ref().is_none_or(|s| s.get(&rec.key) == Some(&rec.size)) {
            out.files.push(ManifestFile { key: rec.key.clone(), size: rec.size, sha256: rec.sha256.clone() });
        }
    }
    out.files.sort_by(|a, b| a.key.cmp(&b.key));
    save_logs_status(c, &out.warnings)?;
    Ok(out)
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct ChainState {
    /// The last backup a new incremental may build on (only advanced after a signed upload).
    base: Option<String>,
    /// The last full backup and when it was made.
    full: Option<String>,
    full_at: Option<String>,
}

fn read_chain_state(c: &BackupConfig) -> Option<ChainState> {
    let text = std::fs::read_to_string(c.dir.join(CHAIN_STATE)).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_chain_state(c: &BackupConfig, state: &ChainState) -> Result<()> {
    let tmp = c.dir.join(format!(".backup-state-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(&tmp, c.dir.join(CHAIN_STATE))?;
    Ok(())
}

struct BackupPlan {
    full: bool,
    base: Option<String>,
}

fn plan_backup(state: Option<&ChainState>, c: &BackupConfig, in_store: &std::collections::HashSet<String>, now: chrono::DateTime<chrono::Utc>) -> BackupPlan {
    let base = state.and_then(|s| s.base.clone()).filter(|b| {
        in_store.contains(b) && c.dir.join(REFS_DIR).join(b).join("repos").is_dir()
    });
    let full_due = state
        .and_then(|s| s.full_at.as_deref())
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_none_or(|t| crate::clock::ahead(t.with_timezone(&chrono::Utc), now) || now.signed_duration_since(t.with_timezone(&chrono::Utc)) >= chrono::Duration::hours(FULL_EVERY_HOURS));
    match base {
        Some(base) if !full_due => BackupPlan { full: false, base: Some(base) },
        _ => BackupPlan { full: true, base: None },
    }
}

fn run_backup_script(root: &Root, c: &BackupConfig, full: bool, base: Option<&str>, snapshot: &Path) -> Result<()> {
    let mut cmd = Command::new("sh");
    cmd.arg(&c.script)
        .env("MF_ROOT", &root.dir)
        // backup.sh snapshots mf.db with this same binary (mf db snapshot).
        .env("MF", std::env::current_exe().context("finding mf's own path")?)
        .env("MF_BACKUP_DIR", &c.dir)
        .env("MF_BACKUP_KEEP", c.keep_local.to_string())
        .env("MF_BACKUP_REFS_OUT", snapshot)
        .env("MF_BACKUP_FORMAT", "tar")
        .env("MF_BACKUP_LOGS", "0")
        .env_remove("MF_BACKUP_DEST");
    if full {
        cmd.env("MF_BACKUP_FULL", "1").env_remove("MF_BACKUP_BASE_DIR");
    } else {
        cmd.env("MF_BACKUP_FULL", "0").env("MF_BACKUP_BASE_DIR", c.dir.join(REFS_DIR).join(base.context("an incremental backup needs a base")?));
    }
    let out = cmd.output().with_context(|| format!("running {}", c.script.display()))?;
    if !out.status.success() {
        bail!("{} failed: {}", c.script.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    for line in script_warnings(&out.stderr) {
        eprintln!("mf backup: {line}");
    }
    Ok(())
}

/// The backup script's warning lines mf logs when the backup succeeds (its "leaving out" lines:
/// a ref it could not carry in this backup's listing).
fn script_warnings(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|l| l.contains("leaving out"))
        .map(str::to_string)
        .collect()
}

/// Makes the newest backup tarball zstd-compressed in-process (a wicket box has no zstd(1)).
/// backup.sh was asked for a plain `.tar`; a test script that already made a compressed tarball is
/// left as it is.
fn finish_tarball(dir: &Path) -> Result<PathBuf> {
    let mut tarball = newest_tarball(dir)?.context("backup.sh made no tarball")?;
    if tarball.extension().and_then(|e| e.to_str()) == Some("tar") {
        let zst = tarball.with_extension("tar.zst");
        zstd_compress_file(&tarball, &zst).with_context(|| format!("compressing {}", tarball.display()))?;
        std::fs::remove_file(&tarball).with_context(|| format!("removing {}", tarball.display()))?;
        tarball = zst;
    }
    Ok(tarball)
}

fn save_refs_snapshot(c: &BackupConfig, name: &str, snapshot: tempfile::TempDir) -> Result<()> {
    let dir = c.dir.join(REFS_DIR);
    std::fs::create_dir_all(&dir)?;
    let kept = snapshot.keep();
    let dest = dir.join(name);
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    std::fs::rename(&kept, &dest).with_context(|| format!("saving the refs snapshot for {name}"))?;
    for e in std::fs::read_dir(&dir)? {
        let e = e?;
        if e.file_name().to_string_lossy() != name {
            std::fs::remove_dir_all(e.path()).ok();
        }
    }
    Ok(())
}

/// The base a stored backup's signed manifest names: Ok(None) for a verified full or old-format
/// manifest, Err when the manifest cannot be read, verified, or names an unsafe base. A failure
/// here must abort pruning, never look like a full backup whose chain can be dropped.
fn stored_base(s3: &Client, expected: &PublicKey, key: &str) -> Result<Option<String>> {
    let manifest_key = format!("{key}.manifest");
    let text = s3.get_string(&manifest_key).with_context(|| format!("reading {manifest_key} of a kept backup"))?;
    let m = verify_manifest(&text, expected).with_context(|| format!("verifying {manifest_key} of a kept backup"))?;
    if let Some(b) = &m.base
        && !is_bare_tarball_name(b)
    {
        bail!("{manifest_key}: base {b:?} is not a bare backup tarball file name");
    }
    Ok(m.base)
}

/// Removes tarballs beyond the newest `keep`, but never one that is in the chain of a kept backup
/// (so a kept daily keeps the weekly full and dailies it needs). Any error reading or verifying a
/// kept backup's manifest aborts pruning before anything is deleted: failing open would delete the
/// full a kept daily needs after one bad GET.
fn prune_tarballs(s3: &Client, c: &BackupConfig, expected: &PublicKey, new_key: &str, new_base: Option<&str>, now: DateTime<Utc>) -> Result<usize> {
    let objects = s3.objects(&s3.key("mf-backup-"))?;
    let listing: Vec<String> = objects.iter().map(|o| o.key.clone()).collect();
    let mut tarballs: Vec<String> = listing.iter().filter(|k| is_tarball_key(k)).cloned().collect();
    tarballs.sort();
    // A tarball older than this run with no manifest in the listing is what a run that failed before
    // its signed manifest left (mf-chcz): no backup, so not counted as kept, and removed below
    // rather than aborting every later run. Absent from the listing is the only test (a manifest
    // that is listed but can't be read still aborts), and one a kept backup names as its base is
    // never an orphan: that is a manifest gone from a chain, and aborts as before.
    let have_manifest: std::collections::HashSet<&String> = listing.iter().filter(|k| k.ends_with(".manifest")).collect();
    // Only one older than the grace (by the store's LastModified) is taken for one: a run still
    // going has put its tarball and not its manifest yet (it signs last, after the packages and
    // logs), and deleting that would lose the backup. A fresh manifestless tarball is neither kept
    // nor removed.
    let grace = orphan_grace(c);
    let modified = |k: &String| objects.iter().find(|o| &o.key == k).map(|o| o.modified.as_str()).unwrap_or("");
    let manifestless: Vec<String> = tarballs.iter().filter(|k| k.as_str() < new_key && !have_manifest.contains(&format!("{k}.manifest"))).cloned().collect();
    let orphans: Vec<String> = manifestless.iter().filter(|k| older_than(modified(k), grace, now)).cloned().collect();
    tarballs.retain(|k| !manifestless.contains(k));
    // A backup named later than now was made on a false clock (mf-lal1): it stays, and takes none
    // of the `keep` places, or it would push the real newer ones out.
    let ahead: Vec<String> = tarballs.iter().filter(|k| k.as_str() != new_key && named_after(k, now)).cloned().collect();
    if tarballs.len() - ahead.len() <= c.keep && orphans.is_empty() {
        return Ok(0);
    }
    let real: Vec<&String> = tarballs.iter().filter(|k| !ahead.contains(*k)).collect();
    let start = real.len().saturating_sub(c.keep);
    let mut needed: std::collections::HashSet<String> = real[start..].iter().map(|k| (*k).clone()).chain(ahead.iter().cloned()).collect();
    let mut stack: Vec<String> = needed.iter().cloned().collect();
    while let Some(k) = stack.pop() {
        let base = if k == new_key {
            match new_base {
                Some(b) if !is_bare_tarball_name(b) => bail!("new backup {k} names an unsafe base {b:?}"),
                other => other.map(str::to_string),
            }
        } else {
            match stored_base(s3, expected, &k) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("mf backup: not pruning old backups: cannot read the chain of kept backup {k}: {e:#}");
                    return Err(e.context(format!("not pruning old backups: cannot read the chain of kept backup {k}")));
                }
            }
        };
        if let Some(b) = base {
            let bk = s3.key(&b);
            if orphans.contains(&bk) {
                eprintln!("mf backup: not pruning old backups: kept backup {k} needs base {b}, whose manifest is gone");
                bail!("not pruning old backups: reading {bk}.manifest of a kept backup's base: it is not in the store");
            } else if tarballs.binary_search(&bk).is_ok() {
                if needed.insert(bk.clone()) {
                    stack.push(bk);
                }
            } else {
                eprintln!("mf backup: not pruning old backups: kept backup {k} needs base {b}, which is not in the store");
                bail!("not pruning old backups: kept backup {k} needs base {b}, which is not in the store");
            }
        }
    }
    let mut gone = 0;
    for k in &orphans {
        eprintln!("mf backup: removing {k}: a failed run left it with no signed manifest");
        s3.delete(k)?;
        gone += 1;
    }
    for k in tarballs {
        if !needed.contains(&k) {
            s3.delete(&k)?;
            s3.delete(&format!("{k}.manifest"))?;
            eprintln!("mf backup: removed {k}: beyond the {} newest and in no kept backup's chain", c.keep);
            let bare = k.strip_prefix(&s3.key("")).unwrap_or(&k).to_string();
            for kit in s3.list(&s3.key(&format!("kits/{bare}/")))? {
                s3.delete(&kit)?;
            }
            gone += 1;
        }
    }
    Ok(gone)
}

/// One backup: the tarball and restore kit, uploaded; new package files, uploaded; old tarballs in
/// the store beyond `keep` and no longer needed by a kept backup's chain, removed; and a signed
/// manifest of the tarball, every package file in the store and the restore kit. The tarball is a
/// weekly full set of repo bundles, or a daily set of incremental bundles on the previous backup.
/// Returns what it did, for the log.
pub fn run_once(root: &Root, c: &BackupConfig) -> Result<String> {
    let store = LocalPackageStore::new(&root.dir);
    run_once_using(root, c, &store)
}

fn run_once_using(root: &Root, c: &BackupConfig, store: &dyn PackageStore) -> Result<String> {
    // One run at a time on this host: `mf backup now` and serve's schedule must not overlap, or a
    // run's sweep could take what the other has put and not yet listed (mf-92ie).
    std::fs::create_dir_all(&c.dir)?;
    crate::store::with_file_lock(&c.dir.join(LOCK), || {
        // Gone again only once this run has succeeded: a run that is killed says nothing itself.
        let begun = c.dir.join(BEGUN);
        if let Err(e) = std::fs::write(&begun, stamp_now()) {
            eprintln!("mf backup: noting the run's beginning in {}: {e}", begun.display());
        }
        let done = run_once_locked(root, c, store)?;
        match std::fs::remove_file(&begun) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => eprintln!("mf backup: removing {}: {e}", begun.display()),
            _ => {}
        }
        Ok(done)
    })
}

/// Held by a run for as long as it lasts.
const LOCK: &str = ".backup-lock";
/// When the last run began, until it succeeds.
const BEGUN: &str = ".backup-begun";

/// A backup run that has not succeeded.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BackupRun {
    /// When it began (RFC 3339 UTC).
    pub begun: String,
    /// Whether it is going on now; otherwise it failed or was cut off.
    pub running: bool,
}

/// The last run, unless it succeeded. Changes nothing, and waits for no run.
pub fn unfinished_run(c: &BackupConfig) -> Result<Option<BackupRun>> {
    let missing = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let lock = match std::fs::File::open(c.dir.join(LOCK)) {
        Ok(f) => f,
        Err(e) if missing(&e) => return Ok(None),
        Err(e) => return Err(e).context("opening the backup lock"),
    };
    // While this holds the lock no run begins or ends, so what the file says is settled.
    let running = match lock.try_lock_shared() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(e)) => return Err(e).context("asking for the backup lock"),
    };
    match std::fs::read_to_string(c.dir.join(BEGUN)) {
        // A full disk leaves the note empty: the file's own time says it then.
        Ok(s) if s.trim().is_empty() => {
            let at = std::fs::metadata(c.dir.join(BEGUN)).and_then(|m| m.modified()).context("reading when the last backup began")?;
            Ok(Some(BackupRun { begun: chrono::DateTime::<chrono::Utc>::from(at).to_rfc3339_opts(chrono::SecondsFormat::Secs, true), running }))
        }
        Ok(s) => Ok(Some(BackupRun { begun: s.trim().to_string(), running })),
        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(e).context("reading when the last backup began"),
    }
}

/// How old an object that no manifest lists must be before a run takes it for what a failed run
/// left: well beyond one run (a run puts its tarball and kit first and its manifest last, after
/// the packages and logs), so a run still going is never swept (mf-92ie).
fn orphan_grace(c: &BackupConfig) -> chrono::Duration {
    chrono::Duration::hours(24.max(2 * c.every_hours as i64))
}

/// Whether the store's LastModified is older than `grace` at `now`. A time that doesn't parse is
/// not old.
fn older_than(modified: &str, grace: chrono::Duration, now: DateTime<Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(modified).map(|t| now - t.with_timezone(&chrono::Utc) > grace).unwrap_or(false)
}

/// Whether the tarball `key` is named for a time past `now`, beyond what clocks may differ by.
fn named_after(key: &str, now: DateTime<Utc>) -> bool {
    let stamp = key.rsplit_once("mf-backup-").and_then(|(_, n)| n.split('.').next()).unwrap_or_default();
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ").is_ok_and(|t| crate::clock::ahead(t.and_utc(), now))
}

/// How old a working file in the backup directory must be before it is taken for what a killed
/// run left.
const LEFTOVER_AGE: Duration = Duration::from_secs(24 * 3600);

/// Whether `name` is a working file a run removes before it ends, unless it is killed: these
/// kinds and no others, since the backup directory also holds the tarballs and mf's records.
fn is_working_file(name: &str, is_dir: bool) -> bool {
    if is_dir {
        // backup.sh's `mktemp -d .backup-XXXXXX`, and the refs listing being made.
        let mktemp = name.strip_prefix(".backup-").is_some_and(|r| r.len() == 6 && r.bytes().all(|b| b.is_ascii_alphanumeric()));
        return mktemp || name.starts_with(".next-refs-");
    }
    let pid = |r: &str| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit());
    let log = name.strip_prefix(".backup-log-").and_then(|r| r.strip_suffix(".zst")).is_some_and(pid);
    // The records' next versions, renamed over them once written.
    let next = [CHAIN_STATE, LOGS_STATE, LOGS_STATUS].iter().any(|record| name.strip_prefix(*record).and_then(|r| r.strip_prefix('-')).is_some_and(pid));
    // A tarball tar or zstd was still writing.
    let part = name.starts_with("mf-backup-") && name.ends_with(".part");
    log || next || part || name.starts_with(".manifest-pkg-") || name.starts_with(".upload-")
}

/// Removes the working files killed runs left in the backup directory, once older than a day
/// (backup.sh run by hand takes no lock). Call it holding `.backup-lock`. What can't be removed
/// is said, and doesn't fail the backup.
fn remove_leftovers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        // Neither call follows a symlink.
        let (Ok(kind), Ok(meta)) = (e.file_type(), e.metadata()) else { continue };
        let old = meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a > LEFTOVER_AGE);
        if !old || !(kind.is_dir() || kind.is_file()) || !is_working_file(&e.file_name().to_string_lossy(), kind.is_dir()) {
            continue;
        }
        let path = e.path();
        match if kind.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) } {
            Ok(()) => eprintln!("mf backup: removed {}, left by a killed run", path.display()),
            Err(err) => eprintln!("mf backup: removing {}, left by a killed run: {err}", path.display()),
        }
    }
}

fn run_once_locked(root: &Root, c: &BackupConfig, store: &dyn PackageStore) -> Result<String> {
    // The key is checked up front, but a missing or wrong key must not lose the data: the backup
    // still uploads the tarball, packages and restore kit, writes no manifest, and returns an
    // error at the end so the run is loud (status, notify) (mf-9e8.1 review).
    let signing = signing_key_for(c);
    std::fs::create_dir_all(&c.dir)?;
    // First, so that a full disk gets its room back before this run needs it.
    remove_leftovers(&c.dir);
    // This process's client for the backup's config. Every request is on a new connection (s3.rs).
    let s3 = Client::shared(c.s3.clone())?;
    let store_tarballs: Vec<String> = s3.list(&s3.key("mf-backup-"))?.into_iter().filter(|k| is_tarball_key(k)).collect();
    let prefix = s3.key("");
    let in_store: std::collections::HashSet<String> = store_tarballs.iter().map(|k| k.strip_prefix(&prefix).unwrap_or(k).to_string()).collect();
    let state = read_chain_state(c);
    let mut plan = plan_backup(state.as_ref(), c, &in_store, chrono::Utc::now());
    let mut snapshot = tempfile::Builder::new().prefix(".next-refs-").tempdir_in(&c.dir)?;
    run_backup_script(root, c, plan.full, plan.base.as_deref(), snapshot.path())?;
    let mut tarball = finish_tarball(&c.dir)?;
    let mut name = tarball.file_name().unwrap().to_string_lossy().to_string();
    // A second backup in the same second would collide with its own base: make it a full instead
    // of uploading an incremental tarball over the full it depends on.
    if plan.base.as_deref() == Some(name.as_str()) {
        drop(snapshot);
        std::fs::remove_file(&tarball).ok();
        plan = BackupPlan { full: true, base: None };
        snapshot = tempfile::Builder::new().prefix(".next-refs-").tempdir_in(&c.dir)?;
        run_backup_script(root, c, plan.full, plan.base.as_deref(), snapshot.path())?;
        tarball = finish_tarball(&c.dir)?;
        name = tarball.file_name().unwrap().to_string_lossy().to_string();
    }
    s3.put_file(&s3.key(&name), &tarball)?;
    let (tarball_size, tarball_sha) = digest_file(&tarball)?;
    let tarball_entry = ManifestFile { key: s3.key(&name), size: tarball_size, sha256: tarball_sha };
    // How to restore, beside the backups rather than inside them: someone starting from nothing
    // but the store's key reads this first (Alex, 2026-12-10).
    let (about, notes_problem) = installation_facts(root)?;
    let published = publish_restore_kit(&s3, c, &tools_exe()?, &name, &about)?;
    let mut tools = published.said;
    if let Some(problem) = notes_problem {
        tools = format!("{tools} ({problem})");
    }

    // Package files: uploaded once each (a published file never changes).
    let pk_prefix = s3.key("packages/");
    let listed_sizes: std::collections::HashMap<String, u64> = s3.objects(&pk_prefix)?.into_iter().map(|o| (o.key, o.size)).collect();
    let mut have: std::collections::HashSet<String> = listed_sizes.keys().cloned().collect();
    // Files of versions deleted or expired since (mf-gah.7) leave the store first: only those
    // mf.db lists, so a data root that lost its packages never empties the store's copies. One
    // published again since under the same name is uploaded afresh below.
    let db = crate::store::open(&root.dir)?;
    // They leave the store only after this backup's manifest is written and the old backups are
    // pruned, and only if no kept manifest still lists them (mf-igcp): an older backup's signed
    // manifest names every file it needs, and deleting one here made `fetch --name <older>` fail.
    let mut pending_gone: Vec<(String, String)> = Vec::new();
    for rel in crate::store::gone(&db)? {
        let key = format!("{pk_prefix}{rel}");
        if have.remove(&key) {
            pending_gone.push((rel, key));
        } else {
            crate::store::gone_done(&db, &rel)?;
        }
    }
    let mut sent = 0;
    let store_files = store.files().map_err(|e| anyhow::anyhow!("listing package store files: {e:?}"))?;
    for rel in &store_files {
        let key = format!("{pk_prefix}{rel}");
        if !have.contains(&key) {
            let (size, sha256) = upload_stored_file(&s3, &key, store, rel)?;
            crate::store::package_hash_put(&db, &key, size, &sha256)?;
            have.insert(key);
            sent += 1;
        }
    }

    let log_sync = sync_logs(root, c, &s3)?;
    let logs_sent = log_sync.sent;
    let signing = match signing {
        Ok(s) => s,
        Err(e) => {
            return Err(e.context(format!(
                "{name}, its files and {} CI log(s) were uploaded, but no signed manifest was written",
                logs_sent
            )));
        }
    };
    // The manifest lists every file the backup and store hold (but itself): its tarball, every
    // package file in the store, and the restore kit. Package files never change: their size and
    // sha256 are kept in mf.db by store key, filled when uploaded or first hashed, so a backup
    // neither re-hashes local copies nor downloads store copies it has hashed before.
    let mut files = published.files;
    let mut keys: Vec<&String> = have.iter().collect();
    keys.sort();
    for key in keys {
        let (size, sha256) = match crate::store::package_hash_get(&db, key)? {
            Some(cached) => cached,
            None => {
                let rel = key.strip_prefix(&pk_prefix).unwrap_or(key);
                let (size, sha256) = match store_files.iter().any(|r| r == rel) {
                    true => stored_digest(store, rel)?,
                    false => {
                        let tmp = c.dir.join(format!(".manifest-pkg-{}", sha256_hex(key.as_bytes())));
                        let r = s3.get_file(key, &tmp).and_then(|n| whole(key, n, listed_sizes.get(key).copied())).and_then(|()| digest_file(&tmp));
                        std::fs::remove_file(&tmp).ok();
                        r?
                    }
                };
                crate::store::package_hash_put(&db, key, size, &sha256)?;
                (size, sha256)
            }
        };
        files.push(ManifestFile { key: key.clone(), size, sha256 });
    }
    files.extend(log_sync.files.clone());
    files.push(tarball_entry);
    files.sort_by(|a, b| a.key.cmp(&b.key));
    if let Some(w) = files.windows(2).find(|w| w[0].key == w[1].key) {
        bail!("manifest would list {} twice", w[0].key);
    }
    let created = crate::base::now();
    let manifest = Manifest { v: 1, kind: "mf-backup-manifest".into(), backup: name.clone(), created: created.clone(), base: plan.base.clone(), files };
    let text = sign_manifest(&signing.key, &manifest)?;
    // Check what is about to be uploaded against the pinned public key, as a restore will.
    let checked = verify_manifest(&text, &signing.expected).context("checking the backup manifest just signed")?;
    if checked != manifest {
        bail!("the signed backup manifest does not read back the same as what was signed");
    }
    let manifest_key = format!("{}.manifest", s3.key(&name));
    let tmp = c.dir.join(format!(".upload-{}", manifest_key.replace('/', "_")));
    std::fs::write(&tmp, text.as_bytes())?;
    let put = s3.put_file(&manifest_key, &tmp);
    std::fs::remove_file(&tmp).ok();
    put?;

    // Nothing leaves the store on an unconfirmed time (clock.rs): the backup itself is made.
    let mut kept_why = String::new();
    let (gone, removed, orphans) = match crate::clock::confirm(root) {
        Ok(now) => {
            let gone = prune_tarballs(&s3, c, &signing.expected, &s3.key(&name), plan.base.as_deref(), now)?;
            let (removed, orphans) = sweep_unlisted(c, &s3, &db, &pk_prefix, &have, &pending_gone, now)?;
            (gone, removed, orphans)
        }
        Err(why) => {
            kept_why = format!("; no old backup or file removed from the store: {why}");
            (0, 0, 0)
        }
    };
    // Only now that the tarball and its signed manifest are in the store does the base advance.
    let next = ChainState {
        base: Some(name.clone()),
        full: if plan.full { Some(name.clone()) } else { state.as_ref().and_then(|s| s.full.clone()) },
        full_at: if plan.full { Some(created) } else { state.as_ref().and_then(|s| s.full_at.clone()) },
    };
    save_refs_snapshot(c, &name, snapshot)?;
    save_chain_state(c, &next)?;
    let kind = if plan.full { "full".to_string() } else { format!("incremental on {}", plan.base.as_deref().unwrap_or("?")) };
    let log_warn_note = if log_sync.warnings.is_empty() { String::new() } else { format!("; CI log warning(s): {}", log_sync.warnings.join("; ")) };
    Ok(format!(
        "{name} uploaded ({kind}); {sent} package file(s) uploaded, {removed} removed; {logs_sent} log(s) uploaded; {gone} old tarball(s) removed from the store; {orphans} orphan kit/tool file(s) removed; {tools}; manifest {name}.manifest signed by {}{log_warn_note}{kept_why}",
        signing.id
    ))
}

/// The guide an agent restores from (deploy/RESTORE.md), filled in with this store's endpoint,
/// bucket, region, prefix and backup key, and `about` this installation.
fn restore_guide(c: &BackupConfig, backup: &str, mf_sha: &str, about: &str) -> Result<String> {
    // A key file that can't be read fails the manifest's signing, loudly; the upload goes on.
    let key = expected_public_key(c).unwrap_or_else(|_| pinned_public_key());
    // mf pins the built-in key itself; any other has to be named to fetch and restore.
    let key_flag = if key.raw == pinned_public_key().raw { String::new() } else { format!(" --key-fingerprint {}", sha256_hex(&key.raw)) };
    Ok(include_str!("../deploy/RESTORE.md")
        .replace("{{ENDPOINT}}", &c.s3.endpoint)
        .replace("{{BUCKET}}", &c.s3.bucket)
        .replace("{{REGION}}", &c.s3.region)
        .replace("{{PREFIX}}", &c.s3.prefix)
        .replace("{{BACKUP_KEY_ID}}", &key.key_id)
        .replace("{{BACKUP_FINGERPRINT}}", &sha256_hex(&key.raw))
        .replace("{{BACKUP_PUBKEY_PEM}}", public_key_pem(&key.raw)?.trim_end())
        .replace("{{KEY_FLAG}}", &key_flag)
        .replace("{{BACKUP_NAME}}", backup)
        .replace("{{MF_SHA}}", mf_sha)
        .replace("{{WRITTEN}}", &chrono::Utc::now().format("%Y-%m-%d %H:%M").to_string())
        .replace("{{INSTALLATION}}", about.trim_end()))
}

/// This installation's facts for its own RESTORE.md, from its config: only the fields named here,
/// none of which holds a secret (a `_file` field is a path), then `restore-notes.md` beside the
/// config, if there is one: what a restore needs that the config doesn't say. A file that can't be
/// read leaves out what it holds and is named in the second value, for the run to say: the backup
/// still uploads.
fn installation_facts(root: &Root) -> Result<(String, Option<String>)> {
    let mut problems: Vec<String> = Vec::new();
    let mut read = |p: &Path| -> toml::Table {
        let table = std::fs::read_to_string(p).map_err(|e| e.to_string()).and_then(|text| toml::from_str(&text).map_err(|e| e.to_string()));
        match table {
            Ok(t) => t,
            Err(e) => {
                if p.exists() {
                    problems.push(format!("RESTORE.md is without what {} says: {e}", p.display()));
                }
                toml::Table::new()
            }
        }
    };
    let conf = read(&root.config);
    fn at<'a>(t: &'a toml::Table, path: &str) -> Option<&'a toml::Value> {
        let mut keys = path.split('.');
        let first = t.get(keys.next()?)?;
        keys.try_fold(first, |v, k| v.get(k))
    }
    let text = |path: &str| -> Option<String> {
        match at(&conf, path)? {
            toml::Value::String(s) => Some(format!("`{s}`")),
            toml::Value::Array(a) => Some(a.iter().filter_map(|v| v.as_str()).map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")),
            _ => None,
        }
    };
    let mut out = format!("- Config file: `{}`\n", root.config.display());
    for (label, path) in [
        ("Who mf tells of its trouble, so ask them first", "wake.owners"),
        ("Web pages (passkeys are bound to this name)", "web.origin"),
        ("Listened on", "serve.listen"),
        ("Listened on with TLS", "serve.tls_listen"),
        ("Reached under", "auth.caller.aud"),
        ("LFS store endpoint", "lfs.s3.endpoint"),
        ("LFS store bucket", "lfs.s3.bucket"),
        ("LFS store region", "lfs.s3.region"),
        ("LFS store prefix", "lfs.s3.prefix"),
    ] {
        if let Some(v) = text(path) {
            out.push_str(&format!("- {label}: {v}\n"));
        }
    }
    // release.toml beside the config may hold [release].
    let beside = root.config.with_file_name("release.toml");
    let release = read(&beside);
    for table in [&conf, &release] {
        if let Some(v) = at(table, "release.environment").and_then(|v| v.as_str()) {
            out.push_str(&format!("- Release claims' environment (`release.environment`): `{v}`\n"));
        }
    }
    for (table, path) in [
        (&conf, "serve.tls_cert"),
        (&conf, "serve.tls_key"),
        (&conf, "backup.s3.secret_file"),
        (&conf, "backup.signing_key_file"),
        (&conf, "lfs.s3.secret_file"),
        (&conf, "release.key_file"),
        (&release, "release.key_file"),
    ] {
        if let Some(v) = at(table, path).and_then(|v| v.as_str()) {
            out.push_str(&format!("- File the config names (`{path}`), to put back or make anew: `{v}`\n"));
        }
    }
    for (repo, t) in conf.get("history").and_then(|v| v.as_table()).into_iter().flatten() {
        if let Some(v) = t.get("frontier_file").and_then(|v| v.as_str()) {
            out.push_str(&format!("- File the config names (`history.{repo}.frontier_file`), without which every push to {repo} is refused: `{v}`\n"));
        }
    }
    // A [mirror] that doesn't load stops mf serve from starting, so it is not one in use.
    for m in crate::mirror::MirrorEntry::load(root).unwrap_or_default() {
        if let Some(v) = &m.credential_file {
            out.push_str(&format!("- File the config names (the mirror of {}'s `credential_file`), to put back or make anew: `{}`\n", m.repo, v.display()));
        }
    }
    let mut dumps: Vec<String> = std::fs::read_dir(root.dir.join("beads"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".sql.gz").map(|n| format!("`{n}`")))
        .collect();
    dumps.sort();
    if !dumps.is_empty() {
        out.push_str(&format!("- Beads databases with a dump: {}\n", dumps.join(", ")));
    }    // github.toml is not in the tarball; it maps repo names and holds no secret.
    match crate::ci_github::GithubRepos::load(root) {
        Ok(repos) => {
            for (repo, github) in repos.iter().flat_map(|r| r.pairs()) {
                out.push_str(&format!("- GitHub repository {repo} may use (`github.toml` beside the config): `{github}`\n"));
            }
        }
        Err(e) => problems.push(format!("RESTORE.md is without what github.toml says: {e:#}")),
    }
    let notes = root.config.with_file_name("restore-notes.md");
    match std::fs::read_to_string(&notes) {
        Ok(text) => out.push_str(&format!("\n{}\n", text.trim())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => problems.push(format!("RESTORE.md is without {}: {e}", notes.display())),
    }
    Ok((out, (!problems.is_empty()).then(|| problems.join("; "))))
}

/// The mf a backup puts in the store as tools/mf: this one.
#[cfg(not(test))]
fn tools_exe() -> Result<PathBuf> {
    std::env::current_exe().context("finding mf's own path")
}

/// In tests, a small stand-in, not the whole test binary.
#[cfg(test)]
fn tools_exe() -> Result<PathBuf> {
    tests::TOOLS_EXE.lock().unwrap().clone().context("a test sets tests::TOOLS_EXE")
}

struct Published {
    said: String,
    files: Vec<ManifestFile>,
}

/// Puts what a restore from scratch needs at the top of the store, beside the tarballs: RESTORE.md,
/// restore.sh, restore-beads.sh, and the mf that wrote them as tools/mf with its tools/mf.sha256
/// (uploaded only when the store's differs, since it is megabytes). Small files are written next
/// to the tarballs first: the client uploads files. Returns what it said and the manifest entries
/// for what it put there.
fn publish_restore_kit(s3: &Client, c: &BackupConfig, exe: &Path, backup: &str, about: &str) -> Result<Published> {
    let put = |key: &str, body: &[u8]| -> Result<()> {
        let tmp = c.dir.join(format!(".upload-{}", key.replace('/', "_")));
        std::fs::write(&tmp, body)?;
        let r = s3.put_file(&s3.key(key), &tmp);
        std::fs::remove_file(&tmp).ok();
        r
    };
    let (exe_size, exe_sha) = digest_file(exe)?;
    let guide = restore_guide(c, backup, &exe_sha, about)?;
    let restore_sh = include_str!("../deploy/restore.sh");
    let restore_beads_sh = include_str!("../deploy/restore-beads.sh");
    let sum = format!("{exe_sha}  mf\n");
    // The newest copies at the top of the store, for whoever starts from the store's key alone.
    // Each run overwrites them, so no manifest lists them (mf-igcp).
    put("RESTORE.md", guide.as_bytes())?;
    put("restore.sh", restore_sh.as_bytes())?;
    put("restore-beads.sh", restore_beads_sh.as_bytes())?;
    // This backup's own copies, which its signed manifest lists: they never change, so any older
    // backup still verifies and fetches. The mf binary is stored once per content (tools/mf-<sha256>),
    // since it is megabytes and rarely changes.
    let kit = format!("kits/{backup}/");
    put(&format!("{kit}RESTORE.md"), guide.as_bytes())?;
    put(&format!("{kit}restore.sh"), restore_sh.as_bytes())?;
    put(&format!("{kit}restore-beads.sh"), restore_beads_sh.as_bytes())?;
    put(&format!("{kit}mf.sha256"), sum.as_bytes())?;
    let by_hash = format!("tools/mf-{exe_sha}");
    let have = c.dir.join(".store-mf.sha256");
    let stored = s3.get_file(&s3.key("tools/mf.sha256"), &have).ok().and_then(|_| std::fs::read_to_string(&have).ok());
    std::fs::remove_file(&have).ok();
    let said = if stored.as_deref() == Some(sum.as_str()) {
        "restore guide uploaded, tools/mf unchanged".to_string()
    } else {
        s3.put_file(&s3.key("tools/mf"), exe)?;
        put("tools/mf.sha256", sum.as_bytes())?;
        "restore guide and tools/mf uploaded".to_string()
    };
    let hashed = s3.key(&by_hash);
    if !s3.list(&hashed)?.contains(&hashed) {
        s3.put_file(&hashed, exe)?;
    }
    let files = vec![
        ManifestFile { key: s3.key(&format!("{kit}RESTORE.md")), size: guide.len() as u64, sha256: sha256_hex(guide.as_bytes()) },
        ManifestFile { key: s3.key(&format!("{kit}restore.sh")), size: restore_sh.len() as u64, sha256: sha256_hex(restore_sh.as_bytes()) },
        ManifestFile { key: s3.key(&format!("{kit}restore-beads.sh")), size: restore_beads_sh.len() as u64, sha256: sha256_hex(restore_beads_sh.as_bytes()) },
        ManifestFile { key: hashed, size: exe_size, sha256: exe_sha },
        ManifestFile { key: s3.key(&format!("{kit}mf.sha256")), size: sum.len() as u64, sha256: sha256_hex(sum.as_bytes()) },
    ];
    Ok(Published { said, files })
}

/// After a backup's manifest is written and the old backups pruned (mf-igcp): removes what no kept
/// manifest lists any more. A package file that went (deleted or expired) stays while an older kept
/// backup lists it, and is retried by a later run (it stays in mf.db's list of what went); an mf
/// binary no kept backup names is removed. Returns how many package files it removed. A manifest
/// that can't be read leaves everything in place: this runs after the backup is complete, so an error
/// here is said and retried, and never fails the run.
fn sweep_unlisted(
    c: &BackupConfig,
    s3: &Client,
    db: &rusqlite::Connection,
    pk_prefix: &str,
    have: &std::collections::HashSet<String>,
    pending_gone: &[(String, String)],
    now: DateTime<Utc>,
) -> Result<(usize, usize)> {
    let grace = orphan_grace(c);
    let tools_prefix = s3.key("tools/mf-");
    let tools: Vec<crate::s3::Object> = s3.objects(&tools_prefix)?;
    // A kit whose backup has no manifest in the store is what a run that failed before its signed
    // manifest left behind (mf-92ie): a candidate, removed below only if no kept manifest lists it
    // and it is older than the grace (a run still going has put its kit and not its manifest yet).
    let kit_prefix = s3.key("kits/");
    let kits: Vec<crate::s3::Object> = s3.objects(&kit_prefix)?;
    let manifests: std::collections::HashSet<String> = s3.list(&s3.key("mf-backup-"))?.into_iter().filter(|k| k.ends_with(".manifest")).collect();
    let orphan_kits: Vec<&crate::s3::Object> = kits
        .iter()
        .filter(|o| older_than(&o.modified, grace, now))
        .filter(|o| o.key.strip_prefix(&kit_prefix).and_then(|r| r.split('/').next()).is_none_or(|b| !manifests.contains(&s3.key(&format!("{b}.manifest")))))
        .collect();
    let old_tools: Vec<&crate::s3::Object> = tools.iter().filter(|o| older_than(&o.modified, grace, now)).collect();
    if pending_gone.is_empty() && orphan_kits.is_empty() && old_tools.is_empty() {
        return Ok((0, 0));
    }
    let listed = match keys_in_existing_manifests(c, s3) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("mf backup: not removing files nothing lists any more: {e:#}");
            return Ok((0, 0));
        }
    };
    let mut removed = 0;
    for (rel, key) in pending_gone {
        debug_assert!(key.starts_with(pk_prefix));
        if have.contains(key) {
            // Published again under the same name: the new copy stays.
            crate::store::gone_done(db, rel)?;
        } else if !listed.contains(key) {
            s3.delete(key)?;
            eprintln!("mf backup: removed {key}: its version went and no kept backup lists it");
            crate::store::gone_done(db, rel)?;
            removed += 1;
        }
    }
    let mut orphans = 0;
    for o in old_tools.into_iter().chain(orphan_kits) {
        if !listed.contains(&o.key) {
            s3.delete(&o.key)?;
            eprintln!("mf backup: removed {}: no kept backup lists it (left by a run that did not finish)", o.key);
            orphans += 1;
        }
    }
    Ok((removed, orphans))
}

/// What the store holds under the prefix: one line per tarball (newest last), then the package files in all.
pub fn list(c: &BackupConfig) -> Result<String> {
    let s3 = Client::shared(c.s3.clone())?;
    let mut out = String::new();
    let mut tarballs = s3.objects(&s3.key("mf-backup-"))?;
    tarballs.retain(|o| is_tarball_key(&o.key));
    tarballs.sort_by(|a, b| a.key.cmp(&b.key));
    for o in &tarballs {
        out.push_str(&format!("{}  {:>12} bytes  {}\n", o.key, o.size, o.modified));
    }
    let packages = s3.objects(&s3.key("packages/"))?;
    let bytes: u64 = packages.iter().map(|o| o.size).sum();
    let logs = s3.objects(&s3.key("logs/"))?;
    let log_bytes: u64 = logs.iter().map(|o| o.size).sum();
    out.push_str(&format!(
        "{} tarball(s) in s3://{}/{}; {} package file(s), {} bytes; {} log(s), {} bytes\n",
        tarballs.len(),
        c.s3.bucket,
        c.s3.prefix,
        packages.len(),
        bytes,
        logs.len(),
        log_bytes
    ));
    Ok(out)
}

/// What one fetch downloaded and verified.
#[derive(Debug, Clone)]
pub(crate) struct Fetched {
    pub files: u64,
    pub bytes: u64,
    pub summary: String,
}

/// How many files one fetch downloads at a time in the packages and logs stages.
const FETCH_DOWNLOAD_THREADS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FetchKind {
    Tarball,
    Kit,
    Package,
    Log,
}

#[derive(Clone, Debug)]
struct FetchJob {
    file: ManifestFile,
    rel: String,
    kind: FetchKind,
}

#[derive(Clone, Copy, Debug)]
struct FetchOutcome {
    kind: FetchKind,
    bytes: u64,
    downloaded: bool,
}

/// `mf backup fetch --logs` with the same directory, name, config and key as this fetch.
fn fetch_logs_command(into: &Path, name: Option<&str>, key_fingerprint: Option<&str>, config: Option<&Path>, root: Option<&Path>) -> String {
    let quote = |s: &str| -> String {
        if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./~:@%+,".contains(c)) {
            s.to_string()
        } else {
            format!("'{}'", s.replace('\'', "'\\''"))
        }
    };
    let mut cmd = String::from("mf backup fetch --logs");
    if let Some(r) = root {
        cmd.push_str(&format!(" --root {}", quote(&r.to_string_lossy())));
    }
    if let Some(c) = config {
        cmd.push_str(&format!(" --config {}", quote(&c.to_string_lossy())));
    }
    if let Some(n) = name {
        cmd.push_str(&format!(" --name {}", quote(n)));
    }
    if let Some(fp) = key_fingerprint {
        cmd.push_str(&format!(" --key-fingerprint {}", quote(fp)));
    }
    cmd.push_str(&format!(" --into {}", quote(&into.to_string_lossy())));
    cmd
}

/// Downloads the newest backup (or `name`): its signed manifests and their signatures, then its
/// chain's tarballs, then the restore kit and package files, and (only with `logs`) the CI log
/// objects last. The manifest's signature is checked against the pinned backup key, or
/// `key_fingerprint` when given; each downloaded file's size and sha256 are checked against the
/// manifest. Existing files with the right size and sha256 are kept, so a fetch resumes in the
/// same directory; any mismatch refuses the fetch, naming what failed. Without `logs`, the summary
/// says how many log objects and bytes were left out and the command that brings them. The
/// manifest is left beside the tarball as `<name>.manifest` for restore.sh.
pub fn fetch(
    c: &BackupConfig,
    name: Option<&str>,
    into: &Path,
    key_fingerprint: Option<&str>,
    logs: bool,
    config: Option<&Path>,
    root: Option<&Path>,
) -> Result<String> {
    let req = FetchRequest { name, into, logs, config, root, key_fingerprint };
    Ok(fetch_with(c, &req, |text| expected_key_for(text, key_fingerprint), |line| eprintln!("{line}"))?.summary)
}

struct FetchRequest<'a> {
    name: Option<&'a str>,
    into: &'a Path,
    logs: bool,
    config: Option<&'a Path>,
    root: Option<&'a Path>,
    key_fingerprint: Option<&'a str>,
}

/// How far a scrub of one backup is (mf-66b3): the first `files` of its `of` files match what its
/// manifests say. It holds only for those same manifests, which fix the files and their order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ScrubPosition {
    /// The tarball's key in the store.
    pub backup: String,
    /// The sha256 of the texts of its chain's signed manifests.
    pub manifests: String,
    pub files: usize,
    pub of: usize,
}

/// Verifies the backup `name` already in `s3` without writing any of it to disk (mf-9e8.3's
/// scrub): the manifest is fetched into memory and checked against the backup command's own key
/// (the committed public key in production, or a test's signing_public_key_file), then every file
/// it lists is streamed into sha256 and checked against its size and sha256. Returns how many
/// files were checked and their total bytes. `done` hears after each file how far the check is; a
/// later call given that as `from` goes on after it, if the backup's manifests are still the same.
pub(crate) fn verify_for_scrub(
    c: &BackupConfig,
    s3: &Client,
    name: &str,
    from: Option<&ScrubPosition>,
    mut done: impl FnMut(ScrubPosition),
) -> Result<Fetched> {
    let expected = expected_public_key(c)?;
    let key = if name.starts_with(&c.s3.prefix) { name.to_string() } else { s3.key(name) };
    // Follow the chain back to its full: each manifest is verified against the same backup key.
    let mut chain: Vec<(String, Manifest, String)> = Vec::new();
    let mut cur = key.clone();
    let mut texts = String::new();
    let mut seen_backups = std::collections::HashSet::new();
    loop {
        let manifest_key = format!("{cur}.manifest");
        let file = cur.rsplit('/').next().unwrap_or(&cur).to_string();
        let text = s3.get_string(&manifest_key).with_context(|| format!("fetching {manifest_key}: this backup has no signed manifest to verify"))?;
        let m = verify_manifest(&text, &expected).with_context(|| format!("verifying {manifest_key}"))?;
        if m.backup != file {
            bail!("{manifest_key}: its manifest names {} it is for {}, not {file}", m.backup, manifest_key);
        }
        let prefix = manifest_prefix(&m)?;
        if prefix != c.s3.prefix {
            bail!("{manifest_key}: its files are under {prefix:?}, not this store's prefix {:?}", c.s3.prefix);
        }
        if !seen_backups.insert(m.backup.clone()) {
            bail!("backup chain loops at {}", m.backup);
        }
        texts.push_str(&text);
        let base = m.base.clone();
        chain.push((cur.clone(), m, prefix));
        match base {
            None => break,
            Some(b) => {
                if !is_bare_tarball_name(&b) {
                    bail!("{manifest_key}: its base {b:?} is not a bare backup tarball file name");
                }
                cur = s3.key(&b);
            }
        }
    }
    // Every file to check, in the manifests' order: all of this backup's, then its chain's tarballs.
    let (_, newest, prefix) = &chain[0];
    let mut seen = std::collections::HashSet::new();
    for f in &newest.files {
        if !seen.insert(f.key.as_str()) {
            bail!("{key}.manifest: lists {} twice", f.key);
        }
        relative_key(&f.key, prefix)?;
    }
    let mut list: Vec<(&ManifestFile, &str)> = newest.files.iter().map(|f| (f, newest.backup.as_str())).collect();
    for (_, m, prefix) in &chain[1..] {
        list.push((tarball_entry(m, prefix)?, &m.backup));
    }
    let manifests = sha256_hex(texts.as_bytes());
    let at = |files| ScrubPosition { backup: key.clone(), manifests: manifests.clone(), files, of: list.len() };
    let start = from.filter(|p| **p == at(p.files) && p.files <= list.len()).map_or(0, |p| p.files);
    if start > 0 {
        eprintln!("mf scrub: going on with {key}: {start} of {} file(s) were checked before", list.len());
    }
    for (i, (f, backup)) in list.iter().enumerate().skip(start) {
        let (size, sha256) = s3.get_digest(&f.key).with_context(|| format!("fetching {} for {backup}", f.key))?;
        if size != f.size || sha256 != f.sha256 {
            bail!(
                "{}: size {size} (the manifest says {}), sha256 {sha256} (the manifest says {})",
                f.key, f.size, f.sha256
            );
        }
        done(at(i + 1));
    }
    let files = list.len() as u64;
    let total_bytes: u64 = list.iter().map(|(f, _)| f.size).sum();
    let chain_note = if chain.len() > 1 { format!(", chain of {} backup(s)", chain.len()) } else { String::new() };
    Ok(Fetched {
        files,
        bytes: total_bytes,
        summary: format!("{} verified with key {} ({files} file(s), {total_bytes} bytes{chain_note})", key, expected.key_id),
    })
}

fn fetch_with<F, P>(c: &BackupConfig, req: &FetchRequest<'_>, expected_for: F, mut progress: P) -> Result<Fetched>
where
    F: FnOnce(&str) -> Result<PublicKey>,
    P: FnMut(&str),
{
    let FetchRequest { name, into, logs, config, root, key_fingerprint } = *req;
    let s3 = Client::shared(c.s3.clone())?;
    let mut tarballs: Vec<String> = s3.list(&s3.key("mf-backup-"))?.into_iter().filter(|k| is_tarball_key(k)).collect();
    tarballs.sort();
    let key = match name {
        Some(n) if n.starts_with(&c.s3.prefix) => n.to_string(),
        Some(n) => s3.key(n),
        None => tarballs.last().cloned().context("the store has no tarball")?,
    };
    if !tarballs.contains(&key) {
        bail!("the store has no {key}");
    }
    let file = key.rsplit('/').next().unwrap_or(&key).to_string();
    std::fs::create_dir_all(into).with_context(|| format!("creating {}", into.display()))?;
    // Stage 1: every manifest in the chain is verified before any tarball or other file is
    // downloaded. The requested backup is fetched first, then its base manifests back to the full.
    let mut chain_newest: Vec<(String, Manifest, String)> = Vec::new();
    let mut cur = key.clone();
    let mut expected: Option<PublicKey> = None;
    let mut expected_for = Some(expected_for);
    let mut seen_backups = std::collections::HashSet::new();
    loop {
        let manifest_key = format!("{cur}.manifest");
        let file = cur.rsplit('/').next().unwrap_or(&cur).to_string();
        let manifest_path = into.join(format!("{file}.manifest"));
        s3.get_file(&manifest_key, &manifest_path)
            .with_context(|| format!("fetching {manifest_key}: this backup has no signed manifest to verify"))?;
        let text = std::fs::read_to_string(&manifest_path)?;
        if expected.is_none() {
            expected = Some((expected_for.take().unwrap())(&text)?);
        }
        let expected = expected.as_ref().unwrap();
        let m = verify_manifest(&text, expected).with_context(|| format!("verifying {manifest_key}"))?;
        if m.backup != file {
            bail!("{manifest_key}: its manifest names {} it is for {}, not {file}", m.backup, manifest_key);
        }
        let prefix = manifest_prefix(&m)?;
        if prefix != c.s3.prefix {
            bail!("{manifest_key}: its files are under {prefix:?}, not this store's prefix {:?}", c.s3.prefix);
        }
        if chain_newest.is_empty() {
            let mut newest_keys = std::collections::HashSet::new();
            for f in &m.files {
                if !newest_keys.insert(f.key.as_str()) {
                    bail!("{}: manifest lists {} twice", manifest_path.display(), f.key);
                }
            }
        }
        if !seen_backups.insert(m.backup.clone()) {
            bail!("backup chain loops at {}", m.backup);
        }
        let base = m.base.clone();
        chain_newest.push((cur.clone(), m, prefix));
        match base {
            None => break,
            Some(b) => {
                if !is_bare_tarball_name(&b) {
                    bail!("{manifest_key}: its base {b:?} is not a bare backup tarball file name");
                }
                cur = s3.key(&b);
            }
        }
    }
    let expected = expected.expect("the first manifest set the expected key");
    progress(&format!("mf backup fetch: manifests: {} manifest(s)", chain_newest.len()));

    // Stage 2: the newest tarball, then the base chain's tarballs (older chain backups only need
    // their tarballs beside their manifests for restore.sh).
    let (_, newest_m, newest_prefix) = &chain_newest[0];
    let newest_tarball = tarball_entry(newest_m, newest_prefix)?;
    let tarball_size = newest_tarball.size;
    let mut seen = std::collections::HashSet::new();
    let mut tarballs_jobs: Vec<FetchJob> = Vec::new();
    let mut kits: Vec<FetchJob> = Vec::new();
    let mut packages_jobs: Vec<FetchJob> = Vec::new();
    let mut logs_jobs: Vec<FetchJob> = Vec::new();
    let mut log_total_bytes = 0u64;
    let shared = shared_names(&newest_m.files, newest_prefix);
    for f in &newest_m.files {
        if !seen.insert(f.key.clone()) {
            continue;
        }
        let rel = relative_key(&f.key, newest_prefix)?;
        if f.key == newest_tarball.key {
            tarballs_jobs.push(FetchJob { file: f.clone(), rel: rel.to_string(), kind: FetchKind::Tarball });
        } else if rel.starts_with("packages/") {
            packages_jobs.push(FetchJob { file: f.clone(), rel: rel.to_string(), kind: FetchKind::Package });
        } else if rel.starts_with("logs/") {
            if !rel.ends_with(".zst") {
                bail!("{}: a CI log object must be zstd-compressed", f.key);
            }
            log_total_bytes += f.size;
            logs_jobs.push(FetchJob { file: f.clone(), rel: fetched_path(rel, &shared), kind: FetchKind::Log });
        } else {
            kits.push(FetchJob { file: f.clone(), rel: rel.to_string(), kind: FetchKind::Kit });
        }
    }
    for (_, m, prefix) in chain_newest.iter().skip(1) {
        let t = tarball_entry(m, prefix)?;
        if !seen.insert(t.key.clone()) {
            continue;
        }
        let rel = relative_key(&t.key, prefix)?;
        tarballs_jobs.push(FetchJob { file: t.clone(), rel: rel.to_string(), kind: FetchKind::Tarball });
    }
    let byte_sum = |jobs: &[FetchJob]| jobs.iter().map(|j| j.file.size).sum::<u64>();
    let log_total = logs_jobs.len();
    progress(&format!("mf backup fetch: tarballs: {} file(s), {} bytes", tarballs_jobs.len(), byte_sum(&tarballs_jobs)));
    let mut results = Vec::new();
    for job in &tarballs_jobs {
        results.push(fetch_one(&s3, into, job, &file)?);
    }
    // Stage 3: the restore kit files, one by one.
    progress(&format!("mf backup fetch: restore kit: {} file(s), {} bytes", kits.len(), byte_sum(&kits)));
    for job in &kits {
        results.push(fetch_one(&s3, into, job, &file)?);
    }
    // Stage 4: package files, several at a time.
    progress(&format!("mf backup fetch: packages: {} file(s), {} bytes", packages_jobs.len(), byte_sum(&packages_jobs)));
    results.extend(fetch_parallel(&s3, into, packages_jobs, &file)?);
    // Stage 5: CI logs last, only when asked for, several at a time.
    if logs {
        progress(&format!("mf backup fetch: logs: {log_total} log(s), {log_total_bytes} bytes"));
        results.extend(fetch_parallel(&s3, into, logs_jobs, &file)?);
    } else {
        progress(&format!("mf backup fetch: logs: skipped; {log_total} log object(s), {log_total_bytes} bytes left out (use --logs)"));
    }
    let mut files = 0u64;
    let mut total_bytes = 0u64;
    let mut skipped = 0u64;
    let mut packages = 0u64;
    let mut packages_bytes = 0u64;
    let mut logs_verified = 0u64;
    for out in results {
        files += 1;
        total_bytes += out.bytes;
        if !out.downloaded {
            skipped += 1;
        }
        match out.kind {
            FetchKind::Package => {
                packages += 1;
                packages_bytes += out.bytes;
            }
            FetchKind::Log => logs_verified += 1,
            FetchKind::Tarball | FetchKind::Kit => {}
        }
    }
    let chain_note = if chain_newest.len() > 1 { format!(", chain of {} backup(s)", chain_newest.len()) } else { String::new() };
    let logs_note = if logs {
        if logs_verified > 0 { format!(", {logs_verified} log(s)") } else { String::new() }
    } else {
        format!(
            ", {log_total} log object(s) ({log_total_bytes} bytes) left out; bring them with: {}",
            fetch_logs_command(into, Some(&file), key_fingerprint, config, root)
        )
    };
    let skipped_note = if skipped > 0 { format!(", {skipped} file(s) already there") } else { String::new() };
    let summary = format!(
        "{} ({tarball_size} bytes){chain_note} in {}, manifest verified with key {}, and {packages} package file(s) ({packages_bytes} bytes){logs_note}{skipped_note}",
        into.join(&file).display(),
        into.display(),
        expected.key_id
    );
    Ok(Fetched { files, bytes: total_bytes, summary })
}

fn fetch_one(s3: &Client, into: &Path, job: &FetchJob, backup_file: &str) -> Result<FetchOutcome> {
    let dest = into.join(&job.rel);
    let downloaded = if dest.exists() {
        if !dest.is_file() {
            bail!("{}: {} exists and is not a file", job.file.key, dest.display());
        }
        check_file(&dest, &job.file).with_context(|| {
            format!("checking existing {} ({}) for {backup_file}: delete it and run the same command again", dest.display(), job.file.key)
        })?;
        false
    } else {
        s3.get_file(&job.file.key, &dest).with_context(|| format!("fetching {} for {backup_file}", job.file.key))?;
        if let Err(e) = check_file(&dest, &job.file) {
            let _ = std::fs::remove_file(&dest);
            return Err(e).with_context(|| format!("verifying downloaded {}", job.file.key));
        }
        true
    };
    if job.kind == FetchKind::Log {
        let plain_rel = job.rel.strip_suffix(".zst").with_context(|| format!("{}: a CI log object must be zstd-compressed", job.file.key))?;
        let plain = into.join(plain_rel);
        if plain.exists() {
            verify_decompressed_matches(&dest, &plain).with_context(|| {
                format!("checking fetched CI log {}; its plain copy does not match: delete it and run the same command again", job.file.key)
            })?;
        } else {
            zstd_decompress_file(&dest, &plain).with_context(|| format!("decompressing CI log {} for restore", job.file.key))?;
        }
    }
    Ok(FetchOutcome { kind: job.kind, bytes: job.file.size, downloaded })
}

fn fetch_parallel(s3: &Client, into: &Path, jobs: Vec<FetchJob>, backup_file: &str) -> Result<Vec<FetchOutcome>> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let n = jobs.len();
    let workers = FETCH_DOWNLOAD_THREADS.min(n);
    let queue = std::sync::Mutex::new(jobs.into_iter().collect::<std::collections::VecDeque<_>>());
    let first_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
    let outcomes = std::sync::Mutex::new(Vec::with_capacity(n));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let job = queue.lock().unwrap().pop_front();
                    let Some(job) = job else { break };
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    match fetch_one(s3, into, &job, backup_file) {
                        Ok(out) => outcomes.lock().unwrap().push(out),
                        Err(e) => {
                            let mut slot = first_err.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });
    match first_err.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(outcomes.into_inner().unwrap()),
    }
}

fn newest_tarball(dir: &Path) -> Result<Option<PathBuf>> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap_or_default().to_string_lossy();
            n.starts_with("mf-backup-") && !n.ends_with(".part") && (n.ends_with(".tar") || n.contains(".tar."))
        })
        .collect();
    v.sort();
    Ok(v.pop())
}

/// Upload one package file from the package store to the backup bucket: its length and sha256
/// are read through the store, then its bytes are sent through the store again (mf-chb.6).
fn upload_stored_file(s3: &Client, key: &str, store: &dyn crate::package_store::PackageStore, rel: &str) -> Result<(u64, String)> {
    let (len, sha) = stored_digest(store, rel)?;
    s3.put_reader(key, len, &sha, || store.open_rel(rel).map_err(|e| anyhow::anyhow!("{e:?}")))?;
    Ok((len, sha))
}

/// A package store file's length and sha256, read through the store (mf-chb.6).
fn stored_digest(store: &dyn crate::package_store::PackageStore, rel: &str) -> Result<(u64, String)> {
    use sha2::Digest;
    use std::io::Read;
    let mut h = sha2::Sha256::new();
    let mut len = 0u64;
    let mut buf = vec![0u8; 1 << 16];
    let mut r = store.open_rel(rel).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        len += n as u64;
        h.update(&buf[..n]);
    }
    Ok((len, hex::encode(h.finalize())))
}

/// The latest time of day `at` (UTC) at or before `now`.
fn latest_at(at: NaiveTime, now: DateTime<Utc>) -> DateTime<Utc> {
    let today = Utc.from_utc_datetime(&now.date_naive().and_time(at));
    if today <= now { today } else { today - chrono::Duration::days(1) }
}

/// Whether a backup is due at `now` (`[backup] at` or `every_hours`), given when one last
/// succeeded (`<dir>/last-uploaded`). A stamp ahead of `now` (the clock went back) is no success,
/// so a clock that jumps can't stop the backups.
pub fn backup_due(c: &BackupConfig, last_success: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    let last = last_success.filter(|s| *s <= now);
    let Some(at) = c.at.as_deref().and_then(|s| parse_at(s).ok()) else {
        return last.is_none_or(|s| now - s >= chrono::Duration::hours(c.every_hours as i64));
    };
    last.is_none_or(|s| s < latest_at(at, now))
}

/// When the next backup is due: `now` when one is due now; otherwise the next time of day `at`
/// after the last one succeeded, or `every_hours` after it.
pub fn next_due(c: &BackupConfig, last_success: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    if backup_due(c, last_success, now) {
        return now;
    }
    if let Some(at) = c.at.as_deref().and_then(|s| parse_at(s).ok()) {
        return latest_at(at, now) + chrono::Duration::days(1);
    }
    (last_success.expect("not due without a success") + chrono::Duration::hours(c.every_hours as i64)).max(now)
}

/// mf serve's schedule: a backup is due at `[backup] at` each day (latest such time since the
/// last that succeeded), or every `every_hours` from it (`<dir>/last-uploaded`), checked every
/// few minutes.
pub fn spawn(root: Root, c: BackupConfig) {
    std::thread::spawn(move || {
        loop {
            if backup_due(&c, stamp_time(&c.dir.join(SUCCEEDED)), Utc::now()) {
                crate::serve_lock::as_leader(|| attempt(&root, &c));
            }
            std::thread::sleep(Duration::from_secs(300));
        }
    });
}

/// When one last succeeded: mf serve's schedule counts from it, and a failure tells the owner how
/// long nothing has.
const SUCCEEDED: &str = "last-uploaded";
/// When mf last told the owner a backup had failed (mf-5y9): a failure streak tells once, then
/// once a day.
const ALERTED: &str = "last-failure-notice";
/// How long a failure streak goes untold: a day, as a backup is meant to happen daily.
const TELL_AGAIN: Duration = Duration::from_secs(24 * 3600);

/// One due backup: makes it, stamps a success, and tells the owner when it fails (2026-12-09:
/// backups failed every few minutes for four days with only a line on mf's stderr).
///
/// The owner hears the first failure of a streak (the last backup that succeeded is older than the
/// last notice, or there is none), and then once a day while none succeeds; the run that ends a
/// told streak says it works again, as a red main's green run does.
pub fn attempt(root: &Root, c: &BackupConfig) {
    let (stamp, alert) = (c.dir.join(SUCCEEDED), c.dir.join(ALERTED));
    let last_success = stamp_time(&stamp);
    let alerted = stamp_time(&alert);
    match run_once(root, c) {
        Ok(done) => {
            eprintln!("mf backup: {done}");
            std::fs::write(&stamp, stamp_now()).ok();
            if alerted.is_some_and(|a| last_success.is_none_or(|s| s < a)) {
                let body = serde_json::json!({
                    "kind": "backup_ok", "backups": c.dir,
                    "last_success": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "said": done,
                });
                crate::wake::tell_owner(root, "backup_ok", body);
            }
            std::fs::remove_file(&alert).ok();
        }
        Err(e) => {
            eprintln!("mf backup: {e:#}");
            std::fs::create_dir_all(&c.dir).ok();
            if tell_failure(last_success, alerted, chrono::Utc::now()) {
                let body = serde_json::json!({
                    "kind": "backup_failed", "error": format!("{e:#}"), "backups": c.dir,
                    "last_success": last_success.map(|s| s.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                    "every_hours": c.every_hours,
                });
                if crate::wake::tell_owner(root, "backup_failed", body) {
                    std::fs::write(&alert, stamp_now()).ok();
                }
            }
        }
    }
}

/// Whether a failed attempt should tell the owner: the first failure since a backup last succeeded
/// (nothing has been said about this streak), and then once a day while none does.
fn tell_failure(last_success: Option<chrono::DateTime<chrono::Utc>>, alerted: Option<chrono::DateTime<chrono::Utc>>, now: chrono::DateTime<chrono::Utc>) -> bool {
    let Some(a) = alerted else { return true };
    if last_success.is_some_and(|s| s > a) {
        return true; // a backup worked after the last notice: this is a new streak's first failure
    }
    crate::clock::ahead(a, now) || now - a >= chrono::Duration::from_std(TELL_AGAIN).unwrap_or_default()
}

/// A stamp's time (RFC 3339), if it has one.
fn stamp_time(p: &Path) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(std::fs::read_to_string(p).ok()?.trim()).ok().map(|t| t.with_timezone(&chrono::Utc))
}

fn stamp_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    /// What tools_exe gives in tests (see it). Set by every test that runs a backup.
    pub(super) static TOOLS_EXE: Mutex<Option<PathBuf>> = Mutex::new(None);

    /// Just enough of S3 (path style) for a backup: list, put, get, delete. Signatures go unchecked.
    type FakeObjects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;
    type FakeFetched = Arc<Mutex<Vec<String>>>;

    /// The keys each fake store (by its url) has had put since it was made or last aged: their
    /// LastModified is now, every other object's is long ago (mf-92ie).
    static FRESH: Mutex<BTreeMap<String, std::collections::BTreeSet<String>>> = Mutex::new(BTreeMap::new());

    /// The keys each fake of `fake_s3_counted` (by its url) was sent a DELETE for.
    static DELETED: Mutex<BTreeMap<String, Vec<String>>> = Mutex::new(BTreeMap::new());

    fn last_modified(base: &str, key: &str) -> &'static str {
        let fresh = FRESH.lock().unwrap().get(base).is_some_and(|s| s.contains(key));
        if fresh { "2999-01-01T00:00:00.000Z" } else { "2020-01-01T00:00:00.000Z" }
    }

    /// Everything in the store at `endpoint` is now old (as after the grace has passed).
    fn age_everything(endpoint: &str) {
        FRESH.lock().unwrap().remove(endpoint);
    }

    fn fake_s3() -> (String, FakeObjects) {
        let (url, objects, _fetched) = fake_s3_counted();
        (url, objects)
    }

    /// A fake S3 like the one above whose PUT for keys containing `fail` returns 500.
    fn fake_s3_failing_put(fail: &str) -> (String, FakeObjects) {
        let fail = fail.to_string();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let objects: FakeObjects = Arc::default();
        let o = objects.clone();
        let base = url.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let url = req.url().to_string();
                let (path, query) = url.split_once('?').unwrap_or((&url, ""));
                let key = path.trim_start_matches('/').split_once('/').map(|(_, k)| crate::server::percent_decode(k)).unwrap_or_default();
                let mut m = o.lock().unwrap();
                let resp = match req.method() {
                    tiny_http::Method::Get if query.contains("list-type=2") => {
                        let prefix = query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).map(crate::server::percent_decode).unwrap_or_default();
                        let items: String = m.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| format!("<Contents><Key>{k}</Key><Size>{}</Size><LastModified>{}</LastModified></Contents>", v.len(), last_modified(&base, k))).collect();
                        tiny_http::Response::from_string(format!("<ListBucketResult><IsTruncated>false</IsTruncated>{items}</ListBucketResult>"))
                    }
                    tiny_http::Method::Get => match m.get(&key) {
                        Some(v) => tiny_http::Response::from_data(v.clone()).with_status_code(200),
                        None => tiny_http::Response::from_string("").with_status_code(404),
                    },
                    tiny_http::Method::Put => {
                        let mut b = vec![];
                        req.as_reader().read_to_end(&mut b).unwrap();
                        if key.contains(&fail) {
                            tiny_http::Response::from_string("injected failure").with_status_code(500)
                        } else {
                            FRESH.lock().unwrap().entry(base.clone()).or_default().insert(key.clone());
                            m.insert(key, b);
                            tiny_http::Response::from_string("")
                        }
                    }
                    tiny_http::Method::Delete => {
                        m.remove(&key);
                        tiny_http::Response::from_string("").with_status_code(204)
                    }
                    _ => tiny_http::Response::from_string("").with_status_code(400),
                };
                drop(m);
                let _ = req.respond(resp);
            }
        });
        (url, objects)
    }

    /// The fake S3 above, also recording every object key fetched by a GET (not list).
    fn fake_s3_counted() -> (String, FakeObjects, FakeFetched) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let objects: FakeObjects = Arc::default();
        let fetched: FakeFetched = Arc::default();
        let base = url.clone();
        let o = objects.clone();
        let f = fetched.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let url = req.url().to_string();
                let (path, query) = url.split_once('?').unwrap_or((&url, ""));
                let key = path.trim_start_matches('/').split_once('/').map(|(_, k)| crate::server::percent_decode(k)).unwrap_or_default();
                let mut m = o.lock().unwrap();
                let resp = match req.method() {
                    tiny_http::Method::Get if query.contains("list-type=2") => {
                        let prefix = query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).map(crate::server::percent_decode).unwrap_or_default();
                        let items: String = m.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| format!("<Contents><Key>{k}</Key><Size>{}</Size><LastModified>{}</LastModified></Contents>", v.len(), last_modified(&base, k))).collect();
                        tiny_http::Response::from_string(format!("<ListBucketResult><IsTruncated>false</IsTruncated>{items}</ListBucketResult>"))
                    }
                    tiny_http::Method::Get => {
                        f.lock().unwrap().push(key.clone());
                        match m.get(&key) {
                            Some(v) => tiny_http::Response::from_data(v.clone()).with_status_code(200),
                            None => tiny_http::Response::from_string("").with_status_code(404),
                        }
                    }
                    tiny_http::Method::Put => {
                        let mut b = vec![];
                        req.as_reader().read_to_end(&mut b).unwrap();
                        FRESH.lock().unwrap().entry(base.clone()).or_default().insert(key.clone());
                            m.insert(key, b);
                        tiny_http::Response::from_string("")
                    }
                    tiny_http::Method::Delete => {
                        DELETED.lock().unwrap().entry(base.clone()).or_default().push(key.clone());
                        m.remove(&key);
                        tiny_http::Response::from_string("").with_status_code(204)
                    }
                    _ => tiny_http::Response::from_string("").with_status_code(400),
                };
                drop(m);
                let _ = req.respond(resp);
            }
        });
        (url, objects, fetched)
    }

    /// Fake S3 answering requests in threads, delaying each GET so concurrent fetches overlap;
    /// returns (requests in flight, largest number in flight at once).
    fn fake_s3_concurrent(delay: std::time::Duration) -> (String, FakeObjects, Arc<Mutex<(usize, usize)>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let objects: FakeObjects = Arc::default();
        let state = Arc::new(Mutex::new((0usize, 0usize)));
        let base = url.clone();
        let o = objects.clone();
        let st = state.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let url = req.url().to_string();
                let (path, query_s) = url.split_once('?').unwrap_or((&url, ""));
                let key = path.trim_start_matches('/').split_once('/').map(|(_, k)| crate::server::percent_decode(k)).unwrap_or_default();
                let query = query_s.to_string();
                let o = o.clone();
                let st = st.clone();
                let base = base.clone();
                std::thread::spawn(move || {
                    let mut m = o.lock().unwrap();
                    let resp = match req.method() {
                        tiny_http::Method::Get if query.contains("list-type=2") => {
                            let prefix = query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).map(crate::server::percent_decode).unwrap_or_default();
                            let items: String = m.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| format!("<Contents><Key>{k}</Key><Size>{}</Size><LastModified>{}</LastModified></Contents>", v.len(), last_modified(&base, k))).collect();
                            tiny_http::Response::from_string(format!("<ListBucketResult><IsTruncated>false</IsTruncated>{items}</ListBucketResult>"))
                        }
                        tiny_http::Method::Get => {
                            drop(m);
                            {
                                let mut s = st.lock().unwrap();
                                s.0 += 1;
                                s.1 = s.1.max(s.0);
                            }
                            std::thread::sleep(delay);
                            let resp = match o.lock().unwrap().get(&key) {
                                Some(v) => tiny_http::Response::from_data(v.clone()).with_status_code(200),
                                None => tiny_http::Response::from_string("").with_status_code(404),
                            };
                            st.lock().unwrap().0 -= 1;
                            let _ = req.respond(resp);
                            return;
                        }
                        tiny_http::Method::Put => {
                            let mut b = vec![];
                            req.as_reader().read_to_end(&mut b).unwrap();
                            FRESH.lock().unwrap().entry(base.clone()).or_default().insert(key.clone());
                            m.insert(key.clone(), b);
                            tiny_http::Response::from_string("")
                        }
                        tiny_http::Method::Delete => {
                            m.remove(&key);
                            tiny_http::Response::from_string("").with_status_code(204)
                        }
                        _ => tiny_http::Response::from_string("").with_status_code(400),
                    };
                    drop(m);
                    let _ = req.respond(resp);
                });
            }
        });
        (url, objects, state)
    }

    /// One stand-in mf for every test that runs a backup (they run in parallel, and share it).
    fn stand_in_mf() -> PathBuf {
        let mut g = TOOLS_EXE.lock().unwrap();
        g.get_or_insert_with(|| {
            let d = tempfile::tempdir().unwrap().keep();
            std::fs::write(d.join("mf"), b"a stand-in mf").unwrap();
            d.join("mf")
        })
        .clone()
    }

    /// A test backup signing key and its public-key file, generated once per test directory.
    fn test_signing_key(d: &Path) -> (PathBuf, PathBuf) {
        let key = d.join("backup-signing-key.pem");
        let public = d.join("backup-signing.pub");
        if !key.exists() {
            let k = crate::release::keygen(&key).unwrap();
            std::fs::write(&public, public_key_pem(k.public_key().as_ref()).unwrap()).unwrap();
        }
        (key, public)
    }

    /// Nothing leaves the store on an unconfirmed time (clock.rs).
    fn trust_the_clock(root: &Root) {
        std::fs::write(&root.config, "[clock]\nurl = \"local\"\n").unwrap();
    }

    fn a_config(d: &Path, endpoint: String) -> BackupConfig {
        let script = d.join("backup.sh");
        std::fs::write(&script, "touch \"$MF_BACKUP_DIR/mf-backup-20261130T000000Z.tar.gz\"\n").unwrap();
        let secret = d.join("secret");
        std::fs::write(&secret, "s").unwrap();
        let (signing_key_file, signing_public_key_file) = test_signing_key(d);
        BackupConfig {
            every_hours: 1,
            at: None,
            script,
            dir: d.join("backups"),
            keep_local: 2,
            keep: 2,
            signing_key_file: Some(signing_key_file),
            signing_public_key_file: Some(signing_public_key_file),
            s3: S3Config { endpoint, bucket: "b".into(), region: "r".into(), prefix: "mf/".into(), access_key_id: "k".into(), secret_file: secret, ca_file: None },
        }
    }

    /// The test signing key's display id (the first 16 hex digits of its fingerprint).
    fn test_key_id(c: &BackupConfig) -> String {
        let text = std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap();
        parse_public_key(&text).unwrap().key_id
    }

    /// The test signing key's full --key-fingerprint: sha256 of its raw 32 bytes.
    fn test_key_fingerprint(c: &BackupConfig) -> String {
        let text = std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap();
        sha256_hex(&parse_public_key(&text).unwrap().raw)
    }

    /// An mf.toml whose `[wake]` names the owner mf tells of its own trouble, linked to a wicket
    /// principal: the gateway stand-in records what mf sends.
    fn an_owner(root: &Root) -> std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&root.config, format!("[wake]\ngateway = \"{url}\"\nowners = [\"alex\"]\n")).unwrap();
        let c = crate::store::open(&root.dir).unwrap();
        crate::store::identity_set(&c, "alex", crate::wake::WICKET, "spiffe://t/z/mf/a/alex").unwrap();
        got
    }

    /// Writes `hours_ago` into a stamp, as an attempt that long before would have.
    fn backdate(p: &Path, hours_ago: i64) {
        std::fs::write(p, (chrono::Utc::now() - chrono::Duration::hours(hours_ago)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap();
    }

    /// A config for the due rule's tests: `at` and `every_hours` as given.
    fn due_config(at: Option<&str>, every_hours: u64) -> BackupConfig {
        let d = std::env::temp_dir();
        BackupConfig {
            every_hours,
            at: at.map(str::to_string),
            script: d.join("unused.sh"),
            dir: d.join("unused-backups"),
            keep_local: 1,
            keep: 1,
            signing_key_file: None,
            signing_public_key_file: None,
            s3: S3Config { endpoint: "http://127.0.0.1:1".into(), bucket: "b".into(), region: "r".into(), prefix: "mf/".into(), access_key_id: "k".into(), secret_file: d.join("unused-secret"), ca_file: None },
        }
    }

    fn at_t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn a_daily_time_is_due_once_a_day_whenever_the_last_one_ran() {
        // mf-g6fs: a backup at 22:00 does not drift by its own length, and a missed day is made up
        // once, then the next is at 22:00 again.
        let c = due_config(Some("22:00"), 24);
        let (y_2310, t_2159, t_2200, t_2205) = (at_t("2026-12-26T23:10:00Z"), at_t("2026-12-27T21:59:59Z"), at_t("2026-12-27T22:00:00Z"), at_t("2026-12-27T22:05:00Z"));
        // No success at all: due whenever it is checked (after `at` has ever passed).
        assert!(backup_due(&c, None, t_2159));
        // Yesterday's 23:10 succeeded: no second one on the 27th until 22:00.
        assert!(!backup_due(&c, Some(y_2310), t_2159));
        assert!(backup_due(&c, Some(y_2310), t_2200), "just after the time: due");
        assert!(backup_due(&c, Some(y_2310), t_2205));
        // A success at exactly the time still counts for that day: not due again 22:10.
        assert!(!backup_due(&c, Some(t_2200), at_t("2026-12-27T22:10:00Z")));
        // It ran and succeeded at 22:05 on the 27th: not twice that day.
        assert!(!backup_due(&c, Some(t_2205), at_t("2026-12-27T22:10:00Z")));
        assert!(!backup_due(&c, Some(t_2205), at_t("2026-12-27T23:59:59Z")));
        assert!(!backup_due(&c, Some(t_2205), at_t("2026-12-28T21:59:59Z")));
        assert!(backup_due(&c, Some(t_2205), at_t("2026-12-28T22:00:00Z")));
        // A long backup that ended at 22:40 does not move the next one (yesterday's 22:00 is not
        // the slot any more): at 22:00 the next day, not 22:40.
        let long = at_t("2026-12-27T22:40:00Z");
        assert!(!backup_due(&c, Some(long), at_t("2026-12-28T21:59:00Z")));
        assert!(backup_due(&c, Some(long), at_t("2026-12-28T22:00:00Z")));
        assert_eq!(next_due(&c, Some(long), at_t("2026-12-28T09:00:00Z")), at_t("2026-12-28T22:00:00Z"));
        assert_eq!(next_due(&c, Some(at_t("2026-12-28T22:05:00Z")), at_t("2026-12-28T22:10:00Z")), at_t("2026-12-29T22:00:00Z"));
        // Down for days: due when it comes back, once; then 22:00 the same day if that passed.
        let old = at_t("2026-12-24T22:10:00Z");
        assert!(backup_due(&c, Some(old), at_t("2026-12-28T09:00:00Z")));
        assert!(!backup_due(&c, Some(at_t("2026-12-28T09:00:00Z")), at_t("2026-12-28T09:05:00Z")), "one make-up only");
        assert!(backup_due(&c, Some(at_t("2026-12-28T09:00:00Z")), at_t("2026-12-28T22:00:00Z")), "and 22:00 is still due");
        // Across midnight: 23:30 on the 27th succeeded; at 00:10 on the 28th it is not due again,
        // and the next one is 23:30 on the 28th.
        let late = due_config(Some("23:30"), 24);
        assert!(!backup_due(&late, Some(at_t("2026-12-27T23:30:10Z")), at_t("2026-12-28T00:10:00Z")));
        assert!(backup_due(&late, Some(at_t("2026-12-25T23:30:10Z")), at_t("2026-12-27T00:10:00Z")), "the 26th 23:30 was missed");
        assert_eq!(next_due(&late, Some(at_t("2026-12-25T23:30:10Z")), at_t("2026-12-27T00:10:00Z")), at_t("2026-12-27T00:10:00Z"));
        assert_eq!(next_due(&late, Some(at_t("2026-12-27T23:30:10Z")), at_t("2026-12-28T00:10:00Z")), at_t("2026-12-28T23:30:00Z"));
        assert_eq!(next_due(&late, Some(at_t("2026-12-26T23:30:10Z")), at_t("2026-12-27T23:31:00Z")), at_t("2026-12-27T23:31:00Z"), "the 27th 23:30 is due now");
        assert_eq!(next_due(&late, Some(at_t("2026-12-27T23:30:10Z")), at_t("2026-12-27T23:31:00Z")), at_t("2026-12-28T23:30:00Z"));
        // Midnight itself: at 00:00 a success from 23:50 yesterday is before today's slot.
        let midnight = due_config(Some("00:00"), 24);
        assert!(!backup_due(&midnight, Some(at_t("2026-12-27T00:00:05Z")), at_t("2026-12-27T23:59:59Z")));
        assert!(backup_due(&midnight, Some(at_t("2026-12-27T00:00:05Z")), at_t("2026-12-28T00:00:00Z")));
    }

    #[test]
    fn without_a_daily_time_the_schedule_is_every_hours_as_before_and_a_clock_jump_never_stops_it() {
        let c = due_config(None, 24);
        let now = at_t("2026-12-27T12:00:00Z");
        assert!(!backup_due(&c, Some(now - chrono::Duration::hours(23)), now));
        assert!(backup_due(&c, Some(now - chrono::Duration::hours(24)), now));
        assert!(backup_due(&c, None, now));
        assert_eq!(next_due(&c, Some(now - chrono::Duration::hours(3)), now), now + chrono::Duration::hours(21));
        let six = due_config(None, 6);
        assert!(!backup_due(&six, Some(now - chrono::Duration::hours(5)), now));
        assert!(backup_due(&six, Some(now - chrono::Duration::hours(6)), now));
        assert_eq!(next_due(&six, Some(now), now), now + chrono::Duration::hours(6));
        // A last-uploaded stamp ahead of now (the clock went back, or a stamp written before a
        // jump) is no success: due now, with or without `at`, rather than never.
        let ahead = now + chrono::Duration::days(400);
        assert!(backup_due(&c, Some(ahead), now), "every_hours: due when nothing has succeeded since now");
        assert!(backup_due(&due_config(Some("22:00"), 24), Some(ahead), now));
        assert_eq!(next_due(&c, Some(ahead), now), now);
    }

    #[test]
    fn the_deployed_mf_toml_sets_a_daily_backup_time() {
        // deploy/wicket/program/mf.toml: the live server backs up at 22:00 UTC, not 24h after the
        // last one ended (which pushed it later every day).
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        std::fs::write(&root.config, include_str!("../deploy/wicket/program/mf.toml")).unwrap();
        let c = BackupConfig::load(&root).unwrap().unwrap();
        assert_eq!((c.at.as_deref(), c.every_hours), (Some("22:00"), 24));
        assert!(crate::scrub::status(&root, &c).is_ok(), "the deployed [backup] loads in mf backup status");
    }

    #[test]
    fn a_bad_backup_time_is_refused_with_a_clear_message() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let write = |at: &str, every: u64| {
            std::fs::write(
                &root.config,
                format!(
                    "[backup]\nevery_hours = {every}\n{at}script = \"/x\"\ndir = \"/x\"\nkeep_local = 1\nkeep = 1\n[backup.s3]\nendpoint = \"https://s3.example\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"p/\"\naccess_key_id = \"k\"\nsecret_file = \"/s\"\n"
                ),
            )
            .unwrap();
        };
        write("at = \"22:00\"\n", 24);
        let c = BackupConfig::load(&root).unwrap().unwrap();
        assert_eq!(c.at.as_deref(), Some("22:00"));
        for bad in ["24:00", "22:60", "9:00", "22", "2200", "10pm", "22:00:00", " 22:00", "-1:00", ""] {
            write(&format!("at = \"{bad}\"\n"), 24);
            let e = format!("{:#}", BackupConfig::load(&root).unwrap_err());
            assert!(e.contains("[backup] at") && e.contains("not a time of day in UTC as HH:MM"), "{bad:?}: {e}");
        }
        write("at = \"25:00\"\n", 24);
        let e = format!("{:#}", BackupConfig::load(&root).unwrap_err());
        assert!(e.contains("[backup] at = \"25:00\"") && e.contains("not a time of day in UTC as HH:MM"), "{e}");
        // `at` with every_hours other than 24 makes no sense and is refused, not ignored.
        for every in ["1", "6", "12", "48"] {
            write("at = \"22:00\"\n", every.parse().unwrap());
            let e = format!("{:#}", BackupConfig::load(&root).unwrap_err());
            assert!(e.contains("every_hours beside it must be 24") && e.contains(every), "{e}");
        }
        // Without `at`, every_hours is any positive number as before.
        write("", 6);
        assert_eq!(BackupConfig::load(&root).unwrap().unwrap().every_hours, 6);
    }

    #[test]
    fn which_failures_are_told() {
        // mf-5y9: the first failure after a backup that worked, and then once a day while none
        // does; five minutes of retries are not five minutes of messages.
        let now = chrono::Utc::now();
        let at = |h: i64| Some(now - chrono::Duration::hours(h));
        assert!(tell_failure(None, None, now), "the first failure of all");
        assert!(tell_failure(at(2), None, now), "nothing said about this streak yet");
        assert!(!tell_failure(at(2), at(1), now), "said five minutes or an hour ago");
        assert!(tell_failure(at(2), at(25), now), "a day with none");
        assert!(!tell_failure(at(5), at(1), now), "said an hour ago, and nothing has worked since");
        assert!(tell_failure(at(1), at(3), now), "a backup worked after the last notice: a new streak's first failure");
        assert!(tell_failure(None, at(25), now), "never one, and a day since the notice");
    }

    #[test]
    fn a_backup_that_fails_tells_the_owner_and_then_once_a_day_until_one_works() {
        // mf-5y9 (2026-12-09): backups failed every five minutes for four days with only a line on
        // mf's stderr. The owner hears it where it can be woken, as a red main's watchers do.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let got = an_owner(&root);
        stand_in_mf();
        let (endpoint, _objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        std::fs::write(&c.script, "echo 'mf backup: No space left on device' >&2\nexit 1\n").unwrap();
        let alert = c.dir.join(ALERTED);
        assert_eq!(unfinished_run(&c).unwrap(), None, "no run yet");

        attempt(&root, &c);
        let failed = unfinished_run(&c).unwrap().expect("the failed run stays noted");
        assert!(!failed.running);
        // The same note while a run holds the lock is that run's.
        crate::store::with_file_lock(&c.dir.join(LOCK), || {
            assert_eq!(unfinished_run(&c)?, Some(BackupRun { running: true, ..failed.clone() }));
            Ok(())
        })
        .unwrap();
        let sent = crate::testfx::messages(&got, 1);
        assert_eq!(sent.len(), 1, "the first failure is told: {sent:?}");
        assert_eq!(sent[0]["to"], "spiffe://t/z/mf/a/alex");
        let body = &sent[0]["body"];
        assert_eq!((body["kind"].as_str(), body["last_success"].as_str()), (Some("backup_failed"), None), "{body}");
        assert!(body["error"].as_str().unwrap_or_default().contains("No space left on device"), "{body}");

        // The retry five minutes later, and the one after that: nothing has succeeded, and mf has
        // said so already.
        attempt(&root, &c);
        attempt(&root, &c);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(got.lock().unwrap().len(), 1, "no message a retry");

        // A day on, none has succeeded still: it says so again, naming the last one that did.
        let last = chrono::Utc::now() - chrono::Duration::days(2);
        std::fs::write(c.dir.join(SUCCEEDED), last.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap();
        backdate(&alert, 25);
        attempt(&root, &c);
        let sent = crate::testfx::messages(&got, 2);
        assert_eq!(sent.len(), 2, "a day with no backup is told again: {sent:?}");
        assert_eq!(sent[1]["body"]["kind"], "backup_failed");
        assert_eq!(sent[1]["body"]["last_success"], last.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));

        // One works again (the incident's 19:15): the owner hears that once, then nothing.
        std::fs::write(&c.script, "touch \"$MF_BACKUP_DIR/mf-backup-20261130T000000Z.tar.gz\"\n").unwrap();
        attempt(&root, &c);
        let sent = crate::testfx::messages(&got, 3);
        assert_eq!(sent.len(), 3, "a backup that works again ends the streak it told of: {sent:?}");
        assert_eq!(sent[2]["body"]["kind"], "backup_ok");
        assert!(!alert.exists(), "the notice is spent");
        assert_eq!(unfinished_run(&c).unwrap(), None, "a run that succeeds leaves no note");
        attempt(&root, &c);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(got.lock().unwrap().len(), 3, "and a working backup tells nobody");
    }

    #[test]
    fn a_backup_tells_nobody_when_mf_toml_names_no_owner() {
        // The message needs someone to carry it: without [wake] owners (or a linked identity for
        // them) mf only logs, as it did before mf-5y9.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (url, got) = crate::testfx::fake_gateway();
        std::fs::write(&root.config, format!("[wake]\ngateway = \"{url}\"\n")).unwrap();
        stand_in_mf();
        let (endpoint, _objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        std::fs::write(&c.script, "exit 1\n").unwrap();
        attempt(&root, &c);
        std::thread::sleep(Duration::from_millis(200));
        assert!(got.lock().unwrap().is_empty(), "nobody to tell: nothing sent");
        assert!(!c.dir.join(ALERTED).exists(), "and nothing to remember as told");
    }

    #[test]
    fn a_backup_removes_what_killed_runs_left_once_a_day_old_and_nothing_else() {
        // mf-8dka: a killed run removes nothing, so its bundles stayed on the data disk for good.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, _objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        stand_in_mf();
        std::fs::create_dir_all(&c.dir).unwrap();
        let day_ago = |p: &Path, hours: u64| {
            std::fs::File::open(p).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(hours * 3600)).unwrap();
        };
        let make = |name: &str, hours: u64| {
            let p = c.dir.join(name.trim_end_matches('/'));
            if name.ends_with('/') {
                std::fs::create_dir_all(p.join("inner")).unwrap();
                std::fs::write(p.join("inner/bundle"), "x").unwrap();
            } else {
                std::fs::write(&p, "x").unwrap();
            }
            day_ago(&p, hours);
            p
        };
        let gone = [".backup-a1B2c3/", ".next-refs-Ab12Cd/", ".backup-log-4242.zst", ".manifest-pkg-0f0f", ".upload-mf_RESTORE.md", "mf-backup-20260101T000000Z.tar.part", "mf-backup-20260101T000000Z.tar.zst.part", ".backup-state-4242", ".backup-logs-4242", ".backup-logs-status-4242"].map(|n| make(n, 25));
        let young = [".backup-Z9y8x7/", ".next-refs-new/", ".backup-log-4343.zst", ".manifest-pkg-new", ".upload-new", "mf-backup-20260102T000000Z.tar.part", ".backup-state-4343", ".backup-logs-4343", ".backup-logs-status-4343"].map(|n| make(n, 23));
        // What stays however old: the records, and names that only look like working files.
        let kept = [
            "mf-backup-20260101T000000Z.tar.zst", ".backup-state", ".backup-logs", ".backup-logs-gone", ".backup-logs-status", "last-uploaded", "last-failure-notice",
            ".backup-state-x", ".backup-logs-gone-4242", "other.part", ".backup-log-x.zst", ".backup-abc123", ".next-refs-file", ".upload-dir/", ".backup-abcdefg/", "other/",
        ]
        .map(|n| make(n, 1000));
        // A leftover links into the data root, as backup.sh's does: the link goes, not the target.
        let logs = d.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("run.log"), "x").unwrap();
        std::os::unix::fs::symlink(&logs, gone[0].join("logs")).unwrap();
        day_ago(&gone[0], 25);

        remove_leftovers(&c.dir);
        for p in &gone {
            assert!(!p.exists(), "removed: {}", p.display());
        }
        for p in young.iter().chain(&kept) {
            assert!(p.exists(), "kept: {}", p.display());
        }
        assert!(logs.join("run.log").exists());

        // And a run does it, holding the lock.
        let left = make(".backup-r4nD0m/", 25);
        run_once(&root, &c).unwrap();
        assert!(!left.exists());
    }

    #[test]
    fn a_backup_puts_the_restore_guide_restore_sh_and_mf_at_the_top_of_the_store() {
        // Alex, 2026-12-10: instructions hidden inside a tarball are hard to find when everything
        // else is gone. They go beside the backups, with the mf they need.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint.clone());
        stand_in_mf();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("restore guide and tools/mf uploaded"), "{said}");
        let o = objects.lock().unwrap().clone();
        let guide = String::from_utf8(o["mf/RESTORE.md"].clone()).unwrap();
        assert!(!guide.contains("{{"), "every placeholder filled: {guide}");
        assert!(guide.contains(&format!("S3='{endpoint}/b/mf/'")) && guide.contains("'aws:amz:r:s3'") && guide.contains("prefix = \"mf/\""), "{guide}");
        assert_eq!(o["mf/restore.sh"], include_bytes!("../deploy/restore.sh"));
        assert_eq!(o["mf/restore-beads.sh"], include_bytes!("../deploy/restore-beads.sh"));
        assert_eq!(o["mf/tools/mf"], b"a stand-in mf");
        use sha2::Digest;
        assert_eq!(String::from_utf8(o["mf/tools/mf.sha256"].clone()).unwrap(), format!("{}  mf\n", hex::encode(sha2::Sha256::digest(b"a stand-in mf"))), "as sha256sum -c reads it");
        assert!(!o.keys().any(|k| k.starts_with("mf/.") || k.contains(".upload-")), "no scratch file in the store: {:?}", o.keys());
    }

    #[test]
    fn a_backup_uploads_a_signed_manifest_of_every_file_with_matching_hashes() {
        // mf-9e8.1: each backup puts <name>.manifest beside its tarball, signed by the backup key;
        // the manifest lists the tarball, every package file in the store and the restore kit,
        // with sizes and sha256s that match the store, and verifies with the pinned public key.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        stand_in_mf();
        let pk_dir = root.dir.join("packages/proj/builds/v1");
        std::fs::create_dir_all(&pk_dir).unwrap();
        std::fs::write(pk_dir.join("pkg.tar"), b"a package's bytes").unwrap();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("manifest mf-backup-20261130T000000Z.tar.gz.manifest signed by "), "{said}");
        let o = objects.lock().unwrap().clone();
        let manifest_key = "mf/mf-backup-20261130T000000Z.tar.gz.manifest";
        let mtext = String::from_utf8(o[manifest_key].clone()).unwrap();
        let pk = parse_public_key(&std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap()).unwrap();
        let m = verify_manifest(&mtext, &pk).unwrap();
        assert_eq!((m.v, m.kind.as_str(), m.backup.as_str()), (1, "mf-backup-manifest", "mf-backup-20261130T000000Z.tar.gz"));
        // Exactly every file in the store except the manifest itself is listed, and hashes match.
        let mut listed: Vec<String> = m.files.iter().map(|f| f.key.clone()).collect();
        listed.sort();
        // The top-level copies of the restore kit are rewritten at every backup, so no manifest lists
        // them (mf-igcp); this backup's own copies under kits/ and tools/mf-<sha256> are listed.
        let rewritten = ["mf/RESTORE.md", "mf/restore.sh", "mf/restore-beads.sh", "mf/tools/mf", "mf/tools/mf.sha256"];
        let mut stored: Vec<String> = o.keys().filter(|k| k.as_str() != manifest_key && !rewritten.contains(&k.as_str())).cloned().collect();
        stored.sort();
        assert_eq!(listed, stored, "every file the backup and store hold, but the rewritten top-level kit, is listed");
        for r in rewritten {
            assert!(!listed.iter().any(|k| k == r), "{r} is rewritten at every backup and so is not in a manifest");
        }
        for f in &m.files {
            assert_eq!(o[&f.key].len() as u64, f.size, "{} size", f.key);
            assert_eq!(sha256_hex(&o[&f.key]), f.sha256, "{} sha256", f.key);
        }
        for want in [
            "mf/mf-backup-20261130T000000Z.tar.gz",
            "mf/packages/proj/builds/v1/pkg.tar",
            "mf/kits/mf-backup-20261130T000000Z.tar.gz/RESTORE.md",
            "mf/kits/mf-backup-20261130T000000Z.tar.gz/restore.sh",
            "mf/kits/mf-backup-20261130T000000Z.tar.gz/restore-beads.sh",
            "mf/kits/mf-backup-20261130T000000Z.tar.gz/mf.sha256",
            &format!("mf/tools/mf-{}", hex::encode(sha2::Sha256::digest(b"a stand-in mf"))),
        ] {
            assert!(listed.iter().any(|k| k == want), "{want} in {listed:?}");
        }
        // The committed public key parses, the guide names its fingerprint, and another key or a
        // changed payload does not verify.
        let pinned = pinned_public_key();
        assert_eq!(pinned.key_id.len(), 16);
        assert!(!PINNED_PUBLIC.contains("PRIVATE KEY"), "only the public half is committed");
        // The guide in the store names the key this installation signs with, and tells the reader
        // to give it to mf, which pins only its own.
        let guide = String::from_utf8(o["mf/RESTORE.md"].clone()).unwrap();
        let own = expected_public_key(&c).unwrap();
        let full = sha256_hex(&own.raw);
        assert!(guide.contains(&own.key_id), "RESTORE.md names the key's display id");
        assert!(guide.contains(&format!("sh restore.sh --key-fingerprint {full} ")), "{guide}");
        assert!(!guide.contains("{{"), "{guide}");
        let built_in = BackupConfig { signing_public_key_file: None, ..c.clone() };
        let guide = restore_guide(&built_in, "mf-backup-20261130T000000Z.tar.gz", "0123abcd", "").unwrap();
        assert!(guide.contains(&pinned.key_id) && guide.contains("sh restore.sh ~/restore/fetched/"), "{guide}");
        let other_dir = tempfile::tempdir().unwrap();
        let other = crate::release::keygen(&other_dir.path().join("k.pem")).unwrap();
        let (other_key, other_id) = crate::release::public(&other);
        let other_pk = PublicKey { key: other_key, key_id: other_id, raw: other.public_key().as_ref().to_vec() };
        let e = verify_manifest(&mtext, &other_pk).unwrap_err().to_string();
        assert!(e.contains("not the pinned key"), "{e}");
        let mut bad: serde_json::Value = serde_json::from_str(&mtext).unwrap();
        let mut payload = unb64(bad["payload"].as_str().unwrap()).unwrap();
        payload.push(b' ');
        bad["payload"] = serde_json::json!(b64(&payload));
        bad["sha256"] = serde_json::json!(sha256_hex(&payload));
        let e = verify_manifest(&bad.to_string(), &pk).unwrap_err().to_string();
        assert!(e.contains("signature"), "a changed payload fails the signature: {e}");
        let mut bad: serde_json::Value = serde_json::from_str(&mtext).unwrap();
        let sig = bad["sig"].as_str().unwrap().to_string();
        let mut bytes = unb64(&sig).unwrap();
        bytes[0] ^= 1;
        bad["sig"] = serde_json::json!(b64(&bytes));
        let e = verify_manifest(&bad.to_string(), &pk).unwrap_err().to_string();
        assert!(e.contains("signature"), "a changed signature fails: {e}");
    }

    #[test]
    fn a_backup_with_a_missing_or_wrong_signing_key_uploads_unsigned_and_fails_loudly() {
        // mf-9e8.1 review: the data matters more than the signature. A missing, unreadable or
        // wrong key still uploads the tarball, packages and restore kit, but writes no manifest
        // and returns a loud error naming the key problem.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let pkg = root.dir.join("packages/proj/builds/v1/pkg");
        std::fs::create_dir_all(pkg.parent().unwrap()).unwrap();
        std::fs::write(&pkg, b"a package").unwrap();
        let (endpoint, objects) = fake_s3();
        let mut c = a_config(d.path(), endpoint);
        stand_in_mf();
        let missing = d.path().join("not-there.pem");
        c.signing_key_file = Some(missing.clone());
        let e = format!("{:#}", run_once(&root, &c).unwrap_err());
        assert!(e.contains("signing_key_file") && e.contains("not-there.pem") && e.contains("no signed manifest"), "{e}");
        {
            let o = objects.lock().unwrap();
            assert!(o.contains_key("mf/mf-backup-20261130T000000Z.tar.gz"), "tarball still uploaded: {:?}", o.keys().collect::<Vec<_>>());
            assert!(o.contains_key("mf/packages/proj/builds/v1/pkg"), "packages still uploaded");
            assert!(o.contains_key("mf/RESTORE.md") && o.contains_key("mf/restore.sh") && o.contains_key("mf/restore-beads.sh"), "restore kit still uploaded");
            assert!(!o.keys().any(|k| k.ends_with(".manifest")), "no manifest without a key: {:?}", o.keys().collect::<Vec<_>>());
        }
        // A second key that isn't the pinned backup key: also unsigned and refused, naming both ids.
        let other_dir = tempfile::tempdir().unwrap();
        let other = crate::release::keygen(&other_dir.path().join("other.pem")).unwrap();
        c.signing_key_file = Some(other_dir.path().join("other.pem"));
        let e = format!("{:#}", run_once(&root, &c).unwrap_err());
        assert!(e.contains("pinned backup public key") && e.contains(&crate::release::public(&other).1) && e.contains("no signed manifest"), "{e}");
        assert!(!objects.lock().unwrap().keys().any(|k| k.ends_with(".manifest")), "still no manifest with the wrong key");
        // No signing_key_file at all is parsed as optional and is an unsigned failure, not a parse error.
        c.signing_key_file = None;
        let e = format!("{:#}", run_once(&root, &c).unwrap_err());
        assert!(e.contains("signing_key_file is not set") && e.contains("no signed manifest"), "{e}");
    }

    #[test]
    fn signing_key_problem_names_the_cause_for_config_check() {
        // mf-9e8.1 review: `mf config check` says when the config cannot sign a manifest.
        let d = tempfile::tempdir().unwrap();
        let mut c = a_config(d.path(), "http://127.0.0.1:1".into());
        assert!(signing_key_problem(&c).is_none());
        let missing = d.path().join("not-there.pem");
        c.signing_key_file = Some(missing.clone());
        let e = signing_key_problem(&c).unwrap();
        assert!(e.contains("signing_key_file") && e.contains("not-there.pem"), "{e}");
        c.signing_key_file = None;
        let e = signing_key_problem(&c).unwrap();
        assert!(e.contains("signing_key_file is not set"), "{e}");
        let other = crate::release::keygen(&d.path().join("other.pem")).unwrap();
        c.signing_key_file = Some(d.path().join("other.pem"));
        let e = signing_key_problem(&c).unwrap();
        assert!(e.contains("pinned backup public key") && e.contains(&crate::release::public(&other).1), "{e}");
    }

    #[test]
    fn a_second_backup_uses_cached_package_hashes_and_downloads_no_package_file() {
        // mf-9e8.1 review: a published file never changes; its size and sha256 are kept in mf.db
        // by store key when uploaded or first hashed, so a later backup neither re-hashes local
        // copies nor downloads packages from the store.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let pkg = root.dir.join("packages/proj/builds/v1/pkg");
        std::fs::create_dir_all(pkg.parent().unwrap()).unwrap();
        let body = b"a published package file's bytes".to_vec();
        std::fs::write(&pkg, &body).unwrap();
        let (endpoint, objects, fetched) = fake_s3_counted();
        let c = a_config(d.path(), endpoint);
        stand_in_mf();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("1 package file(s) uploaded"), "{said}");
        // The local copy is gone (a lost local copy, not a retired version): the store still has it.
        std::fs::remove_dir_all(root.dir.join("packages/proj")).unwrap();
        fetched.lock().unwrap().clear();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("0 package file(s) uploaded"), "{said}");
        let f = fetched.lock().unwrap().clone();
        assert!(!f.iter().any(|k| k.starts_with("mf/packages/")), "the second backup downloaded a package file: {f:?}");
        // Its manifest still lists the package with the right size and sha256 from the cache.
        let pk = parse_public_key(&std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap()).unwrap();
        let mtext = String::from_utf8(objects.lock().unwrap()["mf/mf-backup-20261130T000000Z.tar.gz.manifest"].clone()).unwrap();
        let m = verify_manifest(&mtext, &pk).unwrap();
        let entry = m.files.iter().find(|f| f.key == "mf/packages/proj/builds/v1/pkg").expect("package listed");
        assert_eq!((entry.size, entry.sha256.as_str()), (body.len() as u64, sha256_hex(&body).as_str()));
    }

    #[test]
    fn old_tarballs_and_their_manifests_are_removed_together() {
        // Pruning old tarballs takes each one's manifest, and manifest keys never count as tarballs.
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, objects) = fake_s3();
        let mut c = a_config(d.path(), endpoint);
        stand_in_mf();
        // Put two older tarballs (and signed full manifests) in the store directly; the new backup makes three.
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        for n in ["mf/mf-backup-20261128T000000Z.tar.gz", "mf/mf-backup-20261129T000000Z.tar.gz"] {
            let name = n.rsplit('/').next().unwrap();
            let body = b"old".to_vec();
            let f = ManifestFile { key: n.into(), size: body.len() as u64, sha256: sha256_hex(&body) };
            let m = Manifest {
                v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-11-28T00:00:00Z".into(), base: None, files: vec![f],
            };
            objects.lock().unwrap().insert(n.into(), body);
            objects.lock().unwrap().insert(format!("{n}.manifest"), sign_manifest(&key, &m).unwrap().into_bytes());
        }
        c.keep = 2;
        // mf-lal1: while the time isn't confirmed the backup is made and nothing leaves the store.
        let behind = crate::clock::tests::time_server(200, 27 * 86400, None);
        std::fs::write(&root.config, format!("[clock]\nurl = \"{behind}\"\n")).unwrap();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("no old backup or file removed") && said.contains("ahead of"), "{said}");
        let keys = objects.lock().unwrap().clone();
        for day in ["28", "29", "30"] {
            assert!(keys.contains_key(&format!("mf/mf-backup-202611{day}T000000Z.tar.gz")), "{:?}", keys.keys());
        }
        trust_the_clock(&root);
        std::fs::write(&c.script, "touch \"$MF_BACKUP_DIR/mf-backup-20261201T000000Z.tar.gz\"\n").unwrap();
        run_once(&root, &c).unwrap();
        let keys = objects.lock().unwrap().clone();
        assert!(!keys.contains_key("mf/mf-backup-20261128T000000Z.tar.gz") && !keys.contains_key("mf/mf-backup-20261128T000000Z.tar.gz.manifest"), "{:?}", keys.keys());
        assert!(!keys.contains_key("mf/mf-backup-20261129T000000Z.tar.gz") && !keys.contains_key("mf/mf-backup-20261129T000000Z.tar.gz.manifest"));
        assert!(keys.contains_key("mf/mf-backup-20261130T000000Z.tar.gz") && keys.contains_key("mf/mf-backup-20261130T000000Z.tar.gz.manifest"));
    }

    #[test]
    fn mf_goes_to_the_store_again_only_when_it_changed() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        std::fs::create_dir_all(&c.dir).unwrap();
        let s3 = Client::new(c.s3.clone()).unwrap();
        let exe = d.path().join("mf");
        std::fs::write(&exe, "v1").unwrap();
        assert_eq!(publish_restore_kit(&s3, &c, &exe, "mf-backup-20261130T000000Z.tar.gz", "").unwrap().said, "restore guide and tools/mf uploaded");
        // Changed in the store behind its back: an unchanged mf isn't uploaded again.
        objects.lock().unwrap().insert("mf/tools/mf".into(), b"left alone".to_vec());
        assert_eq!(publish_restore_kit(&s3, &c, &exe, "mf-backup-20261130T000000Z.tar.gz", "").unwrap().said, "restore guide uploaded, tools/mf unchanged");
        assert_eq!(objects.lock().unwrap()["mf/tools/mf"], b"left alone");
        std::fs::write(&exe, "v2").unwrap();
        assert_eq!(publish_restore_kit(&s3, &c, &exe, "mf-backup-20261130T000000Z.tar.gz", "").unwrap().said, "restore guide and tools/mf uploaded");
        assert_eq!(objects.lock().unwrap()["mf/tools/mf"], b"v2");
    }

    #[test]
    fn restore_notes_beside_the_config_are_optional_and_an_unreadable_one_is_told() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        let notes = root.config.with_file_name("restore-notes.md");
        let (facts, problem) = installation_facts(&root).unwrap();
        assert!(facts.contains("Config file") && problem.is_none(), "{facts} {problem:?}");
        std::fs::write(&root.config, "[history.r]\nfrontier_file = \"r.frontier\"\n[mirror]\nrepo = \"r\"\nurl = \"https://example.com/r.git\"\ncredential_file = \"/s/token\"\n").unwrap();
        let (facts, problem) = installation_facts(&root).unwrap();
        assert!(facts.contains("`r.frontier`") && facts.contains("`/s/token`") && problem.is_none(), "{facts} {problem:?}");
        std::fs::write(root.config.with_file_name("github.toml"), "[repos]\nr = \"example/r\"\n").unwrap();
        std::fs::write(root.config.with_file_name("release.toml"), "[release]\nkey_file = \"/s/k\"\nenvironment = \"ci-env\"\n").unwrap();
        let (facts, _) = installation_facts(&root).unwrap();
        assert!(facts.contains("`example/r`") && facts.contains("`ci-env`"), "{facts}");
        std::fs::write(&root.config, "not toml [").unwrap();
        let (_, problem) = installation_facts(&root).unwrap();
        assert!(problem.unwrap().contains("mf.toml"));
        std::fs::remove_file(&root.config).unwrap();
        std::fs::write(&notes, "Ask the ops team.\n").unwrap();
        let (facts, problem) = installation_facts(&root).unwrap();
        assert!(facts.contains("Ask the ops team.") && problem.is_none(), "{facts} {problem:?}");
        std::fs::remove_file(&notes).unwrap();
        std::fs::create_dir(&notes).unwrap();
        let (facts, problem) = installation_facts(&root).unwrap();
        assert!(facts.contains("Config file") && problem.unwrap().contains("restore-notes.md"), "{facts}");
    }

    #[test]
    fn every_mf_command_in_the_restore_guide_is_one_mf_takes() {
        // The guide is followed by someone with nothing else to go on: a flag renamed in mf must
        // fail here, not on the day of a restore.
        use clap::Parser;
        let guide = include_str!("../deploy/RESTORE.md");
        let mut n = 0;
        for line in guide.lines().map(str::trim) {
            let Some(rest) = line.strip_prefix("./mf ") else { continue };
            let rest = rest.replace("{{KEY_FLAG}}", " --key-fingerprint 00");
            let cmd = rest.split(['#', '|', '>', '&']).next().unwrap();
            let args: Vec<&str> = std::iter::once("mf").chain(cmd.split_whitespace()).collect();
            if let Err(e) = crate::Cli::try_parse_from(&args) {
                assert!(matches!(e.kind(), clap::error::ErrorKind::DisplayVersion), "{line}: {e}");
            }
            n += 1;
        }
        assert!(n >= 6, "the guide's mf commands were found: {n}");
    }

    #[test]
    fn the_restore_guides_fetch_config_fetches_the_newest_backup() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, _objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        stand_in_mf();
        run_once(&root, &c).unwrap();
        // fetch.toml as the guide has it, filled in as for this store, with the reader's $HOME and key.
        let guide = restore_guide(&c, "mf-backup-20261130T000000Z.tar.gz", "0123abcd", "").unwrap();
        let body = guide.split("cat > fetch.toml <<EOF\n").nth(1).unwrap().split("\nEOF\n").next().unwrap();
        let home = d.path().join("home");
        std::fs::create_dir_all(home.join("restore")).unwrap();
        std::fs::write(home.join("restore/s3.secret"), "s").unwrap();
        let toml = body.replace("$HOME", &home.to_string_lossy()).replace("<key ID>", "k");
        let fetch_root = Root { config: home.join("restore/fetch.toml"), ..Root::new(home.join("restore")) };
        std::fs::write(&fetch_root.config, toml).unwrap();
        let b = BackupConfig::load(&fetch_root).unwrap().expect("its [backup]");
        let id = test_key_id(&c);
        let fp = test_key_fingerprint(&c);
        // A test store's manifest is signed by its own key, not the committed pinned one; the
        // pinned fetch refuses it, and the fingerprint given on the command line accepts it.
        let said = format!("{:#}", fetch(&b, None, &home.join("restore/fetched"), None, false, None, None).unwrap_err());
        assert!(said.contains("not the pinned key") && said.contains(&id), "{said}");
        let said = format!("{:#}", fetch(&b, None, &home.join("restore/fetched"), Some(&id), false, None, None).unwrap_err());
        assert!(said.contains("full 64 hex digits"), "a 16-hex display id is not a trust anchor: {said}");
        let said = fetch(&b, None, &home.join("restore/fetched"), Some(&fp), false, None, None).unwrap();
        assert!(home.join("restore/fetched/mf-backup-20261130T000000Z.tar.gz").is_file(), "{said}");
        assert!(home.join("restore/fetched/mf-backup-20261130T000000Z.tar.gz.manifest").is_file(), "{said}");
    }

    #[test]
    fn a_backup_uploads_package_files_through_the_store() {
        use crate::package_store::CountingStore;
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        let store_root = d.path().join("store");
        let dir = store_root.join("packages/proj/builds/v1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mf"), b"from the store").unwrap();
        let store = CountingStore::new(&store_root);
        let said = run_once_using(&root, &c, &store).unwrap();
        assert!(said.contains("1 package file(s) uploaded"), "{said}");
        assert_eq!(objects.lock().unwrap()["mf/packages/proj/builds/v1/mf"], b"from the store");
        assert!(!root.dir.join("packages").exists(), "the root's own packages/ was never touched: {:?}", store.calls());
        let calls = store.calls();
        assert!(calls.iter().any(|c| c == "files") && calls.iter().filter(|c| *c == "open_rel").count() >= 2, "{calls:?}");
    }

    #[test]
    fn a_backup_removes_from_the_store_only_the_files_of_versions_that_went() {
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        trust_the_clock(&root);
        let pk = root.dir.join("packages/proj/builds");
        for v in ["v1", "v2"] {
            std::fs::create_dir_all(pk.join(v)).unwrap();
            std::fs::write(pk.join(v).join("mf"), v).unwrap();
        }
        let script = d.path().join("backup.sh");
        std::fs::write(&script, "touch \"$MF_BACKUP_DIR/mf-backup-20261130T000000Z.tar.gz\"\n").unwrap();
        let secret = d.path().join("secret");
        std::fs::write(&secret, "s").unwrap();
        let (endpoint, objects) = fake_s3();
        let (signing_key_file, signing_public_key_file) = test_signing_key(d.path());
        let c = BackupConfig {
            every_hours: 1,
            at: None,
            script,
            dir: d.path().join("backups"),
            keep_local: 2,
            keep: 2,
            signing_key_file: Some(signing_key_file),
            signing_public_key_file: Some(signing_public_key_file),
            s3: S3Config { endpoint, bucket: "b".into(), region: "r".into(), prefix: "mf/".into(), access_key_id: "k".into(), secret_file: secret, ca_file: None },
        };
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("2 package file(s) uploaded, 0 removed"), "{said}");
        // v1 goes (expired or deleted); a file the data root merely lacks stays in the store.
        std::fs::remove_dir_all(pk.join("v1")).unwrap();
        std::fs::remove_dir_all(pk.join("v2")).unwrap();
        crate::store::gone_add(&crate::store::open(&root.dir).unwrap(), &["proj/builds/v1/mf".into()]).unwrap();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("0 package file(s) uploaded, 1 removed"), "{said}");
        let keys: Vec<String> = objects.lock().unwrap().keys().filter(|k| k.starts_with("mf/packages/")).cloned().collect();
        assert_eq!(keys, ["mf/packages/proj/builds/v2/mf"]);
        assert!(crate::store::gone(&crate::store::open(&root.dir).unwrap()).unwrap().is_empty());
        // Published again under the same name, it's uploaded afresh, not left stale.
        std::fs::create_dir_all(pk.join("v2")).unwrap();
        std::fs::write(pk.join("v2/mf"), "v2 again").unwrap();
        crate::store::gone_add(&crate::store::open(&root.dir).unwrap(), &["proj/builds/v2/mf".into()]).unwrap();
        run_once(&root, &c).unwrap();
        assert_eq!(objects.lock().unwrap()["mf/packages/proj/builds/v2/mf"], b"v2 again");
    }

    /// A config whose backups are named by the first line of `name` in its dir, so a test makes several.
    fn a_config_naming(d: &Path, endpoint: String) -> (BackupConfig, PathBuf) {
        let mut c = a_config(d, endpoint);
        let name = d.join("next-name");
        std::fs::write(&c.script, format!("touch \"$MF_BACKUP_DIR/$(cat {})\"\n", name.display())).unwrap();
        c.keep = 2;
        (c, name)
    }

    #[test]
    fn an_older_backup_is_fetchable_after_later_ones_rewrote_the_kit_and_expired_a_package() {
        // mf-igcp: each run overwrote RESTORE.md and tools/mf and deleted expired packages, but every
        // manifest hashed them, so `fetch --name <older>` failed its verification.
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        trust_the_clock(&root);
        let pk = root.dir.join("packages/proj/builds");
        for v in ["v1", "v2"] {
            std::fs::create_dir_all(pk.join(v)).unwrap();
            std::fs::write(pk.join(v).join("mf"), v).unwrap();
        }
        let (endpoint, objects) = fake_s3();
        let (c, name) = a_config_naming(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let (first, second, third) = ("mf-backup-20261128T000000Z.tar.gz", "mf-backup-20261129T000000Z.tar.gz", "mf-backup-20261130T000000Z.tar.gz");
        std::fs::write(&name, first).unwrap();
        run_once(&root, &c).unwrap();
        // v1 expires; the second backup rewrites the top-level kit (its guide names the new backup).
        std::fs::remove_dir_all(pk.join("v1")).unwrap();
        crate::store::gone_add(&crate::store::open(&root.dir).unwrap(), &["proj/builds/v1/mf".into()]).unwrap();
        std::fs::write(&name, second).unwrap();
        run_once(&root, &c).unwrap();
        let top = String::from_utf8(objects.lock().unwrap()["mf/RESTORE.md"].clone()).unwrap();
        assert!(top.contains(second), "the top-level guide is the newest backup's");
        assert!(objects.lock().unwrap().contains_key("mf/packages/proj/builds/v1/mf"), "an older kept backup still lists v1, so it stays");
        // The older backup fetches and verifies, with its own kit and the v1 it lists.
        let older = d.path().join("older");
        let said = fetch(&c, Some(first), &older, Some(&fp), false, None, None).unwrap();
        assert!(said.contains("2 package file(s)"), "{said}");
        let guide = std::fs::read_to_string(older.join(format!("kits/{first}/RESTORE.md"))).unwrap();
        assert!(guide.contains(first) && !guide.contains(second), "its own guide, as it was written");
        assert!(older.join("packages/proj/builds/v1/mf").is_file());
        // The newest does too, and does not list the expired v1.
        let newer = d.path().join("newer");
        let said = fetch(&c, Some(second), &newer, Some(&fp), false, None, None).unwrap();
        assert!(said.contains("1 package file(s)"), "{said}");
        assert!(!newer.join("packages/proj/builds/v1/mf").exists());
        // A third backup prunes the first (keep 2); v1 leaves the store with it, and its kit goes.
        std::fs::write(&name, third).unwrap();
        run_once(&root, &c).unwrap();
        let o = objects.lock().unwrap().clone();
        assert!(!o.contains_key("mf/packages/proj/builds/v1/mf"), "nothing lists v1 any more: {:?}", o.keys());
        assert!(!o.keys().any(|k| k.contains(&format!("kits/{first}/")) || k.starts_with(&format!("mf/{first}"))), "the pruned backup's kit is gone: {:?}", o.keys());
        assert!(crate::store::gone(&crate::store::open(&root.dir).unwrap()).unwrap().is_empty());
        fetch(&c, Some(second), &d.path().join("second-again"), Some(&fp), false, None, None).unwrap();
        fetch(&c, Some(third), &d.path().join("third"), Some(&fp), false, None, None).unwrap();
    }

    #[test]
    fn a_backup_that_fails_leaves_the_previous_one_fetchable() {
        // mf-igcp: a run that uploaded its kit but wrote no manifest (here: no signing key) must not
        // break the backup before it.
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let pk = root.dir.join("packages/proj/builds/v1");
        std::fs::create_dir_all(&pk).unwrap();
        std::fs::write(pk.join("mf"), "v1").unwrap();
        let (endpoint, objects) = fake_s3();
        let (c, name) = a_config_naming(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let first = "mf-backup-20261128T000000Z.tar.gz";
        std::fs::write(&name, first).unwrap();
        run_once(&root, &c).unwrap();
        // The next run's package expires, and the run fails after uploading its kit and tarball.
        std::fs::remove_dir_all(&pk).unwrap();
        crate::store::gone_add(&crate::store::open(&root.dir).unwrap(), &["proj/builds/v1/mf".into()]).unwrap();
        std::fs::write(&name, "mf-backup-20261129T000000Z.tar.gz").unwrap();
        let mut broken = c.clone();
        broken.signing_key_file = Some(d.path().join("no-such-key.pem"));
        assert!(run_once(&root, &broken).is_err(), "no signed manifest was written");
        assert!(objects.lock().unwrap().contains_key("mf/packages/proj/builds/v1/mf"), "a failed run deletes nothing");
        let into = d.path().join("fetched");
        let said = fetch(&c, Some(first), &into, Some(&fp), false, None, None).unwrap();
        assert!(said.contains("1 package file(s)"), "{said}");
        assert!(into.join(format!("kits/{first}/restore.sh")).is_file());
    }

    #[test]
    fn the_next_successful_backup_removes_the_kit_a_failed_run_left_and_keeps_every_listed_object() {
        // mf-92ie: a run that fails before its signed manifest leaves kits/<backup>/ and maybe a
        // tools/mf-<sha256>, which no manifest lists and nothing pruned.
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        trust_the_clock(&root);
        let (endpoint, objects) = fake_s3();
        let (mut c, name) = a_config_naming(d.path(), endpoint);
        // No tarball pruning here: a manifestless tarball in the keep window is mf-chcz's.
        c.keep = 10;
        let fp = test_key_fingerprint(&c);
        let (first, failed, third) = ("mf-backup-20261128T000000Z.tar.gz", "mf-backup-20261129T000000Z.tar.gz", "mf-backup-20261130T000000Z.tar.gz");
        std::fs::write(&name, first).unwrap();
        run_once(&root, &c).unwrap();
        std::fs::write(&name, failed).unwrap();
        let mut broken = c.clone();
        broken.signing_key_file = Some(d.path().join("no-such-key.pem"));
        assert!(run_once(&root, &broken).is_err());
        {
            let o = objects.lock().unwrap();
            assert!(o.keys().any(|k| k.starts_with(&format!("mf/kits/{failed}/"))), "the failed run left its kit: {:?}", o.keys());
            // And a binary no manifest lists.
            drop(o);
            objects.lock().unwrap().insert("mf/tools/mf-deadbeef".into(), b"orphan".to_vec());
        }
        // Within the grace the failed run's kit might be a run still going: a complete run leaves it.
        std::fs::write(&name, third).unwrap();
        run_once(&root, &c).unwrap();
        assert!(objects.lock().unwrap().keys().any(|k| k.starts_with(&format!("mf/kits/{failed}/"))), "a fresh manifestless kit stays (a run may still be going)");
        // Past the grace, the next complete run takes it.
        age_everything(&c.s3.endpoint);
        let fourth = "mf-backup-20261201T000000Z.tar.gz";
        std::fs::write(&name, fourth).unwrap();
        run_once(&root, &c).unwrap();
        let o = objects.lock().unwrap().clone();
        assert!(!o.keys().any(|k| k.starts_with(&format!("mf/kits/{failed}/"))), "the orphan kit is gone: {:?}", o.keys());
        assert!(!o.contains_key("mf/tools/mf-deadbeef"), "the orphan binary is gone");
        for b in [first, third, fourth] {
            assert!(o.keys().any(|k| k.starts_with(&format!("mf/kits/{b}/"))), "{b}'s kit stays");
        }
        fetch(&c, Some(first), &d.path().join("a"), Some(&fp), false, None, None).unwrap();
        fetch(&c, Some(fourth), &d.path().join("b"), Some(&fp), false, None, None).unwrap();
    }

    #[test]
    fn a_failed_runs_tarball_is_pruned_and_the_next_runs_succeed() {
        // mf-chcz: a failed run leaves its tarball with no manifest. It counted as a kept backup, so
        // pruning aborted every later run. Now the next successful run removes it.
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        trust_the_clock(&root);
        let (endpoint, objects) = fake_s3();
        let (c, name) = a_config_naming(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let names = ["mf-backup-20261128T000000Z.tar.gz", "mf-backup-20261129T000000Z.tar.gz", "mf-backup-20261130T000000Z.tar.gz", "mf-backup-20261201T000000Z.tar.gz"];
        std::fs::write(&name, names[0]).unwrap();
        run_once(&root, &c).unwrap();
        std::fs::write(&name, names[1]).unwrap();
        let mut broken = c.clone();
        broken.signing_key_file = Some(d.path().join("no-such-key.pem"));
        assert!(run_once(&root, &broken).is_err());
        assert!(objects.lock().unwrap().contains_key(&format!("mf/{}", names[1])), "the failed run left its tarball");
        for n in &names[2..] {
            std::fs::write(&name, n).unwrap();
            run_once(&root, &c).unwrap_or_else(|e| panic!("{n}: {e:#}"));
        }
        // Fresh, it might be a run still going (it signs last): the runs succeed and leave it.
        assert!(objects.lock().unwrap().contains_key(&format!("mf/{}", names[1])), "a fresh manifestless tarball stays");
        // Past the grace the next complete run removes it, with its kit.
        age_everything(&c.s3.endpoint);
        std::fs::write(&name, "mf-backup-20261202T000000Z.tar.gz").unwrap();
        run_once(&root, &c).unwrap();
        let o = objects.lock().unwrap().clone();
        assert!(!o.contains_key(&format!("mf/{}", names[1])), "the orphan tarball is gone");
        assert!(!o.keys().any(|k| k.starts_with(&format!("mf/kits/{}/", names[1]))), "and its kit");
        let names = ["", "", names[3], "mf-backup-20261202T000000Z.tar.gz"];
        for n in &names[2..] {
            assert!(o.contains_key(&format!("mf/{n}.manifest")));
            fetch(&c, Some(n), &d.path().join(format!("f-{n}")), Some(&fp), false, None, None).unwrap();
        }
    }

    #[test]
    fn a_manifest_that_cannot_be_read_leaves_an_orphan_kit_in_place() {
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let (endpoint, objects) = fake_s3();
        let (c, name) = a_config_naming(d.path(), endpoint);
        std::fs::write(&name, "mf-backup-20261128T000000Z.tar.gz").unwrap();
        run_once(&root, &c).unwrap();
        objects.lock().unwrap().insert("mf/kits/mf-backup-20261127T000000Z.tar.gz/restore.sh".into(), b"orphan".to_vec());
        // The kept backup's manifest is damaged: nothing is judged unlisted.
        objects.lock().unwrap().insert("mf/mf-backup-20261128T000000Z.tar.gz.manifest".into(), b"not a manifest".to_vec());
        age_everything(&c.s3.endpoint);
        std::fs::write(&name, "mf-backup-20261130T000000Z.tar.gz").unwrap();
        let _ = run_once(&root, &c);
        assert!(objects.lock().unwrap().contains_key("mf/kits/mf-backup-20261127T000000Z.tar.gz/restore.sh"), "nothing is deleted when a manifest can't be verified");
    }

    #[test]
    fn an_mf_binary_stays_in_the_store_while_a_kept_backup_lists_it() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        let s3 = Client::shared(c.s3.clone()).unwrap();
        std::fs::create_dir_all(&c.dir).unwrap();
        let (v1, v2) = (d.path().join("v1"), d.path().join("v2"));
        std::fs::write(&v1, b"first mf").unwrap();
        std::fs::write(&v2, b"second mf").unwrap();
        publish_restore_kit(&s3, &c, &v1, "mf-backup-20261129T000000Z.tar.gz", "").unwrap();
        publish_restore_kit(&s3, &c, &v2, "mf-backup-20261130T000000Z.tar.gz", "").unwrap();
        let o = objects.lock().unwrap().clone();
        let h = |b: &[u8]| format!("mf/tools/mf-{}", hex::encode(sha2::Sha256::digest(b)));
        assert_eq!(o[&h(b"first mf")], b"first mf");
        assert_eq!(o[&h(b"second mf")], b"second mf");
        assert_eq!(o["mf/tools/mf"], b"second mf", "the top-level copy is the newest");
    }

    /// A stand-in mf for deploy/backup.sh: `db snapshot --root ROOT DEST` is a copy of mf.db, and
    /// the hooks a restore installs are not used (these tests never push).
    fn stand_in_mf_exe(d: &Path) -> PathBuf {
        let p = d.join("stand-in-mf");
        std::fs::write(&p, "#!/bin/sh\n# db snapshot --root ROOT DEST: what mf db snapshot writes\n[ \"$1\" = db ] && cp \"$4/mf.db\" \"$5\"\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// mf-boww: a relative data root (`mf backup now --root x`) used to leave the tarball's links
    /// into it dangling, and an unset MF failed only after every bundle was made.
    #[test]
    fn backup_sh_takes_a_relative_data_root_and_refuses_at_once_without_mf() {
        let f = crate::testfx::fx();
        let root = &f.forge.root.dir;
        std::fs::write(root.join("mf.toml"), "[serve]\nlisten = \"127.0.0.1:0\"\n").unwrap();
        let bin = stand_in_mf_exe(f.d.path());
        let backups = f.d.path().join("backups");
        let run = |mf: &Path| {
            Command::new("sh")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
                .current_dir(root.parent().unwrap())
                .env("MF_ROOT", root.file_name().unwrap())
                .env("MF", mf)
                .env("MF_BACKUP_DIR", &backups)
                .env("MF_BACKUP_FORMAT", "gzip")
                .env_remove("MF_BACKUP_DEST")
                .output()
                .unwrap()
        };
        assert!(root.join("mf.db").exists());
        let out = run(Path::new(""));
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("set MF to the mf binary"), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!backups.exists(), "it refused before doing any work");
        let out = run(&bin);
        assert!(out.status.success(), "backup.sh: {}", String::from_utf8_lossy(&out.stderr));
        let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
        let names = String::from_utf8(Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
        for want in ["/mf.toml", "/mf.db", "/repos/r.bundle"] {
            assert!(names.lines().any(|n| n.ends_with(want)), "{want} is in it: {names}");
        }
    }

    #[test]
    fn a_backup_reads_the_logs_and_the_small_files_where_they_are_instead_of_copying_them() {
        // mf-2xh (2026-12-09): every bundle, and all 426 MB of CI logs, were copied beside the
        // tarball before it was made, only to be read straight back into it. The logs and the small
        // files go in by the path they have (tar follows a link to them), so a backup copies
        // nothing but what mf has to make: the bundles, and mf.db's consistent copy.
        let f = crate::testfx::fx();
        std::fs::write(f.forge.root.dir.join("mf.toml"), "[serve]\nlisten = \"127.0.0.1:0\"\n").unwrap();
        let log = f.forge.root.dir.join("logs/r/7-ci-test");
        std::fs::create_dir_all(&log).unwrap();
        std::fs::write(log.join("log"), "the job's log\n").unwrap();
        let beads = f.forge.root.dir.join("beads");
        std::fs::create_dir_all(&beads).unwrap();
        std::fs::write(beads.join("r.sql.gz"), "a Beads dump\n").unwrap();
        let bin = stand_in_mf_exe(f.d.path());
        // A `cp` that refuses: the backup before this one copied the logs and the small files with
        // it, and must fail here.
        let shim = f.d.path().join("shim");
        std::fs::create_dir_all(&shim).unwrap();
        std::fs::write(shim.join("cp"), "#!/bin/sh\necho \"backup.sh copied $*\" >&2\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(shim.join("cp"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", shim.display(), std::env::var("PATH").unwrap_or_default());
        let backups = f.d.path().join("backups");
        let out = Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
            .env("PATH", path)
            .env("MF_ROOT", &f.forge.root.dir)
            .env("MF", &bin)
            .env("MF_BACKUP_DIR", &backups)
            .env("MF_BACKUP_FORMAT", "gzip")
            .env_remove("MF_BACKUP_DEST")
            .output()
            .unwrap();
        assert!(out.status.success(), "backup.sh: {}", String::from_utf8_lossy(&out.stderr));
        let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
        let names = String::from_utf8(Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
        assert!(names.lines().any(|n| n.ends_with("/logs/r/7-ci-test/log")), "the logs are in it, by the path they have: {names}");
        assert!(names.lines().any(|n| n.ends_with("/mf.toml")), "{names}");
        assert!(names.lines().any(|n| n.ends_with("/repos/r.bundle")), "{names}");
        assert!(names.lines().any(|n| n.ends_with("/beads/r.sql.gz")), "the Beads dumps are in it: {names}");
        // And nothing is left beside the tarball: the working directory goes, the links with it.
        let left: Vec<String> = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert_eq!(left.len(), 1, "only the tarball stays: {left:?}");
        // What it holds is the file itself, not a link to it (a restore has nothing to follow).
        let types = String::from_utf8(Command::new("tar").arg("tzvf").arg(&tarball).output().unwrap().stdout).unwrap();
        assert!(types.lines().any(|l| l.starts_with('-') && l.ends_with("/logs/r/7-ci-test/log")), "a plain file: {types}");
        assert!(types.lines().any(|l| l.starts_with('-') && l.ends_with("/beads/r.sql.gz")), "a plain file: {types}");
    }

    #[test]
    fn a_backup_takes_mf_db_with_its_lfs_records_and_not_the_lfs_store_or_cache() {
        // mf-1l2.5: the LFS store is canonical and the cache is a cache, so a tarball holds
        // neither; what it must hold is mf.db's record of which repo holds which oid. backup.sh
        // names its items, so a later change must not sweep MF_ROOT/lfs in.
        let f = crate::testfx::fx();
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let oid = "ab".repeat(32);
        crate::store::lfs_record(&c, "r", &oid, 42, "2026-12-01T00:00:00Z").unwrap();
        drop(c);
        // Files where the store's copy and the cache's would be, if a backup swept the root in.
        let cache = f.forge.root.dir.join("lfs/cache").join(&oid[..2]).join(&oid[2..4]);
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join(&oid), b"a cached object, not a backup's").unwrap();
        let bin = stand_in_mf_exe(f.d.path());
        let backups = f.d.path().join("backups");
        let out = Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
            .env("MF_ROOT", &f.forge.root.dir)
            .env("MF", &bin)
            .env("MF_BACKUP_DIR", &backups)
            .env("MF_BACKUP_FORMAT", "gzip")
            .env_remove("MF_BACKUP_DEST")
            .output()
            .unwrap();
        assert!(out.status.success(), "backup.sh: {}", String::from_utf8_lossy(&out.stderr));
        let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
        let names = String::from_utf8(Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
        assert!(names.lines().any(|n| n.ends_with("/repos/r.bundle")), "{names}");
        assert!(names.lines().any(|n| n.ends_with("/mf.db")), "the LFS records go with mf.db: {names}");
        assert!(!names.lines().any(|n| n.contains("/lfs")), "neither the store nor the cache is in it: {names}");
        // And the record really is in the mf.db the tarball holds.
        let untarred = f.d.path().join("untarred");
        std::fs::create_dir_all(&untarred).unwrap();
        assert!(Command::new("tar").arg("xzf").arg(&tarball).arg("-C").arg(&untarred).status().unwrap().success());
        let dir = std::fs::read_dir(&untarred).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).expect("the backup's directory");
        let c = crate::store::open(&dir).unwrap();
        assert_eq!(crate::store::lfs_held(&c, "r", &oid).unwrap(), Some(42), "the oid's record is in the tarball's mf.db");
    }

    #[test]
    fn fetch_and_verify_refuse_a_tampered_manifest_tarball_package_or_restore_script() {
        // mf-9e8.2: fetch checks the signed manifest and every file against it; a changed file
        // anywhere (in the store or after fetch) is refused, naming what failed.
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let pkg = root.dir.join("packages/proj/builds/v1/mf");
        std::fs::create_dir_all(pkg.parent().unwrap()).unwrap();
        std::fs::write(&pkg, "a build").unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("1 package file(s) uploaded"), "{said}");
        let id = test_key_id(&c);
        let fp = test_key_fingerprint(&c);
        let good = objects.lock().unwrap().clone();
        let tarball_key = "mf/mf-backup-20261130T000000Z.tar.gz".to_string();
        let manifest_key = format!("{tarball_key}.manifest");
        let pkg_key = "mf/packages/proj/builds/v1/mf".to_string();

        // No fingerprint: the test key isn't the committed pinned key, and nothing but its
        // manifest is downloaded before the signature is checked.
        let into = d.path().join("pinned");
        let e = format!("{:#}", fetch(&c, None, &into, None, false, None, None).unwrap_err());
        assert!(e.contains("not the pinned key") && e.contains(&id), "{e}");
        assert!(!into.join("mf-backup-20261130T000000Z.tar.gz").exists(), "no tarball before the signature verifies");

        // With its fingerprint: everything downloads, verifies, and verify_files checks it again.
        let into = d.path().join("good");
        let said = fetch(&c, None, &into, Some(&fp), false, None, None).unwrap();
        assert!(said.contains("manifest verified with key") && said.contains("1 package file(s)"), "{said}");
        let kit = "kits/mf-backup-20261130T000000Z.tar.gz/";
        let mf_sha = hex::encode(sha2::Sha256::digest(b"a stand-in mf"));
        for rel in ["mf-backup-20261130T000000Z.tar.gz", "mf-backup-20261130T000000Z.tar.gz.manifest", "packages/proj/builds/v1/mf", &format!("{kit}RESTORE.md"), &format!("{kit}restore.sh"), &format!("{kit}restore-beads.sh"), &format!("{kit}mf.sha256"), &format!("tools/mf-{mf_sha}")] {
            assert!(into.join(rel).is_file(), "fetched {rel}: {said}");
        }
        let manifest = into.join("mf-backup-20261130T000000Z.tar.gz.manifest");
        let said = verify_files(&manifest, &into, Some(&fp), Some("mf-backup-20261130T000000Z.tar.gz")).unwrap();
        assert!(said.contains("manifest verified with key") && said.contains("7 file(s)"), "{said}");
        let e = format!("{:#}", verify_files(&manifest, &into, Some(&fp), Some("mf-backup-19990101T000000Z.tar.gz")).unwrap_err());
        assert!(e.contains("this manifest is for mf-backup-20261130T000000Z.tar.gz"), "{e}");

        // A file changed after fetch is refused with its key and sha256.
        let fetched_tarball = into.join("mf-backup-20261130T000000Z.tar.gz");
        let original = std::fs::read(&fetched_tarball).unwrap();
        let mut changed = original.clone();
        changed.push(b'x');
        std::fs::write(&fetched_tarball, &changed).unwrap();
        let e = format!("{:#}", verify_files(&manifest, &into, Some(&fp), None).unwrap_err());
        assert!(e.contains(&tarball_key) && e.contains("sha256"), "{e}");
        std::fs::write(&fetched_tarball, &original).unwrap();

        // A manifest whose signature was changed is refused, naming the manifest and signature.
        let good_manifest = std::fs::read_to_string(&manifest).unwrap();
        let mut bad = serde_json::from_str::<serde_json::Value>(&good_manifest).unwrap();
        let mut sig = b64(&[0u8; 64]);
        if sig == bad["sig"].as_str().unwrap() {
            sig = b64(&[1u8; 64]);
        }
        bad["sig"] = serde_json::Value::String(sig);
        let bad_manifest = format!("{}\n", serde_json::to_string_pretty(&bad).unwrap());
        std::fs::write(&manifest, &bad_manifest).unwrap();
        let e = format!("{:#}", verify_files(&manifest, &into, Some(&fp), None).unwrap_err());
        assert!(e.contains("signature") && e.contains(&id), "{e}");
        let bad_into = d.path().join("bad-manifest");
        *objects.lock().unwrap() = good.clone();
        objects.lock().unwrap().insert(manifest_key.clone(), bad_manifest.into_bytes());
        let e = format!("{:#}", fetch(&c, None, &bad_into, Some(&fp), false, None, None).unwrap_err());
        assert!(e.contains("signature") && e.contains(&manifest_key), "{e}");
        assert!(!bad_into.join("mf-backup-20261130T000000Z.tar.gz").exists(), "no files downloaded for a bad manifest");

        std::fs::write(&manifest, &good_manifest).unwrap();
        for (what, key, bytes) in [
            ("tarball", tarball_key.clone(), b"a changed tarball".to_vec()),
            ("package", pkg_key.clone(), b"a changed build".to_vec()),
            ("restore.sh", format!("mf/{kit}restore.sh"), b"#!/bin/sh\necho changed\n".to_vec()),
            ("restore-beads.sh", format!("mf/{kit}restore-beads.sh"), b"#!/bin/sh\necho changed\n".to_vec()),
        ] {
            *objects.lock().unwrap() = good.clone();
            objects.lock().unwrap().insert(key.clone(), bytes);
            let into = d.path().join(format!("bad-{what}"));
            let e = format!("{:#}", fetch(&c, None, &into, Some(&fp), false, None, None).unwrap_err());
            assert!(e.contains(&key) && e.contains("sha256"), "{what}: {e}");
            if what == "tarball" {
                assert!(!into.join("mf-backup-20261130T000000Z.tar.gz").exists(), "a downloaded file that fails its hash is not left");
            }
        }

        // A store with no manifest for its tarball is refused before anything else downloads.
        *objects.lock().unwrap() = good.clone();
        objects.lock().unwrap().remove(&manifest_key);
        let into = d.path().join("no-manifest");
        let e = format!("{:#}", fetch(&c, None, &into, Some(&fp), false, None, None).unwrap_err());
        assert!(e.contains("no signed manifest") && e.contains(&manifest_key), "{e}");
        assert!(!into.join("mf-backup-20261130T000000Z.tar.gz").exists());
    }

    #[test]
    fn daily_backups_bundle_only_new_objects_and_no_change_day_adds_no_bundle() {
        // mf-o1a: a weekly full bundle per repo, then daily bundles relative to the previous
        // backup. Refs are snapshotted exactly; a deleted branch and a moved ref restore from that
        // listing, a no-new-objects day writes no bundle, and a base ref missing from the repo is
        // filtered before it can become a failed prerequisite.
        let f = crate::testfx::fx();
        let root = &f.forge.root.dir;
        let old_gone = f.commit("agent/gone", Some("main"), "gone");
        let old_move = f.commit("agent/move", Some("main"), "move0");
        let bin = stand_in_mf_exe(f.d.path());
        let backups = f.d.path().join("backups");
        let run = |full: bool, base: Option<&Path>, snap: &Path| -> PathBuf {
            std::thread::sleep(Duration::from_millis(1050)); // backup.sh names tarballs by the second
            let mut cmd = Command::new("sh");
            cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
                .env("MF_ROOT", root)
                .env("MF", &bin)
                .env("MF_BACKUP_DIR", &backups)
                .env("MF_BACKUP_KEEP", "14")
                .env("MF_BACKUP_FORMAT", "gzip")
                .env("MF_BACKUP_FULL", if full { "1" } else { "0" })
                .env("MF_BACKUP_REFS_OUT", snap)
                .env_remove("MF_BACKUP_DEST");
            if let Some(b) = base {
                cmd.env("MF_BACKUP_BASE_DIR", b);
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "backup.sh failed: {}", String::from_utf8_lossy(&out.stderr));
            newest_tarball(&backups).unwrap().unwrap()
        };
        let names = |t: &Path| String::from_utf8(Command::new("tar").arg("tzf").arg(t).output().unwrap().stdout).unwrap();

        let s1 = tempfile::tempdir().unwrap();
        let full = run(true, None, s1.path());
        let n1 = names(&full);
        assert!(n1.lines().any(|l| l.ends_with("/repos/r.bundle")) && n1.lines().any(|l| l.ends_with("/repos/r.refs")), "{n1}");
        assert!(!n1.contains(".inc.bundle"), "{n1}");
        assert!(std::fs::read_to_string(s1.path().join("repos/r.refs")).unwrap().contains("refs/heads/agent/gone"));

        // A new main commit, a deleted branch, a force-moved ref, and a stale base ref that no
        // longer resolves in this repo (cat-file -e drops it from the negatives).
        let main2 = f.commit("main", Some("main"), "daily");
        let dg = Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "-d", "refs/heads/agent/gone"]).output().unwrap();
        assert!(dg.status.success(), "{}", String::from_utf8_lossy(&dg.stderr));
        let move2 = f.commit("agent/move", Some("main"), "moved");
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join("repos")).unwrap();
        let mut brefs = std::fs::read_to_string(s1.path().join("repos/r.refs")).unwrap();
        brefs.push_str(&format!("{} refs/heads/ghost\n", "de".repeat(20)));
        std::fs::write(base.path().join("repos/r.refs"), brefs).unwrap();
        let s2 = tempfile::tempdir().unwrap();
        let inc = run(false, Some(base.path()), s2.path());
        let n2 = names(&inc);
        assert!(n2.lines().any(|l| l.ends_with("/repos/r.inc.bundle")) && n2.lines().any(|l| l.ends_with("/repos/r.refs")), "{n2}");
        assert!(!n2.contains("/repos/r.bundle"), "a daily tarball has no full bundle: {n2}");
        let refs2 = std::fs::read_to_string(s2.path().join("repos/r.refs")).unwrap();
        assert!(refs2.contains(&format!("{main2} refs/heads/main")), "{refs2}");
        assert!(refs2.contains(&format!("{move2} refs/heads/agent/move")), "{refs2}");
        assert!(!refs2.contains("refs/heads/agent/gone"), "the deleted branch is only in the refs snapshot: {refs2}");
        assert_ne!(old_gone, old_move);
        assert_ne!(old_move, move2);

        // A ref moved to a commit that already exists needs no bundle objects: the refs listing
        // carries it. The same holds when the branch was unchanged.
        std::thread::sleep(Duration::from_millis(1050));
        let g = Command::new("git").arg("--git-dir").arg(&f.bare).args(["update-ref", "refs/tags/v1", &main2]).output().unwrap();
        assert!(g.status.success(), "{}", String::from_utf8_lossy(&g.stderr));
        let s3 = tempfile::tempdir().unwrap();
        let noop = run(false, Some(s2.path()), s3.path());
        let n3 = names(&noop);
        assert!(n3.lines().any(|l| l.ends_with("/repos/r.refs")) && !n3.contains(".inc.bundle"), "no new objects: no incremental bundle: {n3}");
        let refs3 = std::fs::read_to_string(s3.path().join("repos/r.refs")).unwrap();
        assert!(refs3.contains(&format!("{main2} refs/tags/v1")), "{refs3}");
    }

    #[test]
    fn full_and_incremental_backups_ignore_a_vanished_private_ref() {
        // mf-8ggc: a note write removes its refs/notes/mf-tmp/* ref while the backup walks; a ref
        // that points at a missing object must not fail a full backup or hide a moved branch from
        // a daily listing (restore.sh deletes every ref a listing lacks). The private ref is not
        // in the backup's refs listing either.
        let f = crate::testfx::fx();
        let root = &f.forge.root.dir;
        let bin = stand_in_mf_exe(f.d.path());
        let private_ref = f.bare.join("refs/notes/mf-tmp/1-x");
        let add_private_ref = || {
            std::fs::create_dir_all(private_ref.parent().unwrap()).unwrap();
            std::fs::write(&private_ref, format!("{}\n", "ab".repeat(20))).unwrap();
        };
        let run = |full: bool, base: Option<&Path>, refs_out: &Path| -> (PathBuf, String) {
            let backups = tempfile::tempdir().unwrap().keep();
            let mut cmd = Command::new("sh");
            cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
                .env("MF_ROOT", root)
                .env("MF", &bin)
                .env("MF_BACKUP_DIR", &backups)
                .env("MF_BACKUP_KEEP", "2")
                .env("MF_BACKUP_FORMAT", "gzip")
                .env("MF_BACKUP_FULL", if full { "1" } else { "0" })
                .env("MF_BACKUP_REFS_OUT", refs_out)
                .env_remove("MF_BACKUP_DEST");
            if let Some(b) = base {
                cmd.env("MF_BACKUP_BASE_DIR", b);
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "backup.sh (full={full}): {}", String::from_utf8_lossy(&out.stderr));
            let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
            let names = String::from_utf8(Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
            let refs = std::fs::read_to_string(refs_out.join("repos/r.refs")).unwrap();
            assert!(!refs.contains("refs/notes/mf-tmp"), "a scratch ref is not in the listing: {refs}");
            (tarball, names)
        };
        let _first = f.commit("main", None, "first");
        add_private_ref();
        let full_refs = tempfile::tempdir().unwrap();
        let (_full, names1) = run(true, None, full_refs.path());
        assert!(names1.lines().any(|l| l.ends_with("/repos/r.bundle")) && names1.lines().any(|l| l.ends_with("/repos/r.refs")), "{names1}");
        // Move main, then a daily backup beside the private ref whose object is missing. (A push's
        // own connectivity check refuses while the bad ref exists, so it is gone for the commit.)
        std::fs::remove_file(&private_ref).unwrap();
        let main2 = f.commit("main", Some("main"), "second");
        add_private_ref();
        let inc_refs = tempfile::tempdir().unwrap();
        let (_inc, names2) = run(false, Some(full_refs.path()), inc_refs.path());
        assert!(names2.lines().any(|l| l.ends_with("/repos/r.inc.bundle")) && names2.lines().any(|l| l.ends_with("/repos/r.refs")), "{names2}");
        let refs2 = std::fs::read_to_string(inc_refs.path().join("repos/r.refs")).unwrap();
        assert!(refs2.contains(&format!("{main2} refs/heads/main")), "the moved branch is in the daily listing: {refs2}");
    }

    #[test]
    fn a_ref_moved_after_the_bundle_stays_at_its_base_commit_and_restores() {
        // mf-8ggc second way: an unchanged ref is not advertised by the incremental bundle; if it is
        // moved between the bundle/list step and the refs listing, its new commit is carried by
        // neither bundle nor base, and dropping it from the listing made restore delete the ref.
        // It is listed at the base listing's commit instead (the backup is a moment older for that
        // ref); only a ref new since the base may be left out, and mf logs that line.
        use std::os::unix::fs::PermissionsExt;
        let real_git = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap().trim().to_string();
        let bare_ref = |repo: &std::path::Path, args: &[&str]| -> String {
            let o = Command::new("git").arg("--git-dir").arg(repo).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let make_dangling = |f: &crate::testfx::Fx| -> String {
            let sha = f.commit("tmp-move", Some("main"), "m2");
            bare_ref(&f.bare, &["update-ref", "-d", "refs/heads/tmp-move"]);
            sha
        };
        let wrapper = |d: &std::path::Path| -> std::path::PathBuf {
            let bin = d.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let p = bin.join("git");
            std::fs::write(&p, format!("#!/bin/sh\ncase \" $* \" in\n  *\" for-each-ref \"*)\n    n=$(cat \"$MOVE_COUNT\" 2>/dev/null || echo 0)\n    n=$((n+1)); echo \"$n\" > \"$MOVE_COUNT\"\n    if [ \"$n\" = 2 ]; then\n      \"{real_git}\" --git-dir=\"$REPO\" update-ref refs/heads/main \"$MOVE_TO\"\n      [ -z \"${{CREATE_BRANCH:-}}\" ] || \"{real_git}\" --git-dir=\"$REPO\" update-ref \"$CREATE_BRANCH\" \"$MOVE_TO\"\n    fi ;;\nesac\nexec \"{real_git}\" \"$@\"\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            bin
        };
        let run = |f: &crate::testfx::Fx, full: bool, base: Option<&std::path::Path>, refs_out: &std::path::Path, moving: Option<(&std::path::Path, &str, Option<&str>)>| -> (PathBuf, String, String, String) {
            let backups = tempfile::tempdir().unwrap().keep();
            let bin = stand_in_mf_exe(f.d.path());
            let mut cmd = Command::new("sh");
            cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
                .env("MF_ROOT", &f.forge.root.dir)
                .env("MF", &bin)
                .env("MF_BACKUP_DIR", &backups)
                .env("MF_BACKUP_KEEP", "3")
                .env("MF_BACKUP_FORMAT", "gzip")
                .env("MF_BACKUP_FULL", if full { "1" } else { "0" })
                .env("MF_BACKUP_REFS_OUT", refs_out)
                .env_remove("MF_BACKUP_DEST")
                .env_remove("MF_BACKUP_BASE_DIR");
            if let Some(b) = base {
                cmd.env("MF_BACKUP_BASE_DIR", b);
            }
            if let Some((count, moved_to, create)) = moving {
                let wdir = count.parent().unwrap();
                let bin = wrapper(wdir);
                cmd.env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
                    .env("MOVE_COUNT", count)
                    .env("REPO", &f.bare)
                    .env("MOVE_TO", moved_to)
                    .env("CREATE_BRANCH", create.unwrap_or(""));
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "backup.sh (full={full}): {}", String::from_utf8_lossy(&out.stderr));
            let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
            let names = String::from_utf8(Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
            let refs = std::fs::read_to_string(refs_out.join("repos/r.refs")).unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            (tarball, refs, stderr, names)
        };

        // With an incremental bundle (another branch is new since the base), main moves after it.
        let f = crate::testfx::fx();
        let m1 = bare_ref(&f.bare, &["rev-parse", "refs/heads/main"]);
        let full_refs = tempfile::tempdir().unwrap();
        let (full, _, _, names1) = run(&f, true, None, full_refs.path(), None);
        assert!(names1.lines().any(|l| l.ends_with("/repos/r.bundle")), "{names1}");
        let other = f.commit("agent/other", Some("main"), "other");
        let m2 = make_dangling(&f);
        assert_ne!(m1, m2);
        let inc_refs = tempfile::tempdir().unwrap();
        let count = tempfile::tempdir().unwrap();
        let (daily, refs, stderr, names2) = run(&f, false, Some(full_refs.path()), inc_refs.path(), Some((&count.path().join("n"), &m2, None)));
        assert!(names2.lines().any(|l| l.ends_with("/repos/r.inc.bundle")), "{names2}");
        assert!(refs.contains(&format!("{m1} refs/heads/main")), "main is listed at its base commit, not dropped: {refs}");
        assert!(refs.contains(&format!("{other} refs/heads/agent/other")), "{refs}");
        assert!(!refs.contains(&m2), "the moved commit is not in this backup's listing: {refs}");
        assert!(!stderr.contains("leaving out"), "{stderr}");

        // Restore full + daily with the real restore.sh: main is there at its base commit.
        let restore_dir = tempfile::tempdir().unwrap();
        let rd = restore_dir.path();
        std::fs::copy(&full, rd.join("full.tar.gz")).unwrap();
        std::fs::copy(&daily, rd.join("daily.tar.gz")).unwrap();
        std::fs::write(rd.join("full.tar.gz.manifest"), b"").unwrap();
        std::fs::write(rd.join("daily.tar.gz.manifest"), b"").unwrap();
        let fake_mf = rd.join("mf");
        std::fs::write(&fake_mf, "#!/bin/sh\ncase \"$1 $2\" in\n  \"backup verify\") echo verified ;;\n  \"backup chain\") echo full.tar.gz; echo daily.tar.gz ;;\n  \"hook install\") : ;;\n  *) : ;;\nesac\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_mf, std::fs::Permissions::from_mode(0o755)).unwrap();
        let restored = restore_dir.path().join("restored");
        let out = Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/restore.sh"))
            .arg(rd.join("daily.tar.gz"))
            .arg(&restored)
            .env("MF_BIN", &fake_mf)
            .output()
            .unwrap();
        assert!(out.status.success(), "restore.sh: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(bare_ref(&restored.join("repos/r.git"), &["rev-parse", "refs/heads/main"]), m1, "restore has main at the base commit");
        assert_eq!(bare_ref(&restored.join("repos/r.git"), &["rev-parse", "refs/heads/agent/other"]), other);

        // No incremental bundle was made (nothing new at bundle time); moving main still lists it.
        let f = crate::testfx::fx();
        let m1 = bare_ref(&f.bare, &["rev-parse", "refs/heads/main"]);
        let full_refs = tempfile::tempdir().unwrap();
        run(&f, true, None, full_refs.path(), None);
        let m2 = make_dangling(&f);
        let inc_refs = tempfile::tempdir().unwrap();
        let count = tempfile::tempdir().unwrap();
        let (_, refs, _, names) = run(&f, false, Some(full_refs.path()), inc_refs.path(), Some((&count.path().join("n"), &m2, None)));
        assert!(!names.contains(".inc.bundle"), "no new objects: no incremental bundle: {names}");
        assert!(refs.contains(&format!("{m1} refs/heads/main")), "main still listed at its base commit: {refs}");

        // A branch created in that window (new since the base) may be left out, with the line mf logs.
        let f = crate::testfx::fx();
        let full_refs = tempfile::tempdir().unwrap();
        run(&f, true, None, full_refs.path(), None);
        let m2 = make_dangling(&f);
        let inc_refs = tempfile::tempdir().unwrap();
        let count = tempfile::tempdir().unwrap();
        let (_, refs, stderr, _) = run(&f, false, Some(full_refs.path()), inc_refs.path(), Some((&count.path().join("n"), &m2, Some("refs/heads/new"))));
        assert!(!refs.contains("refs/heads/new"), "the new branch could not be carried: {refs}");
        assert!(stderr.contains("backup: r: leaving out refs/heads/new"), "{stderr}");
        assert_eq!(script_warnings(stderr.as_bytes()).len(), 1, "mf logs the leaving-out line: {stderr}");
        assert_eq!(script_warnings(b"backup: r: other warning\n"), Vec::<String>::new());
    }

    #[test]
    fn full_and_daily_backups_handle_sha1_and_sha256_repos_and_restore_both() {
        use std::os::unix::fs::PermissionsExt;
        let f = crate::testfx::fx();
        let root = &f.forge.root.dir;
        let real_git = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap().trim().to_string();
        let git_run = |args: &[&str], cwd: Option<&std::path::Path>| -> String {
            let mut c = Command::new(&real_git);
            if let Some(d) = cwd {
                c.arg("-C").arg(d);
            }
            let o = c.args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        // A sha256 repo beside the fixture's sha1 one.
        let s_bare = root.join("repos/s.git");
        git_run(&["init", "-q", "--bare", "--object-format=sha256", s_bare.to_str().unwrap()], None);
        let sw = f.d.path().join("s-work");
        git_run(&["init", "-q", "--object-format=sha256", sw.to_str().unwrap()], None);
        std::fs::write(sw.join("file"), "s1").unwrap();
        git_run(&["add", "-A"], Some(&sw));
        git_run(&["commit", "-q", "-m", "s1"], Some(&sw));
        let s1 = git_run(&["rev-parse", "HEAD"], Some(&sw));
        git_run(&["--git-dir", s_bare.to_str().unwrap(), "fetch", "-q", sw.to_str().unwrap(), "HEAD:refs/heads/main"], None);
        let bin = stand_in_mf_exe(f.d.path());
        let run = |full: bool, base: Option<&std::path::Path>, refs_out: &std::path::Path| -> (PathBuf, String) {
            let backups = tempfile::tempdir().unwrap().keep();
            let mut cmd = Command::new("sh");
            cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
                .env("MF_ROOT", root)
                .env("MF", &bin)
                .env("MF_BACKUP_DIR", &backups)
                .env("MF_BACKUP_KEEP", "3")
                .env("MF_BACKUP_FORMAT", "gzip")
                .env("MF_BACKUP_FULL", if full { "1" } else { "0" })
                .env("MF_BACKUP_REFS_OUT", refs_out)
                .env_remove("MF_BACKUP_DEST")
                .env_remove("MF_BACKUP_BASE_DIR");
            if let Some(b) = base {
                cmd.env("MF_BACKUP_BASE_DIR", b);
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "backup.sh (full={full}): {}", String::from_utf8_lossy(&out.stderr));
            let tarball = std::fs::read_dir(&backups).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".tar.gz")).expect("a tarball");
            let names = String::from_utf8(Command::new("tar").arg("tzf").arg(&tarball).output().unwrap().stdout).unwrap();
            (tarball, names)
        };
        let full_refs = tempfile::tempdir().unwrap();
        let (full, names1) = run(true, None, full_refs.path());
        assert!(names1.lines().any(|l| l.ends_with("/repos/r.bundle")) && names1.lines().any(|l| l.ends_with("/repos/s.bundle")), "{names1}");
        // New commits in both repos: a daily incremental for both.
        let r2 = f.commit("main", Some("main"), "r2");
        std::fs::write(sw.join("file"), "s2").unwrap();
        git_run(&["add", "-A"], Some(&sw));
        git_run(&["commit", "-q", "-m", "s2"], Some(&sw));
        let s2 = git_run(&["rev-parse", "HEAD"], Some(&sw));
        git_run(&["--git-dir", s_bare.to_str().unwrap(), "fetch", "-q", sw.to_str().unwrap(), "HEAD:refs/heads/main"], None);
        let inc_refs = tempfile::tempdir().unwrap();
        let (daily, names2) = run(false, Some(full_refs.path()), inc_refs.path());
        assert!(names2.lines().any(|l| l.ends_with("/repos/r.inc.bundle")) && names2.lines().any(|l| l.ends_with("/repos/s.inc.bundle")), "{names2}");
        assert_ne!(s1, s2);
        // Restore full + daily with the real restore.sh: both repos come back with their new main.
        let rd = tempfile::tempdir().unwrap();
        std::fs::copy(&full, rd.path().join("full.tar.gz")).unwrap();
        std::fs::copy(&daily, rd.path().join("daily.tar.gz")).unwrap();
        std::fs::write(rd.path().join("full.tar.gz.manifest"), b"").unwrap();
        std::fs::write(rd.path().join("daily.tar.gz.manifest"), b"").unwrap();
        let fake_mf = rd.path().join("mf");
        std::fs::write(&fake_mf, "#!/bin/sh\ncase \"$1 $2\" in\n  \"backup verify\") echo verified ;;\n  \"backup chain\") echo full.tar.gz; echo daily.tar.gz ;;\n  *) : ;;\nesac\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_mf, std::fs::Permissions::from_mode(0o755)).unwrap();
        let restored = rd.path().join("restored");
        let out = Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/restore.sh"))
            .arg(rd.path().join("daily.tar.gz"))
            .arg(&restored)
            .env("MF_BIN", &fake_mf)
            .output()
            .unwrap();
        assert!(out.status.success(), "restore.sh: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(git_run(&["--git-dir", restored.join("repos/r.git").to_str().unwrap(), "rev-parse", "refs/heads/main"], None), r2);
        assert_eq!(git_run(&["--git-dir", restored.join("repos/s.git").to_str().unwrap(), "rev-parse", "refs/heads/main"], None), s2);
    }

    #[test]
    fn a_failing_for_each_ref_fails_the_backup_at_each_place() {
        use std::os::unix::fs::PermissionsExt;
        let real_git = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap().trim().to_string();
        let run = |fail_foreach_at: &str, fail_bundle: bool, fail_heads: bool| -> std::process::Output {
            let f = crate::testfx::fx();
            let d = f.d.path();
            let bin = d.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let p = bin.join("git");
            std::fs::write(&p, format!("#!/bin/sh\ncase \" $* \" in\n  *\" for-each-ref \"*)\n    n=$(cat \"$COUNT\" 2>/dev/null || echo 0); n=$((n+1)); echo \"$n\" > \"$COUNT\"\n    if [ \"$n\" = \"$FAIL_FOREACH_AT\" ]; then echo \"fatal: simulated for-each-ref failure\" >&2; exit 128; fi ;;\nesac\ncase \" $* \" in\n  *\" bundle create \"*) if [ \"${{FAIL_BUNDLE:-}}\" = 1 ]; then echo \"fatal: simulated bundle create failure\" >&2; exit 128; fi ;;\nesac\ncase \" $* \" in\n  *\" bundle list-heads \"*) if [ \"${{FAIL_HEADS:-}}\" = 1 ]; then echo \"fatal: simulated list-heads failure\" >&2; exit 128; fi ;;\nesac\nexec \"{real_git}\" \"$@\"\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            let backups = d.join("backups");
            let count = d.join("count");
            let mf = stand_in_mf_exe(d);
            let mut cmd = Command::new("sh");
            cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
                .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
                .env("MF_ROOT", &f.forge.root.dir)
                .env("MF", &mf)
                .env("MF_BACKUP_DIR", &backups)
                .env("MF_BACKUP_FORMAT", "gzip")
                .env("MF_BACKUP_FULL", "1")
                .env("COUNT", &count)
                .env("FAIL_FOREACH_AT", fail_foreach_at)
                .env("FAIL_BUNDLE", if fail_bundle { "1" } else { "0" })
                .env("FAIL_HEADS", if fail_heads { "1" } else { "0" })
                .env_remove("MF_BACKUP_DEST");
            cmd.output().unwrap()
        };
        // First place: the empty-repo check.
        let o = run("1", false, false);
        assert!(!o.status.success(), "first for-each-ref failure must fail the backup: {}", String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stderr).contains("listing refs failed"), "{}", String::from_utf8_lossy(&o.stderr));
        // Second place: the fallback check after a failed bundle create.
        let o = run("2", true, false);
        assert!(!o.status.success(), "fallback for-each-ref failure must fail, not look empty: {}", String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stderr).contains("listing refs failed"), "{}", String::from_utf8_lossy(&o.stderr));
        // Third place: the final refs listing.
        let o = run("2", false, false);
        assert!(!o.status.success(), "final for-each-ref failure must fail the backup: {}", String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stderr).contains("listing refs failed"), "{}", String::from_utf8_lossy(&o.stderr));
        // A failing bundle list-heads is not read as empty either.
        let o = run("0", false, true);
        assert!(!o.status.success(), "list-heads failure must fail the backup: {}", String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stderr).contains("listing bundle heads failed"), "{}", String::from_utf8_lossy(&o.stderr));
    }

    #[test]
    fn bundle_verify_does_not_read_an_alternate_repos_private_refs() {
        // Newer git's bundle verify walks alternate refs too; with a vanished private ref in the
        // real repo that walk dies unless core.alternateRefsCommand=true is passed.
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        let real_git = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap().trim().to_string();
        let f = crate::testfx::fx();
        let bare = &f.bare;
        f.commit("main", Some("main"), "second");
        let old = {
            let o = Command::new(&real_git).arg("--git-dir").arg(bare).args(["rev-parse", "refs/heads/main~1"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let bad = bare.join("refs/notes/mf-tmp/1-x");
        std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
        std::fs::write(&bad, format!("{}\n", "ab".repeat(20))).unwrap();
        // The same connectivity walk, in an alternate-only verify repo with a prerequisite ref.
        let v = tempfile::tempdir().unwrap();
        let vs = v.path().join("v.git");
        let o = Command::new(&real_git).args(["init", "-q", "--bare", vs.to_str().unwrap()]).output().unwrap();
        assert!(o.status.success());
        let alt = format!("{}", bare.join("objects").display());
        let o = Command::new(&real_git).arg("--git-dir").arg(&vs).args(["update-ref", "refs/verify-base/1", &old]).env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alt).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let walk = |with_setting: bool| -> std::process::Output {
            let mut c = Command::new(&real_git);
            if with_setting {
                c.args(["-c", "core.alternateRefsCommand=true"]);
            }
            let mut ch = c.arg("--git-dir").arg(&vs).args(["rev-list", "--objects", "--stdin", "--not", "--all", "--quiet", "--alternate-refs"]).env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alt).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            use std::io::Write as _;
            ch.stdin.take().unwrap().write_all(format!("{old}\n").as_bytes()).unwrap();
            ch.wait_with_output().unwrap()
        };
        let no = walk(false);
        assert!(!no.status.success(), "without the setting the alternate private ref breaks the walk: {}", String::from_utf8_lossy(&no.stderr));
        let yes = walk(true);
        assert!(yes.status.success(), "with core.alternateRefsCommand=true the walk passes: {}", String::from_utf8_lossy(&yes.stderr));

        // And backup.sh's own bundle verify carries the setting (a git wrapper fails without it,
        // so this test is red locally if the flag is dropped).
        let bin = f.d.path().join("bin-verify");
        std::fs::create_dir_all(&bin).unwrap();
        let w = bin.join("git");
        let seen = f.d.path().join("verify-seen");
        std::fs::write(&w, format!("#!/bin/sh\ncase \" $* \" in\n  *\" bundle verify \"*)\n    echo 1 >> \"$VERIFY_SEEN\"\n    case \" $* \" in *\" core.alternateRefsCommand=true \"*) ;; *) echo \"fatal: bundle verify without core.alternateRefsCommand=true\" >&2; exit 128 ;; esac ;;\nesac\nexec \"{real_git}\" \"$@\"\n")).unwrap();
        std::fs::set_permissions(&w, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mf = stand_in_mf_exe(f.d.path());
        let run = |full: bool, base: Option<&Path>, refs_out: &Path| -> std::process::Output {
            let backups = tempfile::tempdir().unwrap().keep();
            let mut cmd = Command::new("sh");
            cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/backup.sh"))
                .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
                .env("VERIFY_SEEN", &seen)
                .env("MF_ROOT", &f.forge.root.dir)
                .env("MF", &mf)
                .env("MF_BACKUP_DIR", &backups)
                .env("MF_BACKUP_FORMAT", "gzip")
                .env("MF_BACKUP_FULL", if full { "1" } else { "0" })
                .env("MF_BACKUP_REFS_OUT", refs_out)
                .env_remove("MF_BACKUP_DEST")
                .env_remove("MF_BACKUP_BASE_DIR");
            if let Some(b) = base {
                cmd.env("MF_BACKUP_BASE_DIR", b);
            }
            cmd.output().unwrap()
        };
        let full_refs = tempfile::tempdir().unwrap();
        let o = run(true, None, full_refs.path());
        assert!(o.status.success(), "full backup: {}", String::from_utf8_lossy(&o.stderr));
        // A new commit since the full base needs an incremental bundle (and its verify).
        std::fs::remove_file(&bad).unwrap();
        f.commit("main", Some("main"), "third");
        std::fs::write(&bad, format!("{}\n", "ab".repeat(20))).unwrap();
        let o = run(false, Some(full_refs.path()), tempfile::tempdir().unwrap().path());
        assert!(o.status.success(), "daily backup: {}", String::from_utf8_lossy(&o.stderr));
        let seen = std::fs::read_to_string(&seen).unwrap_or_default();
        assert!(seen.lines().count() >= 2, "bundle verify was called by backup.sh for full and incremental bundles: {seen:?}");
    }

    #[test]
    fn backup_plan_is_weekly_full_and_base_advances_only_when_usable() {
        let d = tempfile::tempdir().unwrap();
        let c = a_config(d.path(), "http://127.0.0.1:1".into());
        let now = chrono::Utc::now();
        let recent = (now - chrono::Duration::hours(24)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let old = (now - chrono::Duration::hours(FULL_EVERY_HOURS + 1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let s = ChainState { base: Some("mf-backup-1.tar.gz".into()), full: Some("mf-backup-0.tar.gz".into()), full_at: Some(recent.clone()) };
        let st: std::collections::HashSet<String> = ["mf-backup-1.tar.gz".into()].into_iter().collect();
        std::fs::create_dir_all(c.dir.join(REFS_DIR).join("mf-backup-1.tar.gz/repos")).unwrap();
        let p = plan_backup(Some(&s), &c, &st, now);
        assert!(!p.full && p.base.as_deref() == Some("mf-backup-1.tar.gz"), "recent daily is incremental");
        let p = plan_backup(Some(&ChainState { full_at: Some(old), ..s.clone() }), &c, &st, now);
        assert!(p.full && p.base.is_none(), "a week on it is a full backup");
        let p = plan_backup(None, &c, &st, now);
        assert!(p.full && p.base.is_none(), "no state: full");
        let p = plan_backup(Some(&s), &c, &std::collections::HashSet::new(), now);
        assert!(p.full && p.base.is_none(), "base not in the store: full");
        let f = crate::testfx::fx();
        let d2 = tempfile::tempdir().unwrap();
        let (endpoint, _objects) = fake_s3();
        let mut c2 = a_config(d2.path(), endpoint);
        stand_in_mf();
        // A successful backup advances the base and saves its refs snapshot.
        assert!(run_once(&f.forge.root, &c2).unwrap().contains("full"));
        let st1 = std::fs::read_to_string(c2.dir.join(CHAIN_STATE)).unwrap();
        assert!(st1.contains("mf-backup-20261130T000000Z.tar.gz"), "{st1}");
        assert!(c2.dir.join(REFS_DIR).join("mf-backup-20261130T000000Z.tar.gz").is_dir());
        // A later run whose signed upload fails (missing key) uploads the tarball but writes no
        // manifest and does not advance the base: the state and its refs stay on the last signed one.
        c2.signing_key_file = Some(d2.path().join("missing-key.pem"));
        let e = format!("{:#}", run_once(&f.forge.root, &c2).unwrap_err());
        assert!(e.contains("no signed manifest"), "{e}");
        assert_eq!(std::fs::read_to_string(c2.dir.join(CHAIN_STATE)).unwrap(), st1, "base state unchanged after unsigned upload");
        let refs_dirs: Vec<String> = std::fs::read_dir(c2.dir.join(REFS_DIR)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert_eq!(refs_dirs, ["mf-backup-20261130T000000Z.tar.gz"], "no new base refs saved");
    }

    #[test]
    fn fetch_and_verify_follow_the_backup_chain_and_restore_checks_it() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let fp = test_key_fingerprint(&c);
        let full = "mf-backup-20261201T000000Z.tar.gz";
        let daily = "mf-backup-20261202T000000Z.tar.gz";
        let full_bytes = b"a full backup tarball".to_vec();
        let daily_bytes = b"a daily backup tarball".to_vec();
        let pkg_bytes = b"a package".to_vec();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let full_m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: full.into(), created: "2026-12-01T00:00:00Z".into(), base: None,
            files: vec![mkf("mf/other-full-unused", full_bytes.as_slice()), mkf(&format!("mf/{full}"), &full_bytes)],
        };
        let daily_m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: daily.into(), created: "2026-12-02T00:00:00Z".into(), base: Some(full.into()),
            files: vec![mkf("mf/packages/p/v1/f", &pkg_bytes), mkf(&format!("mf/{daily}"), &daily_bytes)],
        };
        {
            let mut o = objects.lock().unwrap();
            o.insert(format!("mf/{full}"), full_bytes.clone());
            o.insert(format!("mf/{full}.manifest"), sign_manifest(&key, &full_m).unwrap().into_bytes());
            o.insert(format!("mf/{daily}"), daily_bytes.clone());
            o.insert(format!("mf/{daily}.manifest"), sign_manifest(&key, &daily_m).unwrap().into_bytes());
            o.insert("mf/packages/p/v1/f".into(), pkg_bytes.clone());
        }
        let into = d.path().join("fetched");
        let said = fetch(&c, None, &into, Some(&fp), false, None, None).unwrap();
        assert!(said.contains("chain of 2 backup(s)") && said.contains("1 package file(s)"), "{said}");
        assert!(into.join(full).is_file() && into.join(format!("{full}.manifest")).is_file(), "fetch brings the full base too");
        assert!(into.join(daily).is_file() && into.join(format!("{daily}.manifest")).is_file());
        assert!(into.join("packages/p/v1/f").is_file());
        let chain = chain_names(&into.join(format!("{daily}.manifest")), Some(&into), Some(&fp)).unwrap();
        assert_eq!(chain, vec![full.to_string(), daily.to_string()]);
        let manifest = into.join(format!("{daily}.manifest"));
        let v = verify_files(&manifest, &into, Some(&fp), Some(daily)).unwrap();
        assert!(v.contains("3 file(s)") && v.contains("chain of 2 backup(s)"), "{v}");
        let r = verify_restore(&manifest, &into, Some(&fp), Some(daily), None).unwrap();
        assert!(r.contains("chain of 2 backup(s)"), "{r}");
        // A tampered base tarball in the store refuses fetch, naming it.
        objects.lock().unwrap().insert(format!("mf/{full}"), b"changed full".to_vec());
        let bad = d.path().join("bad");
        let e = format!("{:#}", fetch(&c, None, &bad, Some(&fp), false, None, None).unwrap_err());
        assert!(e.contains(&format!("mf/{full}")) && e.contains("sha256"), "{e}");
        // A base manifest missing beside the daily manifest refuses verification.
        std::fs::remove_file(into.join(format!("{full}.manifest"))).unwrap();
        let e = format!("{:#}", verify_files(&manifest, &into, Some(&fp), None).unwrap_err());
        assert!(e.contains(&format!("{full}.manifest")), "{e}");
    }

    #[test]
    fn a_backup_named_for_a_time_to_come_stays_and_takes_none_of_the_keep_places() {
        // mf-lal1: made while the clock was weeks ahead, it sorts newest and would push the real
        // newer backups out.
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let mut c = a_config(d.path(), endpoint);
        c.keep = 2;
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let pk = parse_public_key(&std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap()).unwrap();
        let add = |name: &str| -> String {
            let key_name = format!("mf/{name}");
            let body = name.as_bytes().to_vec();
            let files = vec![ManifestFile { key: key_name.clone(), size: body.len() as u64, sha256: sha256_hex(&body) }];
            let m = Manifest { v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-01T00:00:00Z".into(), base: None, files };
            objects.lock().unwrap().insert(key_name.clone(), body);
            objects.lock().unwrap().insert(format!("{key_name}.manifest"), sign_manifest(&key, &m).unwrap().into_bytes());
            key_name
        };
        let old = add("mf-backup-20261201T000000Z.tar.gz");
        let older_real = add("mf-backup-20261202T000000Z.tar.gz");
        let new = add("mf-backup-20261203T000000Z.tar.gz");
        let ahead = add("mf-backup-20990101T000000Z.tar.gz");
        let s3 = Client::new(c.s3.clone()).unwrap();
        assert_eq!(prune_tarballs(&s3, &c, &pk, &new, None, Utc::now()).unwrap(), 1);
        let o = objects.lock().unwrap();
        assert!(!o.contains_key(&old) && o.contains_key(&older_real) && o.contains_key(&new) && o.contains_key(&ahead), "{:?}", o.keys());
    }

    #[test]
    fn retention_never_drops_a_chain_a_kept_daily_needs() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let mut c = a_config(d.path(), endpoint);
        c.keep = 2;
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let pk = parse_public_key(&std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap()).unwrap();
        let add = |name: &str, base: Option<&str>| -> String {
            let key_name = format!("mf/{name}");
            let body = name.as_bytes().to_vec();
            let f = ManifestFile { key: key_name.clone(), size: body.len() as u64, sha256: sha256_hex(&body) };
            let m = Manifest {
                v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-01T00:00:00Z".into(),
                base: base.map(str::to_string), files: vec![f],
            };
            objects.lock().unwrap().insert(key_name.clone(), body);
            objects.lock().unwrap().insert(format!("{key_name}.manifest"), sign_manifest(&key, &m).unwrap().into_bytes());
            key_name
        };
        let f = add("mf-backup-20261201T000000Z.tar.gz", None);
        let d1 = add("mf-backup-20261202T000000Z.tar.gz", Some("mf-backup-20261201T000000Z.tar.gz"));
        let _d2 = add("mf-backup-20261203T000000Z.tar.gz", Some("mf-backup-20261202T000000Z.tar.gz"));
        let d3 = add("mf-backup-20261204T000000Z.tar.gz", Some("mf-backup-20261203T000000Z.tar.gz"));
        let s3 = Client::new(c.s3.clone()).unwrap();
        // Newest two are d2 and d3; d2's chain needs d1 and the full f, so none may go.
        let gone = prune_tarballs(&s3, &c, &pk, &d3, Some("mf-backup-20261203T000000Z.tar.gz"), Utc::now()).unwrap();
        assert_eq!(gone, 0);
        assert!(objects.lock().unwrap().contains_key(&f) && objects.lock().unwrap().contains_key(&d1));
        // A new weekly full and one daily on it end the old chain: with keep 2, the old four go.
        let e = add("mf-backup-20261208T000000Z.tar.gz", None);
        let f2 = add("mf-backup-20261209T000000Z.tar.gz", Some("mf-backup-20261208T000000Z.tar.gz"));
        let gone = prune_tarballs(&s3, &c, &pk, &f2, Some("mf-backup-20261208T000000Z.tar.gz"), Utc::now()).unwrap();
        assert_eq!(gone, 4, "the superseded chain is dropped together");
        let o = objects.lock().unwrap();
        assert!(o.contains_key(&e) && o.contains_key(&f2) && o.contains_key(&format!("{f2}.manifest")));
        assert!(!o.contains_key(&f) && !o.contains_key(&format!("{f}.manifest")) && !o.contains_key(&d3), "tarballs and their manifests go together");
    }

    #[test]
    fn retention_aborts_without_deleting_when_a_kept_manifest_cannot_be_read_or_verified() {
        // A bad GET or a bad signature on any kept backup's manifest must never look like a full
        // backup whose chain is disposable: delete nothing and return the reason.
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let mut c = a_config(d.path(), endpoint);
        c.keep = 2;
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let pk = parse_public_key(&std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap()).unwrap();
        let add = |name: &str, base: Option<&str>| -> String {
            let key_name = format!("mf/{name}");
            let body = name.as_bytes().to_vec();
            let f = ManifestFile { key: key_name.clone(), size: body.len() as u64, sha256: sha256_hex(&body) };
            let m = Manifest {
                v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-01T00:00:00Z".into(),
                base: base.map(str::to_string), files: vec![f],
            };
            objects.lock().unwrap().insert(key_name.clone(), body);
            objects.lock().unwrap().insert(format!("{key_name}.manifest"), sign_manifest(&key, &m).unwrap().into_bytes());
            key_name
        };
        let _f = add("mf-backup-20261201T000000Z.tar.gz", None);
        let _d1 = add("mf-backup-20261202T000000Z.tar.gz", Some("mf-backup-20261201T000000Z.tar.gz"));
        let d2 = add("mf-backup-20261203T000000Z.tar.gz", Some("mf-backup-20261202T000000Z.tar.gz"));
        let d3 = add("mf-backup-20261204T000000Z.tar.gz", Some("mf-backup-20261203T000000Z.tar.gz"));
        let s3 = Client::new(c.s3.clone()).unwrap();
        let count = || objects.lock().unwrap().keys().filter(|k| is_tarball_key(k)).count();
        let d2_manifest = format!("{d2}.manifest");
        let good_manifest = objects.lock().unwrap()[&d2_manifest].clone();
        // Manifest GET fails (404 / transient error): pruning must not delete anything.
        objects.lock().unwrap().remove(&d2_manifest);
        let e = format!("{:#}", prune_tarballs(&s3, &c, &pk, &d3, Some("mf-backup-20261203T000000Z.tar.gz"), Utc::now()).unwrap_err());
        assert!(e.contains("reading") && e.contains(&d2_manifest), "{e}");
        assert_eq!(count(), 4, "nothing deleted after a failed manifest GET");
        objects.lock().unwrap().insert(d2_manifest.clone(), good_manifest.clone());
        // Manifest verification fails: same, delete nothing.
        let mut bad: serde_json::Value = serde_json::from_slice(&good_manifest).unwrap();
        let sig = bad["sig"].as_str().unwrap().to_string();
        let mut sig_bytes = unb64(&sig).unwrap();
        sig_bytes[0] ^= 1;
        bad["sig"] = serde_json::json!(b64(&sig_bytes));
        objects.lock().unwrap().insert(d2_manifest.clone(), serde_json::to_vec(&bad).unwrap());
        let e = format!("{:#}", prune_tarballs(&s3, &c, &pk, &d3, Some("mf-backup-20261203T000000Z.tar.gz"), Utc::now()).unwrap_err());
        assert!(e.contains("verifying") && e.contains(&d2_manifest), "{e}");
        assert_eq!(count(), 4, "nothing deleted after a failed manifest verification");
        assert!(objects.lock().unwrap().contains_key(&d2_manifest));
    }

    /// A finished log (or `$MF_OUT` file) under `root/logs`.
    fn old_log(root: &Root, rel: &str, text: &str) {
        let p = root.dir.join("logs").join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        std::fs::File::open(&p).unwrap().set_modified(old).unwrap();
    }

    fn zst(text: &str) -> (Vec<u8>, String) {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a"), text).unwrap();
        zstd_compress_file(&d.path().join("a"), &d.path().join("b")).unwrap();
        let b = std::fs::read(d.path().join("b")).unwrap();
        let sha = sha256_hex(&b);
        (b, sha)
    }

    #[test]
    fn a_manifest_naming_one_log_in_both_forms_fetches_and_verifies_both() {
        // An older mf, run after a rollback, lists its own <rel>.zst beside the hashed objects.
        stand_in_mf();
        let d = tempfile::tempdir().unwrap();
        let (root, c, _, objects, _, _) = log_fixture(d.path());
        old_log(&root, "r/3.log", "first run 3\n");
        old_log(&root, "r/4.log", "run 4\n");
        run_once(&root, &c).unwrap();
        let fp = test_key_fingerprint(&c);
        let name = "mf-backup-20261130T000000Z.tar.gz";
        let manifest_key = format!("mf/{name}.manifest");
        let pk = parse_public_key(&std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap()).unwrap();
        let text = String::from_utf8(objects.lock().unwrap()[&manifest_key].clone()).unwrap();
        let written = verify_manifest(&text, &pk).unwrap();
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        // What the older mf adds: its overwrite under the old name, and another replaced object.
        let added = [("mf/logs/r/3.log.zst".to_string(), "second run 3\n"), (content_key("r/3.log", "a third\n"), "a third\n")];
        for old_form_first in [true, false] {
            let mut m = written.clone();
            for (k, text) in &added {
                let (body, sha256) = zst(text);
                m.files.push(ManifestFile { key: k.clone(), size: body.len() as u64, sha256 });
                objects.lock().unwrap().insert(k.clone(), body);
            }
            m.files.sort_by(|a, b| a.key.cmp(&b.key));
            if !old_form_first {
                m.files.reverse();
            }
            objects.lock().unwrap().insert(manifest_key.clone(), sign_manifest(&key, &m).unwrap().into_bytes());
            let into = d.path().join(format!("into-{old_form_first}"));
            fetch(&c, None, &into, Some(&fp), true, None, None).unwrap();
            let full = |text: &str| content_key("r/3.log", text)["mf/".len()..].strip_suffix(".zst").unwrap().to_string();
            for (file, text) in [("logs/r/3.log".to_string(), "second run 3\n"), (full("first run 3\n"), "first run 3\n"), (full("a third\n"), "a third\n"), ("logs/r/4.log".to_string(), "run 4\n")] {
                assert_eq!(std::fs::read_to_string(into.join(&file)).unwrap(), text, "{file}");
            }
            let manifest = into.join(format!("{name}.manifest"));
            for said in [verify_files(&manifest, &into, Some(&fp), None).unwrap(), verify_restore(&manifest, &into, Some(&fp), None, None).unwrap()] {
                assert!(said.contains(", 4 log(s) match") && !said.contains("missing"), "{said}");
            }
        }
    }

    fn content_key(rel: &str, text: &str) -> String {
        format!("mf/logs/{rel}.~{}.zst", zst(text).1)
    }

    fn keys_of(files: &[ManifestFile]) -> Vec<String> {
        files.iter().map(|f| f.key.clone()).collect()
    }

    fn gone_records(c: &BackupConfig) -> Vec<GoneLog> {
        let text = std::fs::read_to_string(c.dir.join(LOGS_GONE)).unwrap_or_default();
        text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    /// A data root, a config, its client and the fake store with its record of GETs.
    fn log_fixture(d: &Path) -> (Root, BackupConfig, Client, FakeObjects, FakeFetched, String) {
        let root = Root::new(d.join("root"));
        root.ensure().unwrap();
        let (endpoint, objects, fetched) = fake_s3_counted();
        let c = a_config(d, endpoint.clone());
        std::fs::create_dir_all(&c.dir).unwrap();
        let s3 = Client::new(c.s3.clone()).unwrap();
        (root, c, s3, objects, fetched, endpoint)
    }

    #[test]
    fn logs_upload_once_and_one_gone_for_a_year_stays_in_the_store() {
        let d = tempfile::tempdir().unwrap();
        let (root, c, s3, objects, fetched, endpoint) = log_fixture(d.path());
        old_log(&root, "r/1-ci.test.log", "the job's log\n");
        old_log(&root, "r/1-ci.test.out/report.xml", "<report/>\n");
        old_log(&root, "drill.log", "the drill's log\n");
        let t0 = chrono::Utc::now();
        let first = sync_logs_at(&root, &c, &s3, t0).unwrap();
        assert_eq!(first.sent, 3, "{:?}", first.warnings);
        let job = content_key("r/1-ci.test.log", "the job's log\n");
        let report = content_key("r/1-ci.test.out/report.xml", "<report/>\n");
        let drill = content_key("drill.log", "the drill's log\n");
        let mut all = vec![job.clone(), report.clone(), drill.clone()];
        all.sort();
        assert_eq!(keys_of(&first.files), all);
        assert_eq!(objects.lock().unwrap()[&job], zst("the job's log\n").0, "a zstd object");
        // Unchanged, or only touched: nothing goes up again.
        std::fs::File::open(root.dir.join("logs/drill.log")).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
        let again = sync_logs_at(&root, &c, &s3, t0).unwrap();
        assert_eq!((again.sent, &again.files), (0, &first.files));
        assert!(gone_records(&c).is_empty());

        std::fs::remove_file(root.dir.join("logs/r/1-ci.test.log")).unwrap();
        std::fs::remove_dir_all(root.dir.join("logs/r/1-ci.test.out")).unwrap();
        for after in [0, 365] {
            let out = sync_logs_at(&root, &c, &s3, t0 + chrono::Duration::days(after)).unwrap();
            assert_eq!((out.sent, keys_of(&out.files)), (0, vec![drill.clone()]), "{:?}", out.warnings);
        }
        let o = objects.lock().unwrap();
        assert!(o.contains_key(&job) && o.contains_key(&report));
        assert_eq!(DELETED.lock().unwrap().get(&endpoint), None, "no DELETE is sent");
        assert!(fetched.lock().unwrap().is_empty(), "no log object is fetched");
        // Their records left the index for the file that is only appended to, once each.
        assert_eq!(read_log_index(&c).logs.keys().collect::<Vec<_>>(), ["drill.log"]);
        let mut gone: Vec<(String, String, i64)> = gone_records(&c).into_iter().map(|g| (g.rel, g.key, g.noticed)).collect();
        gone.sort();
        assert_eq!(gone, [("r/1-ci.test.log".to_string(), job.clone(), t0.timestamp()), ("r/1-ci.test.out/report.xml".to_string(), report.clone(), t0.timestamp())]);
    }

    #[test]
    fn a_log_name_used_again_leaves_the_old_object() {
        let d = tempfile::tempdir().unwrap();
        let (root, c, s3, objects, _fetched, _) = log_fixture(d.path());
        // An index and object from before the content was in the key.
        old_log(&root, "r/7-ci.test.log", "the first run 7\n");
        let (bytes, sha256) = zst("the first run 7\n");
        let legacy = "mf/logs/r/7-ci.test.log.zst".to_string();
        objects.lock().unwrap().insert(legacy.clone(), bytes.clone());
        let meta = std::fs::metadata(root.dir.join("logs/r/7-ci.test.log")).unwrap();
        let mut index = LogIndex::default();
        index.logs.insert("r/7-ci.test.log".into(), LogRecord { local_size: meta.len(), local_mtime: mtime_nanos(&meta), key: legacy.clone(), size: bytes.len() as u64, sha256 });
        save_log_index(&c, &index).unwrap();
        let kept = sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();
        assert_eq!((kept.sent, keys_of(&kept.files)), (0, vec![legacy.clone()]), "unchanged: its object stays as it is");

        old_log(&root, "r/7-ci.test.log", "another run 7, after a restore\n");
        let new = content_key("r/7-ci.test.log", "another run 7, after a restore\n");
        let out = sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();
        assert_eq!((out.sent, keys_of(&out.files)), (1, vec![new.clone()]), "{:?}", out.warnings);
        assert_eq!(objects.lock().unwrap()[&legacy], bytes, "the old object is as it was");
        assert!(objects.lock().unwrap().contains_key(&new));
        assert_eq!(gone_records(&c).iter().map(|g| g.key.clone()).collect::<Vec<_>>(), [legacy]);
    }

    #[test]
    fn a_lost_index_fetches_nothing_and_lists_only_logs_that_are_here() {
        let d = tempfile::tempdir().unwrap();
        let (root, c, s3, objects, fetched, endpoint) = log_fixture(d.path());
        old_log(&root, "r/1.log", "one\n");
        old_log(&root, "r/2.log", "two\n");
        let first = sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();
        // Objects whose logs are long gone: a legacy key and a content key.
        objects.lock().unwrap().insert("mf/logs/r/0.log.zst".into(), zst("zero\n").0);
        objects.lock().unwrap().insert(content_key("r/old.log", "old\n"), zst("old\n").0);
        std::fs::remove_file(c.dir.join(LOGS_STATE)).unwrap();
        let out = sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();
        assert_eq!((out.sent, &out.files), (0, &first.files), "what is here is there already: {:?}", out.warnings);
        assert!(fetched.lock().unwrap().is_empty(), "{:?}", fetched.lock().unwrap());
        assert_eq!(objects.lock().unwrap().len(), 4);
        assert_eq!(DELETED.lock().unwrap().get(&endpoint), None);
    }

    #[test]
    fn a_missing_or_empty_logs_dir_or_another_root_lists_what_the_index_knows() {
        let d = tempfile::tempdir().unwrap();
        let (root, c, s3, objects, fetched, _) = log_fixture(d.path());
        old_log(&root, "a.log", "a\n");
        old_log(&root, "b.log", "b\n");
        let first = sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();
        let logs = root.dir.join("logs");
        let away = d.path().join("away");
        std::fs::rename(&logs, &away).unwrap();
        // A fresh data root sharing the backup directory, then this root with logs/ gone and empty.
        let other = Root::new(d.path().join("empty-root"));
        other.ensure().unwrap();
        for (r, make) in [(&other, false), (&root, false), (&root, true)] {
            if make {
                std::fs::create_dir_all(&logs).unwrap();
            }
            let out = sync_logs_at(r, &c, &s3, chrono::Utc::now()).unwrap();
            assert_eq!(out.files, first.files, "{:?}", out.warnings);
            assert!(out.warnings.iter().any(|w| w.contains("missing or empty")), "{:?}", out.warnings);
            assert_eq!(read_log_index(&c).logs.len(), 2, "the records stay");
            assert!(gone_records(&c).is_empty());
        }
        // Only what the store confirms, by size.
        let b = content_key("b.log", "b\n");
        objects.lock().unwrap().insert(b.clone(), b"cut".to_vec());
        let out = sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();
        assert_eq!(keys_of(&out.files), [content_key("a.log", "a\n")]);
        // And with its log back, that one goes up again.
        std::fs::remove_dir(&logs).unwrap();
        std::fs::rename(&away, &logs).unwrap();
        let back = sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();
        assert_eq!((back.sent, &back.files), (1, &first.files), "{:?}", back.warnings);
        assert_eq!(objects.lock().unwrap()[&b], zst("b\n").0);
        assert!(fetched.lock().unwrap().is_empty());
        // A host with no index and no logs lists none, and says so.
        std::fs::remove_file(c.dir.join(LOGS_STATE)).unwrap();
        let none = sync_logs_at(&other, &c, &s3, chrono::Utc::now()).unwrap();
        assert!(none.files.is_empty());
        assert!(none.warnings.iter().any(|w| w.contains("lists none")), "{:?}", none.warnings);
    }

    #[test]
    fn a_gone_record_is_written_once_and_a_half_written_line_is_closed_off() {
        let d = tempfile::tempdir().unwrap();
        let c = a_config(d.path(), "http://127.0.0.1:9".into());
        std::fs::create_dir_all(&c.dir).unwrap();
        let rec = |key: &str| LogRecord { local_size: 1, local_mtime: 1, key: key.into(), size: 1, sha256: "s".into() };
        let (a, b) = (rec("k1"), rec("k2"));
        record_gone(&c, &[("a", &a)], 1).unwrap();
        // A process that died part way through writing b's line.
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(c.dir.join(LOGS_GONE)).unwrap().write_all(b"{\"rel\":\"b\",\"ke").unwrap();
        record_gone(&c, &[("a", &a), ("b", &b)], 2).unwrap();
        record_gone(&c, &[("a", &a), ("b", &b)], 3).unwrap();
        let got: Vec<(String, i64)> = gone_records(&c).into_iter().map(|g| (g.rel, g.noticed)).collect();
        assert_eq!(got, [("a".to_string(), 1), ("b".to_string(), 2)]);
    }

    #[test]
    fn an_older_backup_and_a_new_one_fetch_a_log_under_its_own_name() {
        let d = tempfile::tempdir().unwrap();
        let (root, c, s3, objects, _fetched, _) = log_fixture(d.path());
        old_log(&root, "old.log", "the old log\n");
        old_log(&root, "keep.log", "a kept log\n");
        let first = sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261201T000000Z.tar.gz";
        let tarball = b"an older backup tarball".to_vec();
        let mut files = first.files.clone();
        // One object named as before the content was in the name.
        let (legacy, sha256) = zst("a legacy log\n");
        files.push(ManifestFile { key: "mf/logs/r/3.log.zst".into(), size: legacy.len() as u64, sha256 });
        objects.lock().unwrap().insert("mf/logs/r/3.log.zst".into(), legacy);
        files.push(ManifestFile { key: format!("mf/{name}"), size: tarball.len() as u64, sha256: sha256_hex(&tarball) });
        files.sort_by(|a, b| a.key.cmp(&b.key));
        let m = Manifest { v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-01T00:00:00Z".into(), base: None, files };
        objects.lock().unwrap().insert(format!("mf/{name}"), tarball);
        objects.lock().unwrap().insert(format!("mf/{name}.manifest"), sign_manifest(&key, &m).unwrap().into_bytes());
        // old.log goes, and comes to mean something else.
        old_log(&root, "old.log", "another log of that name\n");
        sync_logs_at(&root, &c, &s3, chrono::Utc::now()).unwrap();

        let fp = test_key_fingerprint(&c);
        let into = d.path().join("fetched");
        let said = fetch(&c, Some(name), &into, Some(&fp), true, None, None).unwrap();
        assert!(said.contains("3 log(s)"), "{said}");
        assert_eq!(std::fs::read_to_string(into.join("logs/r/3.log")).unwrap(), "a legacy log\n");
        assert_eq!(std::fs::read_to_string(into.join("logs/old.log")).unwrap(), "the old log\n");
        assert!(into.join("logs/old.log.zst").is_file(), "where restore.sh looks for it");
        let manifest = into.join(format!("{name}.manifest"));
        let v = verify_files(&manifest, &into, Some(&fp), Some(name)).unwrap();
        assert!(v.contains("1 file(s)") && v.contains("3 log(s)"), "{v}");
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("3 log(s)") && !v.contains("missing"), "{v}");
        // A bad object is named by the file it is in here, which its key no longer spells.
        std::fs::write(into.join("logs/keep.log.zst"), b"bad").unwrap();
        for e in [verify_files(&manifest, &into, Some(&fp), Some(name)), fetch(&c, Some(name), &into, Some(&fp), true, None, None)] {
            let e = format!("{:#}", e.unwrap_err());
            assert!(e.contains("logs/keep.log.zst") && e.contains("sha256"), "{e}");
        }
    }

    #[test]
    fn log_problems_are_warnings_and_still_write_the_manifest() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        stand_in_mf();
        let (endpoint, objects) = fake_s3_failing_put("zbad.log");
        let c = a_config(d.path(), endpoint);
        let logs = root.dir.join("logs/r");
        std::fs::create_dir_all(&logs).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        for n in ["good.log", "zbad.log", "zzgood.log"] {
            let p = logs.join(n);
            std::fs::write(&p, format!("{n} contents\n")).unwrap();
            std::fs::File::open(&p).unwrap().set_modified(old).unwrap();
        }
        let unsafe_name = root.dir.join("logs").join("bad\\name.log");
        std::fs::write(&unsafe_name, "unsafe\n").unwrap();
        std::os::unix::fs::symlink(root.dir.join("logs/missing-target"), root.dir.join("logs/a-unreadable.log")).unwrap();
        let said = run_once(&root, &c).unwrap();
        assert!(said.contains("CI log warning(s)"), "{said}");
        assert!(said.contains("unsafe path") && said.contains("unreadable CI log"), "{said}");
        assert!(said.contains("stopped the CI log pass at r/zbad.log") && said.contains("logs/r/zbad.log.~"), "{said}");
        let status_text = std::fs::read_to_string(c.dir.join(LOGS_STATUS)).unwrap();
        assert!(status_text.contains("stopped the CI log pass at r/zbad.log") && status_text.contains("unsafe path"), "{status_text}");
        let st = crate::scrub::status(&root, &c).unwrap();
        assert!(st.text().contains("last backup CI log warning(s)") && st.last_log_warnings.as_deref().is_some_and(|w| w.contains("zbad.log")), "{}", st.text());
        // What went up stays, what was not reached did not go up, and the backup still signed
        // a manifest listing the log objects that exist.
        let o = objects.lock().unwrap();
        let good = content_key("r/good.log", "good.log contents\n");
        assert_eq!(o.keys().filter(|k| k.starts_with("mf/logs/")).collect::<Vec<_>>(), [&good]);
        let manifest_key = "mf/mf-backup-20261130T000000Z.tar.gz.manifest";
        let mtext = String::from_utf8(o[manifest_key].clone()).unwrap();
        let pk = parse_public_key(&std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap()).unwrap();
        let m = verify_manifest(&mtext, &pk).unwrap();
        let logs_listed: Vec<&str> = m.files.iter().filter(|f| f.key.starts_with("mf/logs/")).map(|f| f.key.as_str()).collect();
        assert_eq!(logs_listed, [good.as_str()], "{logs_listed:?}");
    }

    #[test]
    fn fetch_decompresses_log_objects_and_verify_restore_checks_them() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261201T000000Z.tar.gz";
        let tarball = b"tarball bytes".to_vec();
        let log = b"the job's log line\n".repeat(20);
        let log_zst = zstd::stream::encode_all(&log[..], 3).unwrap();
        let mk = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-01T00:00:00Z".into(), base: None,
            files: vec![mk(&format!("mf/{name}"), &tarball), mk("mf/logs/r/1-ci.test.log.zst", &log_zst)],
        };
        objects.lock().unwrap().insert(format!("mf/{name}"), tarball);
        objects.lock().unwrap().insert("mf/logs/r/1-ci.test.log.zst".into(), log_zst.clone());
        objects.lock().unwrap().insert(format!("mf/{name}.manifest"), sign_manifest(&key, &m).unwrap().into_bytes());
        let into = d.path().join("fetched");
        let said = fetch(&c, None, &into, Some(&fp), true, None, None).unwrap();
        assert!(said.contains("1 log(s)") && said.contains("0 package file(s)"), "{said}");
        assert_eq!(std::fs::read(into.join("logs/r/1-ci.test.log")).unwrap(), log, "decompressed log beside the fetched objects");
        assert_eq!(std::fs::read(into.join("logs/r/1-ci.test.log.zst")).unwrap(), log_zst, "the signed zstd object stays for verification");
        let manifest = into.join(format!("{name}.manifest"));
        verify_files(&manifest, &into, Some(&fp), Some(name)).unwrap();
        let said = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(said.contains("1 log(s)"), "{said}");

        // A tampered decompressed copy is refused; restoring it again from the verified object passes.
        let plain = into.join("logs/r/1-ci.test.log");
        let good_plain = std::fs::read(&plain).unwrap();
        std::fs::write(&plain, b"tampered log").unwrap();
        let e = format!("{:#}", verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap_err());
        assert!(e.contains("1-ci.test.log") && e.contains("does not match"), "{e}");
        std::fs::write(&plain, &good_plain).unwrap();
        // A tampered zstd object is refused against the signed manifest.
        let zst = into.join("logs/r/1-ci.test.log.zst");
        let good_zst = std::fs::read(&zst).unwrap();
        std::fs::write(&zst, b"not zstd").unwrap();
        let e = format!("{:#}", verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap_err());
        assert!(e.contains("1-ci.test.log.zst") && e.contains("sha256"), "{e}");
        std::fs::write(&zst, &good_zst).unwrap();
        // Without the fetched logs (a tarball+manifest copied alone, no logs/ directory), restore
        // still permits the core backup.
        std::fs::remove_dir_all(into.join("logs")).unwrap();
        verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
    }

    fn put_signed(objects: &FakeObjects, key: &Ed25519KeyPair, m: &Manifest) {
        objects.lock().unwrap().insert(format!("mf/{}.manifest", m.backup), sign_manifest(key, m).unwrap().into_bytes());
    }

    fn flip_byte(path: &Path) {
        let mut b = std::fs::read(path).unwrap();
        assert!(!b.is_empty(), "{} is empty", path.display());
        b[0] ^= 1;
        std::fs::write(path, b).unwrap();
    }

    #[test]
    fn fetch_runs_its_stages_in_order_and_prints_one_progress_line_per_stage() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects, fetched) = fake_s3_counted();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let full = "mf-backup-20261201T000000Z.tar.gz";
        let daily = "mf-backup-20261202T000000Z.tar.gz";
        let full_tar = b"a full tarball".to_vec();
        let daily_tar = b"a daily tarball".to_vec();
        let log_a = b"the first log\n".to_vec();
        let log_b = b"the second log\n".to_vec();
        let log_a_zst = zstd::stream::encode_all(&log_a[..], 3).unwrap();
        let log_b_zst = zstd::stream::encode_all(&log_b[..], 3).unwrap();
        let kit_restore = b"#!/bin/sh\n".to_vec();
        let kit_guide = b"restore guide".to_vec();
        let tool = b"the mf binary".to_vec();
        let pkg_a = b"package a".to_vec();
        let pkg_b = b"package b".to_vec();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let full_m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: full.into(), created: "2026-12-01T00:00:00Z".into(), base: None,
            files: vec![mkf(&format!("mf/{full}"), &full_tar)],
        };
        // The real newest manifest lists logs first; the fetch must still do tarballs and kit first.
        let daily_m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: daily.into(), created: "2026-12-02T00:00:00Z".into(), base: Some(full.into()),
            files: vec![
                mkf("mf/logs/r/a.log.zst", &log_a_zst),
                mkf("mf/packages/p/v1/a", &pkg_a),
                mkf(&format!("mf/kits/{daily}/restore.sh"), &kit_restore),
                mkf("mf/logs/r/b.log.zst", &log_b_zst),
                mkf("mf/packages/p/v1/b", &pkg_b),
                mkf(&format!("mf/kits/{daily}/RESTORE.md"), &kit_guide),
                mkf("mf/tools/mf-abc", &tool),
                mkf(&format!("mf/{daily}"), &daily_tar),
            ],
        };
        {
            let mut o = objects.lock().unwrap();
            for (k, v) in [
                (format!("mf/{full}"), full_tar.clone()),
                (format!("mf/{daily}"), daily_tar.clone()),
                ("mf/packages/p/v1/a".into(), pkg_a.clone()),
                ("mf/packages/p/v1/b".into(), pkg_b.clone()),
                (format!("mf/kits/{daily}/restore.sh"), kit_restore.clone()),
                (format!("mf/kits/{daily}/RESTORE.md"), kit_guide.clone()),
                ("mf/tools/mf-abc".into(), tool.clone()),
                ("mf/logs/r/a.log.zst".into(), log_a_zst.clone()),
                ("mf/logs/r/b.log.zst".into(), log_b_zst.clone()),
            ] {
                o.insert(k, v);
            }
        }
        put_signed(&objects, &key, &full_m);
        put_signed(&objects, &key, &daily_m);
        fetched.lock().unwrap().clear();
        let into = d.path().join("fetched");
        let mut lines = Vec::new();
        let req = FetchRequest { name: None, into: &into, logs: true, config: Some(Path::new("fetch.toml")), root: None, key_fingerprint: Some(&fp) };
        let f = fetch_with(&c, &req, |text| expected_key_for(text, Some(&fp)), |line| lines.push(line.to_string())).unwrap();
        assert!(f.summary.contains("2 log(s)") && f.summary.contains("2 package file(s)"), "{}", f.summary);
        assert_eq!(std::fs::read(into.join("logs/r/a.log")).unwrap(), log_a);
        assert_eq!(std::fs::read(into.join("logs/r/b.log")).unwrap(), log_b);

        let keys = fetched.lock().unwrap().clone();
        let stage = |k: &str| -> u8 {
            if k.ends_with(".manifest") {
                0
            } else if k == format!("mf/{daily}") || k == format!("mf/{full}") {
                1
            } else if k.starts_with("mf/kits/") || k.starts_with("mf/tools/") {
                2
            } else if k.starts_with("mf/packages/") {
                3
            } else if k.starts_with("mf/logs/") {
                4
            } else {
                panic!("unexpected fetch {k}")
            }
        };
        let stages: Vec<u8> = keys.iter().map(|k| stage(k)).collect();
        assert!(stages.windows(2).all(|w| w[0] <= w[1]), "files fetched out of stage order: {keys:?}");
        assert_eq!(stages.iter().filter(|&&s| s == 0).count(), 2, "{keys:?}");
        assert_eq!(stages.iter().filter(|&&s| s == 1).count(), 2, "{keys:?}");
        assert_eq!(stages.iter().filter(|&&s| s == 2).count(), 3, "{keys:?}");
        assert_eq!(stages.iter().filter(|&&s| s == 3).count(), 2, "{keys:?}");
        assert_eq!(stages.iter().filter(|&&s| s == 4).count(), 2, "{keys:?}");
        // Manifests as today: newest first, then its base; tarballs: newest then the chain's older.
        assert_eq!(keys[0], format!("mf/{daily}.manifest"));
        assert_eq!(keys[1], format!("mf/{full}.manifest"));
        let tars: Vec<&String> = keys.iter().filter(|k| stage(k) == 1).collect();
        assert_eq!(tars, [&format!("mf/{daily}"), &format!("mf/{full}")]);

        assert_eq!(lines.len(), 5, "one line per stage: {lines:?}");
        assert_eq!(lines[0], "mf backup fetch: manifests: 2 manifest(s)");
        assert!(lines[1].starts_with("mf backup fetch: tarballs: 2 file(s), ") && lines[1].contains(&(full_tar.len() + daily_tar.len()).to_string()), "{:?}", lines[1]);
        assert!(lines[2].starts_with("mf backup fetch: restore kit: 3 file(s), "), "{:?}", lines[2]);
        assert!(lines[3].starts_with("mf backup fetch: packages: 2 file(s), "), "{:?}", lines[3]);
        assert!(lines[4].starts_with("mf backup fetch: logs: 2 log(s), "), "{:?}", lines[4]);
    }

    #[test]
    fn fetch_downloads_packages_and_logs_a_few_at_a_time_up_to_the_fixed_limit() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects, state) = fake_s3_concurrent(std::time::Duration::from_millis(60));
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261209T000000Z.tar.gz";
        let tarball = b"tarball".to_vec();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let mut files = vec![mkf(&format!("mf/{name}"), &tarball)];
        {
            let mut o = objects.lock().unwrap();
            o.insert(format!("mf/{name}"), tarball);
            for i in 0..8 {
                let pkg = format!("package {i}");
                let pkey = format!("mf/packages/p/v1/{i}");
                o.insert(pkey.clone(), pkg.as_bytes().to_vec());
                files.push(mkf(&pkey, pkg.as_bytes()));
                let log = format!("log {i}\n").repeat(3);
                let zst = zstd::stream::encode_all(log.as_bytes(), 3).unwrap();
                let lkey = format!("mf/logs/r/{i}.log.zst");
                files.push(mkf(&lkey, &zst));
                o.insert(lkey, zst);
            }
        }
        let m = Manifest { v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-09T00:00:00Z".into(), base: None, files };
        put_signed(&objects, &key, &m);
        fetch(&c, None, &d.path().join("fetched"), Some(&fp), true, None, None).unwrap();
        let peak = state.lock().unwrap().1;
        assert!(peak >= 2, "packages and logs download several at a time: peak {peak}");
        assert!(peak <= FETCH_DOWNLOAD_THREADS, "the fixed limit is {FETCH_DOWNLOAD_THREADS}, peak {peak}");
    }

    #[test]
    fn fetch_without_logs_says_what_was_left_out_and_logs_adds_them_later_and_resumes() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects, fetched) = fake_s3_counted();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261206T000000Z.tar.gz";
        let tarball = b"the backup tarball".to_vec();
        let pkg = b"a package file".to_vec();
        let kit = b"#!/bin/sh\nrestore\n".to_vec();
        let log_a = b"log a contents\n".to_vec();
        let log_b = b"log b contents\n".to_vec();
        let log_a_zst = zstd::stream::encode_all(&log_a[..], 3).unwrap();
        let log_b_zst = zstd::stream::encode_all(&log_b[..], 3).unwrap();
        let log_bytes = log_a_zst.len() + log_b_zst.len();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-06T00:00:00Z".into(), base: None,
            files: vec![
                mkf("mf/logs/r/a.log.zst", &log_a_zst),
                mkf("mf/logs/r/b.log.zst", &log_b_zst),
                mkf("mf/packages/p/v1/f", &pkg),
                mkf(&format!("mf/kits/{name}/RESTORE.md"), &kit),
                mkf(&format!("mf/{name}"), &tarball),
            ],
        };
        {
            let mut o = objects.lock().unwrap();
            for (k, v) in [
                (format!("mf/{name}"), tarball.clone()),
                ("mf/packages/p/v1/f".into(), pkg.clone()),
                (format!("mf/kits/{name}/RESTORE.md"), kit.clone()),
                ("mf/logs/r/a.log.zst".into(), log_a_zst.clone()),
                ("mf/logs/r/b.log.zst".into(), log_b_zst.clone()),
            ] {
                o.insert(k, v);
            }
        }
        put_signed(&objects, &key, &m);
        let out = d.path().join("fetched");
        fetched.lock().unwrap().clear();

        // No --logs: manifests, tarball, kit and package only; the summary gives the count, bytes
        // and the same command with --logs added.
        let mut lines = Vec::new();
        let req = FetchRequest { name: None, into: &out, logs: false, config: Some(Path::new("fetch.toml")), root: None, key_fingerprint: Some(&fp) };
        let f = fetch_with(&c, &req, |text| expected_key_for(text, Some(&fp)), |line| lines.push(line.to_string())).unwrap();
        let said = f.summary;
        assert!(said.contains(&format!("2 log object(s) ({log_bytes} bytes) left out")), "{said}");
        assert!(said.contains("mf backup fetch --logs"), "{said}");
        assert!(said.contains("--config fetch.toml") && said.contains(&format!("--key-fingerprint {fp}")), "{said}");
        assert!(said.contains(&format!("--into {}", out.display())), "{said}");
        assert!(lines.iter().any(|l| l.contains("logs: skipped") && l.contains("2 log object(s)")), "{lines:?}");
        let keys = fetched.lock().unwrap().clone();
        assert!(!keys.iter().any(|k| k.starts_with("mf/logs/")), "no log requested without --logs: {keys:?}");
        assert!(out.join(name).is_file() && out.join("packages/p/v1/f").is_file());
        assert!(!out.join("logs").exists(), "no logs directory without --logs");

        // The same command with --logs adds them into the same directory, keeping verified files.
        fetched.lock().unwrap().clear();
        let said = fetch(&c, None, &out, Some(&fp), true, Some(Path::new("fetch.toml")), None).unwrap();
        assert!(said.contains("2 log(s)") && said.contains("file(s) already there"), "{said}");
        let keys = fetched.lock().unwrap().clone();
        assert!(!keys.iter().any(|k| k == &format!("mf/{name}")), "tarball already verified is not fetched again: {keys:?}");
        assert!(!keys.iter().any(|k| k.starts_with("mf/packages/") || k.starts_with("mf/kits/")), "{keys:?}");
        assert_eq!(keys.iter().filter(|k| k.starts_with("mf/logs/")).count(), 2, "{keys:?}");
        assert_eq!(std::fs::read_to_string(out.join("logs/r/a.log")).unwrap(), "log a contents\n");
        assert_eq!(std::fs::read_to_string(out.join("logs/r/b.log")).unwrap(), "log b contents\n");

        // Again: no log object is requested; everything is already there and verified.
        fetched.lock().unwrap().clear();
        let said = fetch(&c, None, &out, Some(&fp), true, Some(Path::new("fetch.toml")), None).unwrap();
        assert!(said.contains("2 log(s)") && said.contains("file(s) already there"), "{said}");
        let keys = fetched.lock().unwrap().clone();
        assert!(keys.iter().all(|k| k.ends_with(".manifest")), "only the manifests are fetched again: {keys:?}");

        // Resume an interrupted --logs fetch: one pair missing is fetched; the other is kept.
        std::fs::remove_file(out.join("logs/r/b.log")).unwrap();
        std::fs::remove_file(out.join("logs/r/b.log.zst")).unwrap();
        fetched.lock().unwrap().clear();
        let said = fetch(&c, None, &out, Some(&fp), true, None, None).unwrap();
        assert!(said.contains("2 log(s)"), "{said}");
        let keys = fetched.lock().unwrap().clone();
        assert!(keys.iter().any(|k| k == "mf/logs/r/b.log.zst"), "{keys:?}");
        assert!(!keys.iter().any(|k| k == "mf/logs/r/a.log.zst"), "verified a.log.zst is kept: {keys:?}");
        assert_eq!(std::fs::read_to_string(out.join("logs/r/b.log")).unwrap(), "log b contents\n");

        // Interrupted after the object was stored but before decompression: the verified zstd
        // object is kept and its plain copy is restored without fetching the object again.
        std::fs::remove_file(out.join("logs/r/a.log")).unwrap();
        fetched.lock().unwrap().clear();
        fetch(&c, None, &out, Some(&fp), true, None, None).unwrap();
        let keys = fetched.lock().unwrap().clone();
        assert!(!keys.iter().any(|k| k.starts_with("mf/logs/")), "{keys:?}");
        assert_eq!(std::fs::read_to_string(out.join("logs/r/a.log")).unwrap(), "log a contents\n");

        // A file already there that does not match is refused, naming it (never overwritten).
        let good = std::fs::read(out.join("logs/r/a.log.zst")).unwrap();
        flip_byte(&out.join("logs/r/a.log.zst"));
        let e = format!("{:#}", fetch(&c, None, &out, Some(&fp), true, None, None).unwrap_err());
        assert!(e.contains("mf/logs/r/a.log.zst") && e.contains("sha256") && e.contains("delete it and run the same command again"), "{e}");
        std::fs::write(out.join("logs/r/a.log.zst"), &good).unwrap();
        let good = std::fs::read(out.join("logs/r/a.log")).unwrap();
        flip_byte(&out.join("logs/r/a.log"));
        let e = format!("{:#}", fetch(&c, None, &out, Some(&fp), true, None, None).unwrap_err());
        assert!(e.contains("logs/r/a.log") && e.contains("does not match") && e.contains("delete it and run the same command again"), "{e}");
        std::fs::write(out.join("logs/r/a.log"), good).unwrap();
        flip_byte(&out.join("packages/p/v1/f"));
        let e = format!("{:#}", fetch(&c, None, &out, Some(&fp), false, None, None).unwrap_err());
        assert!(e.contains("mf/packages/p/v1/f") && e.contains("sha256"), "{e}");
        flip_byte(&out.join("packages/p/v1/f"));
        flip_byte(&out.join(name));
        let e = format!("{:#}", fetch(&c, None, &out, Some(&fp), false, None, None).unwrap_err());
        assert!(e.contains(&format!("mf/{name}")) && e.contains("sha256"), "{e}");
        flip_byte(&out.join(name));
    }

    #[test]
    fn fetch_refuses_a_wrong_tarball_package_or_log_in_the_store_by_its_sha256() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects, _fetched) = fake_s3_counted();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261207T000000Z.tar.gz";
        let tarball = b"the tarball".to_vec();
        let pkg = b"the package".to_vec();
        let log = b"the log\n".repeat(5);
        let log_zst = zstd::stream::encode_all(&log[..], 3).unwrap();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-07T00:00:00Z".into(), base: None,
            files: vec![
                mkf("mf/logs/r/1-ci.test.log.zst", &log_zst),
                mkf("mf/packages/p/v1/f", &pkg),
                mkf(&format!("mf/{name}"), &tarball),
            ],
        };
        {
            let mut o = objects.lock().unwrap();
            o.insert(format!("mf/{name}"), tarball.clone());
            o.insert("mf/packages/p/v1/f".into(), pkg);
            o.insert("mf/logs/r/1-ci.test.log.zst".into(), log_zst);
        }
        put_signed(&objects, &key, &m);
        let good = objects.lock().unwrap().clone();
        // Same-size damage in the store still fails the sha256 check and names the file; a
        // downloaded file that fails is not left under its final name.
        for (label, key_name, rel, logs) in [
            ("log", "mf/logs/r/1-ci.test.log.zst".to_string(), "logs/r/1-ci.test.log.zst", true),
            ("package", "mf/packages/p/v1/f".to_string(), "packages/p/v1/f", false),
            ("tarball", format!("mf/{name}"), name, false),
        ] {
            *objects.lock().unwrap() = good.clone();
            let mut bad = good[&key_name].clone();
            assert!(!bad.is_empty());
            bad[0] ^= 1;
            objects.lock().unwrap().insert(key_name.clone(), bad);
            let out = d.path().join(format!("bad-{label}"));
            let e = format!("{:#}", fetch(&c, None, &out, Some(&fp), logs, None, None).unwrap_err());
            assert!(e.contains(&key_name) && e.contains("sha256"), "{label}: {e}");
            let dest = out.join(rel);
            assert!(!dest.exists(), "{label}: a file that failed its hash is not left: {}", dest.display());
            let mut part = dest.as_os_str().to_os_string();
            part.push(".part");
            assert!(!PathBuf::from(part).exists(), "{label}: no .part is left");
        }
        // And the store still verifies when they are restored.
        *objects.lock().unwrap() = good;
        fetch(&c, None, &d.path().join("good"), Some(&fp), true, None, None).unwrap();
    }

    #[test]
    fn verify_restore_takes_no_logs_or_part_of_them_and_checks_every_present_one() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects, _fetched) = fake_s3_counted();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261208T000000Z.tar.gz";
        let tarball = b"the tarball".to_vec();
        let log_a = b"log a\n".to_vec();
        let log_b = b"log b\n".to_vec();
        let log_a_zst = zstd::stream::encode_all(&log_a[..], 3).unwrap();
        let log_b_zst = zstd::stream::encode_all(&log_b[..], 3).unwrap();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-08T00:00:00Z".into(), base: None,
            files: vec![
                mkf(&format!("mf/{name}"), &tarball),
                mkf("mf/logs/r/a.log.zst", &log_a_zst),
                mkf("mf/logs/r/b.log.zst", &log_b_zst),
            ],
        };
        objects.lock().unwrap().insert(format!("mf/{name}"), tarball);
        objects.lock().unwrap().insert("mf/logs/r/a.log.zst".into(), log_a_zst);
        objects.lock().unwrap().insert("mf/logs/r/b.log.zst".into(), log_b_zst);
        put_signed(&objects, &key, &m);
        let into = d.path().join("fetched");
        fetch(&c, None, &into, Some(&fp), true, None, None).unwrap();
        let manifest = into.join(format!("{name}.manifest"));
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("2 log(s)") && !v.contains("missing"), "{v}");

        // One log gone from a partly filled logs/: counted and named missing, not an error.
        std::fs::remove_file(into.join("logs/r/b.log")).unwrap();
        std::fs::remove_file(into.join("logs/r/b.log.zst")).unwrap();
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("1 log(s)") && v.contains("1 log(s) missing: logs/r/b.log"), "{v}");
        // The log that is there must still match.
        let good = std::fs::read(into.join("logs/r/a.log")).unwrap();
        flip_byte(&into.join("logs/r/a.log"));
        let e = format!("{:#}", verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap_err());
        assert!(e.contains("logs/r/a.log") && e.contains("does not match"), "{e}");
        std::fs::write(into.join("logs/r/a.log"), &good).unwrap();

        // No logs at all: both are counted missing (the count alone, no names), still no error.
        std::fs::remove_file(into.join("logs/r/a.log")).unwrap();
        std::fs::remove_file(into.join("logs/r/a.log.zst")).unwrap();
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("2 log(s) missing") && !v.contains("logs/r/"), "{v}");
        std::fs::remove_dir_all(into.join("logs")).unwrap();
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("2 log(s) missing") && !v.contains("logs/r/"), "{v}");

        // A plain log without its signed zstd object cannot be checked: refused, naming it.
        std::fs::create_dir_all(into.join("logs/r")).unwrap();
        std::fs::write(into.join("logs/r/a.log"), b"unaligned plain log").unwrap();
        let e = format!("{:#}", verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap_err());
        assert!(e.contains("logs/r/a.log") && e.contains("signed log object"), "{e}");
        std::fs::remove_file(into.join("logs/r/a.log")).unwrap();

        // A verified zstd object whose decompressed copy is missing: that log is counted missing.
        std::fs::write(into.join("logs/r/a.log.zst"), objects.lock().unwrap().get("mf/logs/r/a.log.zst").unwrap()).unwrap();
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("2 log(s) missing") && !v.contains("logs/r/"), "{v}");
        // A present but tampered zstd object is refused against its signed sha256.
        let good_zst = std::fs::read(into.join("logs/r/a.log.zst")).unwrap();
        flip_byte(&into.join("logs/r/a.log.zst"));
        let e = format!("{:#}", verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap_err());
        assert!(e.contains("logs/r/a.log.zst") && e.contains("sha256"), "{e}");
        std::fs::write(into.join("logs/r/a.log.zst"), good_zst).unwrap();
    }

    #[test]
    fn verify_files_takes_a_backup_fetched_without_logs_and_still_requires_packages_and_kit() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects, _fetched) = fake_s3_counted();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261210T000000Z.tar.gz";
        let tarball = b"the tarball".to_vec();
        let pkg = b"the package".to_vec();
        let kit = b"#!/bin/sh\n".to_vec();
        let log_a = b"log a\n".to_vec();
        let log_b = b"log b\n".to_vec();
        let log_a_zst = zstd::stream::encode_all(&log_a[..], 3).unwrap();
        let log_b_zst = zstd::stream::encode_all(&log_b[..], 3).unwrap();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-10T00:00:00Z".into(), base: None,
            files: vec![
                mkf("mf/logs/r/a.log.zst", &log_a_zst),
                mkf("mf/logs/r/b.log.zst", &log_b_zst),
                mkf("mf/packages/p/v1/f", &pkg),
                mkf(&format!("mf/kits/{name}/RESTORE.md"), &kit),
                mkf(&format!("mf/{name}"), &tarball),
            ],
        };
        {
            let mut o = objects.lock().unwrap();
            for (k, v) in [
                (format!("mf/{name}"), tarball),
                ("mf/packages/p/v1/f".into(), pkg),
                (format!("mf/kits/{name}/RESTORE.md"), kit),
                ("mf/logs/r/a.log.zst".into(), log_a_zst),
                ("mf/logs/r/b.log.zst".into(), log_b_zst),
            ] {
                o.insert(k, v);
            }
        }
        put_signed(&objects, &key, &m);
        let into = d.path().join("fetched");
        fetch(&c, None, &into, Some(&fp), false, None, None).unwrap();
        let manifest = into.join(format!("{name}.manifest"));
        let v = verify_files(&manifest, &into, Some(&fp), Some(name)).unwrap();
        assert!(v.contains("3 file(s)") && v.contains("2 log(s) missing") && !v.contains("logs/r/"), "{v}");
        // Everything else in the manifest is still required: a missing package or kit file refuses.
        let pkg_path = into.join("packages/p/v1/f");
        let good = std::fs::read(&pkg_path).unwrap();
        std::fs::remove_file(&pkg_path).unwrap();
        let e = format!("{:#}", verify_files(&manifest, &into, Some(&fp), Some(name)).unwrap_err());
        assert!(e.contains("mf/packages/p/v1/f") && e.contains("missing"), "{e}");
        std::fs::write(&pkg_path, good).unwrap();
        let kit_path = into.join(format!("kits/{name}/RESTORE.md"));
        let good = std::fs::read(&kit_path).unwrap();
        std::fs::remove_file(&kit_path).unwrap();
        let e = format!("{:#}", verify_files(&manifest, &into, Some(&fp), Some(name)).unwrap_err());
        assert!(e.contains(&format!("mf/kits/{name}/RESTORE.md")) && e.contains("missing"), "{e}");
        std::fs::write(&kit_path, good).unwrap();
        // With logs fetched, verify_files checks them like verify_restore: present ones must match.
        fetch(&c, None, &into, Some(&fp), true, None, None).unwrap();
        let v = verify_files(&manifest, &into, Some(&fp), Some(name)).unwrap();
        assert!(v.contains("3 file(s)") && v.contains("2 log(s)") && !v.contains("missing"), "{v}");
        flip_byte(&into.join("logs/r/a.log"));
        let e = format!("{:#}", verify_files(&manifest, &into, Some(&fp), Some(name)).unwrap_err());
        assert!(e.contains("logs/r/a.log") && e.contains("does not match"), "{e}");
    }

    #[test]
    fn the_logs_command_always_names_the_backup_just_fetched() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects, fetched) = fake_s3_counted();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let first = "mf-backup-20261211T000000Z.tar.gz";
        let second = "mf-backup-20261212T000000Z.tar.gz";
        let first_tar = b"the first tarball".to_vec();
        let second_tar = b"the second tarball".to_vec();
        let first_log = b"the first log\n".to_vec();
        let second_log = b"the second log\n".to_vec();
        let first_log_zst = zstd::stream::encode_all(&first_log[..], 3).unwrap();
        let second_log_zst = zstd::stream::encode_all(&second_log[..], 3).unwrap();
        let first_kit = b"#!/bin/sh\n".to_vec();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let m1 = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: first.into(), created: "2026-12-11T00:00:00Z".into(), base: None,
            files: vec![
                mkf("mf/logs/r/first.log.zst", &first_log_zst),
                mkf(&format!("mf/kits/{first}/RESTORE.md"), &first_kit),
                mkf(&format!("mf/{first}"), &first_tar),
            ],
        };
        {
            let mut o = objects.lock().unwrap();
            o.insert(format!("mf/{first}"), first_tar);
            o.insert(format!("mf/kits/{first}/RESTORE.md"), first_kit);
            o.insert("mf/logs/r/first.log.zst".into(), first_log_zst);
        }
        put_signed(&objects, &key, &m1);
        let out = d.path().join("fetched");
        let mut lines = Vec::new();
        let req = FetchRequest { name: None, into: &out, logs: false, config: Some(Path::new("fetch.toml")), root: None, key_fingerprint: Some(&fp) };
        let said = fetch_with(&c, &req, |text| expected_key_for(text, Some(&fp)), |line| lines.push(line.to_string())).unwrap().summary;
        let cmd = said.split("bring them with: ").nth(1).expect("summary prints the logs command").trim().to_string();
        assert!(cmd.contains(&format!("--name {first}")), "the logs command names the backup just fetched: {cmd}");
        // A newer backup appears in the store before the printed command is run.
        let m2 = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: second.into(), created: "2026-12-12T00:00:00Z".into(), base: None,
            files: vec![
                mkf("mf/logs/r/second.log.zst", &second_log_zst),
                mkf(&format!("mf/{second}"), &second_tar),
            ],
        };
        {
            let mut o = objects.lock().unwrap();
            o.insert(format!("mf/{second}"), second_tar);
            o.insert("mf/logs/r/second.log.zst".into(), second_log_zst);
        }
        put_signed(&objects, &key, &m2);
        let tokens: Vec<&str> = cmd.split_whitespace().collect();
        assert_eq!(&tokens[..3], ["mf", "backup", "fetch"], "{cmd}");
        assert!(tokens.contains(&"--logs"), "{cmd}");
        let flag = |f: &str| -> Option<String> {
            tokens.iter().position(|t| *t == f).and_then(|i| tokens.get(i + 1)).map(|s| s.to_string())
        };
        let name_arg = flag("--name");
        assert_eq!(name_arg.as_deref(), Some(first), "{cmd}");
        fetched.lock().unwrap().clear();
        fetch(
            &c,
            name_arg.as_deref(),
            Path::new(&flag("--into").expect("--into in printed command")),
            flag("--key-fingerprint").as_deref(),
            true,
            flag("--config").as_deref().map(Path::new),
            None,
        )
        .unwrap();
        let keys = fetched.lock().unwrap().clone();
        assert!(keys.iter().any(|k| k == "mf/logs/r/first.log.zst"), "first backup's log fetched: {keys:?}");
        assert!(!keys.iter().any(|k| k.contains("second") || k.contains(&format!("mf/{second}"))), "the printed command requests only the first backup: {keys:?}");
        assert_eq!(std::fs::read_to_string(out.join("logs/r/first.log")).unwrap(), "the first log\n");
        assert!(!out.join("logs/r/second.log").exists(), "no newer backup's logs in the same directory");
    }

    #[test]
    fn verify_restore_names_at_most_ten_missing_logs_and_counts_alone_when_none_are_present() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects, _fetched) = fake_s3_counted();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261213T000000Z.tar.gz";
        let tarball = b"the tarball".to_vec();
        let mkf = |key: &str, bytes: &[u8]| ManifestFile { key: key.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let mut files = vec![mkf(&format!("mf/{name}"), &tarball)];
        objects.lock().unwrap().insert(format!("mf/{name}"), tarball);
        for i in 0..15 {
            let log = format!("log {i}\n").into_bytes();
            let zst = zstd::stream::encode_all(&log[..], 3).unwrap();
            let key = format!("mf/logs/r/{i}.log.zst");
            files.push(mkf(&key, &zst));
            objects.lock().unwrap().insert(key, zst);
        }
        let m = Manifest { v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-13T00:00:00Z".into(), base: None, files };
        put_signed(&objects, &key, &m);
        let into = d.path().join("fetched");
        fetch(&c, None, &into, Some(&fp), false, None, None).unwrap();
        let manifest = into.join(format!("{name}.manifest"));
        // No logs fetched at all: the count alone, no names.
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("15 log(s) missing") && !v.contains("logs/r/"), "{v}");
        assert!(v.len() < 300, "the check result stays one short line: {v}");
        fetch(&c, None, &into, Some(&fp), true, None, None).unwrap();
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("15 log(s)") && !v.contains("missing"), "{v}");
        // Twelve logs gone, three there: the first ten missing are named, then "and 2 more".
        for i in 0..12 {
            std::fs::remove_file(into.join(format!("logs/r/{i}.log"))).unwrap();
            std::fs::remove_file(into.join(format!("logs/r/{i}.log.zst"))).unwrap();
        }
        let v = verify_restore(&manifest, &into, Some(&fp), Some(name), None).unwrap();
        assert!(v.contains("3 log(s)") && v.contains("12 log(s) missing: "), "{v}");
        for i in 0..10 {
            assert!(v.contains(&format!("logs/r/{i}.log")), "missing log {i} is named: {v}");
        }
        assert!(v.contains("logs/r/9.log, and 2 more"), "only the first ten are named: {v}");
        assert!(!v.contains("logs/r/10.log") && !v.contains("logs/r/11.log"), "the rest are only counted: {v}");
    }

    #[test]
    fn fetch_refuses_a_duplicate_file_in_the_newest_manifest() {
        // The newest manifest's own files must be unique (old code bailed "lists X twice"); only
        // the same tarball listed across a chain is deduped.
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        let fp = test_key_fingerprint(&c);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let name = "mf-backup-20261205T000000Z.tar.gz";
        let body = b"daily".to_vec();
        let mkf = |k: &str, bytes: &[u8]| ManifestFile { key: k.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) };
        let pkg = b"pkg".to_vec();
        let m = Manifest {
            v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-05T00:00:00Z".into(), base: None,
            files: vec![mkf("mf/packages/p/v1/f", &pkg), mkf("mf/packages/p/v1/f", &pkg), mkf(&format!("mf/{name}"), &body)],
        };
        objects.lock().unwrap().insert(format!("mf/{name}"), body);
        objects.lock().unwrap().insert(format!("mf/{name}.manifest"), sign_manifest(&key, &m).unwrap().into_bytes());
        objects.lock().unwrap().insert("mf/packages/p/v1/f".into(), pkg);
        let e = format!("{:#}", fetch(&c, None, &d.path().join("out"), Some(&fp), false, None, None).unwrap_err());
        assert!(e.contains("mf/packages/p/v1/f") && e.contains("twice"), "{e}");
    }

    #[test]
    fn manifest_base_must_be_a_bare_tarball_name() {
        let d = tempfile::tempdir().unwrap();
        let (endpoint, objects) = fake_s3();
        let c = a_config(d.path(), endpoint);
        let key = crate::release::load_key(c.signing_key_file.as_ref().unwrap()).unwrap();
        let pk = parse_public_key(&std::fs::read_to_string(c.signing_public_key_file.as_ref().unwrap()).unwrap()).unwrap();
        let name = "mf-backup-20261205T000000Z.tar.gz";
        for bad in ["../mf-backup-20261204T000000Z.tar.gz", "sub/mf-backup-20261204T000000Z.tar.gz", ".."] {
            let f = ManifestFile { key: format!("mf/{name}"), size: 0, sha256: sha256_hex(b"") };
            let m = Manifest {
                v: 1, kind: "mf-backup-manifest".into(), backup: name.into(), created: "2026-12-05T00:00:00Z".into(),
                base: Some(bad.into()), files: vec![f],
            };
            let path = d.path().join(format!("{name}.manifest"));
            std::fs::write(&path, sign_manifest(&key, &m).unwrap()).unwrap();
            let e = format!("{:#}", chain_in_dir(&path, d.path(), &pk).unwrap_err());
            assert!(e.contains("bare backup tarball"), "base {bad:?}: {e}");
            // stored_base (retention) refuses it too.
            objects.lock().unwrap().insert(format!("mf/{name}.manifest"), std::fs::read(&path).unwrap());
            let e = format!("{:#}", stored_base(&Client::new(c.s3.clone()).unwrap(), &pk, &format!("mf/{name}")).unwrap_err());
            assert!(e.contains("bare backup tarball"), "stored base {bad:?}: {e}");
        }
    }
}
