//! mf's API routes in one table (mf-7z5l): each route's method, path and what its caller needs.
//! The server finds a request's route here, checks the route's [`Need`] in one place
//! ([`check`]), and only then dispatches on the [`Route`]: a path that isn't in the table is
//! answered 404 before any handler, so a route can't be added without saying who may call it.
//!
//! The checks before this one still run first (authentication, the caller's grants on the repo in
//! the path, and the read-only, developer and runner tokens' allow-lists), and the handlers keep
//! their own checks: a route's `Need` is at least what its handler asked of the caller before
//! (mf-7z5l.1), so the table is a floor that is enforced centrally, not the only check.

use crate::base::Error;
use crate::config::Principal;
use crate::http::Method;

/// What a route needs of its caller, beyond a valid token or session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Any authenticated caller; the handler may narrow what it answers (lists filtered by grant,
    /// a `?repo=` it reads).
    Token,
    /// A token that writes: not read-only and not a developer's (--no-merge) token.
    Write,
    /// A person's own owner token: not an agent's, read-only, --no-merge or a runner's.
    PersonOwner,
    /// Write, and the maintain role on every repo (`*`), as creating a repo needs.
    StarMaintain,
    /// Write, and the admin role on every repo (`*`), as importing history needs.
    StarAdmin,
    /// Reading the repo in the path.
    RepoRead,
    /// Running CI on the repo in the path: a token that may write to it (a developer's too), or a
    /// signed-in page (its session is read-only), which may rerun CI (mf-ys9.4).
    RepoRun,
    /// A review thread on the repo in the path: as `RepoRun` (a signed-in page opens one,
    /// mf-mn8). A developer's token reaches the handler, which refuses settling a thread.
    RepoThread,
    /// What a developer's (--no-merge) token may do on the repo in the path: ask for review, mark
    /// a draft. Not read-only.
    RepoDev,
    /// Writing to the repo in the path: not read-only, not a developer's token.
    RepoWrite,
    /// RepoWrite, by an owner on the repo in the path (the owner role, as the caller's grants on
    /// it left it: an admin grant, or an owner's token without grants), never a runner's token.
    RepoOwner,
    /// A runner's token (an agent named `runner.<profile>`, mf-chb.9) that writes.
    Runner,
}

/// A route's method. The table's own type: `http::Method` carries a String for other methods,
/// which a const table can't hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Get,
    Post,
    Delete,
}

impl Verb {
    fn is(self, m: &Method) -> bool {
        matches!((self, m), (Verb::Get, Method::Get) | (Verb::Post, Method::Post) | (Verb::Delete, Method::Delete))
    }
}

/// One route: `path` is `/`-separated segments, each a literal, `{name}` for any one segment
/// (passed to the handler, in order), or a last `**` for any further segments (none too).
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub route: Route,
    pub verb: Verb,
    pub path: &'static str,
    pub need: Need,
}

macro_rules! routes {
    ($($name:ident: $verb:ident $path:literal => $need:ident,)*) => {
        /// Every API route, named; [`TABLE`] gives each its method, path and need.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Route { $($name,)* }
        pub const TABLE: &[Entry] = &[$(Entry { route: Route::$name, verb: Verb::$verb, path: $path, need: Need::$need },)*];
    };
}

