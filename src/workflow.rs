//! CI workflows read from the repo: `.mf/workflows/*.yml` at the pushed commit.
//!
//! An Actions-like subset. The workflow comes from the branch under test, so it
//! only says *what runs*; `runs-on` names a runner profile in the server's
//! mf.toml's `[ci]`, which says *what the job gets*. Unknown keys are errors, so a
//! workflow written for another system (`uses:`, `services:`, ...) fails loudly
//! instead of half-running.
//!
//! A workflow with `on: schedule` (cron in UTC, five fields: minute hour day month weekday; `*`,
//! lists, ranges and `/` steps) runs on main's head when a cron matches, and only then unless it
//! also says `push` (Wicket's nightly full suite).
//!
//! A workflow with `on: merge_queue: {}` runs on merge queue candidates: the commit that will land
//! (Alex, 2026-12-06: a full suite once per change, not at every push). With only that (and, say,
//! `push: branches: [main]`), a branch push doesn't run it; the queue's candidate runs it along
//! with every workflow its branch's pushes run.
//!
//! ```yaml
//! name: ci
//! on:
//!   push:
//!     branches: ["agent/**", "main"]   # globs; leave out to run on every branch
//!   schedule: [{cron: "45 3 * * *"}]   # also nightly at 03:45 UTC, on main's head
//! jobs:
//!   lint:
//!     runs-on: rust                    # a runner profile; default "default"
//!     steps:
//!       - run: cargo fmt --check
//!   test:
//!     needs: [lint]
//!     timeout-minutes: 30              # capped by the profile
//!     env: { RUST_BACKTRACE: "1" }
//!     warm:                            # kept warm between runs (spawn sandbox; mf-9yp.1)
//!       - { path: target, env: CARGO_TARGET_DIR }   # /workspace/target; [] turns the profile's off
//!     steps:
//!       - name: tests
//!         run: cargo test --offline --locked
//! ```

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

pub const DIR: &str = ".mf/workflows";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub name: Option<String>,
    #[serde(default)]
    pub on: On,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub jobs: BTreeMap<String, Job>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct On {
    pub push: Option<Push>,
    pub schedule: Option<Vec<Schedule>>,
    pub merge_queue: Option<MergeQueue>,
}

/// `on: merge_queue: {}`: no settings yet.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeQueue {}

