//! The runner API (mf-chb.9): how an outside runner (`mf runner`) takes and reports the jobs of a
//! runner profile. A runner token (an agent token named `runner.<profile>`) may use it for that
//! profile alone. mf stays the writer of every note and log: the runner only streams bytes in.
//!
//!   POST /api/ci/runner/claim            {"profile", "claim_id"}: the next job, or {"job": null}
//!                                        (long poll), saying whether a run it could still hand a
//!                                        job is coming. A repeat of a claim_id whose answer was
//!                                        lost gets the same job (mf-g9fu); see store::remote_claim
//!   POST /api/ci/runner/jobs/<id>/beat    {"claim_id"}: the runner is still on it (its first: it
//!                                        started, and the job is never handed out again)
//!   POST /api/ci/runner/jobs/<id>/log     raw bytes, appended to the job's log
//!   PUT  /api/ci/runner/jobs/<id>/out     the job's $MF_OUT as a tarball (checked, then unpacked)
//!   POST /api/ci/runner/jobs/<id>/done    {"exit", "timed_out", "claim_id"}
//!
//! claim_id is optional throughout: a runner older than mf-g9fu sends none, and is served as before.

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

/// The claim id a runner sent (mf-g9fu), if any.
fn claim_id(body: &Value) -> Result<Option<&str>, Error> {
    match body.get("claim_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() && s.len() <= 128 => Ok(Some(s)),
        Some(_) => Err(Error::BadRequest("claim_id: a string of 1 to 128 characters".into())),
    }
}