routes! {
    Whoami: Get "/api/whoami" => Token,
    // A deploy says it restarts this run (mf-zow): any token that writes.
    ServeRetiring: Post "/api/serve/retiring" => Write,
    PasskeyEnrol: Post "/api/passkeys/enrol" => PersonOwner,
    PasskeyList: Get "/api/passkeys" => Token,
    PasskeyRevoke: Delete "/api/passkeys/{id}" => PersonOwner,
    ApprovalAsk: Post "/api/approvals" => Write,
    ApprovalStatus: Get "/api/approvals/{id}" => Token,
    // A runner token's own API (mf-chb.9): the handlers also check the runner's profile and repos.
    RunnerClaim: Post "/api/ci/runner/claim" => Runner,
    RunnerBeat: Post "/api/ci/runner/jobs/{id}/beat" => Runner,
    RunnerDone: Post "/api/ci/runner/jobs/{id}/done" => Runner,
    MergeQueueOwn: Post "/api/repos/{r}/merge-queue/own" => RepoDev,
    MergeQueueUnqueue: Post "/api/repos/{r}/merge-queue/unqueue" => RepoWrite,
    // An owner pauses and resumes a repo's queue (mf-zy1d).
    MergeQueuePause: Post "/api/repos/{r}/merge-queue/pause" => RepoOwner,
    MergeQueueResume: Post "/api/repos/{r}/merge-queue/resume" => RepoOwner,
    // An owner ends the queue's hold on a failed main by hand (mf-pmqn).
    MergeQueueRelease: Post "/api/repos/{r}/merge-queue/release" => RepoOwner,
    RepoMergeQueue: Get "/api/repos/{r}/merge-queue" => RepoRead,
    MergeQueueAdd: Post "/api/repos/{r}/merge-queue" => RepoWrite,
    // Managing a repo's grants is an owner's or its admin's (grants::may_manage).
    GrantAdd: Post "/api/repos/{r}/grants" => RepoOwner,
    GrantList: Get "/api/repos/{r}/grants" => RepoRead,
    GrantRemove: Delete "/api/repos/{r}/grants/{who}" => RepoOwner,
    IdentityAdd: Post "/api/identities" => PersonOwner,
    IdentityList: Get "/api/identities" => Token,
    IdentityRemove: Delete "/api/identities/{actor}/{provider}" => PersonOwner,
    // Minting is capped by the minter's own rights; revoking another's token needs a person's
    // owner token (token_api).
    TokenMint: Post "/api/tokens" => Write,
    TokenList: Get "/api/tokens" => Token,
    TokenRevoke: Delete "/api/tokens/{id}" => Write,
    // Lists across repos: each filtered to the repos the caller may read.
    MergeQueue: Get "/api/merge-queue" => Token,
    Queue: Get "/api/queue" => Token,
    Repos: Get "/api/repos" => Token,
    Needs: Get "/api/needs" => Token,
    RepoImport: Post "/api/repos/import" => StarAdmin,
    RepoCreate: Post "/api/repos" => StarMaintain,
    Prime: Get "/api/repos/{r}/prime" => RepoRead,
    // A repo's change generation, for `mf wait` (mf-i3lj).
    Changes: Get "/api/repos/{r}/changes" => RepoRead,
    Status: Get "/api/repos/{r}/status" => RepoRead,
    Outcome: Get "/api/repos/{r}/outcome" => RepoRead,
    // Archiving branches (mf-nrbh): manual archive/restore, and the --in-main / --replaced lists.
    Archive: Post "/api/repos/{r}/archive" => RepoDev,
    ArchiveRestore: Post "/api/repos/{r}/archive/restore" => RepoDev,
    ArchiveInMain: Get "/api/repos/{r}/archive/in-main" => RepoRead,
    ArchiveInMainApply: Post "/api/repos/{r}/archive/in-main" => RepoWrite,
    ArchiveReplaced: Get "/api/repos/{r}/archive/replaced" => RepoRead,
    Ci: Get "/api/repos/{r}/ci" => RepoRead,
    // An owner's, and whoever `[wake] backup_readers` names: the handler checks it, as the list is
    // in mf.toml (scrub::may_read_status).
    BackupStatus: Get "/api/backup/status" => Token,
    DrainView: Get "/api/ci/drain" => Token,
    DrainSet: Post "/api/ci/drain" => PersonOwner,
    CiRun: Post "/api/repos/{r}/ci/run" => RepoRun,
    CiArtifact: Get "/api/repos/{r}/ci/artifact/{run}" => RepoRead,
    CiBranches: Get "/api/repos/{r}/ci/branches" => RepoRead,
    CiGithub: Get "/api/repos/{r}/ci/github" => RepoRead,
    // Why runs didn't pass, per day (mf-pg06.7): one repo's, or every repo the caller may read.
    CiCauses: Get "/api/repos/{r}/ci/causes" => RepoRead,
    CiCausesAll: Get "/api/ci/causes" => Token,
    Tests: Get "/api/repos/{r}/tests" => RepoRead,
    // An owner's (Forge::quarantine_test, unquarantine_test).
    Quarantine: Post "/api/repos/{r}/quarantine" => RepoOwner,
    Unquarantine: Post "/api/repos/{r}/unquarantine" => RepoOwner,
    // mf's pages: the page itself is the same for everyone; what it shows comes from the API.
    UiCi: Get "/ui/ci/**" => Token,
    UiPackages: Get "/ui/packages/**" => Token,
    UiNeeds: Get "/ui/needs" => Token,
    UiQueue: Get "/ui/queue/**" => Token,
    UiBranches: Get "/ui/branches/**" => Token,
    UiReview: Get "/ui/review/**" => Token,
    CiAnnotations: Get "/api/repos/{r}/ci/annotations" => RepoRead,
    CiSummary: Get "/api/repos/{r}/ci/summary/{run}" => RepoRead,
    CiLog: Get "/api/repos/{r}/ci/log/{run}" => RepoRead,
    CiAttempts: Get "/api/repos/{r}/ci/attempts/{run}" => RepoRead,
    Diff: Get "/api/repos/{r}/diff" => RepoRead,
    Review: Get "/api/repos/{r}/review" => RepoRead,
    ReviewVerdict: Post "/api/repos/{r}/review" => RepoWrite,
    ReviewDraft: Post "/api/repos/{r}/review/draft" => RepoDev,
    ReviewThreads: Get "/api/repos/{r}/review/threads" => RepoRead,
    ReviewThread: Post "/api/repos/{r}/review/threads" => RepoThread,
    ReviewRequest: Post "/api/repos/{r}/request" => RepoDev,
    Approve: Post "/api/repos/{r}/approve" => RepoWrite,
    Merge: Post "/api/repos/{r}/merge" => RepoWrite,
    Audit: Get "/api/repos/{r}/audit" => RepoRead,
    Tags: Get "/api/repos/{r}/tags" => RepoRead,
    TagCreate: Post "/api/repos/{r}/tags" => RepoWrite,
    Commit: Get "/api/repos/{r}/commits/{rev}" => RepoRead,
    Packages: Get "/api/repos/{r}/packages" => RepoRead,
    PackageVersions: Get "/api/repos/{r}/packages/{pkg}" => RepoRead,
    PackageVersion: Get "/api/repos/{r}/packages/{pkg}/{ver}" => RepoRead,
    PackageDelete: Delete "/api/repos/{r}/packages/{pkg}/{ver}" => RepoWrite,
    Pins: Get "/api/repos/{r}/pins" => RepoRead,
    PinAdd: Post "/api/repos/{r}/pins" => RepoWrite,
    PinRemove: Delete "/api/repos/{r}/pins/{pkg}/{ver}" => RepoWrite,
}

