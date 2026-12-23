//! The runner API (mf-chb.9): how an outside runner (`mf runner`) takes and reports the jobs of a
//! runner profile. A runner token (an agent token named `runner.<profile>`) may use it for that
//! profile alone. mf stays the writer of every note and log: the runner only streams bytes in.
//!
//!   POST /api/ci/runner/claim            {"profile"}: the next job, or {"job": null} (long poll),
//!                                        saying whether a run it could still hand a job is coming
//!   POST /api/ci/runner/jobs/<id>/beat    the runner is still on it
//!   POST /api/ci/runner/jobs/<id>/log     raw bytes, appended to the job's log
//!   PUT  /api/ci/runner/jobs/<id>/out     the job's $MF_OUT as a tarball (checked, then unpacked)
//!   POST /api/ci/runner/jobs/<id>/done    {"exit", "timed_out"}

use crate::config::Principal;
use crate::base::Error;
use crate::forge::Forge;
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a claim waits for a job before answering none.
const CLAIM_WAIT: Duration = Duration::from_secs(20);

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn db(forge: &Forge) -> Result<rusqlite::Connection, Error> {
    crate::store::open(&forge.root.dir).map_err(Error::Internal)
}

/// Whether a run that could still queue this profile a job is in flight: one spooled in a repo
/// the profile serves (a worker may not have planned it yet), or one a worker has taken and not
/// finished. A one-shot runner (`mf runner --once`) waits for such a run rather than stop in the
/// gap between a merge spooling its run and a worker queueing the job (mf-nfh). It is per repo,
/// not per ref or workflow: waiting for a run of its repo to end is what a one-shot runner is
/// for, and planning a run to see what it holds would take this outside the claim.
fn pending(forge: &Forge, profile: &str) -> bool {
    let Ok(settings) = crate::ci_settings::Settings::load(&forge.root) else { return false };
    let Some(scope) = settings.profiles.get(profile).and_then(|p| p.runner.as_ref()) else { return false };
    let mut repos = crate::ci_drain::in_flight_repos();
    if let Ok(c) = db(forge)
        && let Ok(spooled) = crate::store::spool_repos(&c)
    {
        repos.extend(spooled);
    }
    repos.iter().any(|r| scope.repos.contains(r))
}

/// The profile this principal may run jobs for, or why it may not.
fn profile_of(p: &Principal) -> Result<&str, Error> {
    p.runner_profile().ok_or_else(|| Error::Forbidden("only a runner token (an agent named runner.<profile>) may use the runner API".into()))
}

/// A claimed job this runner may report on.
fn its_job(forge: &Forge, p: &Principal, id: i64) -> Result<crate::store::RemoteJob, Error> {
    let profile = profile_of(p)?;
    let j = crate::store::remote_get(&db(forge)?, id).map_err(Error::Internal)?.ok_or_else(|| Error::NotFound(format!("no runner job {id}")))?;
    if j.profile != profile || j.claimed_by.as_deref() != Some(p.actor().as_str()) {
        return Err(Error::Forbidden(format!("runner job {id} isn't this runner's")));
    }
    if j.state != "claimed" {
        return Err(Error::Refused(json!({ "error": format!("runner job {id} is {} ({})", j.state, j.why.unwrap_or_default()) })));
    }
    Ok(j)
}

/// A runner token's repos must cover every repo its profile serves, and so must its principal's
/// grants: the profile's name alone (`runner.<profile>`) grants nothing beyond them.
fn check_scope(root: &crate::config::Root, settings: &crate::ci_settings::Settings, p: &Principal, profile: &str) -> Result<(), Error> {
    let Some(scope) = settings.profiles.get(profile).and_then(|x| x.runner.as_ref()) else {
        return Err(Error::Forbidden(format!("no runner profile {profile} is configured, so this token has nothing to run")));
    };
    if let Some(r) = scope.repos.iter().find(|r| !p.may_use(r)) {
        return Err(Error::Forbidden(format!("this token may not use the repo {r:?}, which profile {profile} serves, so it can't run that profile's jobs")));
    }
    // And by the grants, repo by repo (mf-3z5b): the request names no repo, so the door only
    // checked that the principal holds some live grant and kept the token's flags. A claimed job
    // carries its repo's script and env, so reading each repo the profile serves is the least.
    if let Some(r) = scope.repos.iter().find(|r| !crate::grants::may_read(root, p, r)) {
        return Err(Error::Forbidden(format!("{} has no grant on the repo {r:?}, which profile {profile} serves, so it can't run that profile's jobs", p.actor())));
    }
    Ok(())
}