/// Whether any of `files` runs only on merge queue candidates (or on them as well): then a
/// branch's own run doesn't stand for its candidate's.
pub fn has_merge_queue(files: &[(String, String)]) -> bool {
    files.iter().any(|(_, t)| parse(t).is_ok_and(|w| w.on.merge_queue.is_some()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub cron: String,
}

/// What a run is for: a push (or merge) of `branch`, or a schedule firing these workflows.
#[derive(Debug, Clone, Copy)]
pub enum Trigger<'a> {
    Push,
    Schedule(&'a [String]),
    /// A merge queue candidate's run: what a push of its branch runs, and `on: merge_queue`.
    Queue,
}

/// Whether a five-field cron (`minute hour day month weekday`, UTC; `*`, `a,b`, `a-b`, `*/n`,
/// `a-b/n`; weekday 0-6 from Sunday, 7 too) matches `t`'s minute.
pub fn cron_matches(expr: &str, t: chrono::DateTime<chrono::Utc>) -> Result<bool> {
    use chrono::{Datelike, Timelike};
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        bail!("cron {expr:?}: five fields (minute hour day month weekday)");
    }
    let field = |s: &str, lo: u32, hi: u32, v: u32| -> Result<bool> {
        for part in s.split(',') {
            let (range, step) = match part.split_once('/') {
                Some((r, n)) => (r, n.parse::<u32>().ok().filter(|n| *n > 0).with_context(|| format!("cron {expr:?}: step {n:?}"))?),
                None => (part, 1),
            };
            let (a, b) = match range {
                "*" => (lo, hi),
                r => match r.split_once('-') {
                    Some((a, b)) => (a.parse::<u32>()?, b.parse::<u32>()?),
                    None => {
                        let a = r.parse::<u32>().with_context(|| format!("cron {expr:?}: {r:?}"))?;
                        (a, if part.contains('/') { hi } else { a })
                    }
                },
            };
            if a < lo || b > hi || a > b {
                bail!("cron {expr:?}: {part:?} is outside {lo}-{hi}");
            }
            if (a..=b).step_by(step as usize).any(|x| x == v) {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let wd = t.weekday().num_days_from_sunday();
    Ok(field(f[0], 0, 59, t.minute())?
        && field(f[1], 0, 23, t.hour())?
        && field(f[2], 1, 31, t.day())?
        && field(f[3], 1, 12, t.month())?
        && (field(f[4], 0, 7, wd)? || (wd == 0 && field(f[4], 0, 7, 7)?)))
}

/// The scheduled workflows in `files`: `(stem, cron)` for each cron each names.
pub fn schedules(files: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = vec![];
    for (stem, text) in files {
        if let Ok(w) = parse(text) {
            for s in w.on.schedule.iter().flatten() {
                out.push((stem.clone(), s.cron.clone()));
            }
        }
    }
    out
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Push {
    pub branches: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    /// Accepted for readability; jobs are named by their key.
    #[allow(dead_code)]
    pub name: Option<String>,
    #[serde(rename = "runs-on", default = "default_profile")]
    pub runs_on: String,
    /// Replace the job checkout's LFS pointer files with their objects (mf-1l2.3).
    #[serde(default)]
    pub lfs: bool,
    #[serde(default)]
    pub needs: Needs,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(rename = "timeout-minutes")]
    pub timeout_minutes: Option<u64>,
    pub steps: Vec<Step>,
    /// Files this job publishes when it passes on main (mf-22u).
    pub publish: Option<Publish>,
    /// Its failure shows as its own, but doesn't fail the run (mf-pvx.9): for checks still
    /// being brought to green, such as new suites.
    #[serde(rename = "continue-on-error", default)]
    pub continue_on_error: bool,
    /// Directories its job box keeps warm between runs (mf-9yp.1): left out, the runner profile's
    /// default (`warm_target`); `[]`, none.
    pub warm: Option<Vec<WarmEntry>>,
}

/// One of a job's `warm:` entries (mf-9yp.1): a path (`target`, under `/workspace`; or
/// `/workspace/target`), or `{ path, env }`, where `env` names a variable the job gets set to it.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum WarmEntry {
    Path(String),
    Dir(WarmSpec),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmSpec {
    pub path: String,
    pub env: Option<String>,
}

/// A warm directory a job declared, checked: its absolute path in the box, and the variable set to it.
#[derive(Debug, Clone, PartialEq)]
pub struct WarmDir {
    pub path: String,
    pub env: Option<String>,
}

/// How many warm directories a job may declare.
pub const WARM_MAX: usize = 4;

/// What a job box keeps beside its checkout under `/workspace`, which a warm directory mounted
/// over would hide: the checkout (`work`), `$MF_OUT` (`out`), its scripts, and mf's own `.mf-*`.
const WARM_RESERVED: [&str; 4] = ["work", "out", "job.sh", "run.sh"];

/// A job's `warm:` entries, checked (mf-9yp.1): each path as wicket takes a warm path (absolute
/// under `/workspace`, segments of `[a-z0-9_-]`, a leading `.` allowed, at most 255 bytes), a
/// relative one taken under `/workspace`; none of mf's own paths in the box; no path twice or
/// inside another; each `env` a shell variable name, none twice; at most [`WARM_MAX`].
fn check_warm(entries: &[WarmEntry]) -> Result<Vec<WarmDir>> {
    if entries.len() > WARM_MAX {
        bail!("{} directories: at most {WARM_MAX}", entries.len());
    }
    let mut out: Vec<WarmDir> = vec![];
    for e in entries {
        let (path, env) = match e {
            WarmEntry::Path(p) => (p.as_str(), None),
            WarmEntry::Dir(d) => (d.path.as_str(), d.env.clone()),
        };
        let abs = if path.starts_with('/') { path.trim_end_matches('/').to_string() } else { format!("/workspace/{}", path.trim_end_matches('/')) };
        let Some(rest) = abs.strip_prefix("/workspace/") else { bail!("{path:?}: a warm directory is under /workspace") };
        let segment_ok = |s: &str| {
            let s = s.strip_prefix('.').unwrap_or(s);
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        };
        if abs.len() > 255 || !rest.split('/').all(segment_ok) {
            bail!("{path:?}: a warm directory's path is segments of a-z, 0-9, '_' or '-' (a leading '.' allowed) under /workspace, at most 255 bytes");
        }
        let top = rest.split('/').next().unwrap_or_default();
        if WARM_RESERVED.contains(&top) || top.starts_with(".mf") {
            bail!("{path:?}: /workspace/{top} is mf's own in the job box");
        }
        if let Some(k) = &env
            && !valid_env_key(k)
        {
            bail!("{path:?}: env {k:?} is not a shell variable name");
        }
        for o in &out {
            let inside = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}/"));
            if inside(&abs, &o.path) || inside(&o.path, &abs) {
                bail!("{path:?}: the same directory as, or nested with, {:?}", o.path);
            }
            if env.is_some() && env == o.env {
                bail!("{path:?}: env {:?} is set for {:?} already", env.as_deref().unwrap_or_default(), o.path);
            }
        }
        out.push(WarmDir { path: abs, env });
    }
    Ok(out)
}

/// `publish:` in a job (mf-22u): when the job passes in a run on the repo's main, mf publishes
/// these files (paths in the checkout, a `*` matching within one name) as `version` of
/// `package`, and signs those `sign` names with its CI release key ([release] in mf.toml).
/// On any other ref the job runs as usual and publishes nothing.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Publish {
    pub package: String,
    /// `${MF_SHA}` (or `$MF_SHA`) is the commit.
    pub version: String,
    pub files: Vec<String>,
    #[serde(default)]
    pub sign: Vec<String>,
}

impl Publish {
    pub fn version_for(&self, sha: &str) -> String {
        self.version.replace("${MF_SHA}", sha).replace("$MF_SHA", sha)
    }
}

/// Whether `name` (a path) matches `pattern`, where `*` matches within one path segment.
pub fn path_match(pattern: &str, name: &str) -> bool {
    let (ps, ns): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), name.split('/').collect());
    ps.len() == ns.len() && ps.iter().zip(&ns).all(|(p, n)| glob_match(p, n))
}

