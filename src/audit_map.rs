//! Old commit ids in the audit log after a history rewrite (mf-eh3u.3).
//!
//! `refs/mf/audit` has its own history and is never rewritten: its lines keep the ids they were
//! written with. When a repo's history is rewritten (mf-eh3u.1), the operator appends one line,
//! event `history_rewrite`, with `mf audit history-rewrite` on the host:
//!
//! ```json
//! {"event":"history_rewrite","old_main":"…","new_main":"…","commits":2900,"changed":2794,
//!  "map":{"package":"history-map","version":"1","file":"commit-map.txt","sha256":"…"},
//!  "archive":"…"}
//! ```
//!
//! The map is an mf package of the repo (`MF_ROOT/packages/<repo>/<package>/<version>/<file>`),
//! one `old new` line per commit, as the rewrite script writes it. Readers that match the log's
//! ids against refs (archived merges, outcome, wake's suspects, main's last merge) read the log
//! through [`read`]: every commit id in a line before a `history_rewrite` line is translated
//! through its map, so old branches don't read as missing or in flight. A log without such a
//! line reads exactly as `audit::read` does. A map that is missing, doesn't parse or whose sha256
//! isn't the line's is never guessed at: the lines keep their old ids, and the reader is told.
//!
//! `mf audit verify` reads the raw lines and never the map: the old lines keep their head, and
//! the new line is one more line of the chain.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const EVENT: &str = "history_rewrite";
/// The map file's name in its package when the line doesn't name one.
pub const DEFAULT_FILE: &str = "commit-map.txt";

/// The log as readers want it: ids translated where a map says, and what couldn't be.
#[derive(Debug, Default)]
pub struct Log {
    pub text: String,
    /// One per history_rewrite line whose map couldn't be used: the lines before it keep old ids.
    pub warnings: Vec<String>,
}

/// A history_rewrite line's map.
#[derive(Debug, Clone, PartialEq)]
pub struct MapRef {
    pub package: String,
    pub version: String,
    pub file: String,
    pub sha256: String,
}

impl MapRef {
    fn of(line: &Value) -> Option<MapRef> {
        let m = &line["map"];
        Some(MapRef {
            package: m["package"].as_str()?.to_string(),
            version: m["version"].as_str()?.to_string(),
            file: m["file"].as_str().unwrap_or(DEFAULT_FILE).to_string(),
            sha256: m["sha256"].as_str()?.to_ascii_lowercase(),
        })
    }
    fn named(&self) -> String {
        format!("{} {} ({})", self.package, self.version, self.file)
    }
}

pub type Map = HashMap<String, String>;

/// Parse a commit map: `old new` per line; a header line (`old new`, as git filter-repo writes)
/// and blank lines are skipped. A commit the rewrite dropped (new = zeros) isn't in the map.
pub fn parse_map(text: &str) -> Result<Map> {
    let hex = |s: &str| (s.len() == 40 || s.len() == 64) && s.chars().all(|c| c.is_ascii_hexdigit());
    let mut m = Map::new();
    for (i, l) in text.lines().enumerate() {
        let f: Vec<&str> = l.split_whitespace().collect();
        match f[..] {
            [] => {}
            ["old", "new"] if i == 0 => {}
            [o, n] if hex(o) && hex(n) => {
                if !crate::git::is_null(n) {
                    m.insert(o.to_ascii_lowercase(), n.to_ascii_lowercase());
                }
            }
            _ => bail!("line {}: not `<old id> <new id>`", i + 1),
        }
    }
    Ok(m)
}

/// The map file a line names, under the data root's package store.
pub fn map_path(packages: &Path, repo: &str, m: &MapRef) -> Result<PathBuf> {
    for (what, s) in [("package", &m.package), ("version", &m.version), ("file", &m.file)] {
        if s.is_empty() || s.contains('/') || s.contains('\\') || s.starts_with('.') {
            bail!("the map's {what} {s:?} isn't a plain name");
        }
    }
    Ok(packages.join(repo).join(&m.package).join(&m.version).join(&m.file))
}

