//! What the import box does (mf-wtcx): reads GitHub's Actions API, GET only, and hands back the
//! finished runs mf has not got yet, with their jobs, logs, annotations and artifacts. The box has
//! no repo, no database and no token (wicket adds it); mf writes what it hands back
//! ([`super::import`]).
//!
//! There is no cursor. A poll lists the runs created since `since`, and fetches each finished
//! attempt above the one mf has (`known`), oldest first. It stops at its call budget, at the share
//! of GitHub's hourly limit kept for mf's own jobs, or at its result's size; `complete` is false
//! then, so mf asks from the same `since` again and fetches only what it still lacks.
//!
//! Everything here is written by strangers: every answer is read through a size limit, only plain
//! files with plain relative names come out of an artifact, and no file name or path GitHub gives
//! is used as one outside that check.

use super::{Http, LOG_MAX, clean_log, github_repo_ok};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};
use std::path::Path;

/// Calls one box makes at most.
pub const POLL_CALLS: u32 = 60;
/// Pages of 100 runs one box lists.
const LIST_PAGES: usize = 10;
/// Pages of 100 jobs one run has read.
const JOB_PAGES: usize = 3;
/// The most of one JSON answer read.
const JSON_MAX: u64 = 8 << 20;
const LOGS_TOTAL_MAX: u64 = 6 << 20;
const ARTIFACT_ZIP_MAX: u64 = 8 << 20;
pub const ARTIFACT_FILES_MAX: usize = 100;
const ARTIFACT_FILE_MAX: u64 = 2 << 20;
const ARTIFACT_TOTAL_MAX: u64 = 6 << 20;
const ARTIFACTS_MAX: usize = 20;
const ANNOTATIONS_PER_RUN: usize = 1000;
/// Past this a box takes no further run.
const RESULT_BUDGET: usize = 20 << 20;
/// The most of the request the box reads.
const REQUEST_MAX: u64 = 8 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// The GitHub repo, `owner/name`.
    pub repo: String,
    /// Unix seconds: runs created before are not looked at.
    pub since: i64,
    /// GitHub run id to the highest attempt mf has.
    pub known: BTreeMap<u64, u64>,
    /// Runs mf's record says it started.
    pub own: BTreeSet<u64>,
    /// Branches of this repo starting so are mf's own jobs'.
    pub own_prefix: String,
    /// Unix seconds: a run finished since is tried again after a momentary failure.
    pub retry_since: i64,
    pub max_calls: u32,
}

/// GitHub's rate-limit headers of the last answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rate {
    pub limit: u64,
    pub remaining: u64,
    pub reset: i64,
}

