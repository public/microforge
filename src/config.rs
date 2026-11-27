//! The data root and the people behind tokens.
//!
//! Layout of `MF_ROOT`:
//!   users.toml        tokens (sha256) -> person + role
//!   repos/<name>.git  bare repos
//!   spool/            CI jobs queued by post-receive
//!   logs/<repo>/<run>.log

use anyhow::{Context, Result, bail};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Agent,
    /// Fetches and reads, nothing else: what an installation pulling builds holds.
    Reader,
}

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "owner" => Some(Role::Owner),
            "agent" => Some(Role::Agent),
            "reader" => Some(Role::Reader),
            _ => None,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Role::Owner => "owner",
            Role::Agent => "agent",
            Role::Reader => "reader",
        })
    }
}

/// Who is making a request: the person and the role their token carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Principal {
    pub user: String,
    pub role: Role,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenEntry {
    pub user: String,
    pub role: Role,
    pub sha256: String,
    pub created: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Users {
    #[serde(default, rename = "token")]
    pub tokens: Vec<TokenEntry>,
}

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Compare two strings without leaking where they differ.
fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Users {
    pub fn lookup(&self, token: &str) -> Option<Principal> {
        let h = hash_token(token);
        self.tokens.iter().find(|t| ct_eq(&t.sha256, &h)).map(|t| Principal {
            user: t.user.clone(),
            role: t.role,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Root {
    pub dir: PathBuf,
}

impl Root {
    pub fn new(dir: impl Into<PathBuf>) -> Root {
        Root { dir: dir.into() }
    }

    /// Create the directory layout if it is missing.
    pub fn ensure(&self) -> Result<()> {
        for d in [self.repos_dir(), self.spool_dir(), self.logs_dir()] {
            std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
        }
        Ok(())
    }

    pub fn users_path(&self) -> PathBuf {
        self.dir.join("users.toml")
    }
    pub fn repos_dir(&self) -> PathBuf {
        self.dir.join("repos")
    }
    pub fn spool_dir(&self) -> PathBuf {
        self.dir.join("spool")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.dir.join("logs")
    }

    pub fn repo_path(&self, name: &str) -> Result<PathBuf> {
        valid_repo_name(name)?;
        Ok(self.repos_dir().join(format!("{name}.git")))
    }

    /// Read on every request, so token changes apply without a restart.
    pub fn users(&self) -> Result<Users> {
        let p = self.users_path();
        if !p.exists() {
            return Ok(Users::default());
        }
        let s = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        toml::from_str(&s).with_context(|| format!("parsing {}", p.display()))
    }

    /// Mint a token, store only its hash, and return the token itself once.
    pub fn add_token(&self, user: &str, role: Role) -> Result<String> {
        if user.is_empty() || !user.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
            bail!("user names are letters, digits, '-', '_' or '.'");
        }
        self.ensure()?;
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let token = format!("mf_{}", hex::encode(bytes));
        let mut users = self.users()?;
        users.tokens.push(TokenEntry {
            user: user.to_string(),
            role,
            sha256: hash_token(&token),
            created: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        });
        write_private(&self.users_path(), &toml::to_string(&users)?)?;
        Ok(token)
    }
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("toml.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn valid_repo_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 100
        && !name.starts_with('.')
        && !name.ends_with(".git")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !ok {
        bail!("invalid repo name {name:?}: use letters, digits, '-', '_' or '.'");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path());
        let owner = root.add_token("alex", Role::Owner).unwrap();
        let agent = root.add_token("alex", Role::Agent).unwrap();
        let users = root.users().unwrap();
        assert_eq!(users.lookup(&owner).unwrap().role, Role::Owner);
        assert_eq!(users.lookup(&agent).unwrap().role, Role::Agent);
        assert!(users.lookup("mf_nope").is_none());
        let raw = std::fs::read_to_string(root.users_path()).unwrap();
        assert!(!raw.contains(&owner), "token must not be stored in clear");
    }

    #[test]
    fn repo_names() {
        for good in ["forge", "my-repo", "a.b_c"] {
            assert!(valid_repo_name(good).is_ok(), "{good}");
        }
        for bad in ["", ".hidden", "../x", "a/b", "x.git", "a b"] {
            assert!(valid_repo_name(bad).is_err(), "{bad}");
        }
    }
}