/// Load and check one map: its bytes must hash to the line's sha256.
pub fn load_map(path: &Path, sha256: &str) -> Result<Arc<Map>> {
    type Cache = HashMap<(PathBuf, String), (u64, std::time::SystemTime, Arc<Map>)>;
    static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
    let meta = std::fs::metadata(path).with_context(|| format!("{}", path.display()))?;
    let stamp = (meta.len(), meta.modified().unwrap_or(std::time::UNIX_EPOCH));
    let key = (path.to_path_buf(), sha256.to_string());
    if let Some((len, at, m)) = CACHE.lock().unwrap().as_ref().and_then(|c| c.get(&key))
        && (*len, *at) == stamp
    {
        return Ok(m.clone());
    }
    let bytes = std::fs::read(path).with_context(|| format!("{}", path.display()))?;
    let got = hex::encode(Sha256::digest(&bytes));
    if got != sha256 {
        bail!("{} has sha256 {got}, not the {sha256} the line records", path.display());
    }
    let m = Arc::new(parse_map(std::str::from_utf8(&bytes).context("the map isn't text")?).with_context(|| format!("{}", path.display()))?);
    CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(key, (stamp.0, stamp.1, m.clone()));
    Ok(m)
}

fn translate_value(v: &mut Value, map: &Map) {
    match v {
        Value::String(s) => {
            if let Some(n) = map.get(s.as_str()) {
                *s = n.clone();
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| translate_value(x, map)),
        Value::Object(o) => {
            for (k, x) in o.iter_mut() {
                if k != "prev" {
                    translate_value(x, map);
                }
            }
        }
        _ => {}
    }
}

/// Translate `text`'s lines before each history_rewrite line through that line's map, which
/// `load` gives (or says why not). Without such a line, `text` is returned as it is.
pub fn translate(text: &str, mut load: impl FnMut(&MapRef) -> Result<Arc<Map>>) -> (String, Vec<String>) {
    let lines: Vec<&str> = text.lines().collect();
    let mut rewrites: Vec<(usize, Option<Arc<Map>>)> = vec![];
    let mut warnings = vec![];
    for (i, l) in lines.iter().enumerate() {
        if !l.contains(EVENT) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        if v["event"] != EVENT {
            continue;
        }
        let seq = v["seq"].as_u64().unwrap_or(i as u64 + 1);
        let map = match MapRef::of(&v) {
            None => {
                warnings.push(format!("the audit log's history_rewrite line (seq {seq}) names no map (package, version, sha256): the {i} lines before it keep their old commit ids"));
                None
            }
            Some(m) => match load(&m) {
                Ok(map) => Some(map),
                Err(e) => {
                    warnings.push(format!("the commit map {} of the audit log's history_rewrite line (seq {seq}) can't be used ({e:#}): the {i} lines before it keep their old commit ids", m.named()));
                    None
                }
            },
        };
        rewrites.push((i, map));
    }
    if rewrites.is_empty() {
        return (text.to_string(), warnings);
    }
    let mut out = String::with_capacity(text.len());
    for (i, l) in lines.iter().enumerate() {
        let maps: Vec<&Arc<Map>> = rewrites.iter().filter(|(at, _)| *at > i).filter_map(|(_, m)| m.as_ref()).collect();
        let parsed = if maps.is_empty() { None } else { serde_json::from_str::<Value>(l).ok() };
        match parsed {
            Some(mut v) => {
                // Oldest rewrite first: an id from before two rewrites goes through both maps.
                for m in maps {
                    translate_value(&mut v, m);
                }
                out.push_str(&serde_json::to_string(&v).unwrap_or_else(|_| l.to_string()));
            }
            None => out.push_str(l),
        }
        out.push('\n');
    }
    (out, warnings)
}

/// The repo's log, with ids from before a rewrite translated (see the module). The repo is
/// `<data root>/repos/<name>.git`, whose package store is `<data root>/packages`.
pub fn read(repo: &Path) -> Result<Log> {
    let (text, _) = crate::audit::read(repo)?;
    if !text.contains(EVENT) {
        return Ok(Log { text, warnings: vec![] });
    }
    let name = repo.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".git")).map(str::to_string);
    let packages = repo.parent().and_then(Path::parent).map(|r| r.join("packages"));
    let (text, warnings) = translate(&text, |m| {
        let (Some(name), Some(packages)) = (&name, &packages) else { bail!("{} isn't <data root>/repos/<name>.git", repo.display()) };
        load_map(&map_path(packages, name, m)?, &m.sha256)
    });
    Ok(Log { text, warnings })
}