/// Whether `pattern` matches `segs`, and the `{name}` segments if it does.
fn matches<'a>(pattern: &str, segs: &[&'a str]) -> Option<Vec<&'a str>> {
    let pat: Vec<&str> = pattern.trim_matches('/').split('/').collect();
    let mut args = vec![];
    for (i, p) in pat.iter().enumerate() {
        if *p == "**" {
            return Some(args);
        }
        let s = segs.get(i)?;
        if p.starts_with('{') {
            args.push(*s);
        } else if p != s {
            return None;
        }
    }
    (segs.len() == pat.len()).then_some(args)
}

/// The route for `method` and `path` (no query), and its `{name}` segments in order; None when
/// no route has both.
pub fn find<'a>(method: &Method, path: &'a str) -> Option<(&'static Entry, Vec<&'a str>)> {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    TABLE.iter().filter(|e| e.verb.is(method)).find_map(|e| matches(e.path, &segs).map(|a| (e, a)))
}

/// The repo a route's path names: its `{r}` segment.
fn repo_of<'a>(e: &Entry, args: &[&'a str]) -> Option<&'a str> {
    let names = e.path.trim_matches('/').split('/').filter(|p| p.starts_with('{'));
    names.zip(args).find(|(n, _)| *n == "{r}").map(|(_, a)| *a)
}