pub fn claim(forge: &Forge, p: &Principal, body: &Value) -> Result<Value, Error> {
    let profile = profile_of(p)?;
    if let Some(asked) = body.get("profile").and_then(Value::as_str)
        && asked != profile {
            return Err(Error::Forbidden(format!("this token runs jobs of profile {profile}, not {asked}")));
        }
    check_scope(&forge.root, &crate::ci_settings::Settings::load(&forge.root).map_err(Error::Internal)?, p, profile)?;
    let c = db(forge)?;
    // A runner may ask to wait less (mf runner --once asks for a moment, not the full long poll).
    let wait = body.get("wait_s").and_then(Value::as_u64).map(Duration::from_secs).unwrap_or(CLAIM_WAIT).min(CLAIM_WAIT);
    let until = Instant::now() + wait;
    loop {
        if let Some(j) = crate::store::remote_claim(&c, profile, &p.actor(), now()).map_err(Error::Internal)? {
            let env: Value = serde_json::from_str(&j.env).unwrap_or(json!({}));
            return Ok(json!({ "job": { "id": j.id, "repo": j.repo, "sha": j.sha, "ref": j.git_ref, "job": j.job, "run": j.run, "script": j.script, "env": env, "timeout_s": j.timeout_s } }));
        }
        if Instant::now() >= until {
            return Ok(json!({ "job": null, "pending": pending(forge, profile) }));
        }
        // Between looks (a query of mf.db) it holds no request slot (mf-i3lj).
        forge.unslotted(|| std::thread::sleep(Duration::from_millis(500)));
    }
}

pub fn beat(forge: &Forge, p: &Principal, id: i64) -> Result<Value, Error> {
    its_job(forge, p, id)?;
    crate::store::remote_beat(&db(forge)?, id, &p.actor(), now()).map_err(Error::Internal)?;
    Ok(json!({ "ok": true }))
}

/// Append a chunk of the job's output to its log (and count it as a heartbeat).
pub fn log(forge: &Forge, p: &Principal, id: i64, body: &mut dyn Read) -> Result<Value, Error> {
    let j = its_job(forge, p, id)?;
    let mut f = std::fs::OpenOptions::new().append(true).open(&j.log)?;
    let n = std::io::copy(body, &mut f)?;
    crate::store::remote_beat(&db(forge)?, id, &p.actor(), now()).map_err(Error::Internal)?;
    Ok(json!({ "ok": true, "bytes": n }))
}

/// The job's $MF_OUT as a tarball: kept like a boxed job's (mf-pvx.1), checked before unpacking.
pub fn out(forge: &Forge, p: &Principal, id: i64, body: &mut dyn Read) -> Result<Value, Error> {
    let j = its_job(forge, p, id)?;
    let log = Path::new(&j.log);
    let cap = crate::ci::OUT_MAX_BYTES + crate::ci::OUT_MAX_FILES as u64 * 1024 + (1 << 20);
    std::fs::create_dir_all(forge.root.work_dir())?;
    let tmp = tempfile::Builder::new().prefix("mf-runner-out-").tempdir_in(forge.root.work_dir())?;
    let tarball = tmp.path().join("out.tar");
    let n = std::io::copy(&mut body.take(cap + 1), &mut std::fs::File::create(&tarball)?)?;
    let kept = if n > cap {
        Ok(crate::ci::OutKept::Dropped(format!("more than {} MiB", crate::ci::OUT_MAX_BYTES >> 20)))
    } else {
        crate::ci::unpack_out(&tarball, &tmp.path().join("out"), &crate::ci::out_dir(log))
    };
    let said = format!("{kept:?}");
    crate::ci::log_out(log, kept);
    Ok(json!({ "ok": true, "kept": said }))
}