/// [`read`], with its warnings said on stderr, for readers that have no other place for them.
pub fn read_saying(repo: &Path, who: &str) -> Result<Log> {
    let log = read(repo)?;
    for w in &log.warnings {
        eprintln!("mf {who}: {}: {w}", repo.display());
    }
    Ok(log)
}

/// What `mf audit history-rewrite` appends: checked against the repo and the map first.
pub struct Rewrite<'a> {
    pub repo_name: &'a str,
    pub old_main: &'a str,
    pub new_main: &'a str,
    pub package: &'a str,
    pub version: &'a str,
    pub file: &'a str,
    /// The sha256 the operator expects of the map (from the rewrite script's output), if given.
    pub sha256: Option<&'a str>,
    pub archive: &'a str,
}

/// `mf audit history-rewrite`: append the repo's history_rewrite line (offline, on the host).
/// It goes through `audit::append`, the compare-and-swap every mf writer uses, and touches no
/// mf.db: safe while mf serve runs, though it belongs in the switch, with mf stopped.
pub fn record(root: &crate::config::Root, w: &Rewrite) -> Result<Value> {
    let repo = root.repo_path(w.repo_name)?;
    if !repo.is_dir() {
        bail!("no repo {} in {}", w.repo_name, root.repos_dir().display());
    }
    let full = |s: &str| (s.len() == 40 || s.len() == 64) && s.chars().all(|c| c.is_ascii_hexdigit());
    if !full(w.old_main) || !full(w.new_main) {
        bail!("--old-main and --new-main take full commit ids");
    }
    let (old_main, new_main) = (w.old_main.to_ascii_lowercase(), w.new_main.to_ascii_lowercase());
    let m = MapRef { package: w.package.into(), version: w.version.into(), file: w.file.into(), sha256: String::new() };
    let path = map_path(&root.dir.join("packages"), w.repo_name, &m)?;
    let bytes = std::fs::read(&path).with_context(|| format!("the commit map {} (publish it as package {} {} of {} first)", path.display(), w.package, w.version, w.repo_name))?;
    let sha = hex::encode(Sha256::digest(&bytes));
    if let Some(want) = w.sha256
        && !want.eq_ignore_ascii_case(&sha)
    {
        bail!("{} has sha256 {sha}, not {want}", path.display());
    }
    let map = parse_map(std::str::from_utf8(&bytes).context("the map isn't text")?).with_context(|| format!("{}", path.display()))?;
    if map.get(&old_main) != Some(&new_main) {
        bail!("the map doesn't take --old-main {} to --new-main {}", &old_main[..12], &new_main[..12]);
    }
    let main = crate::git::resolve(&repo, crate::base::MAIN)?;
    if main.as_deref() != Some(new_main.as_str()) {
        bail!("{}'s main is at {}, not --new-main {}: record the rewrite once main is switched", w.repo_name, main.as_deref().map(|s| &s[..12]).unwrap_or("nothing"), &new_main[..12]);
    }
    let (text, _) = crate::audit::read(&repo)?;
    for l in text.lines().filter(|l| l.contains(EVENT)) {
        if let Ok(v) = serde_json::from_str::<Value>(l)
            && v["event"] == EVENT
            && v["new_main"].as_str() == Some(new_main.as_str())
        {
            bail!("this rewrite is already recorded (seq {})", v["seq"]);
        }
    }
    let changed = map.iter().filter(|(o, n)| o != n).count();
    let p = crate::config::Principal { user: crate::config::shell_actor(), role: crate::config::Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
    crate::audit::append(
        &repo,
        &p,
        EVENT,
        serde_json::json!({
            "repo": w.repo_name, "old_main": old_main, "new_main": new_main, "commits": map.len(), "changed": changed,
            "map": { "package": w.package, "version": w.version, "file": w.file, "sha256": sha },
            "archive": w.archive,
        }),
    )
}

#[cfg(test)]
mod tests;