/// Whether `p` has what `need` asks, on `repo` (the path's) for the repo needs. `page`: a
/// signed-in page's own request.
fn allows(need: Need, p: &Principal, repo: &str, page: bool) -> bool {
    let writes = !p.read_only && !p.no_merge;
    // A signed-in page's session is read-only: it may rerun CI and open threads, nothing more.
    let runs = p.may_read(repo) && if p.read_only { page } else { p.may_use(repo) };
    match need {
        Need::Token => true,
        Need::Write | Need::StarMaintain | Need::StarAdmin => writes,
        Need::PersonOwner => p.is_person_owner(),
        Need::RepoRead => p.may_read(repo),
        Need::RepoRun => runs,
        Need::RepoThread => runs,
        Need::RepoDev => !p.read_only && p.may_use(repo),
        Need::RepoWrite => writes && p.may_use(repo),
        Need::RepoOwner => writes && p.may_use(repo) && p.role == crate::config::Role::Owner && p.runner_profile().is_none(),
        Need::Runner => writes && p.runner_profile().is_some(),
    }
}

/// What a refused caller lacked, for its 403.
fn what(need: Need, repo: &str) -> String {
    match need {
        Need::Token => "a token".into(),
        Need::Write | Need::StarMaintain | Need::StarAdmin => "a token that writes (not a read-only or --no-merge one)".into(),
        Need::PersonOwner => "a person's own owner token (not an agent's, read-only or --no-merge one)".into(),
        Need::RepoRead => format!("a token that may read the repo {repo:?}"),
        Need::RepoRun => format!("a token that may write to the repo {repo:?}, or a signed-in page"),
        Need::RepoThread => format!("a token that may write to the repo {repo:?}, or a signed-in page"),
        Need::RepoDev => format!("a token that may write to the repo {repo:?}"),
        Need::RepoWrite => format!("a token that may write to the repo {repo:?} (not a read-only or --no-merge one)"),
        Need::RepoOwner => format!("an owner's token that may write to the repo {repo:?}"),
        Need::Runner => "a runner's token (an agent named runner.<profile>)".into(),
    }
}