/// A claimed job this runner may report on, held by its claim `cid` when it names one.
fn its_job(forge: &Forge, p: &Principal, id: i64, cid: Option<&str>) -> Result<crate::store::RemoteJob, Error> {
    let profile = profile_of(p)?;
    let j = crate::store::remote_get(&db(forge)?, id).map_err(Error::Internal)?.ok_or_else(|| Error::NotFound(format!("no runner job {id}")))?;
    if j.profile != profile || j.claimed_by.as_deref() != Some(p.actor().as_str()) {
        return Err(Error::Forbidden(format!("runner job {id} isn't this runner's")));
    }
    if j.state != "claimed" {
        return Err(Error::Refused(json!({ "error": format!("runner job {id} is {} ({})", j.state, j.why.unwrap_or_default()) })));
    }
    if !crate::store::remote_claim_is(&db(forge)?, id, cid).map_err(Error::Internal)? {
        return Err(Error::Refused(json!({ "error": format!("runner job {id} was handed to another claim of this runner: don't run it") })));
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
    let cid = claim_id(body)?;
    let c = db(forge)?;
    // A runner may ask to wait less (mf runner --once asks for a moment, not the full long poll).
    let wait = body.get("wait_s").and_then(Value::as_u64).map(Duration::from_secs).unwrap_or(CLAIM_WAIT).min(CLAIM_WAIT);
    let until = Instant::now() + wait;
    loop {
        if let Some(j) = crate::store::remote_claim(&c, profile, &p.actor(), cid, now()).map_err(Error::Internal)? {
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

/// A runner token fetching `repo`: every runner (one older than mf-g9fu too) clones a claimed
/// job's commit before it runs anything, so its claimed jobs of that repo have reached it. They
/// count as started, and are never handed back to a later claim (`store::remote_claim`): a runner
/// restarted after it got one may have left it running. Best effort: a failure here leaves the
/// fetch as it was.
pub fn fetching(forge: &Forge, p: &Principal, repo: &str) {
    let Some(profile) = p.runner_profile() else { return };
    let r = db(forge).map_err(|e| anyhow::anyhow!("{e}")).and_then(|c| crate::store::remote_fetched(&c, profile, &p.actor(), repo, now()));
    if let Err(e) = r {
        eprintln!("mf: runner {}: marking its jobs of {repo} started: {e:#}", p.actor());
    }
}

pub fn beat(forge: &Forge, p: &Principal, id: i64, body: &Value) -> Result<Value, Error> {
    let cid = claim_id(body)?;
    its_job(forge, p, id, cid)?;
    if !crate::store::remote_beat(&db(forge)?, id, &p.actor(), cid, now()).map_err(Error::Internal)? {
        return Err(Error::Refused(json!({ "error": format!("runner job {id} isn't this claim's any more") })));
    }
    Ok(json!({ "ok": true }))
}

/// Append a chunk of the job's output to its log (and count it as a heartbeat).
pub fn log(forge: &Forge, p: &Principal, id: i64, body: &mut dyn Read) -> Result<Value, Error> {
    let j = its_job(forge, p, id, None)?;
    let mut f = std::fs::OpenOptions::new().append(true).open(&j.log)?;
    let n = std::io::copy(body, &mut f)?;
    crate::store::remote_beat(&db(forge)?, id, &p.actor(), None, now()).map_err(Error::Internal)?;
    Ok(json!({ "ok": true, "bytes": n }))
}

/// The job's $MF_OUT as a tarball: kept like a boxed job's (mf-pvx.1), checked before unpacking.
pub fn out(forge: &Forge, p: &Principal, id: i64, body: &mut dyn Read) -> Result<Value, Error> {
    let j = its_job(forge, p, id, None)?;
    // A result is the runner's word that it ran it (mf-g9fu): the job is never handed out again.
    crate::store::remote_beat(&db(forge)?, id, &p.actor(), None, now()).map_err(Error::Internal)?;
    let log = Path::new(&j.log);
    let cap = crate::ci::OUT_MAX_BYTES + crate::ci::OUT_MAX_FILES as u64 * 1024 + (1 << 20);
    std::fs::create_dir_all(forge.root.work_dir())?;
    let tmp = tempfile::Builder::new().prefix("mf-runner-out-").tempdir_in(forge.root.work_dir())?;
    let tarball = tmp.path().join("out.tar");
    let n = std::io::copy(&mut body.take(cap + 1), &mut std::fs::File::create(&tarball)?)?;
    // The same tarball again is a runner repeating a send whose answer was lost (mf-g9fu): kept
    // and said once.
    let sum = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        std::io::copy(&mut std::fs::File::open(&tarball)?, &mut h)?;
        hex::encode(h.finalize())
    };
    let taken = log.with_extension("out-sha256");
    if std::fs::read_to_string(&taken).is_ok_and(|t| t.trim() == sum) {
        return Ok(json!({ "ok": true, "kept": "taken before" }));
    }
    let kept = if n > cap {
        Ok(crate::ci::OutKept::Dropped(format!("more than {} MiB", crate::ci::OUT_MAX_BYTES >> 20)))
    } else {
        crate::ci::unpack_out(&tarball, &tmp.path().join("out"), &crate::ci::out_dir(log))
    };
    let said = format!("{kept:?}");
    crate::ci::log_out(log, kept);
    if let Err(e) = std::fs::write(&taken, &sum) {
        eprintln!("mf: runner job {id}: noting its $MF_OUT was taken: {e}");
    }
    Ok(json!({ "ok": true, "kept": said }))
}

pub fn done(forge: &Forge, p: &Principal, id: i64, body: &Value) -> Result<Value, Error> {
    its_job(forge, p, id, claim_id(body)?)?;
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

    /// A forge with profile deploy serving repo a, a queued job of it, and runner tokens for it.
    struct Deploy {
        f: crate::testfx::Fx,
        job: i64,
    }

    fn deploy() -> Deploy {
        let f = crate::testfx::fx();
        let root = &f.forge.root;
        std::fs::write(&root.config, "[ci]\njobs = 4\ntimeout_s = 1800\nsandbox = \"bwrap\"\n[ci.env]\nPATH = \"/bin\"\nHOME = \"/h\"\n[ci.profile.deploy]\nrunner = true\nrepos = [\"a\"]\nworkflows = [\"d\"]\nrefs = [\"refs/heads/main\"]\n[ci.profile.deploy.env]\nPATH = \"/bin\"\nHOME = \"/h\"\n").unwrap();
        let c = crate::store::open(&root.dir).unwrap();
        let log = root.dir.join("a.log");
        std::fs::write(&log, "").unwrap();
        let job = crate::store::RemoteJob { id: 0, profile: "deploy".into(), repo: "a".into(), sha: "0".repeat(40), git_ref: "refs/heads/main".into(), job: "d/deploy".into(), run: 1, script: "deploy".into(), env: "{}".into(), timeout_s: 60, log: log.display().to_string(), state: "queued".into(), claimed_by: None, claimed_at: None, beat: None, exit_code: None, timed_out: None, why: None, created: 0 };
        let job = crate::store::remote_add(&c, &job).unwrap();
        Deploy { f, job }
    }

    impl Deploy {
        /// A runner of profile deploy: `agent` is its token's agent name.
        fn runner(&self, agent: &str) -> Principal {
            let root = &self.f.forge.root;
            let secret = root.add_token("alex", Role::Agent, &crate::config::NewToken { agent: Some(agent.into()), ..Default::default() }).unwrap();
            let mut p = match root.users().unwrap().find(&secret, chrono::Utc::now()) {
                crate::config::Lookup::Valid(p) => p,
                other => panic!("{other:?}"),
            };
            let c = crate::store::open(&root.dir).unwrap();
            crate::grants::put(&c, &crate::grants::Grant { principal: agent.into(), repo: "a".into(), role: crate::grants::GrantRole::Write, push: None, expires: None, created_by: "t".into(), created: String::new() }).unwrap();
            crate::grants::resolve_global(root, &mut p).unwrap();
            p
        }

        fn claim(&self, p: &Principal, cid: Option<&str>) -> Value {
            claim(&self.f.forge, p, &json!({ "wait_s": 0, "claim_id": cid })).unwrap()["job"].clone()
        }

        fn state(&self) -> crate::store::RemoteJob {
            crate::store::remote_get(&crate::store::open(&self.f.forge.root.dir).unwrap(), self.job).unwrap().unwrap()
        }
    }

    #[test]
    fn a_runner_whose_claim_answer_was_dropped_still_gets_the_job() {
        // mf-g9fu: run 10596's deploy-home1 claim got "peer closed connection" while mf had marked
        // the job claimed; mf then waited for a runner that never knew it had a job.
        let d = deploy();
        let r = d.runner("runner.deploy");
        assert_eq!(d.claim(&r, Some("k1"))["id"], d.job);
        // That answer was lost: the runner repeats its claim, and gets the same job.
        assert_eq!(d.claim(&r, Some("k1"))["id"], d.job, "the repeat gets it");
        beat(&d.f.forge, &r, d.job, &json!({ "claim_id": "k1" })).unwrap();
        assert!(d.claim(&r, Some("k2")).is_null(), "started: never handed out again");
        done(&d.f.forge, &r, d.job, &json!({ "exit": 0, "claim_id": "k1" })).unwrap();
        assert_eq!(d.state().exit_code, Some(0));
    }

    #[test]
    fn a_slow_answer_and_a_repeat_or_two_runners_never_both_run_the_job() {
        let d = deploy();
        // A profile's runners are one actor (runner.<profile>): two processes, or one restarted
        // before a slow answer came, are two claims of it.
        let r = d.runner("runner.deploy");
        assert_eq!(d.claim(&r, Some("k1"))["id"], d.job);
        // The second claim gets it, and the first claim's copy, arriving late, may not start it.
        assert_eq!(d.claim(&r, Some("k2"))["id"], d.job);
        let late = beat(&d.f.forge, &r, d.job, &json!({ "claim_id": "k1" }));
        assert!(matches!(late, Err(Error::Refused(_))), "the late copy is told not to run it: {late:?}");
        assert!(matches!(done(&d.f.forge, &r, d.job, &json!({ "exit": 0, "claim_id": "k1" })), Err(Error::Refused(_))));
        beat(&d.f.forge, &r, d.job, &json!({ "claim_id": "k2" })).unwrap();
        // Started: no claim gets it again, not even its own claim's id repeated.
        assert!(d.claim(&r, Some("k2")).is_null());
        assert!(d.claim(&r, None).is_null());
        assert_eq!(d.state().state, "claimed");
    }

    #[test]
    fn a_runner_without_a_claim_id_works_as_before_and_gets_a_lost_answers_job_back() {
        // A runner older than mf-g9fu (home1's is installed apart from mf) sends no claim id.
        let d = deploy();
        let r = d.runner("runner.deploy");
        assert_eq!(d.claim(&r, None)["id"], d.job);
        assert_eq!(d.claim(&r, None)["id"], d.job, "its answer lost: its next claim gets it back");
        // Its log is its first word on the job (it beats only after 30 s without output).
        log(&d.f.forge, &r, d.job, &mut b"deploy: ...\n".as_slice()).unwrap();
        assert!(d.claim(&r, None).is_null(), "started: never again");
        beat(&d.f.forge, &r, d.job, &json!({})).unwrap();
        done(&d.f.forge, &r, d.job, &json!({ "exit": 3, "timed_out": false })).unwrap();
        assert_eq!(d.state().exit_code, Some(3));
    }

    #[test]
    fn a_job_whose_commit_its_runner_fetched_is_never_handed_back() {
        // The coordinator's case: an old runner got the job, cloned and started it, and was
        // restarted (KillMode=process leaves the job running) before its first beat or output.
        // Its clone is mf's sign the job reached it: its next claim must not deploy twice.
        let d = deploy();
        let r = d.runner("runner.deploy");
        assert_eq!(d.claim(&r, None)["id"], d.job);
        fetching(&d.f.forge, &d.runner("runner.deploy-b"), "a");
        assert_eq!(d.claim(&r, None)["id"], d.job, "another runner's fetch says nothing of this one's job");
        fetching(&d.f.forge, &r, "other-repo");
        assert_eq!(d.claim(&r, None)["id"], d.job, "nor a fetch of another repo");
        fetching(&d.f.forge, &r, "a");
        assert!(d.claim(&r, None).is_null(), "fetched: it may be running; never handed back");
        assert!(d.claim(&r, Some("k9")).is_null());
    }

    #[test]
    fn the_same_out_sent_twice_is_kept_and_said_once() {
        // mf-g9fu: a runner sends its $MF_OUT again while mf restarts; mf may have taken the first
        // and lost only its answer.
        let d = deploy();
        let r = d.runner("runner.deploy");
        assert_eq!(d.claim(&r, Some("k"))["id"], d.job);
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("out")).unwrap();
        std::fs::write(t.path().join("out/made"), "made").unwrap();
        let tar = |name: &str| {
            assert!(std::process::Command::new("tar").arg("-C").arg(t.path().join("out")).arg("-cf").arg(t.path().join(name)).arg(".").status().unwrap().success());
            std::fs::read(t.path().join(name)).unwrap()
        };
        let one = tar("one.tar");
        out(&d.f.forge, &r, d.job, &mut one.as_slice()).unwrap();
        out(&d.f.forge, &r, d.job, &mut one.as_slice()).unwrap();
        let log_path = Path::new(&d.state().log).to_path_buf();
        let said = |log: &str| log.matches("$MF_OUT").count();
        assert_eq!(said(&std::fs::read_to_string(&log_path).unwrap()), 1, "said once: {}", std::fs::read_to_string(&log_path).unwrap());
        assert_eq!(std::fs::read_to_string(crate::ci::out_dir(&log_path).join("made")).unwrap(), "made");
        // Another tarball is taken as before.
        std::fs::write(t.path().join("out/more"), "more").unwrap();
        let two = tar("two.tar");
        out(&d.f.forge, &r, d.job, &mut two.as_slice()).unwrap();
        assert_eq!(said(&std::fs::read_to_string(&log_path).unwrap()), 2);
        assert_eq!(std::fs::read_to_string(crate::ci::out_dir(&log_path).join("more")).unwrap(), "more");
    }
}