pub fn done(forge: &Forge, p: &Principal, id: i64, body: &Value) -> Result<Value, Error> {
    its_job(forge, p, id)?;
    let exit = body.get("exit").and_then(Value::as_i64).ok_or_else(|| Error::BadRequest("exit: the job's exit status".into()))?;
    let timed_out = body.get("timed_out").and_then(Value::as_bool).unwrap_or(false);
    if !crate::store::remote_finish(&db(forge)?, id, &p.actor(), exit, timed_out).map_err(Error::Internal)? {
        return Err(Error::Refused(json!({ "error": format!("runner job {id} had already ended") })));
    }
    Ok(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Role;

    #[test]
    fn a_runner_token_must_cover_its_profiles_repos_to_claim() {
        let env = "[profile.deploy]\nrunner = true\nrepos = [\"a\", \"b\"]\nworkflows = [\"d\"]\nrefs = [\"refs/heads/main\"]\n[profile.deploy.env]\nPATH = \"/bin\"\nHOME = \"/h\"\n";
        let settings = crate::ci_settings::parse(env).unwrap();
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let check_scope = |s: &crate::ci_settings::Settings, p: &Principal, profile: &str| check_scope(&root, s, p, profile);
        let tok = |repos: Option<Vec<&str>>| Principal { user: "alex".into(), role: Role::Agent, agent: Some("runner.deploy".into()), repos: repos.map(|r| r.into_iter().map(String::from).collect()), read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert!(check_scope(&settings, &tok(None), "deploy").is_ok(), "every repo");
        assert!(check_scope(&settings, &tok(Some(vec!["a", "b", "c"])), "deploy").is_ok());
        assert!(matches!(check_scope(&settings, &tok(Some(vec!["a"])), "deploy"), Err(Error::Forbidden(_))), "covers only a");
        assert!(matches!(check_scope(&settings, &tok(Some(vec!["z"])), "deploy"), Err(Error::Forbidden(_))));
        assert!(matches!(check_scope(&settings, &tok(None), "nope"), Err(Error::Forbidden(_))), "no such profile");
    }

    #[test]
    fn a_runner_whose_grants_cover_only_some_of_its_profiles_repos_claims_nothing() {
        // mf-3z5b review: a runner token minted with no repo list reaches every repo by its flags;
        // with a grant only on a, it must not claim b's jobs (their script and env).
        let f = crate::testfx::fx();
        let root = &f.forge.root;
        std::fs::write(&root.config, "[ci]\njobs = 4\ntimeout_s = 1800\nsandbox = \"bwrap\"\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/h\"\n[ci.profile.deploy]\nrunner = true\nrepos = [\"a\", \"b\"]\nworkflows = [\"d\"]\nrefs = [\"refs/heads/main\"]\n[ci.profile.deploy.env]\nPATH = \"/bin\"\nHOME = \"/h\"\n").unwrap();
        let secret = root.add_token("alex", Role::Agent, &crate::config::NewToken { agent: Some("runner.deploy".into()), ..Default::default() }).unwrap();
        let p = match root.users().unwrap().find(&secret, chrono::Utc::now()) {
            crate::config::Lookup::Valid(p) => p,
            other => panic!("{other:?}"),
        };
        let c = crate::store::open(&root.dir).unwrap();
        let grant = |repo: &str| crate::grants::Grant { principal: "runner.deploy".into(), repo: repo.into(), role: crate::grants::GrantRole::Write, push: None, expires: None, created_by: "t".into(), created: String::new() };
        c.execute("DELETE FROM grants WHERE principal = 'runner.deploy'", []).unwrap();
        crate::grants::put(&c, &grant("a")).unwrap();
        let job = crate::store::RemoteJob { id: 0, profile: "deploy".into(), repo: "b".into(), sha: "0".repeat(40), git_ref: "refs/heads/main".into(), job: "d/deploy".into(), run: 1, script: "echo b's secret".into(), env: "{}".into(), timeout_s: 60, log: root.dir.join("b.log").display().to_string(), state: "queued".into(), claimed_by: None, claimed_at: None, beat: None, exit_code: None, timed_out: None, why: None, created: 0 };
        crate::store::remote_add(&c, &job).unwrap();
        let mut seen = p.clone();
        crate::grants::resolve_global(root, &mut seen).unwrap();
        let r = claim(&f.forge, &seen, &json!({ "wait_s": 0 }));
        assert!(matches!(&r, Err(Error::Forbidden(why)) if why.contains("\"b\"")), "no grant on b: refused, no job: {r:?}");
        // With a grant on b too, the same token claims it.
        crate::grants::put(&c, &grant("b")).unwrap();
        let got = claim(&f.forge, &seen, &json!({ "wait_s": 0 })).unwrap();
        assert_eq!(got["job"]["repo"], "b", "{got}");
    }
}