fn default_profile() -> String {
    "default".to_string()
}

/// `needs: lint` or `needs: [lint, build]`.
#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
pub enum Needs {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl Needs {
    pub fn list(&self) -> Vec<String> {
        match self {
            Needs::None => vec![],
            Needs::One(s) => vec![s.clone()],
            Needs::Many(v) => v.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub name: Option<String>,
    pub run: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(rename = "working-directory")]
    pub working_directory: Option<String>,
}

/// One job to run, with everything needed to run it.
#[derive(Debug, Clone)]
pub struct PlannedJob {
    /// `<workflow file stem>/<job id>`, unique within the commit.
    pub id: String,
    pub runs_on: String,
    /// See Job::lfs.
    pub lfs: bool,
    pub needs: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_minutes: Option<u64>,
    /// See Job::continue_on_error.
    pub continue_on_error: bool,
    pub steps: Vec<PlannedStep>,
    pub publish: Option<Publish>,
    /// Its declared warm directories (mf-9yp.1): None, the runner profile's default.
    pub warm: Option<Vec<WarmDir>>,
    /// What mf says at the top of the job's log: why it runs as it does (mf-spl.6).
    pub notice: Option<String>,
    /// Why mf took its publish block away (mf-spl.6): the job's summary ends with it.
    pub unpublished: Option<String>,
}

impl PlannedJob {
    /// `summary`, the job's end in its note, and that it publishes nothing where mf took its
    /// publish block away, so the run says it, not only the log (mf-k72x). After the verdict's own
    /// words: readers of a summary match how it begins, or a part of it.
    pub fn summed_up(&self, summary: String) -> String {
        match &self.unpublished {
            Some(why) => format!("{summary}; publishes nothing: {why}"),
            None => summary,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlannedStep {
    pub name: String,
    pub run: String,
    pub env: BTreeMap<String, String>,
    pub working_directory: Option<String>,
}

pub fn parse(text: &str) -> Result<Workflow> {
    let w: Workflow = serde_yaml::from_str(text)?;
    if w.jobs.is_empty() {
        bail!("no jobs");
    }
    for (id, j) in &w.jobs {
        valid_name(id).with_context(|| format!("job {id:?}"))?;
        if j.steps.is_empty() {
            bail!("job {id:?} has no steps");
        }
        if let Some(wd) = j.steps.iter().filter_map(|s| s.working_directory.as_deref()).find(|d| bad_path(d)) {
            bail!("job {id:?}: working-directory {wd:?} must be a relative path inside the checkout");
        }
    }
    Ok(w)
}

fn valid_name(s: &str) -> Result<()> {
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
        bail!("names are letters, digits, '-' or '_'");
    }
    Ok(())
}

fn bad_path(p: &str) -> bool {
    p.starts_with('/') || p.split('/').any(|c| c == "..")
}

/// Does `glob` match a branch name? `*` matches within one path segment,
/// `**` matches across segments.
pub fn glob_match(glob: &str, name: &str) -> bool {
    fn go(g: &[u8], n: &[u8]) -> bool {
        match g {
            [] => n.is_empty(),
            [b'*', b'*', rest @ ..] => (0..=n.len()).any(|i| go(rest, &n[i..])),
            [b'*', rest @ ..] => {
                (0..=n.len()).take_while(|&i| i == 0 || n[i - 1] != b'/').any(|i| go(rest, &n[i..]))
            }
            [c, rest @ ..] => n.first() == Some(c) && go(rest, &n[1..]),
        }
    }
    go(glob.as_bytes(), name.as_bytes())
}

/// The jobs that a push of `branch` triggers, across the commit's workflow
/// files (`(file stem, text)`), in an order where every job comes after its
/// needs. Errors name the file.
pub(crate) fn check_publish(p: &Publish) -> Result<Publish> {
    if !crate::packages::valid_name(&p.package) {
        bail!("package {:?} isn't a package name", p.package);
    }
    if p.files.is_empty() {
        bail!("files is empty");
    }
    for f in p.files.iter().chain(&p.sign) {
        if f.is_empty() || f.starts_with('/') || f.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
            bail!("{f:?}: a path in the checkout, with no . or .. parts");
        }
    }
    if let Some(s) = p.sign.iter().find(|s| !p.files.contains(s)) {
        bail!("sign names {s:?}, which files doesn't");
    }
    Ok(p.clone())
}

/// Whether a push of `branch` runs this workflow.
pub fn push_runs(w: &Workflow, branch: &str) -> bool {
    match &w.on.push {
        None => w.on.schedule.is_none() && w.on.merge_queue.is_none(),
        Some(Push { branches: None }) => true,
        Some(Push { branches: Some(globs) }) => globs.iter().any(|g| glob_match(g, branch)),
    }
}

/// Whether main runs this workflow at all: on a push of it, a schedule, or a merge queue.
pub fn runs_on_main(w: &Workflow) -> bool {
    push_runs(w, "main") || w.on.schedule.is_some() || w.on.merge_queue.is_some()
}

pub fn plan(files: &[(String, String)], branch: &str) -> Result<Vec<PlannedJob>> {
    plan_for(files, branch, Trigger::Push)
}

/// The jobs a run plans: a push's (every workflow but a schedule-only one), or a schedule's (the
/// workflows it fired).
pub fn plan_for(files: &[(String, String)], branch: &str, trigger: Trigger) -> Result<Vec<PlannedJob>> {
    let mut jobs = vec![];
    for (stem, text) in files {
        let w = parse(text).with_context(|| format!("{DIR}/{stem}.yml"))?;
        for s in w.on.schedule.iter().flatten() {
            cron_matches(&s.cron, chrono::Utc::now()).with_context(|| format!("{DIR}/{stem}.yml"))?;
        }
        let on_push = push_runs(&w, branch);
        let triggered = match trigger {
            Trigger::Schedule(stems) => w.on.schedule.is_some() && stems.contains(stem),
            Trigger::Push => on_push,
            Trigger::Queue => on_push || w.on.merge_queue.is_some(),
        };
        if !triggered {
            continue;
        }
        let local: BTreeSet<&String> = w.jobs.keys().collect();
        for (id, j) in &w.jobs {
            let needs = j.needs.list();
            if let Some(missing) = needs.iter().find(|n| !local.contains(n)) {
                bail!("{DIR}/{stem}.yml: job {id:?} needs unknown job {missing:?}");
            }
            let mut env = w.env.clone();
            env.extend(j.env.clone());
            jobs.push(PlannedJob {
                id: format!("{stem}/{id}"),
                runs_on: j.runs_on.clone(),
                lfs: j.lfs,
                needs: needs.iter().map(|n| format!("{stem}/{n}")).collect(),
                env,
                timeout_minutes: j.timeout_minutes,
                continue_on_error: j.continue_on_error,
                publish: match &j.publish {
                    None => None,
                    Some(p) => Some(check_publish(p).with_context(|| format!("{DIR}/{stem}.yml: job {id:?}: publish"))?),
                },
                warm: match &j.warm {
                    None => None,
                    Some(w) => Some(check_warm(w).with_context(|| format!("{DIR}/{stem}.yml: job {id:?}: warm"))?),
                },
                notice: None,
                unpublished: None,
                steps: j
                    .steps
                    .iter()
                    .enumerate()
                    .map(|(i, s)| PlannedStep {
                        name: s.name.clone().unwrap_or_else(|| format!("step {}", i + 1)),
                        run: s.run.clone(),
                        env: s.env.clone(),
                        working_directory: s.working_directory.clone(),
                    })
                    .collect(),
            });
        }
        let _ = w.name; // shown nowhere yet; the file stem names the workflow
    }
    order(jobs)
}

/// Topological order by `needs`; a cycle is an error.
fn order(mut jobs: Vec<PlannedJob>) -> Result<Vec<PlannedJob>> {
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut out = vec![];
    while !jobs.is_empty() {
        let ready = jobs.iter().position(|j| j.needs.iter().all(|n| done.contains(n)));
        let Some(i) = ready else {
            let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
            bail!("jobs need each other in a cycle: {}", ids.join(", "));
        };
        let j = jobs.remove(i);
        done.insert(j.id.clone());
        out.push(j);
    }
    Ok(out)
}

/// The shell script that runs a job's steps in order, stopping at the first
/// failure. Env values and paths are single-quoted.
pub fn script(job: &PlannedJob) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let mut s = String::from("#!/bin/bash\nset -eo pipefail\n");
    for (k, v) in &job.env {
        if k == "MF_QUEUE_CANDIDATE" {
            continue; // only mf sets this (mf-hpwj): a branch workflow cannot make itself a candidate
        }
        s.push_str(&format!("export {k}={}\n", q(v)));
    }
    for (i, step) in job.steps.iter().enumerate() {
        let n = i + 1;
        s.push_str(&format!("echo {}\n", q(&format!("::: step {n}: {}", step.name))));
        // Each step's end, for the worker to read back (mf-pvx.4): `::: step N: exit C after Ss`.
        s.push_str("t0=$SECONDS; c=0\n(\n");
        s.push_str(&format!("  cd \"$MF_WORK\"/{}\n", q(step.working_directory.as_deref().unwrap_or("."))));
        for (k, v) in &step.env {
            if k == "MF_QUEUE_CANDIDATE" {
                continue;
            }
            s.push_str(&format!("  export {k}={}\n", q(v)));
        }
        s.push_str(&format!("  bash -eo pipefail -c {}\n", q(&step.run)));
        s.push_str(") || c=$?\n");
        // Its own line even when the step's output ended without a newline, or in a CR. The
        // script can't see how it ended without carrying the output through itself, so output
        // that did end in a newline is followed by one empty line, in the log as everywhere.
        s.push_str(&format!("printf '\\n::: step {n}: exit %s after %ss\\n' \"$c\" \"$((SECONDS - t0))\"\n[ \"$c\" = 0 ] || exit \"$c\"\n"));
    }
    s
}

pub fn valid_env_key(k: &str) -> bool {
    !k.is_empty() && !k.starts_with(|c: char| c.is_ascii_digit()) && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Every env key in a plan must be a plain shell name (they go into `export`).
pub fn check_env_keys(jobs: &[PlannedJob]) -> Result<()> {
    for j in jobs {
        let keys = j.env.keys().chain(j.steps.iter().flat_map(|s| s.env.keys()));
        if let Some(bad) = keys.into_iter().find(|k| !valid_env_key(k)) {
            bail!("job {}: env name {bad:?} is not a shell variable name", j.id);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    #[test]
    fn crons_match_their_minutes() {
        let at = |y, mo, d, h, mi| chrono::Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap();
        let m = |e: &str, t| super::cron_matches(e, t).unwrap();
        // 2026-12-05 is a Saturday.
        assert!(m("45 3 * * *", at(2026, 12, 5, 3, 45)));
        assert!(!m("45 3 * * *", at(2026, 12, 5, 3, 46)) && !m("45 3 * * *", at(2026, 12, 5, 4, 45)));
        assert!(m("* * * * *", at(2026, 1, 1, 0, 0)));
        assert!(m("*/15 * * * *", at(2026, 12, 5, 9, 30)) && !m("*/15 * * * *", at(2026, 12, 5, 9, 31)));
        assert!(m("0 9-17/4 * * *", at(2026, 12, 5, 13, 0)) && !m("0 9-17/4 * * *", at(2026, 12, 5, 12, 0)));
        assert!(m("0 0 * * 6", at(2026, 12, 5, 0, 0)) && !m("0 0 * * 1-5", at(2026, 12, 5, 0, 0)));
        assert!(m("0 0 * * 7", at(2026, 12, 6, 0, 0)) && m("0 0 * * 0", at(2026, 12, 6, 0, 0)), "Sunday is 0 and 7");
        assert!(m("0 0 1,15 * *", at(2026, 12, 15, 0, 0)) && !m("0 0 1,15 * *", at(2026, 12, 14, 0, 0)));
        for bad in ["45 3 * *", "60 * * * *", "* 24 * * *", "*/0 * * * *", "x * * * *", "5-1 * * * *"] {
            assert!(super::cron_matches(bad, at(2026, 1, 1, 0, 0)).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_merge_queue_workflow_runs_on_candidates_and_not_on_branch_pushes() {
        let files = vec![
            ("ci".to_string(), "jobs:\n  checks:\n    steps:\n      - run: 'true'\n".to_string()),
            ("tests".to_string(), "on:\n  push:\n    branches: [main]\n  merge_queue: {}\njobs:\n  full:\n    steps:\n      - run: 'true'\n".to_string()),
            ("queue-only".to_string(), "on:\n  merge_queue: {}\njobs:\n  q:\n    steps:\n      - run: 'true'\n".to_string()),
        ];
        let ids = |p: Vec<PlannedJob>| p.into_iter().map(|j| j.id).collect::<Vec<_>>();
        assert_eq!(ids(super::plan_for(&files, "agent/x", super::Trigger::Push).unwrap()), ["ci/checks"], "a branch push runs only its own");
        assert_eq!(ids(super::plan_for(&files, "agent/x", super::Trigger::Queue).unwrap()), ["ci/checks", "tests/full", "queue-only/q"], "a candidate runs those and the queue's");
        assert_eq!(ids(super::plan_for(&files, "main", super::Trigger::Push).unwrap()), ["ci/checks", "tests/full"], "main's push runs what names main");
        assert!(super::has_merge_queue(&files) && !super::has_merge_queue(&files[..1]));
    }

    #[test]
    fn a_scheduled_workflow_runs_only_when_scheduled() {
        let files = vec![
            ("ci".to_string(), "jobs:\n  t:\n    steps:\n      - run: 'true'\n".to_string()),
            ("nightly".to_string(), "on:\n  schedule: [{cron: \"45 3 * * *\"}]\njobs:\n  full:\n    steps:\n      - run: 'true'\n".to_string()),
            ("both".to_string(), "on:\n  push:\n    branches: [main]\n  schedule: [{cron: \"0 1 * * *\"}]\njobs:\n  b:\n    steps:\n      - run: 'true'\n".to_string()),
        ];
        let ids = |p: Vec<super::PlannedJob>| p.into_iter().map(|j| j.id).collect::<Vec<_>>();
        assert_eq!(ids(super::plan(&files, "main").unwrap()), ["ci/t", "both/b"], "a push runs all but the schedule-only one");
        assert_eq!(ids(super::plan(&files, "agent/x").unwrap()), ["ci/t"]);
        let fired = vec!["nightly".to_string()];
        assert_eq!(ids(super::plan_for(&files, "main", super::Trigger::Schedule(&fired)).unwrap()), ["nightly/full"], "a schedule runs what it fired");
        assert_eq!(super::schedules(&files), [("nightly".to_string(), "45 3 * * *".to_string()), ("both".to_string(), "0 1 * * *".to_string())]);
        let broken = vec![("n".to_string(), "on:\n  schedule: [{cron: \"45 3 * *\"}]\njobs:\n  f:\n    steps:\n      - run: 'true'\n".to_string())];
        assert!(super::plan(&broken, "main").is_err(), "a bad cron is the workflow's error");
    }

    /// mf's own workflows (.mf/workflows): its build, which deploy/wicket/build.sh downloads,
    /// runs and publishes on main only, and every push runs the tests.
    #[test]
    fn microforges_own_workflows_build_on_main_only() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/.mf/workflows");
        let files: Vec<(String, String)> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            // Its files: github/ holds the GitHub wrapper (mf-200p), which mf's planner never reads.
            .filter(|p| p.is_file())
            .map(|p| (p.file_stem().unwrap().to_string_lossy().to_string(), std::fs::read_to_string(&p).unwrap()))
            .collect();
        let main = plan(&files, "main").unwrap();
        let ids: Vec<&str> = main.iter().map(|j| j.id.as_str()).collect();
        let b = main.iter().find(|j| j.id == "build/build").unwrap_or_else(|| panic!("a build job on main: {ids:?}"));
        let p = b.publish.as_ref().expect("it publishes");
        assert_eq!((p.package.as_str(), p.files.clone()), ("mf-main", vec!["dist/mf".to_string(), "dist/mf.sha256".to_string()]));
        assert!(main.iter().any(|j| j.id == "ci/test"));
        let branch = plan(&files, "agent/mf-1-x").unwrap();
        assert!(branch.iter().all(|j| j.id != "build/build"), "no release build on a branch");
        assert!(branch.iter().any(|j| j.id == "ci/test"));
    }

    use super::*;

    const WF: &str = r#"
on:
  push:
    branches: ["agent/**", "main"]
env: { A: "1" }
jobs:
  test:
    needs: lint
    runs-on: rust
    env: { B: "it's" }
    steps:
      - run: cargo test
        working-directory: sub
  lint:
    steps:
      - name: fmt
        run: cargo fmt --check
"#;

    #[test]
    fn plans_jobs_in_needs_order() {
        let p = plan(&[("ci".into(), WF.into())], "agent/mf-1-x").unwrap();
        let ids: Vec<&str> = p.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, ["ci/lint", "ci/test"]);
        assert_eq!(p[1].needs, ["ci/lint"]);
        assert_eq!(p[1].runs_on, "rust");
        assert_eq!(p[0].runs_on, "default");
        assert_eq!(p[1].env["A"], "1");
        assert_eq!(p[0].steps[0].name, "fmt");
        assert_eq!(p[1].steps[0].name, "step 1");
    }

    #[test]
    fn a_job_declares_its_warm_directories() {
        // mf-9yp.1: the repo says what's worth keeping warm; mf keys and publishes it.
        let wf = |warm: &str| format!("jobs:\n  t:\n    steps:\n      - run: 'true'\n{warm}");
        let warm = |w: &str| plan(&[("ci".into(), wf(w))], "main").map(|p| p[0].warm.clone());
        assert_eq!(warm("").unwrap(), None, "none declared: the profile's default");
        assert_eq!(warm("    warm: []\n").unwrap(), Some(vec![]), "[] turns it off");
        let d = |p: &str, e: Option<&str>| WarmDir { path: p.into(), env: e.map(Into::into) };
        assert_eq!(warm("    warm: [target]\n").unwrap(), Some(vec![d("/workspace/target", None)]), "a relative path is under /workspace");
        assert_eq!(
            warm("    warm:\n      - { path: /workspace/target, env: CARGO_TARGET_DIR }\n      - .cache/npm\n      - node_modules/\n").unwrap(),
            Some(vec![d("/workspace/target", Some("CARGO_TARGET_DIR")), d("/workspace/.cache/npm", None), d("/workspace/node_modules", None)])
        );
        let bad = |w: &str| format!("{:#}", warm(w).unwrap_err());
        for (w, says) in [
            ("    warm: [/tmp/target]\n", "under /workspace"),
            ("    warm: [/workspace]\n", "under /workspace"),
            ("    warm: [/workspacex/t]\n", "under /workspace"),
            ("    warm: [../etc]\n", "segments of"),
            ("    warm: [a/./b]\n", "segments of"),
            ("    warm: [a//b]\n", "segments of"),
            ("    warm: [Target]\n", "segments of"),
            ("    warm: ['a b']\n", "segments of"),
            ("    warm: [work]\n", "mf's own"),
            ("    warm: [work/target]\n", "mf's own"),
            ("    warm: [out]\n", "mf's own"),
            ("    warm: [.mf-cache]\n", "mf's own"),
            ("    warm: [target, /workspace/target]\n", "the same directory"),
            ("    warm: [cache, cache/npm]\n", "nested"),
            ("    warm: [cache/npm, cache]\n", "nested"),
            ("    warm: [a, b, c, d, e]\n", "at most 4"),
            ("    warm: [{ path: a, env: X }, { path: b, env: X }]\n", "set for"),
            ("    warm: [{ path: a, env: 'not-a-name' }]\n", "not a shell variable name"),
        ] {
            let e = bad(w);
            assert!(e.contains(says) && e.contains("job \"t\": warm"), "{w}: {e}");
        }
        let long = format!("    warm: [{}]\n", "a".repeat(250));
        assert!(bad(&long).contains("at most 255 bytes"));
        assert!(warm("    warm: [{ path: a, key: k }]\n").is_err(), "a workflow names no key: mf builds it");
        assert!(warm("    warm: [{ path: a, publish: true }]\n").is_err(), "nor whether it publishes");
    }

    #[test]
    fn a_job_asks_for_lfs_with_a_boolean() {
        let wf = |lfs: &str| format!("jobs:\n  t:\n    steps:\n      - run: 'true'\n{lfs}");
        assert!(!plan(&[("ci".into(), wf(""))], "main").unwrap()[0].lfs, "off by default");
        assert!(plan(&[("ci".into(), wf("    lfs: true\n"))], "main").unwrap()[0].lfs);
        assert!(!plan(&[("ci".into(), wf("    lfs: false\n"))], "main").unwrap()[0].lfs);
        let e = format!("{:#}", plan(&[("ci".into(), wf("    lfs: 'yes'\n"))], "main").unwrap_err());
        assert!(e.contains("lfs") && e.contains("boolean"), "a non-boolean is refused: {e}");
    }

    #[test]
    fn branch_filters() {
        assert!(plan(&[("ci".into(), WF.into())], "feature/x").unwrap().is_empty());
        assert_eq!(plan(&[("ci".into(), WF.into())], "main").unwrap().len(), 2);
        assert!(glob_match("agent/*", "agent/x"));
        assert!(!glob_match("agent/*", "agent/x/y"));
        assert!(glob_match("agent/**", "agent/x/y"));
        assert!(glob_match("**", "anything/at/all"));
        assert!(!glob_match("main", "mainline"));
    }

    #[test]
    fn rejects_what_it_does_not_run() {
        let uses = "jobs:\n  a:\n    steps:\n      - uses: actions/checkout@v4\n";
        assert!(plan(&[("x".into(), uses.into())], "b").is_err());
        let pr = "on:\n  pull_request: {}\njobs:\n  a:\n    steps:\n      - run: 'true'\n";
        assert!(plan(&[("x".into(), pr.into())], "b").is_err());
        let missing = "jobs:\n  a:\n    needs: nope\n    steps:\n      - run: 'true'\n";
        assert!(plan(&[("x".into(), missing.into())], "b").is_err());
        let cycle = "jobs:\n  a:\n    needs: b\n    steps: [{run: 'true'}]\n  b:\n    needs: a\n    steps: [{run: 'true'}]\n";
        assert!(plan(&[("x".into(), cycle.into())], "b").is_err());
        let escape = "jobs:\n  a:\n    steps:\n      - run: 'true'\n        working-directory: ../..\n";
        assert!(plan(&[("x".into(), escape.into())], "b").is_err());
        let empty = "jobs:\n  a:\n    steps: []\n";
        assert!(plan(&[("x".into(), empty.into())], "b").is_err());
    }

    #[test]
    fn script_quotes_values() {
        let p = plan(&[("ci".into(), WF.into())], "main").unwrap();
        let s = script(&p[1]);
        assert!(s.contains("export B='it'\\''s'"), "{s}");
        assert!(s.contains("cd \"$MF_WORK\"/'sub'"), "{s}");
        assert!(check_env_keys(&p).is_ok());
    }

    /// What the job's real script writes, read back as the worker reads it: each step keeps its
    /// own verdict however its output ends, and marker text inside a line is only output.
    #[test]
    fn a_steps_verdict_survives_output_with_no_final_newline() {
        let fake = "printf 'said ::: step 1: exit 7 after 9s'";
        let cases: [(&[&str], &[&str]); 5] = [
            (&["printf done", "printf 'progress\\r'", "echo ok", "true"], &["pass", "pass", "pass", "pass"]),
            (&["echo ok", "printf broke; exit 3", "echo never"], &["pass", "fail", "skipped"]),
            (&["printf 'broke\\r'; false", "echo never"], &["fail", "skipped"]),
            (&[fake, "printf 'x ::: step 2: exit 0 after 0s'; exit 1"], &["pass", "fail"]),
            (&["echo ok", "echo broke >&2; exit 2"], &["pass", "fail"]),
        ];
        for (runs, want) in cases {
            let steps: String = runs.iter().map(|r| format!("      - run: {}\n", serde_json::Value::from(*r))).collect();
            let p = plan(&[("ci".into(), format!("jobs:\n  t:\n    steps:\n{steps}"))], "agent/x").unwrap();
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("job.log");
            let out = std::fs::File::create(&log).unwrap();
            let status = std::process::Command::new("bash")
                .args(["-c", &script(&p[0])])
                .env("MF_WORK", dir.path())
                .stdout(out.try_clone().unwrap())
                .stderr(out)
                .status()
                .unwrap();
            assert_eq!(status.success(), !want.contains(&"fail"), "{runs:?}");
            let got = crate::ci::step_results(&log, &p[0]);
            let said = std::fs::read_to_string(&log).unwrap();
            assert_eq!(got.iter().map(|s| s.status.as_str()).collect::<Vec<_>>(), want, "{runs:?}: {said}");
            // The framing: nothing added after unfinished output, one empty line after a whole one.
            if runs[0] == "printf done" {
                assert!(said.contains("\ndone\n::: step 1: exit 0 ") && said.contains("\nok\n\n::: step 3: exit 0 "), "{said:?}");
            }
        }
    }

    #[test]
    fn script_never_exports_the_candidate_signal_from_a_workflow() {
        let wf = "jobs:\n  t:\n    env:\n      MF_QUEUE_CANDIDATE: \"1\"\n    steps:\n      - run: \"true\"\n        env:\n          MF_QUEUE_CANDIDATE: \"1\"\n";
        let p = plan(&[("ci".into(), wf.into())], "agent/x").unwrap();
        let s = script(&p[0]);
        assert!(!s.contains("MF_QUEUE_CANDIDATE"), "{s}");
    }

    #[test]
    fn publish_is_checked_when_planned() {
        let wf = |publish: &str| format!("jobs:\n  b:\n    steps:\n      - run: true\n    publish:\n{publish}");
        let ok = plan(&[("build".into(), wf("      package: w-main\n      version: ${MF_SHA}\n      files: [dist/*.tar.gz]\n      sign: [dist/*.tar.gz]\n"))], "main").unwrap();
        let p = ok[0].publish.as_ref().unwrap();
        assert_eq!(p.version_for("abc"), "abc");
        for (bad, why) in [
            ("      package: w-main\n      version: v\n      files: []\n", "files is empty"),
            ("      package: w-main\n      version: v\n      files: [../x]\n", "no . or .. parts"),
            ("      package: w-main\n      version: v\n      files: [a]\n      sign: [b]\n", "which files doesn't"),
            ("      package: 'bad name'\n      version: v\n      files: [a]\n", "isn't a package name"),
            ("      package: w\n      version: v\n      files: [a]\n      extra: 1\n", "unknown field"),
        ] {
            let e = format!("{:#}", plan(&[("build".into(), wf(bad))], "main").unwrap_err());
            assert!(e.contains(why), "{bad}: {e}");
        }
        assert!(path_match("dist/*.tar.gz", "dist/w-1.tar.gz") && !path_match("dist/*.tar.gz", "dist/x/w.tar.gz") && !path_match("*.tar.gz", "dist/w.tar.gz"));
    }

}