/// The share of the hourly limit kept for mf's own GitHub jobs.
pub fn reserve(limit: u64) -> u64 {
    (limit / 4).max(5)
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Reply {
    /// Finished run attempts, oldest first.
    pub runs: Vec<Fetched>,
    /// Every run since `since` was listed and every one wanted is in `runs`.
    pub complete: bool,
    /// What went wrong, when something did.
    pub error: Option<String>,
    pub rate: Option<Rate>,
    /// Stopped for GitHub's hourly limit.
    pub rate_low: bool,
}

/// One finished run attempt, as GitHub gave it: `run` its object, `jobs` its jobs' objects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fetched {
    pub run: Value,
    pub jobs: Vec<Value>,
    pub logs: Vec<Log>,
    pub annotations: Vec<Annotation>,
    pub artifacts: Vec<Artifact>,
    /// What was left out, and why.
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Log {
    pub job_id: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Annotation {
    pub job_id: u64,
    /// mf's annotation shape.
    pub annotation: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Artifact {
    pub id: u64,
    pub name: String,
    pub files: Vec<File>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub path: String,
    /// Base64.
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skipped {
    pub job_id: Option<u64>,
    pub text: String,
}

/// Why a call gave nothing.
enum Miss {
    /// The call budget or the rate guard: ask again later.
    Stop,
    /// GitHub does not give it.
    Failed(String),
    /// GitHub did not give it this time: a server error, a limit or no answer.
    Momentary(String),
}

struct Api<'a> {
    http: &'a Http,
    calls: u32,
    max_calls: u32,
    rate: Option<Rate>,
    rate_low: bool,
}

impl Api<'_> {
    fn note_rate(&mut self, r: &ureq::Response) {
        let num = |name: &str| r.header(name).and_then(|s| s.trim().parse::<u64>().ok());
        if let (Some(limit), Some(remaining), Some(reset)) = (num("x-ratelimit-limit"), num("x-ratelimit-remaining"), num("x-ratelimit-reset")) {
            self.rate = Some(Rate { limit, remaining, reset: reset.min(i64::MAX as u64) as i64 });
        }
    }

    fn low(&self) -> bool {
        self.rate.is_some_and(|r| r.remaining <= reserve(r.limit))
    }

    fn spent(&self) -> bool {
        self.calls >= self.max_calls
    }

    /// The first `cap` bytes of an answer, and whether there were more.
    fn bytes(&mut self, path: &str, cap: u64) -> std::result::Result<(Vec<u8>, bool), Miss> {
        if self.low() {
            self.rate_low = true;
            return Err(Miss::Stop);
        }
        if self.spent() {
            return Err(Miss::Stop);
        }
        let url = self.http.url(path);
        self.calls += 1;
        match self.http.req("GET", &url).call() {
            Ok(r) => {
                self.note_rate(&r);
                let mut out = vec![];
                if let Err(e) = r.into_reader().take(cap + 1).read_to_end(&mut out) {
                    eprintln!("mf github import: GET {path}: {e}");
                    return Err(Miss::Momentary(format!("GET {path}: the answer broke off")));
                }
                let more = out.len() as u64 > cap;
                out.truncate(cap as usize);
                Ok((out, more))
            }
            Err(ureq::Error::Status(code, r)) => {
                self.note_rate(&r);
                if matches!(code, 403 | 429) && self.low() {
                    self.rate_low = true;
                    return Err(Miss::Stop);
                }
                let said = format!("GET {path}: HTTP {code}");
                Err(if code == 429 || code >= 500 { Miss::Momentary(said) } else { Miss::Failed(said) })
            }
            // Not shown to readers: it can name the signed URL a download was sent to.
            Err(e) => {
                eprintln!("mf github import: GET {path}: {e}");
                Err(Miss::Momentary(format!("GET {path}: no answer")))
            }
        }
    }

    fn json(&mut self, path: &str) -> std::result::Result<Value, Miss> {
        let (bytes, more) = self.bytes(path, JSON_MAX)?;
        if more {
            return Err(Miss::Failed(format!("GET {path}: over {JSON_MAX} bytes")));
        }
        serde_json::from_slice(&bytes).map_err(|e| Miss::Failed(format!("GET {path}: not JSON: {e}")))
    }
}

/// The fields of a run mf reads, so the result stays small however much GitHub says.
fn slim_run(run: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for k in ["id", "run_attempt", "name", "path", "head_sha", "head_branch", "event", "status", "conclusion", "created_at", "run_started_at", "updated_at"] {
        out.insert(k.into(), run[k].clone());
    }
    out.insert("head_repository".into(), serde_json::json!({ "full_name": run["head_repository"]["full_name"] }));
    Value::Object(out)
}

fn slim_job(job: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for k in ["id", "name", "conclusion", "created_at", "started_at", "completed_at"] {
        out.insert(k.into(), job[k].clone());
    }
    let labels: Vec<Value> = job["labels"].as_array().into_iter().flatten().take(10).cloned().collect();
    out.insert("labels".into(), labels.into());
    let steps: Vec<Value> = job["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .take(200)
        .map(|s| serde_json::json!({ "name": s["name"], "conclusion": s["conclusion"], "started_at": s["started_at"], "completed_at": s["completed_at"] }))
        .collect();
    out.insert("steps".into(), steps.into());
    Value::Object(out)
}

/// A relative path of plain names, from a stranger's zip.
pub fn safe_rel(path: &str) -> Option<Vec<&str>> {
    if path.is_empty() || path.len() > 512 || path.starts_with('/') || path.contains('\\') || path.chars().any(char::is_control) {
        return None;
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() > 16 || parts.iter().any(|p| p.is_empty() || p.len() > 200 || *p == "." || *p == "..") {
        return None;
    }
    Some(parts)
}

/// An artifact's plain files, unpacked in memory; any link, special file or unsafe name refuses
/// the whole artifact.
fn unzip(bytes: &[u8], remaining: u64) -> std::result::Result<(Vec<File>, u64), String> {
    let mut z = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("its zip doesn't read: {e}"))?;
    if z.len() > ARTIFACT_FILES_MAX {
        return Err(format!("more than {ARTIFACT_FILES_MAX} entries in its zip"));
    }
    let mut files = vec![];
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    for i in 0..z.len() {
        let mut e = z.by_index(i).map_err(|e| format!("entry {i}: {e}"))?;
        let name = e.name().map_err(|err| format!("entry {i}: {err}"))?.to_string();
        if e.is_dir() {
            continue;
        }
        if !matches!(e.unix_mode().map_or(0, |m| m & 0o170000), 0 | 0o100000) {
            return Err("only plain files are kept: it holds a link or a special file".into());
        }
        if safe_rel(&name).is_none() {
            return Err("it holds an unsafe file name".into());
        }
        if !seen.insert(name.clone()) {
            return Err("it holds a file twice".into());
        }
        let mut data = vec![];
        e.by_ref().take(ARTIFACT_FILE_MAX + 1).read_to_end(&mut data).map_err(|err| format!("entry {i}: {err}"))?;
        if data.len() as u64 > ARTIFACT_FILE_MAX {
            return Err(format!("it holds a file over {} MiB", ARTIFACT_FILE_MAX >> 20));
        }
        total += data.len() as u64;
        if total > remaining {
            return Err(format!("over the run's {} MiB limit on expanded files", ARTIFACT_TOTAL_MAX >> 20));
        }
        files.push(File { path: name, data: base64::engine::general_purpose::STANDARD.encode(data) });
    }
    Ok((files, total))
}

/// GitHub's check-run annotation as mf's.
fn annotation(an: &Value) -> Option<Value> {
    let level = match an["annotation_level"].as_str() {
        Some("failure") => "error",
        Some("warning") => "warning",
        Some("notice") => "notice",
        _ => return None,
    };
    let text = |v: &Value, max: usize| v.as_str().map(|s| s.chars().filter(|c| *c == '\n' || !c.is_control()).take(max).collect::<String>()).filter(|s| !s.is_empty());
    let mut out = serde_json::json!({ "level": level, "message": text(&an["message"], 4000)? });
    if let Some(t) = text(&an["title"], 200) {
        out["title"] = t.replace('\n', " ").into();
    }
    if let Some(p) = an["path"].as_str().filter(|p| safe_rel(p).is_some()) {
        out["file"] = p.into();
        if let Some(l) = an["start_line"].as_u64().filter(|l| *l >= 1) {
            out["line"] = l.into();
        }
    }
    Some(out)
}

/// A run's logs, annotations and artifacts. A call that fails says so in `skipped`; a momentary
/// failure gives the run up for this poll while `retry`. A stop for the
/// call budget gives the run up (`Stop`) when `whole` is wanted; otherwise (the first run of a box,
/// which no later box could fetch more of) what fits is kept and the rest is said to be left out.
fn details(api: &mut Api, id: u64, out: &mut Fetched, whole: bool, retry: bool) -> std::result::Result<(), Miss> {
    macro_rules! get {
        ($call:expr, $job:expr, $what:expr) => {
            match $call {
                Ok(v) => Some(v),
                Err(Miss::Momentary(e)) if retry => return Err(Miss::Momentary(e)),
                Err(Miss::Failed(e) | Miss::Momentary(e)) => {
                    out.skipped.push(Skipped { job_id: $job, text: format!("{}: {e}", $what) });
                    None
                }
                Err(Miss::Stop) if whole || api.rate_low => return Err(Miss::Stop),
                Err(Miss::Stop) => {
                    out.skipped.push(Skipped { job_id: $job, text: format!("{}: left out, the run has more than one import can fetch", $what) });
                    None
                }
            }
        };
    }
    let jobs: Vec<u64> = out.jobs.iter().filter_map(|j| j["id"].as_u64()).collect();
    let mut logs_total = 0u64;
    let mut annotations = 0usize;
    for jid in jobs {
        if let Some((raw, _)) = get!(api.bytes(&format!("/actions/jobs/{jid}/logs"), 4 * LOG_MAX as u64), Some(jid), "its log from GitHub") {
            let text = clean_log(&raw);
            if logs_total + text.len() as u64 > LOGS_TOTAL_MAX {
                out.skipped.push(Skipped { job_id: Some(jid), text: format!("its log left out: the run's logs are over {} MiB", LOGS_TOTAL_MAX >> 20) });
            } else {
                logs_total += text.len() as u64;
                out.logs.push(Log { job_id: jid, text });
            }
        }
        // A job is a check run of the same id.
        if let Some(v) = get!(api.json(&format!("/check-runs/{jid}/annotations?per_page=50")), Some(jid), "its annotations from GitHub") {
            for a in v.as_array().into_iter().flatten().filter_map(annotation) {
                if annotations < ANNOTATIONS_PER_RUN {
                    annotations += 1;
                    out.annotations.push(Annotation { job_id: jid, annotation: a });
                }
            }
        }
    }
    let Some(list) = get!(api.json(&format!("/actions/runs/{id}/artifacts?per_page=100")), None, "its artifacts from GitHub") else { return Ok(()) };
    let mut kept_bytes = 0u64;
    for a in list["artifacts"].as_array().into_iter().flatten() {
        let Some(aid) = a["id"].as_u64() else { continue };
        let name: String = a["name"].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(100).collect();
        let mut skip = |why: String| out.skipped.push(Skipped { job_id: None, text: format!("artifact {name}: {why}") });
        let size = a["size_in_bytes"].as_u64().unwrap_or(0);
        if name == "github-pages" {
            skip("GitHub Pages' artifact, left out".into());
        } else if a["expired"].as_bool() == Some(true) {
            skip("expired at GitHub".into());
        } else if out.artifacts.len() >= ARTIFACTS_MAX {
            skip(format!("left out, over {ARTIFACTS_MAX} artifacts"));
        } else if size > ARTIFACT_ZIP_MAX || kept_bytes >= ARTIFACT_TOTAL_MAX {
            skip(format!("{size} bytes, left out over the import limit"));
        } else if let Some((zip, more)) = get!(api.bytes(&format!("/actions/artifacts/{aid}/zip"), ARTIFACT_ZIP_MAX), None, format!("artifact {name}")) {
            if more {
                out.skipped.push(Skipped { job_id: None, text: format!("artifact {name}: over {} MiB", ARTIFACT_ZIP_MAX >> 20) });
                continue;
            }
            match unzip(&zip, ARTIFACT_TOTAL_MAX - kept_bytes) {
                Ok((files, expanded)) => {
                    kept_bytes += expanded;
                    out.artifacts.push(Artifact { id: aid, name, files });
                }
                Err(e) => out.skipped.push(Skipped { job_id: None, text: format!("artifact {name}: left out: {e}") }),
            }
        }
    }
    Ok(())
}

/// One attempt of a run: its jobs, then the rest.
fn attempt(api: &mut Api, id: u64, n: u64, latest: u64, listed: &Value, whole: bool, retry: bool) -> std::result::Result<Fetched, Miss> {
    let run = if n == latest { slim_run(listed) } else { slim_run(&api.json(&format!("/actions/runs/{id}/attempts/{n}"))?) };
    let mut jobs = vec![];
    for page in 1..=JOB_PAGES {
        let v = api.json(&format!("/actions/runs/{id}/attempts/{n}/jobs?per_page=100&page={page}"))?;
        let Some(list) = v["jobs"].as_array() else { return Err(Miss::Failed(format!("run {id}: its jobs are not a list"))) };
        jobs.extend(list.iter().map(slim_job));
        if list.len() < 100 {
            break;
        }
    }
    let mut out = Fetched { run, jobs, logs: vec![], annotations: vec![], artifacts: vec![], skipped: vec![] };
    details(api, id, &mut out, whole, retry)?;
    Ok(out)
}

fn created(run: &Value) -> Option<i64> {
    run["created_at"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.timestamp())
}

pub fn poll(http: &Http, req: &Request) -> Reply {
    let mut api = Api { http, calls: 0, max_calls: req.max_calls, rate: None, rate_low: false };
    let mut reply = Reply::default();
    let mut wanted: BTreeMap<u64, Value> = BTreeMap::new();
    let date = chrono::DateTime::from_timestamp(req.since, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_else(|| "1970-01-01".into());
    let mut listed = false;
    for page in 1..=LIST_PAGES {
        // `created=>=date`, encoded.
        let v = match api.json(&format!("/actions/runs?per_page=100&page={page}&created=%3E%3D{date}")) {
            Ok(v) => v,
            Err(Miss::Stop) => break,
            Err(Miss::Failed(e) | Miss::Momentary(e)) => {
                reply.error = Some(e);
                break;
            }
        };
        let Some(runs) = v["workflow_runs"].as_array() else {
            reply.error = Some("GitHub's workflow_runs is not a list".into());
            break;
        };
        for run in runs {
            let Some(id) = run["id"].as_u64() else { continue };
            let ours = run["head_repository"]["full_name"].as_str().is_some_and(|r| r.eq_ignore_ascii_case(&req.repo));
            let mfs = req.own.contains(&id) || ours && run["head_branch"].as_str().is_some_and(|b| b.starts_with(&req.own_prefix));
            let new = run["run_attempt"].as_u64().unwrap_or(1) > req.known.get(&id).copied().unwrap_or(0);
            if !mfs && new && run["status"].as_str() == Some("completed") && created(run).is_some_and(|t| t >= req.since) {
                wanted.insert(id, run.clone());
            }
        }
        if runs.len() < 100 || runs.last().and_then(created).is_some_and(|t| t < req.since) {
            listed = true;
            break;
        }
    }
    let mut complete = listed;
    let mut size = 0usize;
    let mut waiting = false;
    // Run ids grow with time, so this is oldest first.
    'runs: for (id, run) in &wanted {
        let latest = run["run_attempt"].as_u64().unwrap_or(1).max(1);
        // Re-runs of one run, at most: the newest ten.
        let first = req.known.get(id).copied().unwrap_or(0).max(latest.saturating_sub(10)) + 1;
        // A run that keeps failing is not waited for past `retry_since`.
        let retry = run["updated_at"].as_str().or(run["created_at"].as_str()).and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).is_some_and(|t| t.timestamp() >= req.retry_since);
        for n in first..=latest {
            match attempt(&mut api, *id, n, latest, run, !reply.runs.is_empty(), retry) {
                Ok(f) => {
                    size += serde_json::to_vec(&f).map(|v| v.len()).unwrap_or(0);
                    if size > RESULT_BUDGET && !reply.runs.is_empty() {
                        complete = false;
                        break 'runs;
                    }
                    reply.runs.push(f);
                }
                Err(Miss::Stop) => {
                    complete = false;
                    break 'runs;
                }
                // This run waits for a later poll; the others go on.
                Err(Miss::Failed(e) | Miss::Momentary(e)) => {
                    reply.error = Some(e);
                    waiting |= retry;
                    continue 'runs;
                }
            }
        }
    }
    reply.complete = complete && !waiting;
    reply.rate = api.rate;
    reply.rate_low = api.rate_low;
    reply
}

/// `mf ci github-import-box`: reads the request, polls, writes the reply.
pub fn import_box_main(req_path: &Path, out: &Path) -> Result<()> {
    let mut text = String::new();
    std::fs::File::open(req_path).with_context(|| format!("reading {}", req_path.display()))?.take(REQUEST_MAX).read_to_string(&mut text)?;
    let req: Request = serde_json::from_str(&text).context("the import request")?;
    if !github_repo_ok(&req.repo) {
        bail!("the import request's repo must be owner/name");
    }
    let reply = poll(&Http::new(&req.repo, "sha1")?, &req);
    let part = out.with_extension("json.part");
    std::fs::write(&part, serde_json::to_vec(&reply)?).with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, out).with_context(|| format!("writing {}", out.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn artifact_must_fit_in_the_runs_remaining_expanded_budget() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let data = vec![b'a'; 4096];
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("report.txt", options).unwrap();
        zip.write_all(&data).unwrap();
        let zip = zip.finish().unwrap().into_inner();
        assert!(zip.len() < 2048);
        assert!(unzip(&zip, 2048).unwrap_err().contains("expanded files"));
        let (files, expanded) = unzip(&zip, 4096).unwrap();
        assert_eq!(expanded, 4096);
        assert_eq!(files.len(), 1);
    }
}
