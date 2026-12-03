//! CI workflows read from the repo: `.mf/workflows/*.yml` at the pushed commit.
//!
//! An Actions-like subset. The workflow comes from the branch under test, so it
//! only says *what runs*; `runs-on` names a runner profile in the server's
//! mf.toml's `[ci]`, which says *what the job gets*. Unknown keys are errors, so a
//! workflow written for another system (`uses:`, `services:`, ...) fails loudly
//! instead of half-running.
//!
//! ```yaml
//! name: ci
//! on:
//!   push:
//!     branches: ["agent/**", "main"]   # globs; leave out to run on every branch
//! jobs:
//!   lint:
//!     runs-on: rust                    # a runner profile; default "default"
//!     steps:
//!       - run: cargo fmt --check
//!   test:
//!     needs: [lint]
//!     timeout-minutes: 30              # capped by the profile
//!     env: { RUST_BACKTRACE: "1" }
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
    pub needs: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_minutes: Option<u64>,
    /// See Job::continue_on_error.
    pub continue_on_error: bool,
    pub steps: Vec<PlannedStep>,
    pub publish: Option<Publish>,
    /// What mf says at the top of the job's log: why it runs as it does (mf-spl.6).
    pub notice: Option<String>,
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
fn check_publish(p: &Publish) -> Result<Publish> {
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

pub fn plan(files: &[(String, String)], branch: &str) -> Result<Vec<PlannedJob>> {
    let mut jobs = vec![];
    for (stem, text) in files {
        let w = parse(text).with_context(|| format!("{DIR}/{stem}.yml"))?;
        let triggered = match &w.on.push {
            None => true,
            Some(Push { branches: None }) => true,
            Some(Push { branches: Some(globs) }) => globs.iter().any(|g| glob_match(g, branch)),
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
                needs: needs.iter().map(|n| format!("{stem}/{n}")).collect(),
                env,
                timeout_minutes: j.timeout_minutes,
                continue_on_error: j.continue_on_error,
                publish: match &j.publish {
                    None => None,
                    Some(p) => Some(check_publish(p).with_context(|| format!("{DIR}/{stem}.yml: job {id:?}: publish"))?),
                },
                notice: None,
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
        s.push_str(&format!("export {k}={}\n", q(v)));
    }
    for (i, step) in job.steps.iter().enumerate() {
        let n = i + 1;
        s.push_str(&format!("echo {}\n", q(&format!("::: step {n}: {}", step.name))));
        // Each step's end, for the worker to read back (mf-pvx.4): `::: step N: exit C after Ss`.
        s.push_str("t0=$SECONDS; c=0\n(\n");
        s.push_str(&format!("  cd \"$MF_WORK\"/{}\n", q(step.working_directory.as_deref().unwrap_or("."))));
        for (k, v) in &step.env {
            s.push_str(&format!("  export {k}={}\n", q(v)));
        }
        s.push_str(&format!("  bash -eo pipefail -c {}\n", q(&step.run)));
        s.push_str(") || c=$?\n");
        s.push_str(&format!("echo \"::: step {n}: exit $c after $((SECONDS - t0))s\"\n[ \"$c\" = 0 ] || exit \"$c\"\n"));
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
    /// mf's own workflows (.mf/workflows): its build, which deploy/wicket/build.sh downloads,
    /// runs and publishes on main only, and every push runs the tests.
    #[test]
    fn microforges_own_workflows_build_on_main_only() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/.mf/workflows");
        let files: Vec<(String, String)> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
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
