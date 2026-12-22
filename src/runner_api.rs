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

/// A runner token's repos must cover every repo its profile serves: the profile's name alone
/// (`runner.<profile>`) grants nothing beyond the token's own scope.
fn check_scope(settings: &crate::ci_settings::Settings, p: &Principal, profile: &str) -> Result<(), Error> {
    let Some(scope) = settings.profiles.get(profile).and_then(|x| x.runner.as_ref()) else {
        return Err(Error::Forbidden(format!("no runner profile {profile} is configured, so this token has nothing to run")));
    };
    if let Some(r) = scope.repos.iter().find(|r| !p.may_use(r)) {
        return Err(Error::Forbidden(format!("this token may not use the repo {r:?}, which profile {profile} serves, so it can't run that profile's jobs")));
    }
    Ok(())
}

pub fn claim(forge: &Forge, p: &Principal, body: &Value) -> Result<Value, Error> {
    let profile = profile_of(p)?;
    if let Some(asked) = body.get("profile").and_then(Value::as_str)
        && asked != profile {
            return Err(Error::Forbidden(format!("this token runs jobs of profile {profile}, not {asked}")));
        }
    check_scope(&crate::ci_settings::Settings::load(&forge.root).map_err(Error::Internal)?, p, profile)?;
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
        let tok = |repos: Option<Vec<&str>>| Principal { user: "alex".into(), role: Role::Agent, agent: Some("runner.deploy".into()), repos: repos.map(|r| r.into_iter().map(String::from).collect()), read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        assert!(check_scope(&settings, &tok(None), "deploy").is_ok(), "every repo");
        assert!(check_scope(&settings, &tok(Some(vec!["a", "b", "c"])), "deploy").is_ok());
        assert!(matches!(check_scope(&settings, &tok(Some(vec!["a"])), "deploy"), Err(Error::Forbidden(_))), "covers only a");
        assert!(matches!(check_scope(&settings, &tok(Some(vec!["z"])), "deploy"), Err(Error::Forbidden(_))));
        assert!(matches!(check_scope(&settings, &tok(None), "nope"), Err(Error::Forbidden(_))), "no such profile");
    }
}