/// The one check every route passes before its handler: what its [`Need`] asks of `p`, the
/// principal as the caller's grants on the path's repo (or globally) left it. `page` says the
/// request is a signed-in page's own (its session cookie and `X-MF-Page: 1`).
pub fn check(root: &crate::config::Root, e: &Entry, args: &[&str], p: &Principal, page: bool, method: &Method, path: &str) -> Result<(), Error> {
    let is_repo_need = matches!(e.need, Need::RepoRead | Need::RepoRun | Need::RepoThread | Need::RepoDev | Need::RepoWrite | Need::RepoOwner);
    let repo = repo_of(e, args);
    if is_repo_need && repo.is_none() {
        return Err(Error::Internal(anyhow::anyhow!("route {:?} needs a repo but its path {} names none", e.route, e.path)));
    }
    let repo = repo.unwrap_or_default();
    if !allows(e.need, p, repo, page) {
        // A person-owner route's refusal still begins as its handler's did (scripts and tests
        // match "only an owner").
        let why = match e.need {
            Need::RepoOwner => format!("only an owner may {} {path}: it needs {}", method.as_str(), what(e.need, repo)),
            Need::PersonOwner => format!("only an owner, with their own token, may {} {path}: it needs {}", method.as_str(), what(e.need, repo)),
            _ => format!("{} {path} needs {}", method.as_str(), what(e.need, repo)),
        };
        return Err(Error::Forbidden(why));
    }
    match e.need {
        Need::StarMaintain => crate::grants::require_star(root, p, crate::grants::GrantRole::Maintain),
        Need::StarAdmin => crate::grants::require_star(root, p, crate::grants::GrantRole::Admin),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path for the entry: each `{name}` as `x` (`{r}` as `r`), `**` as nothing.
    pub(crate) fn sample(e: &Entry) -> String {
        let segs: Vec<&str> = e.path.trim_matches('/').split('/').filter(|s| *s != "**").map(|s| if s == "{r}" { "r" } else if s.starts_with('{') { "x" } else { s }).collect();
        format!("/{}", segs.join("/"))
    }

    fn method(v: Verb) -> Method {
        match v {
            Verb::Get => Method::Get,
            Verb::Post => Method::Post,
            Verb::Delete => Method::Delete,
        }
    }

    /// Whether some path matches both patterns.
    fn overlap(a: &str, b: &str) -> bool {
        let (a, b): (Vec<&str>, Vec<&str>) = (a.trim_matches('/').split('/').collect(), b.trim_matches('/').split('/').collect());
        for i in 0..a.len().max(b.len()) {
            match (a.get(i), b.get(i)) {
                (Some(&"**"), _) | (_, Some(&"**")) => return true,
                (Some(x), Some(y)) if x == y || x.starts_with('{') || y.starts_with('{') => {}
                _ => return false,
            }
        }
        true
    }

    #[test]
    fn every_route_is_in_the_table_once_and_found_by_its_own_path() {
        let mut seen = std::collections::HashSet::new();
        for e in TABLE {
            assert!(seen.insert(format!("{:?}", e.route)), "{:?} is in the table twice", e.route);
            let path = sample(e);
            let (found, args) = find(&method(e.verb), &path).unwrap_or_else(|| panic!("{:?}'s own path {path} finds no route", e.route));
            assert_eq!(found.route, e.route, "{path} finds {:?}, not {:?}", found.route, e.route);
            assert_eq!(args.len(), e.path.matches('{').count(), "{path}");
            if e.path.starts_with("/api/repos/{r}") {
                assert!(matches!(e.need, Need::RepoRead | Need::RepoRun | Need::RepoThread | Need::RepoDev | Need::RepoWrite | Need::RepoOwner), "{:?} is about one repo: its need says which right on it", e.route);
                assert_eq!(repo_of(e, &args), Some("r"));
            } else {
                assert!(!matches!(e.need, Need::RepoRead | Need::RepoRun | Need::RepoThread | Need::RepoDev | Need::RepoWrite | Need::RepoOwner), "{:?} names no repo, so a repo need can't be checked", e.route);
            }
            // Only reads are open to every token.
            if e.verb != Verb::Get {
                assert_ne!(e.need, Need::Token, "{:?} writes: its need must say who may", e.route);
                assert_ne!(e.need, Need::RepoRead, "{:?} writes: its need must say who may", e.route);
            }
        }
    }

    #[test]
    fn no_two_routes_answer_the_same_request() {
        for (i, a) in TABLE.iter().enumerate() {
            for b in &TABLE[i + 1..] {
                assert!(a.verb != b.verb || !overlap(a.path, b.path), "{:?} ({}) and {:?} ({}) both match some request", a.route, a.path, b.route, b.path);
            }
        }
    }

    #[test]
    fn a_path_not_in_the_table_has_no_route() {
        assert!(find(&Method::Get, "/api/repos/r/nonesuch").is_none());
        assert!(find(&Method::Post, "/api/whoami").is_none(), "a route is its method and path");
        assert!(find(&Method::Head, "/api/whoami").is_none());
        assert!(find(&Method::Get, "/api/repos/r/status/extra").is_none(), "no trailing segments without **");
        assert_eq!(find(&Method::Get, "/ui/ci").map(|(e, _)| e.route), Some(Route::UiCi), "** matches no further segments too");
        assert_eq!(find(&Method::Get, "/ui/ci/r/b").map(|(e, _)| e.route), Some(Route::UiCi));
    }

    fn principal(read_only: bool, no_merge: bool, agent: Option<&str>, repos: Option<&[&str]>) -> Principal {
        Principal {
            user: "alex".into(),
            // An agent's token is never an owner's (Root::add_token refuses one).
            role: if agent.is_some() { crate::config::Role::Agent } else { crate::config::Role::Owner },
            agent: agent.map(str::to_string),
            repos: repos.map(|r| r.iter().map(|s| s.to_string()).collect()),
            read_repos: None,
            expires: None,
            read_only,
            push: None,
            no_merge,
        }
    }

    #[test]
    fn each_need_is_what_the_check_asks() {
        // The callers mf has: whom each need lets through (mf-7z5l.1). `page` is a signed-in page,
        // whose session principal is read-only.
        let d = tempfile::tempdir().unwrap();
        let root = crate::config::Root::new(d.path());
        root.ensure().unwrap();
        let owner = principal(false, false, None, None);
        let agent = principal(false, false, Some("dev1"), None);
        let dev = principal(false, true, Some("dev1"), None);
        let reader = principal(true, false, None, None);
        let elsewhere = principal(false, false, Some("dev1"), Some(&["other"]));
        let session = principal(true, false, None, None);
        // A runner's token (mf-chb.9); the prelude keeps it to the runner API and fetches besides.
        let runner = principal(false, false, Some("runner.ci"), None);
        let callers: [(&str, &Principal, bool); 8] = [
            ("owner", &owner, false),
            ("agent", &agent, false),
            ("dev", &dev, false),
            ("reader", &reader, false),
            ("elsewhere", &elsewhere, false),
            ("session", &session, false),
            ("page", &session, true),
            ("runner", &runner, false),
        ];
        let expect = |need: Need| -> &'static [&'static str] {
            match need {
                Need::Token => &["owner", "agent", "dev", "reader", "elsewhere", "session", "page", "runner"],
                Need::Write | Need::StarMaintain | Need::StarAdmin => &["owner", "agent", "elsewhere", "runner"],
                Need::PersonOwner => &["owner"],
                Need::RepoRead => &["owner", "agent", "dev", "reader", "session", "page", "runner"],
                Need::RepoRun => &["owner", "agent", "dev", "page", "runner"],
                Need::RepoThread => &["owner", "agent", "dev", "page", "runner"],
                Need::RepoDev => &["owner", "agent", "dev", "runner"],
                Need::RepoWrite => &["owner", "agent", "runner"],
                Need::RepoOwner => &["owner"],
                Need::Runner => &["runner"],
            }
        };
        for e in TABLE {
            let path = sample(e);
            let (_, args) = find(&method(e.verb), &path).unwrap();
            for (name, p, page) in callers {
                let ok = check(&root, e, &args, p, page, &method(e.verb), &path).is_ok();
                assert_eq!(ok, expect(e.need).contains(&name), "{name} on {:?} ({:?} {path})", e.route, e.need);
            }
        }
    }

    /// A server on a fixture whose repo is `r`, and a token of each kind for it.
    fn serve() -> (crate::testfx::Fx, String, String, String) {
        let f = crate::testfx::fx();
        let owner = f.forge.root.add_token("alex", crate::config::Role::Owner, &crate::config::NewToken::default()).unwrap();
        let agent = f.forge.root.add_token("alex", crate::config::Role::Agent, &crate::config::NewToken { agent: Some("dev1".into()), ..Default::default() }).unwrap();
        let url = crate::server::serve_here(crate::forge::Forge::new(crate::config::Root::new(f.forge.root.dir.clone())));
        (f, url, owner, agent)
    }

    fn call(url: &str, token: &str, verb: Verb, path: &str) -> (u16, String) {
        let m = match verb {
            Verb::Get => "GET",
            Verb::Post => "POST",
            Verb::Delete => "DELETE",
        };
        match ureq::request(m, &format!("{url}{path}")).set("Authorization", &format!("Bearer {token}")).set("content-type", "application/json").send_string("{}") {
            Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
            Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
            Err(e) => panic!("{m} {path}: {e}"),
        }
    }

    #[test]
    fn the_runs_causes_are_served_per_day_and_repo_with_their_runs_and_only_for_repos_the_caller_reads() {
        // mf-pg06.7: GET /api/repos/{r}/ci/causes and /api/ci/causes, the shape mf-pg06.4 adopts.
        let (f, url, owner, _) = serve();
        let sha = f.commit("agent/x", Some("main"), "x");
        let n: crate::base::CiNote = serde_json::from_value(serde_json::json!({
            "status": "error", "run": 41, "sha": sha, "ref": "refs/heads/agent/x", "started": "2026-12-20T10:00:00Z", "duration_s": 5, "log": "mf ci log 41",
            "jobs": [{ "job": "ci/test", "runs_on": "rust", "status": "error", "summary": "x", "cause": "never-started" }],
        }))
        .unwrap();
        f.forge.write_ci_note(&f.bare, &n).unwrap();
        for path in ["/api/repos/r/ci/causes?since=2026-12-20&until=2026-12-20", "/api/ci/causes?since=2026-12-20"] {
            let (code, body) = call(&url, &owner, Verb::Get, path);
            assert_eq!(code, 200, "{path}: {body}");
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v, serde_json::json!([{ "day": "2026-12-20", "repo": "r", "cause": "infra", "count": 1, "runs": [{
                "run": 41, "sha": sha, "ref": "refs/heads/agent/x", "class": "branch", "cause": "infra", "kind": "never-started", "resource": "rust",
                "url": format!("/ui/ci/r/agent/x?sha={sha}"), "log": "mf ci log 41" }] }]), "{path}");
        }
        let (code, body) = call(&url, &owner, Verb::Get, "/api/repos/r/ci/causes?since=yesterday");
        assert_eq!(code, 400, "{body}");
        // A token for another repo only sees none of r's.
        let other = f.forge.root.add_token("alex", crate::config::Role::Agent, &crate::config::NewToken { agent: Some("dev2".into()), repos: Some(vec!["other".into()]), ..Default::default() }).unwrap();
        let (code, body) = call(&url, &other, Verb::Get, "/api/ci/causes");
        assert_eq!((code, body.as_str()), (200, "[]"));
    }

    #[test]
    fn the_backup_status_is_for_owners_and_named_readers_alone() {
        let (f, url, owner, agent) = serve();
        let root = &f.forge.root;
        let path = "/api/backup/status";
        let token = |role, o| root.add_token("alex", role, &o).unwrap();
        let read_only = token(crate::config::Role::Owner, crate::config::NewToken { read_only: true, ..Default::default() });
        let reader = token(crate::config::Role::Agent, crate::config::NewToken { agent: Some("watcher".into()), no_merge: true, ..Default::default() });
        std::fs::write(&root.config, "").unwrap();
        // Without [backup] only who may read it learns so.
        let (code, body) = call(&url, &owner, Verb::Get, path);
        assert!(code == 404 && body.contains("no [backup]"), "{code} {body}");
        assert_eq!(call(&url, &agent, Verb::Get, path).0, 403);

        let dir = f.d.path().join("backups");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("last-uploaded"), "2026-12-30T22:10:00Z").unwrap();
        std::fs::write(
            &root.config,
            format!(
                "[wake]\nbackup_readers = [\"watcher\"]\n[backup]\nevery_hours = 24\nat = \"22:00\"\nscript = \"b.sh\"\ndir = \"{}\"\nkeep_local = 1\nkeep = 7\nsigning_key_file = \"/keys/signing-key-file\"\n[backup.s3]\nendpoint = \"https://s3.test\"\nbucket = \"b\"\nregion = \"r\"\nprefix = \"mf/\"\naccess_key_id = \"the-key-id\"\nsecret_file = \"/keys/the-secret-file\"\n",
                dir.display()
            ),
        )
        .unwrap();
        for (who, t) in [("an agent", &agent), ("a read-only token of the owner's", &read_only)] {
            let (code, body) = call(&url, t, Verb::Get, path);
            assert!(code == 403 && !body.contains("2026-12-30"), "{who}: {code} {body}");
            assert_eq!(body.contains("this token is read-only"), t == &read_only, "{who}: {body}");
        }
        for (who, t) in [("the owner", &owner), ("a named reader", &reader)] {
            let (code, body) = call(&url, t, Verb::Get, path);
            assert_eq!(code, 200, "{who}: {body}");
            for secret in ["the-key-id", "secret-file", "signing-key-file"] {
                assert!(!body.contains(secret), "{who}: {body}");
            }
        }
        // A note of a run begun before the last success is an old one; a later run's counts, and
        // one a full disk left empty has the file's time. One of the same second counts too.
        std::fs::write(dir.join(".backup-lock"), "").unwrap();
        for (note, failed) in [("2026-12-29T22:00:00Z", false), ("2099-01-01T00:00:00Z", true), ("", true)] {
            std::fs::write(dir.join(".backup-begun"), note).unwrap();
            if note.is_empty() {
                let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(4070908800);
                std::fs::File::options().write(true).open(dir.join(".backup-begun")).unwrap().set_modified(at).unwrap();
            }
            let (_, body) = call(&url, &owner, Verb::Get, path);
            assert_eq!(body.contains("2099-01-01T00:00:00Z"), failed, "{note:?}: {body}");
        }
        std::fs::write(dir.join(".backup-begun"), "2026-12-30T22:10:00Z").unwrap();
        let (_, body) = call(&url, &owner, Verb::Get, path);
        assert!(body.contains("\"begun\": \"2026-12-30T22:10:00Z\""), "{body}");
        // What the client makes of it is what the server's own machine prints.
        let st = crate::client::Client { url: url.clone(), token: Some(owner), json: false }.backup_status_text().unwrap();
        assert!(st.contains("last uploaded: 2026-12-30T22:10:00Z\n") && st.contains("next backup due: ") && st.contains("last scrub: never\n"), "{st}");
        assert!(st.contains("no agent is messaged about a failed backup or scrub (notify.toml's command, if any, hears of a failed scrub only)"), "{st}");
    }

    #[test]
    fn every_route_in_the_table_reaches_its_handler() {
        // Each route's own path, as an owner, with an empty body: whatever the handler answers
        // (mostly a 400 for the missing fields), it is the handler's, never "no route" or a route
        // the handler doesn't take.
        let (f, url, owner, _) = serve();
        // The runner API's routes are walked with a runner's token, as only one passes them.
        let runner = f.forge.root.add_token("alex", crate::config::Role::Agent, &crate::config::NewToken { agent: Some("runner.ci".into()), ..Default::default() }).unwrap();
        for e in TABLE {
            let path = sample(e);
            let who = if e.need == Need::Runner { &runner } else { &owner };
            let (code, body) = call(&url, who, e.verb, &path);
            assert!(!body.contains(&format!("{path} needs ")), "{:?} {path}: refused by the table: {code} {body}", e.route);
            assert!(!(code == 404 && body.contains("no route")), "{:?} {path}: {code} {body}", e.route);
            assert!(!body.contains("has no handler"), "{:?} {path}: {code} {body}", e.route);
        }
    }

    #[test]
    fn an_unlisted_route_is_404_before_any_handler_and_a_need_is_checked_centrally() {
        let (_f, url, owner, agent) = serve();
        for (verb, path) in [(Verb::Get, "/api/nonesuch"), (Verb::Post, "/api/whoami"), (Verb::Delete, "/api/repos/r/tags"), (Verb::Get, "/api/repos/r/status/extra"), (Verb::Get, "/ui/nonesuch")] {
            let (code, body) = call(&url, &owner, verb, path);
            assert_eq!(code, 404, "{verb:?} {path}: {body}");
            assert!(body.contains("no route"), "{verb:?} {path}: {body}");
        }
        // An agent's token passes every check before the table's (it writes), so the 403 is the
        // table's PersonOwner need, said before the handler reads the body.
        let (code, body) = call(&url, &agent, Verb::Post, "/api/ci/drain");
        assert_eq!(code, 403, "{body}");
        assert!(body.contains("only an owner, with their own token, may POST /api/ci/drain"), "{body}");
        let (code, body) = call(&url, &agent, Verb::Post, "/api/identities");
        assert_eq!(code, 403, "{body}");
        assert!(body.contains("needs a person's own owner token"), "{body}");
        // A repo's grants and quarantine are an owner's (RepoOwner), and the runner API a runner's
        // (Runner): the table says so, before the handlers that say it too (mf-7z5l.1 review).
        for (verb, path) in [(Verb::Post, "/api/repos/r/grants"), (Verb::Delete, "/api/repos/r/grants/dev1"), (Verb::Post, "/api/repos/r/quarantine"), (Verb::Post, "/api/repos/r/unquarantine")] {
            let (code, body) = call(&url, &agent, verb, path);
            assert_eq!(code, 403, "{verb:?} {path}: {body}");
            assert!(body.contains(&format!("only an owner may {} {path}: it needs an owner's token", match verb { Verb::Post => "POST", Verb::Delete => "DELETE", Verb::Get => "GET" })), "{verb:?} {path}: {body}");
        }
        let (code, body) = call(&url, &agent, Verb::Post, "/api/ci/runner/claim");
        assert_eq!(code, 403, "{body}");
        assert!(body.contains("POST /api/ci/runner/claim needs a runner's token"), "{body}");
    }
}
