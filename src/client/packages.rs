//! Packages and commits: `mf package ...` and `mf commit`, what an
//! installation that updates itself asks of a build.

use super::{ApiError, Client, SetAuth, agent, enc};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::Duration;

impl Client {
    pub fn commit(&self, repo: &str, rev: &str, since: Option<&str>) -> Result<()> {
        let mut path = format!("/api/repos/{}/commits/{}", enc(repo), enc(rev));
        if let Some(b) = since {
            path.push_str(&format!("?since={}", enc(b)));
        }
        let v = self.get(&path)?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("?");
            let mut s = match v["behind_main"].as_u64() {
                Some(0) => format!("{sha}: main's head"),
                Some(n) => format!("{sha}: on main, {n} commit(s) behind its head"),
                None => format!("{sha}: not on main"),
            };
            if let (Some(b), Some(d)) = (v["since"].as_str(), v["descends"].as_bool()) {
                s.push_str(&format!("\n{} {b}", if d { "descends from" } else { "does not descend from" }));
            }
            s
        });
        Ok(())
    }

    fn version_line(v: &Value) -> String {
        let files: Vec<&str> = v["files"].as_array().into_iter().flatten().filter_map(|f| f["name"].as_str()).collect();
        format!(
            "{} (#{}, {} by {}): {}",
            v["version"].as_str().unwrap_or("?"),
            v["id"],
            v["created"].as_str().unwrap_or("?"),
            v["created_by"].as_str().unwrap_or("?"),
            files.join(", ")
        )
    }

    pub fn package_list(&self, repo: &str, package: Option<&str>) -> Result<()> {
        match package {
            None => {
                let v = self.get(&format!("/api/repos/{}/packages", enc(repo)))?;
                self.print(&v, |v| {
                    let rows: Vec<String> = v.as_array().into_iter().flatten()
                        .map(|p| format!("{} ({} versions)", p["package"].as_str().unwrap_or("?"), p["versions"]))
                        .collect();
                    if rows.is_empty() { "no packages".into() } else { rows.join("\n") }
                });
            }
            Some(p) => {
                let v = self.get(&format!("/api/repos/{}/packages/{}", enc(repo), enc(p)))?;
                self.print(&v, |v| {
                    let rows: Vec<String> = v.as_array().into_iter().flatten().map(Self::version_line).collect();
                    if rows.is_empty() { format!("no versions of {p}") } else { rows.join("\n") }
                });
            }
        }
        Ok(())
    }

    pub fn package_show(&self, repo: &str, package: &str, version: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/packages/{}/{}", enc(repo), enc(package), enc(version)))?;
        self.print(&v, |v| {
            let mut s = Self::version_line(v);
            for f in v["files"].as_array().into_iter().flatten() {
                s.push_str(&format!("\n  {}  {}  {} bytes", f["sha256"].as_str().unwrap_or("?"), f["name"].as_str().unwrap_or("?"), f["size"]));
            }
            s
        });
        Ok(())
    }

    pub fn package_upload(&self, repo: &str, package: &str, version: &str, files: &[std::path::PathBuf]) -> Result<()> {
        let mut out = vec![];
        for f in files {
            let name = f.file_name().and_then(|n| n.to_str()).with_context(|| format!("{}: no file name", f.display()))?;
            let file = std::fs::File::open(f).with_context(|| format!("opening {}", f.display()))?;
            let len = file.metadata()?.len();
            let url = format!("{}/api/repos/{}/packages/{}/{}/{}", self.url.trim_end_matches('/'), enc(repo), enc(package), enc(version), enc(name));
            let res = agent(&self.url).put(&url)
                .set_auth(self.token.as_deref())
                .set("Content-Type", "application/octet-stream")
                .set("Content-Length", &len.to_string())
                .timeout(Duration::from_secs(3600))
                .send(file);
            let v: Value = match res {
                Ok(r) => r.into_json()?,
                Err(ureq::Error::Status(status, r)) => {
                    return Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }).with_context(|| format!("uploading {name}"));
                }
                Err(e) => return Err(e).with_context(|| format!("talking to {}", self.url)),
            };
            if !self.json {
                println!("{}  {}  {} bytes", v["sha256"].as_str().unwrap_or("?"), name, v["size"]);
            }
            out.push(v);
        }
        if self.json {
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Ok(())
    }

    pub fn package_download(&self, repo: &str, package: &str, version: &str, file: &str, output: Option<&std::path::Path>) -> Result<()> {
        use sha2::Digest;
        let info = self.get(&format!("/api/repos/{}/packages/{}/{}", enc(repo), enc(package), enc(version)))?;
        let want = info["files"].as_array().into_iter().flatten()
            .find(|f| f["name"] == file)
            .and_then(|f| f["sha256"].as_str().map(str::to_string))
            .with_context(|| format!("{package} {version} has no file {file}"))?;
        let dest = output.map(std::path::Path::to_path_buf).unwrap_or_else(|| file.into());
        let url = format!("/api/repos/{}/packages/{}/{}/{}", enc(repo), enc(package), enc(version), enc(file));
        let res = agent(&self.url).get(&format!("{}{url}", self.url.trim_end_matches('/')))
            .set_auth(self.token.as_deref())
            .timeout(Duration::from_secs(3600))
            .call();
        let mut body = match res {
            Ok(r) => r.into_reader(),
            Err(ureq::Error::Status(status, r)) => return Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }.into()),
            Err(e) => return Err(e).with_context(|| format!("talking to {}", self.url)),
        };
        let dir = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let mut hash = sha2::Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = std::io::Read::read(&mut body, &mut buf)?;
            if n == 0 { break; }
            hash.update(&buf[..n]);
            std::io::Write::write_all(&mut tmp, &buf[..n])?;
        }
        let got = hex::encode(hash.finalize());
        if got != want {
            bail!("{file}: sha256 {got}, the package says {want}");
        }
        tmp.persist(&dest).map_err(|e| e.error).with_context(|| format!("writing {}", dest.display()))?;
        self.print(&json!({ "file": file, "sha256": got, "path": dest }), |_| format!("{got}  {}", dest.display()));
        Ok(())
    }

    pub fn package_delete(&self, repo: &str, package: &str, version: &str) -> Result<()> {
        let v: Value = self.call("DELETE", &format!("/api/repos/{}/packages/{}/{}", enc(repo), enc(package), enc(version)), None)?.into_json()?;
        self.print(&v, |_| format!("deleted {package} {version}"));
        Ok(())
    }

    pub fn package_pin(&self, repo: &str, package: &str, version: &str, pin: bool) -> Result<()> {
        let v: Value = if pin {
            self.call("POST", &format!("/api/repos/{}/pins", enc(repo)), Some(serde_json::json!({ "package": package, "version": version })))?.into_json()?
        } else {
            self.call("DELETE", &format!("/api/repos/{}/pins/{}/{}", enc(repo), enc(package), enc(version)), None)?.into_json()?
        };
        self.print(&v, |_| format!("{} {package} {version}", if pin { "pinned" } else { "unpinned" }));
        Ok(())
    }

    pub fn package_pins(&self, repo: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/pins", enc(repo)))?;
        self.print(&v, |v| {
            let rows: Vec<String> = v.as_array().into_iter().flatten()
                .map(|p| format!("{} {}  pinned by {} at {}", p["package"].as_str().unwrap_or("?"), p["version"].as_str().unwrap_or("?"), p["by"].as_str().unwrap_or("?"), p["at"].as_str().unwrap_or("?")))
                .collect();
            if rows.is_empty() { "no pins".into() } else { rows.join("\n") }
        });
        Ok(())
    }

    /// Replace this mf with the newest `mf-main` build (or --version's). The file is checked
    /// against the package's sha256, and its mf.sig against the pinned release key, requiring the
    /// claims to name repo microforge, ref refs/heads/main, environment mf-ci and commit equal to
    /// the version. A version without mf.sig is refused unless `allow_unsigned` is set (then only
    /// the package's own sha256 is checked and the install says it is unsigned). Writes over the
    /// running binary when a temp beside it can be made and persisted, else into $MF_BIN_DIR
    /// (default /workspace/bin). Uses only package GETs an old client's token already has.
    pub fn update(&self, repo: &str, version: Option<&str>, allow_unsigned: bool) -> Result<()> {
        let cur = std::env::current_exe().context("finding the running mf")?;
        let fallback_dir = std::env::var_os("MF_BIN_DIR").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from("/workspace/bin"));
        self.update_with(repo, version, allow_unsigned, &cur, &fallback_dir, crate::release::PINNED_RELEASE_PUB)
    }

    fn update_with(&self, repo: &str, version: Option<&str>, allow_unsigned: bool, cur: &std::path::Path, fallback_dir: &std::path::Path, pinned_pub: &str) -> Result<()> {
        let cur = cur.to_path_buf();
        let fallback_dir = fallback_dir.to_path_buf();
        let info = match version {
            Some(v) => self.get(&format!("/api/repos/{}/packages/mf-main/{}", enc(repo), enc(v)))?,
            None => {
                let versions = self.get(&format!("/api/repos/{}/packages/mf-main", enc(repo)))?;
                let mut versions = versions.as_array().cloned().unwrap_or_default();
                // The API lists newest first (by package id); sort anyway so a reorder can't pick old.
                versions.sort_by_key(|v| std::cmp::Reverse(v["id"].as_u64().unwrap_or(0)));
                versions.into_iter().next().with_context(|| format!("{repo} has no mf-main package to update from"))?
            }
        };
        let ver = info["version"].as_str().context("the package has no version")?.to_string();
        let files = info["files"].as_array().cloned().unwrap_or_default();
        let file = files.iter().find(|f| f["name"] == "mf").with_context(|| format!("mf-main {ver} has no mf file"))?;
        let want = file["sha256"].as_str().context("the mf file has no sha256")?.to_string();
        let sig_file = files.iter().find(|f| f["name"] == "mf.sig").cloned();
        if sig_file.is_none() && !allow_unsigned {
            bail!("mf-main {ver} has no mf.sig: its release signature is missing, so it was not installed and nothing was changed; to install it anyway with only the package's sha256 checked, run the same command with --allow-unsigned");
        }
        // Try a temp beside the running binary when the file itself is writable; any failure there
        // (a root-owned directory, a read-only mount) falls back to $MF_BIN_DIR.
        let mut dest = cur.clone();
        let mut replaced = false;
        let mut tmp = None;
        if std::fs::metadata(&cur).map(|m| !m.permissions().readonly()).unwrap_or(false)
            && let Some(dir) = cur.parent()
        {
            tmp = tempfile::NamedTempFile::new_in(dir).ok();
            replaced = tmp.is_some();
        }
        if !replaced {
            std::fs::create_dir_all(&fallback_dir).with_context(|| format!("creating {}", fallback_dir.display()))?;
            dest = fallback_dir.join("mf");
        }
        let file_dir = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new(".")).to_path_buf();
        let mut tmp = match tmp {
            Some(t) => t,
            None => tempfile::NamedTempFile::new_in(&file_dir).with_context(|| format!("writing beside {}", dest.display()))?,
        };
        let url = format!("{}/api/repos/{}/packages/mf-main/{}/mf", self.url.trim_end_matches('/'), enc(repo), enc(&ver));
        let res = agent(&self.url).get(&url).set_auth(self.token.as_deref()).timeout(Duration::from_secs(3600)).call();
        let mut body = match res {
            Ok(r) => r.into_reader(),
            Err(ureq::Error::Status(status, r)) => return Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }.into()),
            Err(e) => return Err(e).with_context(|| format!("talking to {}", self.url)),
        };
        use sha2::Digest;
        let mut hash = sha2::Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = std::io::Read::read(&mut body, &mut buf)?;
            if n == 0 { break; }
            hash.update(&buf[..n]);
            std::io::Write::write_all(&mut tmp, &buf[..n])?;
        }
        let got = hex::encode(hash.finalize());
        if got != want {
            bail!("mf-main {ver} mf: sha256 {got}, the package says {want}");
        }
        let signed = if let Some(sig) = sig_file {
            let sig_url = format!("{}/api/repos/{}/packages/mf-main/{}/mf.sig", self.url.trim_end_matches('/'), enc(repo), enc(&ver));
            let sig_text = match agent(&self.url).get(&sig_url).set_auth(self.token.as_deref()).timeout(Duration::from_secs(60)).call() {
                Ok(r) => r.into_string()?,
                Err(ureq::Error::Status(status, r)) => return Err(ApiError { status, body: r.into_json().unwrap_or(Value::Null) }.into()),
                Err(e) => return Err(e).with_context(|| format!("talking to {}", self.url)),
            };
            let pinned = crate::release::parse_public_key(pinned_pub).context("the pinned release key")?;
            let bytes = std::fs::read(tmp.path())?;
            let claims = crate::release::verify(&pinned, "mf", &bytes, &sig_text).with_context(|| format!("mf-main {ver} mf.sig ({} bytes)", sig["size"]))?;
            let expected = crate::release::ExpectedClaims {
                repo: Some("microforge"),
                git_ref: Some("refs/heads/main"),
                environment: Some("mf-ci"),
                commit: Some(ver.as_str()),
            };
            crate::release::check_claims(&claims, &expected).with_context(|| format!("mf-main {ver} mf.sig ({} bytes)", sig["size"]))?;
            true
        } else {
            false
        };
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755))?;
        if let Err(e) = tmp.persist(&dest) {
            if !replaced {
                return Err(e.error).with_context(|| format!("writing {}", dest.display()));
            }
            // The temp was made beside the running binary but replacing it failed: fall back.
            std::fs::create_dir_all(&fallback_dir).with_context(|| format!("creating {}", fallback_dir.display()))?;
            dest = fallback_dir.join("mf");
            e.file.persist(&dest).map_err(|e| e.error).with_context(|| format!("writing {}", dest.display()))?;
            replaced = false;
        }
        let path = dest.display().to_string();
        let file_dir = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new(".")).to_path_buf();
        let out = json!({ "path": path, "version": ver, "sha256": got, "signed": signed, "replaced": replaced });
        self.print(&out, |v| {
            let path = v["path"].as_str().unwrap_or("?");
            let trust = if signed { "signed".to_string() } else { "unsigned: no mf.sig; only the package's sha256 was checked".to_string() };
            if replaced {
                format!("updated {path} to mf-main {} ({}, {trust})", v["version"].as_str().unwrap_or("?"), v["sha256"].as_str().unwrap_or("?"))
            } else {
                format!("wrote {path} (mf-main {}, {}, {trust})\nput it first on PATH: export PATH={}:$PATH", v["version"].as_str().unwrap_or("?"), v["sha256"].as_str().unwrap_or("?"), file_dir.display())
            }
        });
        Ok(())
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NewToken, Principal, Role, Root};
    use crate::release::{self, Provenance};
    use base64::Engine;
    use ring::signature::KeyPair;
    use std::os::unix::fs::PermissionsExt;

    fn sign_claims(key: &ring::signature::Ed25519KeyPair, bytes: &[u8], claims: serde_json::Value) -> String {
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes));
        let mut claims = claims;
        claims["v"] = serde_json::json!(1);
        claims["artifact"] = serde_json::json!("mf");
        claims["sha256"] = serde_json::json!(sha);
        let payload = serde_json::to_string(&claims).unwrap();
        let mut msg = release::DOMAIN.to_vec();
        msg.extend_from_slice(payload.as_bytes());
        let sig = key.sign(&msg);
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        serde_json::json!({
            "alg": "ed25519",
            "key": b64(key.public_key().as_ref()),
            "sha256": sha,
            "sig": b64(sig.as_ref()),
            "payload": b64(payload.as_bytes()),
        })
        .to_string()
    }

    fn upload(client: &Client, dir: &std::path::Path, version: &str, bytes: &[u8], sig: Option<&str>) {
        std::fs::create_dir_all(dir).unwrap();
        let mf = dir.join("mf");
        std::fs::write(&mf, bytes).unwrap();
        let mut files = vec![mf];
        if let Some(sig) = sig {
            let p = dir.join("mf.sig");
            std::fs::write(&p, sig).unwrap();
            files.push(p);
        }
        client.package_upload("microforge", "mf-main", version, &files).unwrap();
    }

    #[test]
    fn update_checks_the_signed_claims_before_replacing_an_old_binary() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let token = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let forge = crate::forge::Forge::new(root);
        let owner = Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "microforge").unwrap();
        let url = crate::server::serve_here(forge);
        let client = Client { url, token: Some(token), json: false };
        let upload_dir = d.path().join("upload");
        let key = release::keygen(&d.path().join("release.pem")).unwrap();
        let pin = release::public_key_pem(key.public_key().as_ref()).unwrap();
        let old_dir = d.path().join("old");
        std::fs::create_dir_all(&old_dir).unwrap();
        let cur = old_dir.join("mf");
        let old = b"#!/bin/sh\necho old mf\n";
        std::fs::write(&cur, old).unwrap();
        let fallback = d.path().join("bin");
        let fresh = b"#!/bin/sh\necho new mf\n";
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(fresh));
        let version_for = |which: &str| match which {
            "repo" => "1".repeat(40),
            "ref" => "2".repeat(40),
            "environment" => "3".repeat(40),
            "commit" => "4".repeat(40),
            "missing" => "5".repeat(40),
            _ => "6".repeat(40),
        };
        let signed = |repo: &str, git_ref: &str, environment: &str, commit: &str| {
            let p = Provenance { repo, commit, git_ref, workflow: ".mf/workflows/build.yml", run_id: 1, run_attempt: 1, environment };
            release::sign(&key, "mf", &sha, &p, 1_800_000_000)
        };
        // One build signed with this key for each wrong claim: update refuses before replacing the
        // old binary, and names the claim with both values.
        let wrong_commit = "9".repeat(40);
        for (which, wrong, right) in [
            ("repo", "wicket".to_string(), "microforge".to_string()),
            ("ref", "refs/heads/other".to_string(), "refs/heads/main".to_string()),
            ("environment", "other-ci".to_string(), "mf-ci".to_string()),
            ("commit", wrong_commit.clone(), version_for("commit")),
        ] {
            let ver = version_for(which);
            let (r, g, e, c) = match which {
                "repo" => ("wicket", "refs/heads/main", "mf-ci", ver.as_str()),
                "ref" => ("microforge", "refs/heads/other", "mf-ci", ver.as_str()),
                "environment" => ("microforge", "refs/heads/main", "other-ci", ver.as_str()),
                "commit" => ("microforge", "refs/heads/main", "mf-ci", wrong_commit.as_str()),
                _ => unreachable!(),
            };
            let sig = signed(r, g, e, c);
            upload(&client, &upload_dir, &ver, fresh, Some(&sig));
            let err = format!("{:#}", client.update_with("microforge", Some(&ver), false, &cur, &fallback, &pin).unwrap_err());
            for needle in [which, wrong.as_str(), right.as_str()] {
                assert!(err.contains(needle), "wrong {which}: expected {needle:?} in: {err}");
            }
            assert_eq!(std::fs::read(&cur).unwrap(), old, "a wrong {which} claim leaves the old binary in place");
            let left: Vec<_> = std::fs::read_dir(&old_dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            assert_eq!(left, ["mf"], "a wrong {which} claim leaves nothing beside the old binary");
            assert!(!fallback.join("mf").exists());
        }
        // A missing claim is a mismatch too, never fine.
        let ver = version_for("missing");
        let mut claims = serde_json::json!({
            "repo": "microforge", "ref": "refs/heads/main", "commit": ver,
            "workflow": ".mf/workflows/build.yml", "run_id": 1, "run_attempt": 1,
            "signed_at": 1_800_000_000u64,
        });
        claims.as_object_mut().unwrap().remove("environment");
        let sig = sign_claims(&key, fresh, claims);
        upload(&client, &upload_dir, &ver, fresh, Some(&sig));
        let err = format!("{:#}", client.update_with("microforge", Some(&ver), false, &cur, &fallback, &pin).unwrap_err());
        assert!(err.contains("environment") && err.contains("missing") && err.contains("mf-ci"), "{err}");
        assert_eq!(std::fs::read(&cur).unwrap(), old, "a missing claim leaves the old binary in place");
        let left: Vec<_> = std::fs::read_dir(&old_dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(left, ["mf"], "a missing claim leaves nothing beside the old binary");
        // The right claims pass and replace the old binary.
        let ver = version_for("good");
        let sig = signed("microforge", "refs/heads/main", "mf-ci", &ver);
        upload(&client, &upload_dir, &ver, fresh, Some(&sig));
        client.update_with("microforge", Some(&ver), false, &cur, &fallback, &pin).unwrap();
        assert_eq!(std::fs::read(&cur).unwrap(), fresh);
        assert_eq!(std::fs::metadata(&cur).unwrap().permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn update_refuses_an_unsigned_build_unless_allowed_and_bad_signatures_even_then() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        root.ensure().unwrap();
        let token = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let forge = crate::forge::Forge::new(root);
        let owner = Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "microforge").unwrap();
        let url = crate::server::serve_here(forge);
        let client = Client { url, token: Some(token), json: false };
        let upload_dir = d.path().join("upload");
        let key = release::keygen(&d.path().join("release.pem")).unwrap();
        let pin = release::public_key_pem(key.public_key().as_ref()).unwrap();
        let old_dir = d.path().join("old");
        std::fs::create_dir_all(&old_dir).unwrap();
        let cur = old_dir.join("mf");
        let old = b"#!/bin/sh\necho old mf\n";
        std::fs::write(&cur, old).unwrap();
        let fallback = d.path().join("bin");
        let fresh = b"#!/bin/sh\necho new mf\n";

        // Unsigned without the flag: refused, naming what is missing and how to override, leaving
        // both the running binary and the fallback alone.
        let unsigned = "1".repeat(40);
        upload(&client, &upload_dir, &unsigned, fresh, None);
        let err = format!("{:#}", client.update_with("microforge", Some(unsigned.as_str()), false, &cur, &fallback, &pin).unwrap_err());
        assert!(err.contains("mf.sig") && err.contains("nothing was changed") && err.contains("--allow-unsigned"), "{err}");
        assert_eq!(std::fs::read(&cur).unwrap(), old);
        assert!(!fallback.exists(), "the fallback is not even created");
        // Unsigned with the flag: installed.
        client.update_with("microforge", Some(unsigned.as_str()), true, &cur, &fallback, &pin).unwrap();
        assert_eq!(std::fs::read(&cur).unwrap(), fresh);
        // A signature that is present and wrong is refused even with the flag.
        let bad_sig = "2".repeat(40);
        upload(&client, &upload_dir, &bad_sig, fresh, Some("not a release signature"));
        let err = format!("{:#}", client.update_with("microforge", Some(&bad_sig), true, &cur, &fallback, &pin).unwrap_err());
        assert!(err.contains("release signature"), "{err}");
        assert_eq!(std::fs::read(&cur).unwrap(), fresh);
    }
}
