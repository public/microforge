//! `mf serve`: one port for git smart-HTTP (`/git/<repo>.git/...`, via
//! `git http-backend`) and the JSON API (`/api/...`). Every request needs a
//! token: as the HTTP Basic password for git, or `Authorization: Bearer`.

use crate::config::Principal;
use crate::base::Error;
use crate::forge::Forge;
use crate::routes::Route;
use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use std::sync::atomic::Ordering;
use crate::http::{Method, Request, Response};

type Resp = Response;

fn header(name: &str, value: &str) -> (String, String) {
    (name.to_string(), value.to_string())
}

fn json_resp(code: u16, v: &Value) -> Resp {
    let body = serde_json::to_vec_pretty(v).unwrap();
    let len = body.len() as u64;
    Response::new(code, vec![header("Content-Type", "application/json")], Box::new(std::io::Cursor::new(body)), Some(len))
}

fn text_resp(code: u16, s: String) -> Resp {
    let len = s.len() as u64;
    Response::new(code, vec![header("Content-Type", "text/plain; charset=utf-8")], Box::new(std::io::Cursor::new(s.into_bytes())), Some(len))
}

/// No valid token. Only git is asked for one by a Basic challenge: a browser shown it elsewhere
/// pops up a password box that no password of a person's answers.
fn unauthorized(path: &str) -> Resp {
    let mut r = json_resp(401, &json!({ "error": "a valid token is required" }));
    if path.starts_with("/git/") {
        r.add_header("WWW-Authenticate", "Basic realm=\"microforge\"");
    }
    r
}

fn error_resp(e: Error) -> Resp {
    match e {
        Error::BadRequest(m) => json_resp(400, &json!({ "error": m })),
        Error::Forbidden(m) => json_resp(403, &json!({ "error": m })),
        Error::NotFound(m) => json_resp(404, &json!({ "error": m })),
        Error::Refused(v) => json_resp(409, &v),
        Error::Gone(v) => json_resp(410, &v),
        Error::TooLarge(m) => json_resp(413, &json!({ "error": m })),
        Error::TooMany(m) => json_resp(429, &json!({ "error": m })),
        Error::Unavailable(m) => json_resp(503, &json!({ "error": m })),
        Error::Internal(e) => {
            eprintln!("mf serve: {e:#}");
            json_resp(500, &json!({ "error": "internal error" }))
        }
    }
}

/// A cookie's value from the request's Cookie header.
fn cookie_from(req: &Request, name: &str) -> Option<String> {
    req.header("Cookie")?.split(';').find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == name && !v.is_empty()).then(|| v.to_string())
    })
}

fn session_cookie(value: &str, max_age: i64) -> String {
    format!("{}={value}; Path=/; Max-Age={max_age}; HttpOnly; Secure; SameSite=Strict", crate::passkeys::SESSION_COOKIE)
}

fn token_from(req: &Request) -> Option<String> {
    let v = req.header("Authorization")?;
    if let Some(t) = v.strip_prefix("Bearer ") {
        return Some(t.trim().to_string());
    }
    let b = v.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(b.trim()).ok()?;
    let s = String::from_utf8(decoded).ok()?;
    let (_user, pass) = s.split_once(':')?;
    Some(pass.to_string())
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                i += 1;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `since` and `until` of a causes query (mf-pg06.7): days, YYYY-MM-DD.
fn cause_days(query: &str) -> std::result::Result<(Option<String>, Option<String>), Error> {
    let day = |k: &str| -> std::result::Result<Option<String>, Error> {
        match query_param(query, k).filter(|s| !s.is_empty()) {
            Some(d) if chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").is_ok() => Ok(Some(d)),
            Some(d) => Err(Error::BadRequest(format!("{k} must be a day, YYYY-MM-DD: {d:?}"))),
            None => Ok(None),
        }
    };
    Ok((day("since")?, day("until")?))
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (percent_decode(k) == key).then(|| percent_decode(v))
    })
}

/// Serve on `listen`, and over TLS on `tls`'s address when given, until the process ends.
pub fn serve(forge: Arc<Forge>, listen: &str, tls: Option<(String, Arc<rustls::ServerConfig>)>, t: crate::http::Timeouts) -> Result<()> {
    let h: crate::http::Handler = Arc::new(move |req| dispatch(&forge, req));
    let plain = crate::http::serve(listen, None, t, h.clone())?;
    eprintln!("mf serve: listening on http://{}", plain.addr);
    if let Some((tl, cfg)) = tls {
        let s = crate::http::serve(&tl, Some(cfg), t, h)?;
        eprintln!("mf serve: TLS on {}", s.addr);
    }
    plain.wait_forever()
}

/// The most time an anonymous request's body may take to arrive, however slowly it is sent.
const PUBLIC_BODY_TOTAL: Duration = Duration::from_secs(10);

/// The routes that take a small body with no token.
fn public_body_route(method: &Method, path: &str) -> bool {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    *method == Method::Post
        && matches!(segs.as_slice(), ["api", "signin", "finish"] | ["api", "passkeys", "enrol", "options"] | ["api", "passkeys", "enrol", "finish"] | ["api", "approvals", _, "challenge" | "finish"])
}

fn dispatch(forge: &Forge, req: Request) {
    dispatch_within(forge, req, PUBLIC_BODY_TOTAL)
}

fn dispatch_within(forge: &Forge, mut req: Request, body_total: Duration) {
    // Liveness only: the process is up and serving. Deploy probes use this, so a server that is
    // merely busy is not rolled back; /healthz below is the health view and goes through the
    // request slots (mf-78k review).
    if req.url() == "/livez" {
        let _ = req.respond(text_resp(200, "ok\n".into()));
        return;
    }
    // An anonymous body is read before taking a slot, under one total deadline: a sender that
    // trickles it holds a connection, never a request slot an authenticated request needs.
    if public_body_route(req.method(), req.url().split('?').next().unwrap_or("")) && req.buffer_body(1 << 16, body_total).is_err() {
        let _ = req.respond(text_resp(408, "the request body was too slow to arrive\n".into()));
        return;
    }
    // A bounded number at once (mf-gah.4): past it, a request gets 503 at once. /healthz is a
    // request like any other, so a saturated server reports unhealthy rather than always ok
    // (mf-78k).
    if forge.busy.fetch_add(1, Ordering::SeqCst) >= forge.limits.max_requests {
        forge.busy.fetch_sub(1, Ordering::SeqCst);
        let _ = req.respond(text_resp(503, "mf is busy: too many requests at once; try again shortly\n".into()).with_header("Retry-After", "5"));
        return;
    }
    struct Done<'a>(&'a Forge);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.busy.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _done = Done(forge);
    handle(forge, req)
}

fn handle(forge: &Forge, mut req: Request) {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let (path, query) = (path.to_string(), query.to_string());

    if path == "/healthz" {
        // The request itself proves handling can run; the store read proves the API's state is
        // readable (mf-78k). A failure is 503, as an overloaded server's is.
        let resp = match forge.root.users() {
            Ok(_) => text_resp(200, "ok\n".into()),
            Err(e) => {
                eprintln!("mf healthz: {e:#}");
                text_resp(503, format!("mf is unhealthy: {e:#}\n"))
            }
        };
        let _ = req.respond(resp);
        return;
    }

    // The latest signed mf CLI, with no token (mf-smm; Alex, 2026-12-06): the newest version of
    // mf-main in the microforge repo whose mf.sig verifies with the server's release key, its
    // signature and its sha256. Until one is published, /api/cli/mf and mf.sha256 fall back to
    // the running server's own binary (streamed, sha cached) so existing cloud sessions keep
    // installing; mf.sig stays 404 then, so the pinned setup script refuses unsigned input.
    // Only these files: repos and packages still need a token. Under /api/, which the edge passes
    // without a browser sign-in.
    if *req.method() == Method::Get && matches!(path.as_str(), "/api/cli/mf" | "/api/cli/mf.sig" | "/api/cli/mf.sha256") {
        let _ = req.respond(cli_download(forge, &path).unwrap_or_else(error_resp));
        return;
    }

    // mf's front door is its CI page, for now (mf-ys9.4).
    if matches!(path.as_str(), "/" | "/ui" | "/ui/") && *req.method() == Method::Get {
        let _ = req.respond(Response::new(303, vec![header("Location", "/ui/needs")], Box::new(std::io::empty()), Some(0)));
        return;
    }

    // Passkey pages and their ceremony endpoints (mf-ys9.1): no token. An enrolment needs its
    // one-time code; an approval needs a passkey of the person it names.
    if let Some(resp) = public_passkey_route(forge, &mut req, &path) {
        let _ = req.respond(resp);
        return;
    }

    // A browser signed in with a passkey (mf-ys9.1) carries a session cookie instead of a token,
    // for mf's pages and API (never git). Its LFS object's download link is the one exception
    // (mf-1l2.4): a page's GET of one object's bytes, as a read token makes it too.
    let session = (token_from(&req).is_none() && session_may_read(&path, req.method()))
        .then(|| cookie_from(&req, crate::passkeys::SESSION_COOKIE))
        .flatten()
        .and_then(|s| crate::passkeys::session_principal(&forge.root, &s));
    let via_session = session.is_some();
    let found = match (session, token_from(&req), forge.root.users()) {
        (Some(p), _, _) => crate::config::Lookup::Valid(p),
        (None, Some(t), Ok(users)) => match users.find(&t, chrono::Utc::now()) {
            // Its last use, for `mf token list` and the renewal asks (mf-hz1.6).
            crate::config::Lookup::Valid(p) => {
                crate::token_renewal::touch(&forge.root, &crate::config::hash_token(&t), chrono::Utc::now().timestamp());
                crate::config::Lookup::Valid(p)
            }
            // Not one of mf's tokens: an ID token from a trusted issuer (mf-9o4)?
            crate::config::Lookup::Unknown => match crate::oidc::authenticate(&forge.root, &t) {
                Ok(Some(p)) => crate::config::Lookup::Valid(p),
                Ok(None) => crate::config::Lookup::Unknown,
                Err(r) => {
                    let mut resp = json_resp(r.status, &json!({ "error": r.why }));
                    if path.starts_with("/git/") && r.status == 401 {
                        resp.add_header("WWW-Authenticate", "Basic realm=\"microforge\"");
                    }
                    let _ = req.respond(resp);
                    return;
                }
            },
            other => other,
        },
        // Not "unknown": the caller's token may be good.
        (None, Some(_), Err(e)) => {
            eprintln!("mf: {path}: a token can't be checked: {e:#}");
            let _ = req.respond(json_resp(503, &json!({ "error": "mf can't read its tokens: try again shortly" })).with_header("Retry-After", "5"));
            return;
        }
        (None, None, _) => crate::config::Lookup::Unknown,
    };
    let principal = match found {
        crate::config::Lookup::Valid(p) => p,
        crate::config::Lookup::Expired(at) => {
            let mut r = json_resp(401, &json!({ "error": format!("this token expired at {at}: ask for a new one") }));
            if path.starts_with("/git/") {
                r.add_header("WWW-Authenticate", "Basic realm=\"microforge\"");
            }
            let _ = req.respond(r);
            return;
        }
        // mf's pages send a browser that isn't signed in to sign in, and back.
        crate::config::Lookup::Unknown if path.starts_with("/ui/") && *req.method() == Method::Get => {
            let next: String = path.bytes().map(|b| if b.is_ascii_alphanumeric() || b"/-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
            let _ = req.respond(Response::new(303, vec![header("Location", &format!("/ui/signin?next={next}"))], Box::new(std::io::empty()), Some(0)));
            return;
        }
        crate::config::Lookup::Unknown => {
            let _ = req.respond(unauthorized(&path));
            return;
        }
    };
    // What the caller's grants allow on the repo in the path (mf-hz1.2): its role sets what the
    // checks below read (read-only, no-merge, the branches it pushes, owner for an admin). A
    // principal with no grant at all keeps its token's flags. No grant on the repo: 403.
    let mut principal = principal;
    if let Some(r) = repo_in_path(&path)
        && let Err(why) = crate::grants::resolve(&forge.root, &mut principal, &r)
    {
        let _ = req.respond(error_resp(Error::Forbidden(why)));
        return;
    }
    // A request about no one repo (tokens, identities, creating a repo): the token's flags, capped
    // by its best grant, and an owner's powers only with an admin grant on `*`. whoami answers
    // even a principal whose grants are gone, so it can see why.
    if repo_in_path(&path).is_none()
        && path != "/api/whoami"
        && let Err(why) = crate::grants::resolve_global(&forge.root, &mut principal)
    {
        let _ = req.respond(error_resp(Error::Forbidden(why)));
        return;
    }

    // An archived repository takes nothing but reads, whoever asks and whatever the route (mf-lmtk).
    if let Some(r) = repo_in_path(&path)
        && !plain_read(req.method(), &path, &query)
        && let Err(e) = crate::archived_repo::refuse_write(&forge.root.dir, &r)
    {
        let _ = req.respond(error_resp(e));
        return;
    }

    // Who is calling, as wicket's egress says (mf-dlf.7): attribution for the push and review events
    // this request makes, never authorization. A missing or bad header changes nothing.
    let _caller = crate::caller::serving(crate::caller::from_header(&forge.root, req.header("Wicket-Caller"), req.method().as_str(), &path));

    // A read-only token reads: GET and HEAD, and git's fetch (a POST to git-upload-pack), and
    // nothing that writes.
    if principal.read_only {
        // A signed-in page may rerun CI (mf-ys9.4): it changes no code. The header is one a
        // cross-site form can't send, and the cookie is SameSite=Strict besides.
        let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
        let rerun = via_session && *req.method() == Method::Post && matches!(segs.as_slice(), ["api", "repos", _, "ci", "run"]) && req.header("X-MF-Page") == Some("1");
        // A signed-in owner opens a review thread from the review page (mf-mn8): a note, never a
        // verdict or a merge, and only with the page's own header.
        let thread = via_session && *req.method() == Method::Post && matches!(segs.as_slice(), ["api", "repos", _, "review", "threads"]) && req.header("X-MF-Page") == Some("1");
        let reads = plain_read(req.method(), &path, &query) || rerun || thread;
        if !reads {
            let why = format!("this token is read-only: {} {path} writes", req.method());
            let _ = req.respond(error_resp(Error::Forbidden(why)));
            return;
        }
    }

    // A developer's token (mf-ufy.3, --no-merge) reads, pushes the branches it may (the update
    // hook decides which), runs CI, asks for review, answers review threads (opening, replying
    // or marking addressed: never settling one) and owns its own branch's queue failure. Nothing
    // else: no merge, merge queue, approval, review verdict, tag, publish, token or administration.
    if principal.no_merge {
        let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
        let read = matches!(req.method(), Method::Get | Method::Head) && !path.ends_with("/git-receive-pack");
        let git = path.starts_with("/git/");
        let allowed = *req.method() == Method::Post && matches!(segs.as_slice(), ["api", "repos", _, "ci", "run"] | ["api", "repos", _, "request"] | ["api", "repos", _, "review", "draft"] | ["api", "repos", _, "review", "threads"] | ["api", "repos", _, "merge-queue", "own"] | ["api", "repos", _, "archive"] | ["api", "repos", _, "archive", "restore"]);
        if !(read || git || allowed) {
            let why = format!("a developer's token (--no-merge) pushes, runs CI, asks for review, opens, replies to and marks addressed review threads and owns its own branch's queue failure, nothing more: not {} {path}", req.method());
            let _ = req.respond(error_resp(Error::Forbidden(why)));
            return;
        }
    }

    // A runner token (mf-chb.9) runs its profile's jobs and nothing else: the runner API, git
    // fetches of the repos it may use, and whoami.
    if principal.runner_profile().is_some() {
        let fetch = path.starts_with("/git/")
            && ((*req.method() == Method::Get && path.ends_with("/info/refs") && query.contains("service=git-upload-pack"))
                || (*req.method() == Method::Post && path.ends_with("/git-upload-pack")));
        if !(fetch || path.starts_with("/api/ci/runner/") || path == "/api/whoami") {
            let why = format!("a runner token only runs its profile's jobs: not {} {path}", req.method());
            let _ = req.respond(error_resp(Error::Forbidden(why)));
            return;
        }
        // Its clone of a claimed job's commit: the runner has the job (mf-g9fu).
        if fetch && let Some(repo) = path.strip_prefix("/git/").and_then(|r| r.split('/').next()) {
            crate::runner_api::fetching(forge, &principal, repo.strip_suffix(".git").unwrap_or(repo));
        }
    }

    if let Some(rest) = path.strip_prefix("/git/") {
        // Git LFS's own paths (mf-1l2.1), before git's.
        if let Some(resp) = lfs_route(forge, &principal, &mut req, &path, &query) {
            let _ = req.respond(resp);
            return;
        }
        // A reader fetches; it never pushes.
        match git_cgi(forge, &principal, &mut req, rest, &query) {
            Ok(resp) => {
                let _ = req.respond(resp);
            }
            Err(e) => {
                let _ = req.respond(error_resp(e));
            }
        }
        return;
    }

    let method = req.method().clone();
    // A runner's log and $MF_OUT stream in (mf-chb.9).
    if let ["api", "ci", "runner", "jobs", id, what @ ("log" | "out")] = path.trim_matches('/').split('/').collect::<Vec<_>>().as_slice() {
        let resp = match (id.parse::<i64>(), *what, &method) {
            (Ok(id), "log", Method::Post) => crate::runner_api::log(forge, &principal, id, req.as_reader()),
            (Ok(id), "out", Method::Put) => crate::runner_api::out(forge, &principal, id, req.as_reader()),
            _ => Err(Error::NotFound(format!("no route {method} {path}"))),
        };
        let _ = req.respond(resp.map(|v| json_resp(200, &v)).unwrap_or_else(error_resp));
        return;
    }
    // A running job's log, as Server-Sent Events (mf-huo).
    if let ["api", "repos", r, "ci", "log", run, "stream"] = path.trim_matches('/').split('/').collect::<Vec<_>>().as_slice() {
        let resp = (|| -> std::result::Result<Response, Error> {
            if method != Method::Get {
                return Err(Error::NotFound(format!("no route {method} {path}")));
            }
            // By its grants (mf-3z5b), like every other read of a repo's data.
            read_by_grants(forge, &principal, r)?;
            let run: u64 = run.parse().map_err(|_| Error::BadRequest("run must be a number".into()))?;
            let job = query_param(&query, "job").ok_or_else(|| Error::BadRequest("job: which job's log".into()))?;
            let sha = query_param(&query, "sha").ok_or_else(|| Error::BadRequest("sha: the run's commit".into()))?;
            // A reconnecting EventSource says where it got to; a first connection may say `from`.
            let from = req.header("Last-Event-ID").and_then(|v| v.trim().parse::<u64>().ok()).or_else(|| query_param(&query, "from").and_then(|v| v.parse().ok())).unwrap_or(0);
            let tail = crate::logstream::open(forge, r, run, &job, &sha, from)?;
            Ok(Response::new(200, vec![header("Content-Type", "text/event-stream"), header("Cache-Control", "no-cache"), header("X-Accel-Buffering", "no")], Box::new(tail), None))
        })();
        let _ = req.respond(resp.unwrap_or_else(error_resp));
        return;
    }
    // Branch events for `mf watch` (mf-83s), as Server-Sent Events.
    if path == "/api/watch" {
        let resp = (|| -> std::result::Result<Response, Error> {
            if method != Method::Get {
                return Err(Error::NotFound(format!("no route {method} {path}")));
            }
            let repo = query_param(&query, "repo").ok_or_else(|| Error::BadRequest("repo: which repo to watch".into()))?;
            // By its grants, as the other reads (mf-uhqv), not the token's repo list alone.
            read_by_grants(forge, &principal, &repo)?;
            let branch = query_param(&query, "branch").filter(|b| !b.is_empty());
            let all = query_param(&query, "all").is_some_and(|v| v == "1" || v == "true");
            // A reconnecting client says where it got to; a fresh one starts at the newest event.
            let from = req.header("Last-Event-ID").and_then(|v| v.trim().parse::<i64>().ok()).or_else(|| query_param(&query, "from").and_then(|v| v.parse().ok()));
            let stream = crate::watch::open(forge, &repo, branch.as_deref(), all, &principal.actor(), from)?;
            Ok(Response::new(200, vec![header("Content-Type", "text/event-stream"), header("Cache-Control", "no-cache"), header("X-Accel-Buffering", "no")], Box::new(stream), None))
        })();
        let _ = req.respond(resp.unwrap_or_else(error_resp));
        return;
    }
    // Package files stream through the package store (mf-chb.6).
    let segs: Vec<String> = path.trim_matches('/').split('/').map(str::to_string).collect();
    if let ["api", "repos", r, "packages", pkg, ver, file] = segs.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        let resp = match method {
            Method::Put => forge
                .package_upload(&principal, r, pkg, ver, file, req.as_reader())
                .map(|info| json_resp(201, &json!(info))),
            Method::Get => forge.package_file(r, pkg, ver, file).map(|(body, size)| {
                Response::new(200, vec![header("Content-Type", "application/octet-stream")], body, Some(size))
            }),
            _ => Err(Error::NotFound(format!("no route {method} {path}"))),
        };
        let _ = req.respond(resp.unwrap_or_else(error_resp));
        return;
    }
    // Beads database dumps (mf-8i1.1): the Beads box PUTs each nightly `dolt dump` here as
    // `beads/<repo>.sql.gz` in the data root, where backup.sh puts it in every signed backup.
    // Every accepted or rejected upload is audited on the repo.
    if let ["api", "repos", r, "beads-dump"] = segs.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        if method != Method::Put {
            let _ = req.respond(error_resp(Error::NotFound(format!("no route {method} {path}"))));
            return;
        }
        let declared = req.body_length();
        let repo = forge.repo(r);
        let repo_path = match &repo {
            Ok(p) => p.clone(),
            Err(_) => {
                let e = Error::NotFound(format!("no repo named {r:?}"));
                let _ = crate::audit::append_file(
                    &forge.root.audit_path(),
                    &principal.actor(),
                    "beads_dump_rejected",
                    json!({ "repo": r, "bytes": declared, "error": e.to_string() }),
                );
                let _ = req.respond(error_resp(e));
                return;
            }
        };
        let result = (|| -> std::result::Result<crate::beads::DumpInfo, Error> {
            let max = forge.limits.max_push;
            if declared.is_some_and(|n| n > max) {
                return Err(Error::TooLarge(format!("beads dump is over the largest accepted size ({max} bytes, [serve] max_push_mib)")));
            }
            crate::beads::store(&forge.root, r, req.as_reader(), max)
        })();
        let resp = match result {
            Ok(info) => {
                forge.audit(
                    &repo_path,
                    &principal,
                    "beads_dump_upload",
                    json!({ "repo": r, "bytes": info.bytes, "sql_bytes": info.sql_bytes, "sha256": info.sha256 }),
                );
                serde_json::to_value(&info).map(|v| json_resp(200, &v)).map_err(|e| Error::Internal(e.into()))
            }
            Err(e) => {
                forge.audit(
                    &repo_path,
                    &principal,
                    "beads_dump_rejected",
                    json!({ "repo": r, "bytes": declared, "error": e.to_string() }),
                );
                Err(e)
            }
        };
        let _ = req.respond(resp.unwrap_or_else(error_resp));
        return;
    }
    // Every other route is in the routes table (mf-7z5l): found there, its need checked here,
    // before its body is read or its handler runs. A path that isn't in it has no route.
    let Some((entry, args)) = crate::routes::find(&method, &path) else {
        let _ = req.respond(error_resp(Error::NotFound(format!("no route {method} {path}"))));
        return;
    };
    let page = via_session && req.header("X-MF-Page") == Some("1");
    if let Err(e) = crate::routes::check(&forge.root, entry, &args, &principal, page, &method, &path) {
        let _ = req.respond(error_resp(e));
        return;
    }
    let mut body = String::new();
    let _ = req.as_reader().take(1 << 20).read_to_string(&mut body);
    let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let own_token = token_from(&req).map(|t| crate::config::hash_token(&t)).unwrap_or_default();
    let resp = match api(forge, &principal, &own_token, entry.route, &args, &method, &query, &body) {
        Ok(r) => r,
        Err(e) => error_resp(e),
    };
    let _ = req.respond(resp);
}

/// How many newest `mf-main` versions a cache miss verifies before falling back: a run of bad
/// newest versions must not make every request walk (and read) all older ones.
const CLI_CANDIDATES: usize = 8;

#[derive(Clone)]
struct CliFile {
    version: String,
    version_id: u64,
    mf_len: u64,
    sig_len: u64,
    sha256: String,
}

#[derive(Clone)]
struct SignedCache {
    root: std::path::PathBuf,
    key: Vec<u8>,
    environment: String,
    newest_id: u64,
    chosen: Option<CliFile>,
}

#[derive(Clone)]
struct OwnCli {
    path: std::path::PathBuf,
    len: u64,
    mtime: Option<std::time::SystemTime>,
    sha256: String,
}

/// The verified signed CLI selection and the fallback server binary's digest (mf-smm).
struct CliCache {
    signed: Option<SignedCache>,
    own: Option<OwnCli>,
}

static CLI_CACHE: std::sync::Mutex<CliCache> = std::sync::Mutex::new(CliCache { signed: None, own: None });

fn file_meta(path: &std::path::Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()))
}

fn cli_file_valid(forge: &Forge, f: Option<&CliFile>) -> bool {
    let Some(f) = f else { return true };
    match forge.package_version("microforge", "mf-main", &f.version) {
        Ok(v) if v.id == f.version_id => {
            let has = |name: &str, len: u64| v.files.iter().any(|x| x.name == name && x.size == len);
            let sha = v.files.iter().any(|x| x.name == "mf" && x.sha256 == f.sha256);
            has("mf", f.mf_len) && has("mf.sig", f.sig_len) && sha
        }
        _ => false,
    }
}

/// Returns the newest signed `mf-main` build chosen for `(root, key, environment, newest version
/// id)`, re-verifying only when that key, the newest version id, or the chosen version's
/// immutable record (id, files' sizes and sha256) changes. A miss checks at most the newest
/// CLI_CANDIDATES versions and remembers the result (including "none") for the newest version id.
fn signed_cli(forge: &Forge, raw: &[u8], environment: &str) -> std::result::Result<Option<CliFile>, Error> {
    let versions = forge.package_versions("microforge", "mf-main").map_err(|e| Error::Internal(anyhow::anyhow!("listing mf-main: {e:?}")))?;
    let newest_id = versions.first().map(|v| v.id).unwrap_or(0);
    let mut cache = CLI_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let matches = cache.signed.as_ref().is_some_and(|c| {
        c.root == forge.root.dir && c.key == raw && c.environment == environment && c.newest_id == newest_id && cli_file_valid(forge, c.chosen.as_ref())
    });
    if matches {
        return Ok(cache.signed.as_ref().unwrap().chosen.clone());
    }
    let mut chosen = None;
    for v in versions.iter().take(CLI_CANDIDATES) {
        let (mut mf, mf_len) = match forge.package_file("microforge", "mf-main", &v.version, "mf") {
            Ok(x) => x,
            Err(_) => continue,
        };
        let (mut sig_reader, sig_len) = match forge.package_file("microforge", "mf-main", &v.version, "mf.sig") {
            Ok(x) => x,
            Err(_) => continue,
        };
        let mut bytes = Vec::new();
        let mut sig = String::new();
        if std::io::Read::read_to_end(&mut mf, &mut bytes).is_err() || std::io::Read::read_to_string(&mut sig_reader, &mut sig).is_err() {
            continue;
        }
        if bytes.len() as u64 != mf_len {
            continue;
        }
        let claims = match crate::release::verify(raw, "mf", &bytes, &sig) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let expected = crate::release::ExpectedClaims {
            repo: Some("microforge"),
            git_ref: Some("refs/heads/main"),
            environment: Some(environment),
            commit: Some(v.version.as_str()),
        };
        if crate::release::check_claims(&claims, &expected).is_err() {
            continue;
        }
        let sha256 = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes));
        if !v.files.iter().any(|x| x.name == "mf" && x.size == mf_len && x.sha256 == sha256) {
            continue;
        }
        chosen = Some(CliFile {
            version: v.version.clone(),
            version_id: v.id,
            mf_len,
            sig_len,
            sha256,
        });
        break;
    }
    cache.signed = Some(SignedCache { root: forge.root.dir.clone(), key: raw.to_vec(), environment: environment.to_string(), newest_id, chosen: chosen.clone() });
    Ok(chosen)
}

fn own_cli() -> std::result::Result<OwnCli, Error> {
    let path = std::env::current_exe().map_err(|e| Error::Internal(anyhow::anyhow!("finding mf's own binary: {e}")))?;
    let (len, mtime) = file_meta(&path).ok_or_else(|| Error::Internal(anyhow::anyhow!("reading mf's own binary metadata")))?;
    let mut cache = CLI_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(o) = cache.own.as_ref().filter(|o| o.path == path && o.len == len && o.mtime == mtime) {
        return Ok(o.clone());
    }
    let mut f = std::fs::File::open(&path)?;
    let mut h = <sha2::Sha256 as sha2::Digest>::new();
    std::io::copy(&mut f, &mut h)?;
    let own = OwnCli { path, len, mtime, sha256: hex::encode(<sha2::Sha256 as sha2::Digest>::finalize(h)) };
    cache.own = Some(own.clone());
    Ok(own)
}

/// The latest signed build of package `mf-main` in repo `microforge`: `mf`, its `mf.sig`, or
/// its sha256 in sha256sum's format. Only a version whose `mf.sig` verifies against the server's
/// configured release key and names artifact `mf`, repo `microforge`, commit equal to the
/// version, ref `refs/heads/main` and the configured release environment is served; an unsigned,
/// tampered or other version is skipped. The verification is cached per (root, key, environment,
/// newest version id, chosen version's immutable record) and the files are served by streaming
/// from the package store. Until a signed build exists (or with no [release] key configured), `/api/cli/mf` and
/// `/api/cli/mf.sha256` serve the server's own binary (streamed; its sha256 cached) so existing
/// cloud setups keep working, while `/api/cli/mf.sig` is 404 so the pinned setup refuses it.
fn cli_download(forge: &Forge, path: &str) -> std::result::Result<Resp, Error> {
    use ring::signature::KeyPair;
    let chosen = match crate::release::ReleaseConfig::load(&forge.root).map_err(Error::Internal)? {
        Some(rc) => {
            let key = crate::release::load_key(&rc.key_file).map_err(Error::Internal)?;
            let raw = key.public_key().as_ref().to_vec();
            signed_cli(forge, &raw, &rc.environment)?
        }
        None => None,
    };
    if let Some(f) = chosen {
        return match path {
            "/api/cli/mf" => {
                let (body, len) = forge.package_file("microforge", "mf-main", &f.version, "mf")?;
                Ok(Response::new(200, vec![header("Content-Type", "application/octet-stream"), header("Content-Disposition", "attachment; filename=mf")], body, Some(len)))
            }
            "/api/cli/mf.sig" => {
                let (body, len) = forge.package_file("microforge", "mf-main", &f.version, "mf.sig")?;
                Ok(Response::new(200, vec![header("Content-Type", "text/plain; charset=utf-8"), header("Content-Disposition", "attachment; filename=mf.sig")], body, Some(len)))
            }
            "/api/cli/mf.sha256" => Ok(text_resp(200, format!("{}  mf\n", f.sha256))),
            _ => Err(Error::NotFound("not an mf CLI file".into())),
        };
    }
    match path {
        "/api/cli/mf.sig" => Err(Error::NotFound("no signed mf-main build is published yet".into())),
        "/api/cli/mf" => {
            let own = own_cli()?;
            let file = std::fs::File::open(&own.path)?;
            Ok(Response::new(200, vec![header("Content-Type", "application/octet-stream"), header("Content-Disposition", "attachment; filename=mf")], Box::new(file), Some(own.len)))
        }
        "/api/cli/mf.sha256" => {
            let own = own_cli()?;
            Ok(text_resp(200, format!("{}  mf\n", own.sha256)))
        }
        _ => Err(Error::NotFound("not an mf CLI file".into())),
    }
}

fn html_resp(s: String) -> Resp {
    let len = s.len() as u64;
    Response::new(
        200,
        vec![
            header("Content-Type", "text/html; charset=utf-8"),
            header("Content-Security-Policy", "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self'; font-src 'self'; connect-src 'self'; frame-ancestors 'none'"),
            header("Referrer-Policy", "no-referrer"),
        ],
        Box::new(std::io::Cursor::new(s.into_bytes())),
        Some(len),
    )
}

fn public_passkey_route(forge: &Forge, req: &mut Request, path: &str) -> Option<Resp> {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    let method = req.method().clone();
    let read_body = |req: &mut Request| -> Value {
        let mut b = String::new();
        let _ = req.as_reader().take(1 << 16).read_to_string(&mut b);
        serde_json::from_str(&b).unwrap_or(Value::Null)
    };
    let r = match (&method, segs.as_slice()) {
        (Method::Get, ["ui", "enrol"]) => Ok(html_resp(crate::passkeys::enrol_page())),
        (Method::Get, ["ui", "approve", _]) => Ok(html_resp(crate::passkeys::approve_page())),
        (Method::Get, ["ui", "signin"]) => Ok(html_resp(crate::passkeys::signin_page())),
        // The pages' stylesheets and fonts (mf-v5v): public, as the sign-in page needs them.
        (Method::Get, ["ui", "static", rest @ ..]) => match crate::web::asset(&rest.join("/")) {
            Some((bytes, kind)) => Ok(Response::new(
                200,
                vec![header("Content-Type", kind), header("Cache-Control", "public, max-age=3600"), header("X-Content-Type-Options", "nosniff")],
                Box::new(std::io::Cursor::new(bytes)),
                Some(bytes.len() as u64),
            )),
            None => Ok(text_resp(404, "not found\n".into())),
        },
        (Method::Post, ["api", "signin", "options"]) => crate::passkeys::signin_options(&forge.root).map(|v| json_resp(200, &v)),
        (Method::Post, ["api", "signin", "finish"]) => crate::passkeys::signin_finish(&forge.root, &read_body(req))
            .map(|(v, secret)| json_resp(200, &v).with_header("Set-Cookie", &session_cookie(&secret, crate::passkeys::SESSION_TTL))),
        (Method::Post, ["api", "signout"]) => crate::passkeys::signout(&forge.root, cookie_from(req, crate::passkeys::SESSION_COOKIE).as_deref())
            .map(|v| json_resp(200, &v).with_header("Set-Cookie", &session_cookie("", 0))),
        (Method::Post, ["api", "passkeys", "enrol", "options"]) => crate::passkeys::enrol_options(&forge.root, &read_body(req)).map(|v| json_resp(200, &v)),
        (Method::Post, ["api", "passkeys", "enrol", "finish"]) => crate::passkeys::enrol_finish(&forge.root, &read_body(req)).map(|v| json_resp(201, &v)),
        (Method::Get, ["api", "approvals", id, "options"]) => crate::passkeys::approve_options(&forge.root, id).map(|v| json_resp(200, &v)),
        (Method::Post, ["api", "approvals", id, "challenge"]) => crate::passkeys::approve_challenge(&forge.root, id, &read_body(req)).map(|v| json_resp(200, &v)),
        (Method::Post, ["api", "approvals", id, "finish"]) => crate::passkeys::approve_finish(&forge.root, id, &read_body(req)).map(|v| json_resp(200, &v)),
        _ => return None,
    };
    Some(r.unwrap_or_else(error_resp))
}

/// Where a page's session cookie acts: mf's pages and API, and the download link an LFS object's
/// diff gives a browser (a plain GET a read-only token may make too, mf-1l2.4). Never git's own
/// paths.
fn session_may_read(path: &str, method: &Method) -> bool {
    if path.starts_with("/api/") || path.starts_with("/ui/") {
        return true;
    }
    // A review thread is the page's one write (mf-mn8); the read-only check below needs the
    // page's header for it, and everything else a session writes is still refused.
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    (*method == Method::Get && lfs_object_path(path))
        || (*method == Method::Post && matches!(segs.as_slice(), ["api", "repos", _, "review", "threads"]))
}

/// `/git/<repo>.git/info/lfs/objects/<oid>`: one LFS object's bytes, as a GET.
fn lfs_object_path(path: &str) -> bool {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    matches!(segs.as_slice(), ["git", repo, "info", "lfs", "objects", oid] if repo.ends_with(".git") && crate::lfs::valid_oid(oid))
}

/// Whether a request only reads: a GET or HEAD that isn't a push's, git's fetch, or LFS's batch, a
/// POST through which a read token downloads its objects (the batch itself refuses the token's
/// uploads, mf-1l2.1).
fn plain_read(method: &Method, path: &str, query: &str) -> bool {
    match method {
        Method::Get | Method::Head => !path.ends_with("/git-receive-pack") && !query.contains("service=git-receive-pack"),
        Method::Post => path.starts_with("/git/") && (path.ends_with("/git-upload-pack") || path.ends_with("/info/lfs/objects/batch")),
        _ => false,
    }
}

/// The repo a request is about, from its path: `/git/<repo>.git/...` or
/// `/api/repos/<repo>/...` (not `/api/repos` itself, or `/api/repos/import`).
fn repo_in_path(path: &str) -> Option<String> {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    match segs.as_slice() {
        ["git", r, ..] => Some(r.strip_suffix(".git").unwrap_or(r).to_string()),
        ["api", "repos", "import"] => None,
        ["api", "repos", r, ..] => Some(r.to_string()),
        _ => None,
    }
}

/// How long a run of this kind usually waits for its first box, and then runs (mf-lhk), or null
/// while there are too few passed runs to say.
fn typical_json(typical: Option<(u64, u64)>) -> Value {
    match typical {
        Some((wait, run)) => json!({ "wait_s": wait, "run_s": run }),
        None => Value::Null,
    }
}

fn need(body: &Value, query: &str, key: &str) -> Result<String, Error> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| query_param(query, key))
        .ok_or_else(|| Error::BadRequest(format!("missing {key:?}")))
}

/// The runs put back after an error of mf's own that wait before they're taken again (mf-61nw):
/// a repo whose runs keep failing (a ref mf can't write) shows here, with when each is due.
/// What people call wicket's node "local" (`[ci.spawn] local_node`, mf-8h24), for the waiting
/// list's words; None when CI doesn't spawn boxes or its config can't be read.
pub(crate) fn local_node(forge: &Forge) -> Option<String> {
    match crate::ci_settings::Settings::load(&forge.root) {
        Ok(s) => match s.sandbox {
            crate::ci_settings::Sandbox::Spawn(r) => r.local_node,
            _ => None,
        },
        Err(e) => {
            eprintln!("mf: reading [ci] for the waiting list's node names: {e:#}");
            None
        }
    }
}

fn held_json(forge: &Forge) -> Vec<Value> {
    let now = chrono::Utc::now().timestamp();
    match crate::store::open(&forge.root.dir).and_then(|c| crate::store::spool_held(&c, now)) {
        Ok(v) => v.into_iter().map(|h| json!({ "repo": h.repo, "sha": h.sha, "ref": h.git_ref, "failures": h.failures, "due_in_s": h.not_before - now })).collect(),
        Err(e) => {
            eprintln!("mf: reading the runs put back: {e:#}");
            vec![]
        }
    }
}

/// Whether `p` may read `repo` by its grants (the shared check lists and reads use), or why not.
fn read_by_grants(forge: &Forge, p: &Principal, repo: &str) -> Result<(), Error> {
    if crate::grants::may_read(&forge.root, p, repo) {
        Ok(())
    } else {
        Err(Error::Forbidden(format!("this token may not use the repo {repo:?}")))
    }
}

/// What a token that doesn't read every repo sees of the drain's view (mf-uhqv): the runs, the
/// waiting jobs and the runs put back of the repos its grants let it read, and the commits before
/// the turn counted over those repos alone.
fn only_readable_drain(forge: &Forge, p: &Principal, view: &mut Value) {
    // The whole view for who may run the drain (a person owner, whose powers the grants already
    // cap: an owner with a repo list is still the one who waits for a deploy's drain, and a
    // partial view would let it restart under runs it can't see) and for a token that reads every
    // repo. Jobs with no repo (a fetch box, say) are the whole server's, so only they see those.
    if p.is_person_owner() || crate::grants::may_read(&forge.root, p, "*") {
        return;
    }
    let mut readable: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut may = |r: &str| *readable.entry(r.to_string()).or_insert_with(|| crate::grants::may_read(&forge.root, p, r));
    for key in ["running", "on_runners", "waiting", "held"] {
        if let Some(Value::Array(items)) = view.get_mut(key) {
            items.retain(|i| i["repo"].as_str().is_some_and(&mut may));
        }
    }
    if let Some(t) = view["turn"].as_i64() {
        let repos = crate::store::open(&forge.root.dir).and_then(|c| crate::store::spool_unclaimed_repos_upto(&c, t)).unwrap_or_default();
        view["before_turn"] = json!(repos.iter().filter(|r| may(r)).count());
    }
    // The warm bases name their repo and job too.
    let readable = |r: Option<&str>| r.is_some_and(|r| crate::grants::may_read(&forge.root, p, r));
    view["warm_text"] = json!(crate::ci_prune::warning_of(&forge.root.dir, readable));
    view["warm_sizes"] = json!(crate::ci_prune::sizes_text_of(&forge.root.dir, readable));
}

/// How many imported GitHub runs `GET /api/repos/{r}/ci/github` lists.
const GITHUB_RUNS_SHOWN: usize = 30;

/// A commit's CI answer with the GitHub Actions runs imported for it, beside mf's own run and
/// never in its place (mf-wtcx). Absent when there are none.
fn with_github_runs(forge: &Forge, repo: &str, mut v: Value) -> Value {
    if v["ci"].is_object() {
        v["ci"]["source"] = json!("mf");
    }
    let runs = v["sha"].as_str().and_then(|sha| crate::ci_github::import::on_commit(&forge.repo(repo).ok()?, sha).ok());
    if let Some(runs) = runs.filter(|r| !r.is_empty()) {
        v["github_runs"] = json!(runs);
    }
    v
}

/// `GET /api/ci/drain`'s answer, and `mf ci drain --status --json`: the runs still going, the
/// runner-only ones a restart wouldn't cut off apart (mf-7b2.27), the drain's turn and the nodes
/// CI avoids (mf-30k). One read of each repo's notes for every running run, not one per run
/// (mf-jvr): the queue page and every deploy wait on this answer.
/// A drain's `except` (mf-ivaz): "<repo>@<commit>", or a list of them; None when not given.
fn drain_except(body: &Value) -> Result<Option<Vec<(String, String)>>, Error> {
    let list: Vec<&str> = match body.get("except") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(a)) => a.iter().map(|x| x.as_str().ok_or_else(|| Error::BadRequest("except: <repo>@<commit> strings".into()))).collect::<Result<_, _>>()?,
        Some(_) => return Err(Error::BadRequest("except: <repo>@<commit>, or a list of them".into())),
    };
    let one = |e: &str| e.split_once('@').filter(|(r, s)| !r.is_empty() && !s.is_empty()).map(|(r, s)| (r.to_string(), s.to_string())).ok_or_else(|| Error::BadRequest(format!("except: {e:?} is not <repo>@<commit>")));
    Ok(Some(list.into_iter().map(one).collect::<Result<Vec<_>, _>>()?))
}

/// A drain's `why` (mf-vkss): the holder's own words, which the queue page says beside who and
/// until when; None when not given.
fn drain_why(body: &Value) -> Result<Option<&str>, Error> {
    match body.get("why") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(w)) if w.chars().count() <= 200 && !w.chars().any(char::is_control) => Ok(Some(w.as_str())),
        Some(_) => Err(Error::BadRequest("why: a short line of text, at most 200 characters".into())),
    }
}

/// A drain that came on, went off or lets other runs through (mf-ivaz), in every repo's audit: it
/// holds them all. A lease's renewal is not audited.
fn audit_drain(forge: &Forge, p: &Principal, draining: bool, lease: Option<u64>) {
    let pz = crate::ci_drain::paused();
    let details = json!({ "drain": draining, "by": p.actor(), "for": lease, "except": pz.as_ref().map(|z| z.through.iter().map(|(r, s)| format!("{r}@{s}")).collect::<Vec<_>>()), "said": pz.as_ref().map(|z| z.said.clone()) });
    for name in forge.live_repos().unwrap_or_default() {
        if let Ok(repo) = forge.repo(&name) {
            forge.audit(&repo, p, "ci_drain", details.clone());
        }
    }
}

fn drain_view(forge: &Forge, draining: bool, running: Vec<(String, String)>) -> Result<Value, Error> {
    let safe = crate::ci_workers::restart_safe_many(forge, &running);
    let (mut on_runners, mut still_running) = (vec![], vec![]);
    for (run, safe) in running.into_iter().zip(safe) {
        if safe {
            on_runners.push(run);
        } else {
            still_running.push(run);
        }
    }
    let running = still_running;
    let as_json = |v: Vec<(String, String)>| -> Vec<Value> { v.into_iter().map(|(r, s)| json!({ "repo": r, "sha": s })).collect() };
    let turn = crate::ci_drain::turn(forge)?;
    let nodes = crate::ci_nodes::suspects_json(&forge.root.dir);
    // Who holds the drain, until when (unix seconds; none without a lease) and why (mf-vkss).
    let pz = crate::ci_drain::paused().filter(|_| draining);
    let (by, until, why) = pz.map_or((None, None, None), |z| (z.by, z.until, z.why));
    Ok(json!({ "draining": draining, "by": by, "until": until, "why": why, "running": as_json(running), "on_runners": as_json(on_runners), "turn": turn.map(|(t, _)| t), "before_turn": turn.map_or(0, |(_, n)| n), "nodes": nodes["nodes"], "nodes_text": nodes["text"], "warm_text": crate::ci_prune::warning(&forge.root.dir), "warm_sizes": crate::ci_prune::sizes_text(&forge.root.dir), "waiting": crate::ci_line::waiting(local_node(forge).as_deref()), "held": held_json(forge) }))
}

fn own_reviewer_flag(body: &Value) -> Result<bool, Error> {
    match body.get("own_reviewer") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(Error::BadRequest("own_reviewer must be true or false".into())),
    }
}

/// A verdict's `commit`: the full id of the commit it is about (mf-usez), if the caller names one,
/// in the body or, as `ref` may be, in the query. Anything else there, or a different commit in
/// each, is refused, never taken for no guard.
fn expected_commit(body: &Value, query: &str) -> Result<Option<String>, Error> {
    let bad = || Error::BadRequest("commit: the full id of the commit you reviewed, in lowercase hex".into());
    let in_body = match body.get("commit") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().ok_or_else(bad)?.to_string()),
    };
    let in_query = query_param(query, "commit");
    let full = |s: &String| matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !in_body.iter().chain(&in_query).all(full) {
        return Err(bad());
    }
    match (in_body, in_query) {
        (Some(b), Some(q)) if b != q => Err(Error::BadRequest(format!("commit: the body names {b} and the query {q}"))),
        (b, q) => Ok(b.or(q)),
    }
}

fn request_review(forge: &Forge, p: &Principal, repo: &str, query: &str, body: &Value) -> Result<Resp, Error> {
    let s = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
    let branch = need(body, query, "ref")?;
    let note = s("note");
    let replaces = s("replaces").filter(|x| !x.trim().is_empty());
    let own_reviewer = own_reviewer_flag(body)?;
    let v = if own_reviewer {
        forge.request_review_with_options(p, repo, &branch, note, replaces, true)?
    } else {
        forge.request_review(p, repo, &branch, note, replaces)?
    };
    Ok(json_resp(200, &v))
}

/// The longest a CI status request (`wait=`), or a wait for a repo's change (`changes`), waits.
const CI_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(20);

/// A route's handler: `route` and its `{name}` segments (`args`, in order) are the routes table's
/// (crate::routes), whose need the caller has already passed.
#[allow(clippy::too_many_arguments)]
fn api(forge: &Forge, p: &Principal, own_token: &str, route: Route, args: &[&str], method: &Method, query: &str, body: &Value) -> Result<Resp, Error> {
    use Method::*;
    Ok(match (route, args) {
        (Route::Whoami, []) => json_resp(200, &json!(p)),
        // A deploy says it restarts this run, so its successor isn't reported as a crash (mf-zow).
        (Route::ServeRetiring, []) => json_resp(200, &crate::restart::retiring(&forge.root, p, body)?),
        (Route::PasskeyEnrol, []) => json_resp(201, &crate::passkeys::enrol_code(&forge.root, p)?),
        (Route::PasskeyList, []) => json_resp(200, &crate::passkeys::list(&forge.root, p)?),
        (Route::PasskeyRevoke, [id]) => json_resp(200, &crate::passkeys::revoke(&forge.root, p, id)?),
        (Route::ApprovalAsk, []) => json_resp(201, &crate::passkeys::ask_api(&forge.root, p, body)?),
        (Route::ApprovalStatus, [id]) => json_resp(200, &crate::passkeys::status(&forge.root, p, id)?),
        (Route::RunnerClaim, []) => json_resp(200, &crate::runner_api::claim(forge, p, body)?),
        (Route::RunnerBeat, [id]) => json_resp(200, &crate::runner_api::beat(forge, p, id.parse().map_err(|_| Error::BadRequest("a job id".into()))?, body)?),
        (Route::RunnerDone, [id]) => json_resp(200, &crate::runner_api::done(forge, p, id.parse().map_err(|_| Error::BadRequest("a job id".into()))?, body)?),
        // A branch's author owns its batch's failure (mf-26o): it is dropped, the rest retested.
        (Route::MergeQueueOwn, [r]) => {
            let branch = body.get("ref").and_then(Value::as_str).ok_or_else(|| Error::BadRequest("ref: the branch whose failure it is".into()))?;
            let why = body.get("why").and_then(Value::as_str).unwrap_or_default();
            let e = crate::merge_queue::own(forge, p, r, branch, why).map_err(|e| Error::BadRequest(format!("{e:#}")))?;
            json_resp(200, &json!({ "dropped": e }))
        }
        (Route::MergeQueueUnqueue, [r]) => {
            let branch = body.get("ref").and_then(Value::as_str).ok_or_else(|| Error::BadRequest("ref: the branch to unqueue".into()))?;
            let why = body.get("why").and_then(Value::as_str).unwrap_or_default();
            json_resp(200, &crate::merge_queue::unqueue(forge, p, r, branch, why)?)
        }
        // An owner pauses and resumes a repo's queue (mf-zy1d). The table's RepoOwner need checks
        // the same; the arm keeps its own.
        (Route::MergeQueuePause | Route::MergeQueueResume | Route::MergeQueueRelease, [r]) if p.role != crate::config::Role::Owner => {
            return Err(Error::Forbidden(format!("only an owner may pause, resume or release {r}'s merge queue")));
        }
        (Route::MergeQueuePause, [r]) => {
            let why = body.get("why").and_then(Value::as_str).unwrap_or_default();
            let paused = crate::merge_queue::pause::pause(forge, p, r, why).map_err(|e| Error::BadRequest(format!("{e:#}")))?;
            json_resp(200, &json!({ "paused": paused }))
        }
        (Route::MergeQueueRelease, [r]) => {
            let why = body.get("why").and_then(Value::as_str).unwrap_or_default();
            let rerun = body.get("rerun").and_then(Value::as_bool).unwrap_or(false);
            let v = crate::merge_queue::hold::owner_release(forge, p, r, why, rerun).map_err(|e| Error::BadRequest(format!("{e:#}")))?;
            json_resp(200, &v)
        }
        (Route::MergeQueueResume, [r]) => {
            let was = crate::merge_queue::pause::resume(forge, p, r).map_err(|e| Error::BadRequest(format!("{e:#}")))?;
            json_resp(200, &json!({ "resumed": was }))
        }
        (Route::RepoMergeQueue, [r]) => json_resp(200, &forge.merge_queue_known(Some(r))?),
        (Route::MergeQueueAdd, [r]) => {
            let refs: Vec<String> = body.get("refs").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
            if refs.is_empty() {
                return Err(Error::BadRequest("refs: the branches to queue".into()));
            }
            let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
            let when_green = body.get("when_green").and_then(Value::as_bool).unwrap_or(false);
            let (added, pending) = if when_green && !force {
                let (added, pending) = crate::merge_queue::add_when_green(forge, p, r, &refs).map_err(|e| Error::BadRequest(format!("{e:#}")))?;
                (added, pending)
            } else {
                (crate::merge_queue::add(forge, p, r, &refs, force).map_err(|e| Error::BadRequest(format!("{e:#}")))?, vec![])
            };
            let first = if body.get("first").and_then(Value::as_bool).unwrap_or(false) { crate::merge_queue::first(forge, p, r, &refs)? } else { vec![] };
            json_resp(200, &json!({ "added": added, "when_green": pending, "first": first, "queue": crate::merge_queue::places(forge).into_iter().filter(|(repo, ..)| repo == r).map(|(_, _, n, e)| json!({ "place": n, "entry": e })).collect::<Vec<_>>() }))
        }
        (Route::GrantAdd, [r]) => json_resp(201, &crate::grants::add(&forge.root, p, r, body)?),
        (Route::GrantList, [r]) => json_resp(200, &crate::grants::list_json(&forge.root, r)?),
        (Route::GrantRemove, [r, who]) => json_resp(200, &crate::grants::remove(&forge.root, p, r, who)?),
        (Route::IdentityAdd, []) => json_resp(201, &crate::identity_api::add(&forge.root, p, body)?),
        (Route::IdentityList, []) => json_resp(200, &crate::identity_api::list(&forge.root, query_param(query, "actor").as_deref())?),
        (Route::IdentityRemove, [actor, provider]) => json_resp(200, &crate::identity_api::remove(&forge.root, p, actor, provider)?),
        (Route::TokenMint, []) => json_resp(201, &crate::token_api::mint(&forge.root, &forge.limits, p, own_token, body)?),
        (Route::TokenList, []) => json_resp(200, &crate::token_api::list(&forge.root, p)?),
        (Route::TokenRevoke, [id]) => json_resp(200, &crate::token_api::revoke(&forge.root, p, own_token, id)?),
        (Route::MergeQueue, []) => {
            let mut q = forge.merge_queue_known(None)?;
            if let Value::Array(items) = &mut q {
                items.retain(|i| i["repo"].as_str().is_some_and(|r| crate::grants::may_read(&forge.root, p, r)));
            }
            json_resp(200, &q)
        }
        (Route::Queue, []) => {
            let only = query_param(query, "repo");
            if let Some(r) = only.as_deref() {
                read_by_grants(forge, p, r)?;
            }
            // Default: the merge queue plus the asker's own branches (and others' open review
            // requests), merge checks only for the asker's branches (mf-cv9). ?all=1 is the
            // whole-repo board, computed on request (stale-while-revalidate); ?known=1 is the
            // whole board's warm copy (accepted as all=1's cached form); ?issue= is one issue's branches.
            let all = query_param(query, "all").is_some_and(|v| v == "1" || v == "true");
            let known = query_param(query, "known").is_some_and(|v| v == "1" || v == "true");
            let needs_review = query_param(query, "needs_review").is_some_and(|v| v == "1" || v == "true");
            let issue = query_param(query, "issue");
            let mut q = if needs_review {
                forge.queue_needs_review(only.as_deref())?
            } else {
                match (all, issue.as_deref(), known) {
                    (_, Some(issue), _) => forge.queue_issue(only.as_deref(), issue)?,
                    (_, None, true) => forge.queue_known(only.as_deref())?,
                    (true, None, false) => forge.queue_fresh(only.as_deref())?,
                    (false, None, false) => forge.queue_for(only.as_deref(), &p.actor())?,
                }
            };
            if let Value::Array(items) = &mut q {
                items.retain(|i| i["repo"].as_str().is_some_and(|r| crate::grants::may_read(&forge.root, p, r)));
                crate::auto_review::annotate_queue(&forge.root, items);
            }
            json_resp(200, &q)
        }
        (Route::Repos, []) => json_resp(200, &json!(forge.repo_list()?.into_iter().filter(|r| crate::grants::may_read(&forge.root, p, r)).collect::<Vec<_>>())),
        (Route::Needs, []) => json_resp(200, &forge.needs(p)?),
        (Route::RepoImport, []) => {
            crate::grants::require_star(&forge.root, p, crate::grants::GrantRole::Admin)?;
            let branches: Vec<String> = body
                .get("branches")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            json_resp(201, &forge.repo_import(p, &need(body, query, "name")?, &need(body, query, "from")?, &branches)?)
        }
        (Route::RepoCreate, []) => {
            crate::grants::require_star(&forge.root, p, crate::grants::GrantRole::Maintain)?;
            json_resp(201, &forge.repo_create(p, &need(body, query, "name")?)?)
        }
        // The repo's session rules, from main only (mf-tj0.2): null without .mf/prime.md.
        (Route::Prime, [r]) => {
            let repo = forge.repo(r)?;
            let text = crate::git::read_blob(&repo, &format!("{}:{}", crate::base::MAIN, crate::client::PRIME_PATH))?;
            json_resp(200, &json!({ "repo": r, "path": crate::client::PRIME_PATH, "text": text }))
        }
        // A repo's change generation (mf-i3lj), for `mf wait`: with since=<generation>, answered
        // once it differs or after up to wait=<s> (CI_WAIT_MAX at most), holding no request slot.
        // It reads no git: the waiter looks at the branch itself only once something changed.
        (Route::Changes, [r]) => {
            forge.repo(r)?;
            let wait = query_param(query, "wait").and_then(|w| w.parse::<u64>().ok()).map_or(std::time::Duration::ZERO, |w| std::time::Duration::from_secs(w).min(CI_WAIT_MAX));
            let generation = match query_param(query, "since") {
                Some(since) => forge.unslotted(|| crate::changes::wait_past(r, &since, std::time::Instant::now() + wait)),
                None => crate::changes::generation(r),
            };
            json_resp(200, &json!({ "generation": generation }))
        }
        (Route::Status, [r]) => json_resp(200, &forge.status(r, &need(body, query, "ref")?)?),
        (Route::Archive, [r]) => {
            let v = crate::archive::archive_manual(forge, p, r, &need(body, query, "ref")?, body.get("why").and_then(Value::as_str).unwrap_or(""))?;
            json_resp(200, &v)
        }
        (Route::ArchiveRestore, [r]) => {
            let v = crate::archive::restore_manual(forge, p, r, &need(body, query, "ref")?)?;
            json_resp(200, &v)
        }
        (Route::ArchiveInMain, [r]) => json_resp(200, &crate::archive::list_in_main(forge, r)?),
        (Route::ArchiveInMainApply, [r]) => {
            let listed: Vec<(String, String)> = body
                .get("branches")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter().filter_map(|x| Some((x.get("ref").and_then(Value::as_str)?.to_string(), x.get("sha").and_then(Value::as_str)?.to_string()))).collect()
                })
                .unwrap_or_default();
            json_resp(200, &crate::archive::apply_in_main(forge, p, r, &listed)?)
        }
        (Route::ArchiveReplaced, [r]) => json_resp(200, &crate::archive::list_replaced(forge, r)?),
        (Route::Outcome, [r]) => {
            let target = query_param(query, "ref").or_else(|| query_param(query, "target")).filter(|s| !s.is_empty());
            let since = query_param(query, "since").filter(|s| !s.is_empty());
            json_resp(200, &forge.outcome(r, target.as_deref(), since.as_deref())?)
        }
        (Route::Ci, [r]) => {
            let git_ref = need(body, query, "ref")?;
            // One commit's run, as a merge queue candidate's (the queue page links to it).
            if let Some(sha) = query_param(query, "sha") {
                if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(Error::BadRequest("sha: a full commit id".into()));
                }
                // A run linked with ?sha= is a merge queue candidate's (mf-lhk): its estimate is
                // the queue's, not a branch run's.
                let typical = forge.run_typical(r, &git_ref, true);
                let mut ci = json!(forge.ci_of(r, &sha)?);
                crate::ci_attempts::with_starts(&forge.root.dir, local_node(forge).as_deref(), r, &mut ci);
                let v = json!({ "sha": sha, "ref": git_ref, "ci": ci, "typical": typical_json(typical) });
                return Ok(json_resp(200, &with_github_runs(forge, r, v)));
            }
            // A long poll (mf-8sr.5): with wait=<s>, answer once the head's CI result is final, or
            // after up to CI_WAIT_MAX. Between looks it sleeps until the repo changes (mf-i3lj),
            // holding no request slot: the status (a dozen git processes) is worked out again only
            // then, not every 100 ms. At the deadline the last look is the answer; the client asks
            // again, so a change missed is late by one wait at most, never answered wrong.
            let wait = query_param(query, "wait").and_then(|w| w.parse::<u64>().ok()).map(|w| std::time::Duration::from_secs(w).min(CI_WAIT_MAX));
            let until = std::time::Instant::now() + wait.unwrap_or_default();
            let st = loop {
                // Read before the look, so a change during it wakes the sleep that follows.
                let seen = crate::changes::generation(r);
                let st = forge.status(r, &git_ref)?;
                let done = st["ci"]["status"].as_str().is_some_and(|s| matches!(s, "pass" | "fail" | "error" | "superseded")) && st["ci"]["sha"] == st["sha"];
                if done || std::time::Instant::now() >= until {
                    break st;
                }
                if forge.unslotted(|| crate::changes::wait_past(r, &seen, until)) == seen {
                    break st;
                }
            };
            let typical = forge.run_typical(r, st["ref"].as_str().unwrap_or(""), false);
            let mut ci = st["ci"].clone();
            crate::ci_attempts::with_starts(&forge.root.dir, local_node(forge).as_deref(), r, &mut ci);
            // A head whose run waits in the spool, unnumbered (mf-4xpc): its place and why.
            let head = st["sha"].as_str().unwrap_or_default();
            // ci_seen has no note to show for a head never run before, and shows a run before's
            // note as "waiting for a free CI worker": both are its spooled, unnumbered run.
            let unnumbered = ci.is_null() || ci["sha"].as_str() != Some(head) || ci["summary"].as_str().is_some_and(|s| s.starts_with("waiting for a free CI worker"));
            let waiting = unnumbered.then(|| crate::ci_attempts::spooled(&forge.root.dir, r, head)).flatten();
            let v = json!({ "sha": st["sha"], "ref": st["ref"], "ci": ci, "waiting": waiting, "typical": typical_json(typical) });
            json_resp(200, &with_github_runs(forge, r, v))
        }
        (Route::BackupStatus, []) => {
            if !crate::scrub::may_read_status(&forge.root, p)? {
                let why = if p.read_only { "; this token is read-only, and even an owner's read-only token counts as anyone's" } else { "" };
                return Err(Error::Forbidden(format!("the backup status is for an owner, with their own full token, and for whom [wake] backup_readers in mf.toml names{why}")));
            }
            let c = crate::backup::BackupConfig::load(&forge.root)?.ok_or_else(|| Error::NotFound("mf.toml has no [backup]".into()))?;
            json_resp(200, &json!(crate::scrub::status(&forge.root, &c)?))
        }
        (Route::DrainView, []) | (Route::DrainSet, []) => {
            if *method == Post && !p.is_person_owner() {
                return Err(Error::Forbidden("only an owner's own token may start or stop a drain".into()));
            }
            let on = if *method == Post { Some(body.get("drain").and_then(Value::as_bool).ok_or_else(|| Error::BadRequest("drain: true or false".into()))?) } else { None };
            // A drain lease (mf-8o9.4): seconds until the drain lapses unless renewed.
            let lease = match body.get("for") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_u64().filter(|s| *s > 0).ok_or_else(|| Error::BadRequest("for: a positive number of seconds".into()))?),
            };
            // In turn (mf-ils): what's queued now still runs; later commits wait.
            let in_turn = on == Some(true) && body.get("in_turn").and_then(Value::as_bool).unwrap_or(false);
            if lease.is_some() && (on != Some(true) || in_turn) {
                return Err(Error::BadRequest("for needs drain: true and cannot be used with in_turn".into()));
            }
            if in_turn {
                crate::ci_drain::drain_in_turn(forge)?;
            }
            // The runs it lets through (mf-ivaz): `except`, each "<repo>@<commit>" (a deploy's own).
            let through = drain_except(body)?;
            if through.is_some() && (on != Some(true) || in_turn) {
                return Err(Error::BadRequest("except needs drain: true and cannot be used with in_turn".into()));
            }
            let why = drain_why(body)?;
            if why.is_some() && (on != Some(true) || in_turn) {
                return Err(Error::BadRequest("why needs drain: true and cannot be used with in_turn".into()));
            }
            let ((draining, running), moved) = crate::ci_drain::drain_through(if in_turn { None } else { on }, lease, Some(&p.actor()), through, why);
            if moved {
                audit_drain(forge, p, draining, lease);
            }
            let mut view = drain_view(forge, draining, running)?;
            if *method != Post {
                only_readable_drain(forge, p, &mut view);
            }
            json_resp(200, &view)
        }
        (Route::CiRun, [r]) => json_resp(200, &forge.ci_run(p, r, &need(body, query, "ref")?, body.get("first").and_then(Value::as_bool).unwrap_or(false))?),
        (Route::CiArtifact, [r, run]) => {
            let run: u64 = run.parse().map_err(|_| Error::BadRequest("run must be a number".into()))?;
            let (job, path) = (query_param(query, "job"), query_param(query, "path"));
            match forge.run_artifact(r, run, job.as_deref(), path.as_deref())? {
                crate::forge::ArtifactAnswer::List(v) => json_resp(200, &v),
                crate::forge::ArtifactAnswer::File(f, size) => Response::new(200, vec![header("Content-Type", "application/octet-stream")], Box::new(std::fs::File::open(f)?), Some(size)),
            }
        }
        (Route::CiBranches, [r]) => json_resp(200, &forge.ci_branches(r)?),
        (Route::CiGithub, [r]) => {
            forge.repo(r)?;
            json_resp(200, &crate::ci_github::import::recent(&forge.root, r, GITHUB_RUNS_SHOWN)?)
        }
        (Route::CiCauses, [r]) => {
            let (since, until) = cause_days(query)?;
            forge.repo(r)?;
            json_resp(200, &crate::ci_causes::counts(forge, &[r.to_string()], since.as_deref(), until.as_deref()).map_err(Error::Internal)?)
        }
        (Route::CiCausesAll, []) => {
            let (since, until) = cause_days(query)?;
            let repos: Vec<String> = forge.repo_list()?.into_iter().filter(|r| crate::grants::may_read(&forge.root, p, r)).collect();
            json_resp(200, &crate::ci_causes::counts(forge, &repos, since.as_deref(), until.as_deref()).map_err(Error::Internal)?)
        }
        (Route::Tests, [r]) => json_resp(200, &forge.tests(r)?),
        (Route::Quarantine, [r]) => json_resp(
            200,
            &forge.quarantine_test(
                p,
                r,
                body.get("classname").and_then(Value::as_str),
                &need(body, query, "test")?,
                body.get("file").and_then(Value::as_str),
                body.get("line").and_then(Value::as_u64),
                body.get("message").or_else(|| body.get("reason")).and_then(Value::as_str),
            )?,
        ),
        (Route::Unquarantine, [r]) => json_resp(200, &forge.unquarantine_test(p, r, body.get("classname").and_then(Value::as_str), &need(body, query, "test")?)?),
        (Route::UiCi, []) => html_resp(crate::web::ci_page()),
        (Route::UiPackages, []) => html_resp(crate::web::packages_page()),
        (Route::UiNeeds, []) => html_resp(crate::web::needs_page()),
        (Route::UiQueue, []) => html_resp(crate::web::queue_page()),
        (Route::UiBranches, []) => html_resp(crate::web::branches_page()),
        (Route::CiAnnotations, [r]) => json_resp(200, &forge.ci_annotations(r, &need(body, query, "ref")?)?),
        (Route::CiSummary, [r, run]) => {
            let run: u64 = run.parse().map_err(|_| Error::BadRequest("run must be a number".into()))?;
            text_resp(200, forge.run_summary(r, run, query_param(query, "job").as_deref())?)
        }
        // A job's start attempts (mf-pg06.17): `mf ci log`'s header.
        (Route::CiAttempts, [r, run]) => {
            let run: u64 = run.parse().map_err(|_| Error::BadRequest("run must be a number".into()))?;
            let job = need(body, query, "job")?;
            json_resp(200, &json!({ "run": run, "job": job, "attempts": crate::ci_attempts::attempts_json(&forge.root.dir, r, run, &job, local_node(forge).as_deref()) }))
        }
        (Route::CiLog, [r, run]) => {
            let run: u64 = run.parse().map_err(|_| Error::BadRequest("run must be a number".into()))?;
            let (body, len) = forge.run_log_stream(r, run, query_param(query, "job").as_deref())?;
            Response::new(200, vec![header("Content-Type", "text/plain; charset=utf-8")], Box::new(body), Some(len))
        }
        (Route::Diff, [r]) => json_resp(200, &forge.diff(r, &need(body, query, "ref")?)?),
        (Route::UiReview, []) => html_resp(crate::web::review_page()),
        (Route::Review, [r]) => {
            let mut review = forge.review_show(r, &need(body, query, "ref")?)?;
            if review["for_head"] == true && review["review"]["verdict"] == "changes"
                && let (Some(git_ref), Some(head)) = (review["ref"].as_str(), review["head"].as_str())
                && let Some(comment) = crate::auto_review::superseded_comment(&forge.root, r, git_ref, head)
            {
                review["auto_review_comment"] = json!(comment);
            }
            json_resp(200, &review)
        },
        (Route::ReviewVerdict, [r]) => {
            let comments = body.get("comments").and_then(Value::as_str).map(str::to_string);
            let no_queue = body.get("no_queue").and_then(Value::as_bool).unwrap_or(false);
            let git_ref = need(body, query, "ref")?;
            let verdict = need(body, query, "verdict")?;
            let v = forge.record_verdict(p, r, &git_ref, &verdict, comments, no_queue, expected_commit(body, query)?.as_deref())?;
            json_resp(200, &v)
        }
        (Route::ReviewDraft, [r]) => {
            let draft = body.get("draft").and_then(Value::as_bool).unwrap_or(true);
            json_resp(200, &forge.review_draft(p, r, &need(body, query, "ref")?, draft)?)
        }
        (Route::ReviewThreads, [r]) => json_resp(200, &forge.review_threads(r, &need(body, query, "ref")?, query_param(query, "open").is_some_and(|v| v == "1" || v == "true"))?),
        (Route::ReviewThread, [r]) => {
            let s = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
            let need_s = |k: &str| s(k).filter(|v| !v.trim().is_empty()).ok_or_else(|| Error::BadRequest(format!("{k}: required")));
            let act = match need(body, query, "act")?.as_str() {
                "open" => {
                    let anchor = match s("path") {
                        None => None,
                        Some(p) => {
                            // With no first line, the thread is on the whole file (mf-1l2.4): an
                            // LFS object's page has no lines of its pointer to point at.
                            let n = |k: &str| body.get(k).and_then(Value::as_u64).map(|x| x as u32);
                            let lines = n("from").map(|a| [a, n("to").unwrap_or(a)]);
                            Some((p, lines))
                        }
                    };
                    crate::review::Act::Open { anchor, body: need_s("body")? }
                }
                "reply" => crate::review::Act::Reply { id: need_s("thread")?, body: need_s("body")? },
                "addressed" => crate::review::Act::Addressed { id: need_s("thread")?, commit: s("commit"), body: s("body") },
                "resolve" => crate::review::Act::Resolve { id: need_s("thread")?, body: s("body") },
                "dismiss" => crate::review::Act::Dismiss { id: need_s("thread")?, body: need_s("body")? },
                "reopen" => crate::review::Act::Reopen { id: need_s("thread")?, body: s("body") },
                other => return Err(Error::BadRequest(format!("act {other:?}: open, reply, addressed, resolve, dismiss or reopen"))),
            };
            // A developer's token may open, reply and mark addressed, never settle a thread.
            if p.no_merge {
                let settled = match &act {
                    crate::review::Act::Resolve { id, .. } => Some(("resolve", id.as_str())),
                    crate::review::Act::Dismiss { id, .. } => Some(("dismiss", id.as_str())),
                    crate::review::Act::Reopen { id, .. } => Some(("reopen", id.as_str())),
                    _ => None,
                };
                if let Some((verb, id)) = settled {
                    return Err(Error::Forbidden(format!("a developer's token (--no-merge) may open, reply to or mark a review thread addressed, not {verb} {id}")));
                }
            }
            json_resp(200, &forge.review_thread(p, r, &need(body, query, "ref")?, act)?)
        }
        (Route::ReviewRequest, [r]) => request_review(forge, p, r, query, body)?,
        (Route::Approve, [r]) => {
            let git_ref = need(body, query, "ref")?;
            let no_queue = body.get("no_queue").and_then(Value::as_bool).unwrap_or(false);
            let v = forge.record_verdict(p, r, &git_ref, "approve", None, no_queue, expected_commit(body, query)?.as_deref())?;
            json_resp(200, &v)
        }
        (Route::Merge, [r]) => json_resp(200, &forge.merge(p, r, &need(body, query, "ref")?)?),
        (Route::Audit, [r]) => json_resp(200, &forge.audit_show(r)?),
        (Route::Tags, [r]) => json_resp(200, &forge.tag_list(r)?),
        (Route::TagCreate, [r]) => {
            let message = body.get("message").and_then(Value::as_str);
            let rev = body.get("rev").and_then(Value::as_str).filter(|r| !r.is_empty());
            json_resp(201, &forge.tag_create(p, r, &need(body, query, "name")?, rev, message)?)
        }
        (Route::Commit, [r, rev]) => json_resp(200, &forge.commit(r, rev, query_param(query, "since").as_deref())?),
        (Route::Packages, [r]) => json_resp(200, &forge.package_list(r)?),
        (Route::PackageVersions, [r, pkg]) => json_resp(200, &forge.package_versions_view(r, pkg)?),
        (Route::PackageVersion, [r, pkg, ver]) => json_resp(200, &forge.package_version_view(r, pkg, ver)?),
        (Route::PackageDelete, [r, pkg, ver]) => json_resp(200, &forge.package_delete(p, r, pkg, ver)?),
        (Route::Pins, [r]) => json_resp(200, &json!(forge.package_pins(r)?)),
        (Route::PinAdd, [r]) => json_resp(201, &forge.package_pin(p, r, &need(body, query, "package")?, &need(body, query, "version")?)?),
        (Route::PinRemove, [r, pkg, ver]) => json_resp(200, &forge.package_unpin(p, r, pkg, ver)?),
        // A route in the table that no arm above takes (routes::tests walks every one).
        (route, args) => return Err(Error::NotFound(format!("the route {route:?} has no handler for {args:?}"))),
    })
}

/// git-lfs reads its answers only as this type.
fn lfs_json(code: u16, v: &Value) -> Resp {
    let body = serde_json::to_vec(v).unwrap();
    let len = body.len() as u64;
    Response::new(code, vec![header("Content-Type", "application/vnd.git-lfs+json")], Box::new(std::io::Cursor::new(body)), Some(len))
}

/// An error as git-lfs reads it: its content type, and the message under `message`, not mf's `error`.
fn lfs_error(e: Error) -> Resp {
    let (code, m) = match e {
        Error::BadRequest(m) => (400, m),
        Error::Forbidden(m) => (403, m),
        Error::NotFound(m) => (404, m),
        Error::TooLarge(m) => (413, m),
        Error::TooMany(m) => (429, m),
        Error::Unavailable(m) => (503, m),
        Error::Gone(v) => (410, v.get("error").and_then(Value::as_str).unwrap_or("expired").to_string()),
        Error::Refused(v) => (409, v.get("error").and_then(Value::as_str).unwrap_or("refused").to_string()),
        Error::Internal(e) => {
            eprintln!("mf lfs: {e:#}");
            (500, "internal error".to_string())
        }
    };
    let resp = lfs_json(code, &json!({ "message": m }));
    // An LFS 503 is a wait (a GC pass deleting that object, mf-7ljf); git-lfs tries again.
    if code == 503 { resp.with_header("Retry-After", "30") } else { resp }
}

/// The body of an LFS request, as JSON (the batch's and verify's are small).
fn read_json(req: &mut Request, max: usize) -> Value {
    let mut b = String::new();
    let _ = req.as_reader().take(max as u64).read_to_string(&mut b);
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

/// An href's origin: `http://host` or `https://host`.
fn lfs_origin(https: bool, host: &str) -> String {
    format!("{}://{host}", if https { "https" } else { "http" })
}

/// The origin the client reached mf by, for the hrefs a batch hands back: the Host it sent, over
/// https when this connection is TLS or an edge in front says it terminated TLS.
fn lfs_base(req: &Request) -> Result<String, Error> {
    let host = req.header("Host").unwrap_or_default().trim();
    if host.is_empty() {
        return Err(Error::BadRequest("Host: the host the client reached mf by, for the hrefs it gets back".into()));
    }
    let https = req.secure() || req.header("X-Forwarded-Proto").is_some_and(|v| v.trim().eq_ignore_ascii_case("https"));
    Ok(lfs_origin(https, host))
}

/// Git LFS (mf-1l2.1) under `/git/<repo>.git/info/lfs/`: the batch API git-lfs speaks, the object
/// uploads and downloads it hands out, the verify answer, and the locks answer that keeps pushes
/// quiet. None when the path isn't LFS's, so git's own paths go on to `git http-backend`.
fn lfs_route(forge: &Forge, p: &Principal, req: &mut Request, path: &str, query: &str) -> Option<Resp> {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    let ["git", repo_seg, "info", "lfs", rest @ ..] = segs.as_slice() else { return None };
    let repo = repo_seg.strip_suffix(".git")?;
    let method = req.method().clone();
    // LFS objects belong to a repo that exists: a batch for a made-up name would record objects
    // no one can fetch.
    if let Err(e) = forge.repo(repo) {
        return Some(lfs_error(e));
    }
    let lfs = match crate::lfs::Lfs::for_root(&forge.root) {
        Ok(Some(l)) => l,
        // No [lfs] in mf.toml: LFS is off, and the batch API says so.
        Ok(None) => return Some(lfs_json(501, &json!({ "message": "Git LFS is not enabled on this server" }))),
        Err(e) => return Some(lfs_error(e)),
    };
    let r = (|| -> Result<Resp, Error> {
        match (&method, rest) {
            (Method::Post, ["objects", "batch"]) => {
                let base = lfs_base(req)?;
                let body = read_json(req, 1 << 20);
                lfs.batch(p, repo, &base, &body).map(|v| lfs_json(200, &v))
            }
            // The href a batch handed out carries the size it named: an upload is checked against
            // it as it streams in.
            (Method::Put, ["objects", oid]) => match query_param(query, "size").and_then(|v| v.parse::<u64>().ok()) {
                None => Err(Error::BadRequest("size: the object's size, as the batch named it".into())),
                Some(size) => lfs.upload(repo, &percent_decode(oid), size, req.as_reader()).map(|_| lfs_json(200, &json!({}))),
            },
            (Method::Get, ["objects", oid]) => {
                let (f, size) = lfs.download(repo, &percent_decode(oid))?;
                Ok(Response::new(200, vec![header("Content-Type", "application/octet-stream")], Box::new(f), Some(size)))
            }
            (Method::Post, ["objects", oid, "verify"]) => {
                let body = read_json(req, 1 << 16);
                let size = body.get("size").and_then(Value::as_u64).unwrap_or_default();
                lfs.verify(repo, &percent_decode(oid), size).map(|v| lfs_json(200, &v))
            }
            // Locking isn't supported here, and a 404 is how a client is told so: it then pushes
            // without asking again, and without a warning on every push.
            (Method::Get | Method::Post, ["locks", ..]) => Ok(lfs_json(404, &json!({ "message": "locking is not supported on this server" }))),
            _ => Err(Error::NotFound(format!("no route {method} {path}"))),
        }
    })();
    Some(r.unwrap_or_else(lfs_error))
}

/// git's settings wherever mf serves a fetch: one pack thread and a 16 MiB delta base cache keep
/// its memory small (mf-u7x9): full clones had taken the box past 2 GiB.
pub(crate) const PACK_SETTINGS: [(&str, &str); 2] = [("pack.threads", "1"), ("core.deltaBaseCacheLimit", "16m")];

/// A git-upload-pack response body that keeps the clone slot and the git process until the body
/// ends or is dropped (client gone, git failed): then the process group is killed if it still
/// runs, and the slot freed (mf-u7x9).
struct UploadBody {
    out: BufReader<std::process::ChildStdout>,
    child: std::process::Child,
    _slot: crate::clone_gate::CloneSlot,
    eof: bool,
}

impl Read for UploadBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.out.read(buf)?;
        if n == 0 {
            self.eof = true;
        }
        Ok(n)
    }
}

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn kill_process_group(child: &mut std::process::Child) {
    let pid = child.id() as i32;
    // SAFETY: kill(2) with a negative pid signals the child's own process group (it leads one:
    // process_group(0)); no memory is shared.
    if unsafe { kill(-pid, 9) } != 0 {
        eprintln!("mf: killing a clone's git process group: {}", std::io::Error::last_os_error());
    }
    if let Err(e) = child.wait() {
        eprintln!("mf: waiting for a killed clone's git: {e}");
    }
}

impl Drop for UploadBody {
    fn drop(&mut self) {
        if self.eof {
            if let Err(e) = self.child.wait() {
                eprintln!("mf: waiting for git http-backend: {e}");
            }
        } else {
            kill_process_group(&mut self.child);
        }
    }
}

/// Read a CGI response's headers and blank line from `git http-backend` (a Status header becomes
/// the code, or 200 when absent).
fn read_cgi_headers(out: &mut BufReader<std::process::ChildStdout>) -> Result<(u16, Vec<(String, String)>), Error> {
    let mut code = 200u16;
    let mut headers = vec![];
    loop {
        let mut line = String::new();
        if out.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("Status") {
                code = v.split_whitespace().next().and_then(|c| c.parse().ok()).unwrap_or(500);
            } else {
                headers.push(header(k.trim(), v));
            }
        }
    }
    Ok((code, headers))
}

/// The clean 503 for a clone that waited its bound for upload-pack slot (mf-u7x9).
fn clone_busy() -> Resp {
    text_resp(503, "mf is busy: too many git fetches are running at once; try again shortly\n".into()).with_header("Retry-After", "5")
}

/// Hand the request to `git http-backend` as CGI. The body is spooled to a
/// temp file first, so the backend can never block us writing its stdin
/// while we wait on its stdout.
fn git_cgi(forge: &Forge, p: &Principal, req: &mut Request, rest: &str, query: &str) -> Result<Resp, Error> {
    let repo_seg = rest.split('/').next().unwrap_or("");
    let name = repo_seg
        .strip_suffix(".git")
        .ok_or_else(|| Error::NotFound("git URLs look like /git/<repo>.git".into()))?;
    forge.repo(name)?;
    // Only POST git-upload-pack clones take the clone gate (mf-u7x9): pushes, info/refs, pages
    // and the API never wait on it.
    let upload = *req.method() == Method::Post && rest.ends_with("/git-upload-pack");

    // Spooled under the data root, beside CI's work (mf-gah.4): /tmp may be a small RAM disk.
    // Capped at [serve] max_push_mib, by what's declared and by what actually arrives.
    let max = forge.limits.max_push;
    let too_big = || Error::TooLarge(format!("a push is at most {} MiB here ([serve] max_push_mib)", max >> 20));
    if req.body_length().is_some_and(|n| n > max) {
        return Err(too_big());
    }
    let spool = forge.root.work_dir();
    std::fs::create_dir_all(&spool)?;
    let mut body = tempfile::tempfile_in(&spool)?;
    let got = std::io::copy(&mut req.as_reader().take(max + 1), &mut body).map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut => Error::BadRequest(format!("the push stalled: {e}")),
        _ => e.into(),
    })?;
    if got > max {
        return Err(too_big());
    }
    // Short of what it declared: the client went away mid-body, so git gets nothing to act on.
    if req.body_length().is_some_and(|n| n != got) {
        return Err(Error::BadRequest(format!("the body ended after {got} of {} bytes", req.body_length().unwrap_or(0))));
    }
    use std::io::Seek;
    body.rewind()?;
    // Wait for a clone slot before starting git. The wait is bounded by [serve]
    // io_timeout_s (300 s by default), the longest a request body may stall either way: waiting
    // longer would be a longer stall than the server's own request timeout.
    let slot = if upload {
        // Waiting for a clone slot must not hold a request slot: pushes, pages and the API need
        // those while clones queue (mf-u7x9). Put the request's slot back before returning.
        struct Paused<'a>(&'a Forge);
        impl Drop for Paused<'_> {
            fn drop(&mut self) {
                self.0.busy.fetch_add(1, Ordering::SeqCst);
            }
        }
        forge.busy.fetch_sub(1, Ordering::SeqCst);
        let paused = Paused(forge);
        let slot = forge.clones.acquire(crate::clone_gate::Side::Http, forge.upload_wait);
        drop(paused);
        match slot {
            Some(s) => Some(s),
            None => return Ok(clone_busy()),
        }
    } else {
        None
    };

    let hdr = |n: &str| req.header(n).map(str::to_string);
    let exe = std::env::current_exe().context("finding mf binary")?;
    // mf's own hooks are its push gate and CI trigger: they run whatever the
    // machine's git config says. A system config may turn hooks off (wicket's
    // agent image sets core.hooksPath=/dev/null), which would let any push
    // through unchecked, so this repo's hooks directory is named explicitly.
    let name = rest.split('/').next().unwrap_or_default();
    let hooks = forge.repo(name.strip_suffix(".git").unwrap_or(name))?.join("hooks");
    let mut cmd = Command::new("git");
    cmd.arg("http-backend")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GIT_PROJECT_ROOT", forge.root.repos_dir())
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", format!("/{rest}"))
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", req.method().as_str())
        .env("REMOTE_USER", &p.user)
        .env("REMOTE_ADDR", req.remote_addr().map(|a| a.ip().to_string()).unwrap_or_default())
        .env("MF_EXE", exe)
        .env("MF_ROOT", &forge.root.dir)
        // Its config may be outside the data root (--config): the update hook reads [lfs] there.
        .env("MF_CONFIG", &forge.root.config)
        .env("MF_USER", &p.user)
        .env("MF_ROLE", p.role.to_string())
        .env("MF_ACTOR", p.actor())
        .env("MF_ON_BEHALF_OF", p.on_behalf_of().unwrap_or_default())
        // The branches this token may push (mf-ufy.3), for the update hook; empty: any but main.
        .env("MF_PUSH", p.push.as_ref().map(|v| serde_json::to_string(v).unwrap()).unwrap_or_default())
        .env("MF_NO_MERGE", if p.no_merge { "1" } else { "" })
        .env("MF_CALLER", crate::caller::current().map(|c| c.principal).unwrap_or_default())
        .env("MF_CALLER_SESSION", crate::caller::current().and_then(|c| c.session).unwrap_or_default());
    // One list holds the hooks path, the memory settings and the prune expiry, and numbers them
    // itself: a wrong GIT_CONFIG_COUNT would drop the last entry or make git fail.
    let mut config: Vec<(&str, std::ffi::OsString)> = vec![("core.hooksPath", hooks.into())];
    config.extend(PACK_SETTINGS.map(|(k, v)| (k, v.into())));
    // A push's auto gc prunes by age too, by this machine's clock: it gets a date from a confirmed
    // time instead (clock.rs, mf-lal1). It outranks the repo's own gc.pruneExpire.
    let age = crate::maintenance::MaintenanceConfig::load(&forge.root).ok().flatten().map_or(crate::maintenance::GIT_PRUNE_AGE, |m| m.prune_age());
    if let Some(expiry) = crate::clock::auto_gc_expiry(&forge.root, age) {
        config.push(("gc.pruneExpire", expiry.into()));
    }
    cmd.env("GIT_CONFIG_COUNT", config.len().to_string());
    for (i, (k, v)) in config.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k).env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
    if let Some(v) = hdr("Content-Type") {
        cmd.env("CONTENT_TYPE", v);
    }
    if let Some(n) = req.body_length() {
        cmd.env("CONTENT_LENGTH", n.to_string());
    }
    if let Some(v) = hdr("Content-Encoding") {
        cmd.env("HTTP_CONTENT_ENCODING", v);
    }
    if let Some(v) = hdr("Git-Protocol") {
        cmd.env("GIT_PROTOCOL", v);
    }
    if upload {
        // Its own process group: git http-backend starts upload-pack, which starts pack-objects,
        // and a client that goes away or a failed git must not leave them running (mf-u7x9).
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    let mut child = cmd
        .stdin(Stdio::from(body))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting git http-backend")?;
    let mut out = BufReader::new(child.stdout.take().unwrap());

    // CGI response: headers, a blank line, then the body.
    let (code, headers) = match read_cgi_headers(&mut out) {
        Ok(v) => v,
        Err(e) => {
            if upload {
                kill_process_group(&mut child);
            }
            return Err(e);
        }
    };
    // A clone keeps its child and slot in the response body: when the body ends, or the client
    // goes away and the body is dropped, the process group is killed if still running and the
    // slot freed. A push's refs are set when its child ends: its repo's waiters look again
    // (mf-i3lj; the post-receive hook marks it dirty from its own process).
    if let Some(slot) = slot {
        let body: Box<dyn Read + Send> = Box::new(UploadBody { out, child, _slot: slot, eof: false });
        return Ok(Response::new(code, headers, body, None));
    }
    let pushed = rest.ends_with("/git-receive-pack").then(|| repo_seg.strip_suffix(".git").unwrap_or(repo_seg).to_string());
    std::thread::spawn(move || {
        let _ = child.wait();
        if let Some(r) = pushed {
            crate::changes::bump(&r);
        }
    });
    Ok(Response::new(code, headers, Box::new(out), None))
}

/// A server on a free port in this process, routing as `mf serve` does (for unit tests): its URL.
#[cfg(test)]
pub(crate) fn serve_here(forge: Forge) -> String {
    let forge = Arc::new(forge);
    let h: crate::http::Handler = Arc::new(move |req| dispatch(&forge, req));
    let t = crate::http::Timeouts { header: std::time::Duration::from_secs(30), io: std::time::Duration::from_secs(30), max_conns: 64, anon_per_ip: crate::http::ANON_PER_IP };
    format!("http://{}", crate::http::serve("127.0.0.1:0", None, t, h).unwrap().addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NewToken, Role, Root};
    use std::time::Duration;

    #[test]
    fn the_git_behind_a_push_sees_the_pack_settings_and_the_prune_expiry() {
        // mf-odon with mf-lal1: asked of a hook of the started receive-pack, not of our env.
        let f = crate::testfx::fx();
        let token = f.forge.root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let hooks = f.bare.join("hooks");
        std::fs::remove_dir_all(&hooks).unwrap();
        std::fs::create_dir(&hooks).unwrap();
        let seen = f.d.path().join("seen");
        let hook = hooks.join("post-update");
        std::fs::write(&hook, format!("#!/bin/sh\nfor k in pack.threads core.deltaBaseCacheLimit gc.pruneExpire; do echo \"$k=$(git config --get $k)\"; done > '{}'\n", seen.display())).unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let url = serve_here(Forge::new(f.forge.root.clone()));
        let work = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(work.path()).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "c"]);
        let auth = format!("http.extraHeader=Authorization: Bearer {token}");
        git(&["-c", &auth, "push", "-q", &format!("{url}/git/r.git"), "HEAD:refs/heads/agent/x"]);
        // The push's answer ends when receive-pack does, and post-update has run by then.
        let seen = std::fs::read_to_string(&seen).unwrap();
        assert_eq!(seen, "pack.threads=1\ncore.deltaBaseCacheLimit=16m\ngc.pruneExpire=never\n");
    }

    #[test]
    fn own_reviewer_option_must_be_a_boolean() {
        assert!(!own_reviewer_flag(&json!({})).unwrap());
        assert!(!own_reviewer_flag(&json!({"own_reviewer": null})).unwrap());
        assert!(!own_reviewer_flag(&json!({"own_reviewer": false})).unwrap());
        assert!(own_reviewer_flag(&json!({"own_reviewer": true})).unwrap());
        for bad in [json!("true"), json!(1), json!([]), json!({})] {
            assert!(matches!(own_reviewer_flag(&json!({"own_reviewer": bad})), Err(Error::BadRequest(_))));
        }
    }

    #[test]
    fn an_lfs_503_says_when_to_try_again() {
        let retry = |e| lfs_error(e).header_value("Retry-After");
        assert_eq!(retry(Error::Unavailable("cleaning up".into())), Some("30".into()));
        assert_eq!(retry(Error::NotFound("no".into())), None);
    }

    #[test]
    fn a_drain_names_the_runs_it_lets_through_as_repo_at_commit() {
        // mf-ivaz: `except`, one or a list; anything else is a bad request, not a drain.
        assert_eq!(drain_except(&json!({})).unwrap(), None);
        assert_eq!(drain_except(&json!({ "except": "microforge@abc" })).unwrap(), Some(vec![("microforge".into(), "abc".into())]));
        assert_eq!(drain_except(&json!({ "except": ["a@1", "b@2"] })).unwrap().map(|v| v.len()), Some(2));
        for bad in [json!({ "except": "abc" }), json!({ "except": "@abc" }), json!({ "except": [1] }), json!({ "except": 3 })] {
            assert!(matches!(drain_except(&bad), Err(Error::BadRequest(_))), "{bad}");
        }
    }

    #[test]
    fn a_drain_says_why_in_a_short_line_or_is_a_bad_request() {
        // mf-vkss: `mf ci drain --why "wicket deploy"`; the queue page shows it.
        assert_eq!(drain_why(&json!({})).unwrap(), None);
        assert_eq!(drain_why(&json!({ "why": null })).unwrap(), None);
        assert_eq!(drain_why(&json!({ "why": "wicket deploy" })).unwrap(), Some("wicket deploy"));
        for bad in [json!({ "why": 3 }), json!({ "why": "x".repeat(201) }), json!({ "why": "two\nlines" })] {
            assert!(matches!(drain_why(&bad), Err(Error::BadRequest(_))), "{bad}");
        }
    }

    #[test]
    fn an_lfs_batchs_hrefs_say_how_the_client_reached_mf() {
        // git-lfs's actions are absolute URLs: https where the client is on TLS (or an edge says
        // it terminated it), and the Host it asked for, never mf's listen address behind a proxy.
        assert_eq!(lfs_origin(false, "mf.local:8470"), "http://mf.local:8470");
        assert_eq!(lfs_origin(true, "home1.local"), "https://home1.local");
    }

    #[test]
    fn a_pages_session_reads_its_pages_and_an_lfs_objects_bytes_never_git() {
        // mf-1l2.4: the review page's download link is a GET of one LFS object, which the page's
        // session cookie opens as a read token does; git's own paths still need a token.
        let oid = "a".repeat(64);
        assert!(session_may_read(&format!("/git/r.git/info/lfs/objects/{oid}"), &Method::Get));
        assert!(session_may_read("/api/repos/r/diff", &Method::Get));
        assert!(session_may_read("/ui/review/r/b", &Method::Get));
        assert!(session_may_read("/api/repos/r/review/threads", &Method::Post), "the review page's comment (mf-mn8)");
        assert!(!session_may_read(&format!("/git/r.git/info/lfs/objects/{oid}"), &Method::Put), "never a write");
        assert!(!session_may_read(&format!("/git/r.git/info/lfs/objects/{oid}/verify"), &Method::Get), "only an object's bytes");
        assert!(!session_may_read("/git/r.git/info/lfs/objects/batch", &Method::Get), "not the batch's paths");
        assert!(!session_may_read("/git/r.git/info/lfs/objects/abc", &Method::Get), "only a sha256 oid");
        assert!(!session_may_read("/git/r.git/info/refs", &Method::Get), "never git");
        assert!(!session_may_read("/git/r.git/git-upload-pack", &Method::Post), "never git");
    }

    /// A token whose own flags reach every repo, with grants on `granted` only (mf-uhqv).
    fn granted_only(f: &crate::testfx::Fx, who: &str, granted: &str) -> Principal {
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        crate::grants::put(&c, &crate::grants::Grant { principal: who.into(), repo: granted.into(), role: crate::grants::GrantRole::Read, push: None, expires: None, created_by: "t".into(), created: String::new() }).unwrap();
        Principal { user: "alex".into(), role: Role::Agent, agent: Some(who.into()), repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false }
    }

    #[test]
    fn the_queue_needs_watch_and_drain_reads_follow_the_grants_not_the_tokens_repo_list() {
        // mf-uhqv: /api/merge-queue, /api/needs, /api/watch and GET /api/ci/drain looked at the
        // token's repo list, which is every repo for a token minted without one, whatever its
        // principal's grants say. A token with no grant on a repo sees nothing of it; one with the
        // grant still does.
        let f = crate::testfx::fx();
        let sha = f.commit("main", None, "uhqv");
        f.note(&sha, "pass", 1, "2026-12-23T10:00:00Z");
        let (without, with) = (granted_only(&f, "nogrant", "elsewhere"), granted_only(&f, "granted", "r"));
        let get = |p: &Principal, route: Route, q: &str| -> Value {
            serde_json::from_str(&api(&f.forge, p, "tok", route, &[], &Method::Get, q, &json!({})).unwrap().into_body_string()).unwrap()
        };
        let names = |v: &Value| -> Vec<String> { v.as_array().unwrap().iter().filter_map(|i| i["repo"].as_str().map(str::to_string)).collect() };
        // /api/merge-queue
        assert!(!names(&get(&without, Route::MergeQueue, "")).contains(&"r".to_string()));
        assert!(names(&get(&with, Route::MergeQueue, "")).contains(&"r".to_string()));
        // /api/needs
        let mains = |p: &Principal| names(&get(p, Route::Needs, "")["mains"]);
        assert!(mains(&without).is_empty(), "{:?}", mains(&without));
        assert_eq!(mains(&with), vec!["r".to_string()]);
        // /api/watch
        assert!(read_by_grants(&f.forge, &without, "r").is_err());
        assert!(read_by_grants(&f.forge, &with, "r").is_ok());
        // GET /api/ci/drain: running, waiting and held runs, and the count before the turn.
        let mut seen = json!({ "running": [{ "repo": "r", "sha": "a" }], "on_runners": [{ "repo": "r", "sha": "b" }], "waiting": [{ "repo": "r" }], "held": [{ "repo": "r" }], "turn": null, "before_turn": 0 });
        let mut other = seen.clone();
        only_readable_drain(&f.forge, &without, &mut seen);
        only_readable_drain(&f.forge, &with, &mut other);
        for k in ["running", "on_runners", "waiting", "held"] {
            assert!(seen[k].as_array().unwrap().is_empty(), "{k}: {seen}");
            assert_eq!(other[k].as_array().unwrap().len(), 1, "{k}: {other}");
        }
        // Jobs with no repo, and a repo-limited owner's view (mf-3z5b): the drain's owner sees all.
        let norepo = json!({ "waiting": [{ "repo": null, "job": "fetch" }, { "repo": "r" }], "turn": null });
        let (mut for_without, mut for_with, mut for_owner) = (norepo.clone(), norepo.clone(), norepo.clone());
        only_readable_drain(&f.forge, &without, &mut for_without);
        only_readable_drain(&f.forge, &with, &mut for_with);
        let mut limited_owner = f.owner.clone();
        limited_owner.repos = Some(vec!["elsewhere".into()]);
        only_readable_drain(&f.forge, &limited_owner, &mut for_owner);
        assert_eq!(for_without["waiting"].as_array().unwrap().len(), 0, "{for_without}");
        assert_eq!(for_with["waiting"].as_array().unwrap().len(), 1, "a repo-less job is the whole server's: {for_with}");
        assert_eq!(for_owner["waiting"].as_array().unwrap().len(), 2, "the drain's owner sees all: {for_owner}");
        // The warm bases' text and sizes name their repo and job: only those it reads.
        for (path, key) in [("/w", crate::ci_spawn::warm_key("r", "job", "/workspace/target", None, None)), ("/o", crate::ci_spawn::warm_key("elsewhere", "build", "/workspace/target", None, None))] {
            let rec = format!("microforge: warm: base {path}: 5242880 KiB\n");
            crate::ci_prune::record_base(&f.forge.root.dir, &[(path.to_string(), key)], &|_| false, &rec).unwrap();
        }
        let mut seen = json!({ "turn": null, "before_turn": 0 });
        only_readable_drain(&f.forge, &without, &mut seen);
        let (t, s) = (seen["warm_text"].as_str().unwrap().to_string(), seen["warm_sizes"].as_str().unwrap().to_string());
        assert!(t.contains("elsewhere/build") && !t.contains("/r/"), "{t}");
        assert!(s.contains("elsewhere") && !s.contains("/r/"), "{s}");
        let full = json!({ "turn": null, "before_turn": 0, "warm_text": "whole", "warm_sizes": "whole" });
        let mut all = full.clone();
        only_readable_drain(&f.forge, &with, &mut all);
        let (wt, ws) = (all["warm_text"].as_str().unwrap(), all["warm_sizes"].as_str().unwrap());
        assert!(wt.contains("/r/job") && !wt.contains("elsewhere") && ws.contains("/r/job") && !ws.contains("elsewhere"), "{all}");
        // The drain's owner reads every repo, whatever its own repo list: its view is the whole one.
        let mut all = full.clone();
        only_readable_drain(&f.forge, &limited_owner, &mut all);
        assert_eq!(all, full, "{all}");
        // The commits before a turn are counted over the repos it reads.
        let c = crate::store::open(&f.forge.root.dir).unwrap();
        let job = crate::hooks::Job { repo: "r".into(), git_ref: "refs/heads/main".into(), sha: sha.clone(), pushed_by: "alex".into(), on_behalf_of: None, scheduled: vec![], candidate: None };
        crate::hooks::spool_job(&f.forge.root.dir, &job).unwrap();
        let turn = crate::store::spool_waiting(&c).unwrap().len() as i64 + 100;
        let (mut a, mut b) = (json!({ "turn": turn, "before_turn": 1 }), json!({ "turn": turn, "before_turn": 1 }));
        only_readable_drain(&f.forge, &without, &mut a);
        only_readable_drain(&f.forge, &with, &mut b);
        assert_eq!((a["before_turn"].as_u64(), b["before_turn"].as_u64()), (Some(0), Some(1)), "{a} {b}");
    }

    #[test]
    fn a_ci_log_stream_is_read_by_the_grants_not_the_tokens_repo_list() {
        // mf-3z5b: the stream's own route checked the token's flags, which reach every repo for a
        // token minted without a list, whatever its principal's grants say.
        use std::io::{Read, Write};
        let f = crate::testfx::fx();
        let root = f.forge.root.clone();
        let tok = |agent: &str, granted: &str| {
            let secret = root.add_token("alex", crate::config::Role::Agent, &crate::config::NewToken { agent: Some(agent.into()), ..Default::default() }).unwrap();
            let c = crate::store::open(&root.dir).unwrap();
            c.execute("DELETE FROM grants WHERE principal = ?1", [agent]).unwrap();
            crate::grants::put(&c, &crate::grants::Grant { principal: agent.into(), repo: granted.into(), role: crate::grants::GrantRole::Read, push: None, expires: None, created_by: "t".into(), created: String::new() }).unwrap();
            secret
        };
        let (nogrant, granted) = (tok("nogrant", "elsewhere"), tok("granted", "r"));
        let url = serve_here(Forge::new(root));
        let addr = url.trim_start_matches("http://").to_string();
        let get = |secret: &str, path: &str| {
            let mut s = std::net::TcpStream::connect(&addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {secret}\r\nConnection: close\r\n\r\n").unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out.split_whitespace().nth(1).and_then(|c| c.parse::<u16>().ok()).unwrap_or(0)
        };
        let stream = "/api/repos/r/ci/log/1/stream?job=j&sha=abc";
        assert_eq!(get(&nogrant, stream), 403, "no grant on r: refused");
        assert_ne!(get(&granted, stream), 403, "a grant on r passes the check");
        assert_eq!(get(&nogrant, "/api/queue?repo=r"), 403, "the queue's repo filter reads by grants too");
        // mf-uaa4.1: a repo's connection to GitHub is for its readers alone.
        assert_eq!(get(&nogrant, "/api/repos/r/ci/github"), 403, "no grant on r: no GitHub facts");
        assert_eq!(get(&granted, "/api/repos/r/ci/github"), 200);
        assert_eq!(get(&granted, "/api/queue?repo=r"), 200);
        // /api/watch, through its route (mf-uhqv review): refused without a grant; with one the
        // event stream opens (only its status line is read: it stays open).
        assert_eq!(get(&nogrant, "/api/watch?repo=r"), 403, "no grant on r: no watch");
        let mut s = std::net::TcpStream::connect(&addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        write!(s, "GET /api/watch?repo=r HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {granted}\r\n\r\n").unwrap();
        let mut head = [0u8; 64];
        s.read_exact(&mut head).unwrap();
        assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"), "{}", String::from_utf8_lossy(&head));
    }

    #[test]
    fn the_drains_waiting_list_says_a_refusal_by_its_cause_with_local_named() {
        // mf-8h24: waiting[].refused was wicket's run_finished JSON as it came, which the queue page
        // cut at 80 characters: never the cause. It is the cause in words now, "local" by its
        // name; refused_raw keeps wicket's text for the API.
        let f = crate::testfx::fx();
        let gw = "http://drain-words-test.invalid/mcp";
        std::fs::write(
            &f.forge.root.config,
            format!("[ci]\nsandbox = \"spawn\"\njobs = 1\ntimeout_s = 60\nmemory = \"2g\"\ncpus = 1\n[ci.env]\nPATH = \"/usr/bin:/bin\"\nHOME = \"/tmp\"\n[ci.spawn]\ngateway = \"{gw}\"\nfeed_port = 8471\nstart_timeout_s = 60\nlocal_node = \"home1\"\n"),
        )
        .unwrap();
        let line = crate::ci_line::line_for(gw);
        let id = line.join(1, 1, "4g/4".into(), std::time::Instant::now(), None, Some(("r-8h24".into(), 8231, "tests/clippy".into())));
        let raw = r#"{"message_id":"m-1","kind":"run_finished","from":{"agent":"mf-ci-tests-clippy","run":"run_01x"},"body":{"status":"failed","cause":"its box didn't start: node local could not start the box: node local: no room on this node for the box: CPU: it asks for 4.0 vCPU, and 2.2 of the node's 16.0 are free","node":"local","refused_for_room":true}}"#;
        // The job's thread answers every turn it is offered, as a real one waiting for room does
        // (mf-6uk1): the line offers a waiting job again every OFFER_EVERY, and a turn left
        // unanswered for ANSWER_WITHIN became "its job thread didn't answer its turn" in place of
        // the refusal, whenever the drain's answer came later than that (CI run 8406).
        // Stops the answering thread and leaves the line when the test ends, a failed one too.
        struct Answering(Arc<std::sync::atomic::AtomicBool>, Option<std::thread::JoinHandle<()>>, Arc<crate::ci_line::Line>, u64);
        impl Drop for Answering {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(t) = self.1.take() {
                    let _ = t.join();
                }
                self.2.leave(self.3);
            }
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _answering = {
            let (l, halt) = (line.clone(), stop.clone());
            let t = std::thread::spawn(move || {
                while !halt.load(std::sync::atomic::Ordering::SeqCst) {
                    if l.wait_turn(id, std::time::Duration::from_millis(50)) {
                        l.answer(id, crate::ci_line::Answer::Refused(crate::ci_line::Refusal::NoRoom, raw.into()));
                    }
                }
            });
            Answering(stop, Some(t), line.clone(), id)
        };
        // The walk notes the refusal on the job once its offer returns: the drain is read once it
        // has. A walk whose turn went unanswered for ANSWER_WITHIN (this thread starved on a loaded
        // box) notes "didn't answer" instead, until the next answered walk: only the refusal itself
        // ends the wait, so a slow box delays the test and never fails it (mf-6uk1 review).
        let expected = "home1: no room for the box: CPU: it asks for 4.0 vCPU, and 2.2 of the node's 16.0 are free";
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let w = loop {
            let v = drain_view(&f.forge, false, vec![]).unwrap();
            let w = v["waiting"].as_array().unwrap().iter().find(|w| w["repo"] == "r-8h24").cloned().unwrap_or_else(|| panic!("{v}"));
            if w["refused"] == expected {
                break w;
            }
            assert!(std::time::Instant::now() < deadline, "the refusal never reached the drain's list: {w}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!(w["refused"], expected, "{w}");
        assert_eq!(w["needs"], "needs 4 CPUs, 4 GB", "{w}");
        assert_eq!(w["refused_raw"], raw, "{w}");
    }

    #[test]
    fn the_drain_carries_the_warm_base_warning_for_the_queue_page() {
        // mf-sa6t: /api/ci/drain (the queue page's source) says a base is over 4 GiB.
        let f = crate::testfx::fx();
        assert_eq!(drain_view(&f.forge, false, vec![]).unwrap()["warm_text"], "");
        crate::ci_prune::record_base(&f.forge.root.dir, &[("/workspace/target".to_string(), "r/key".to_string())], &|_| false, "microforge: warm: base /workspace/target: 5242880 KiB\n").unwrap();
        let v = drain_view(&f.forge, false, vec![]).unwrap();
        assert!(v["warm_text"].as_str().unwrap().contains("5.0 GiB: ~"), "{v}");
    }

    #[test]
    fn the_drains_answer_reads_each_repos_notes_once_not_a_git_process_per_run() {
        // mf-jvr, 2026-12-12: /api/ci/drain took 0.9-4 s because it ran `git notes show` for every
        // running run (229 ms for 40 of them on a fixture), and the queue page and every deploy
        // wait on its answer. One read of the repo's notes now serves every run.
        let f = crate::testfx::fx();
        let mut running = vec![];
        for i in 0..80 {
            let b = format!("agent/mf-jvr-{i:02}");
            let sha = f.commit_file(&b, Some("main"), &format!("f{i}"), "x");
            f.note_on(&sha, &format!("refs/heads/{b}"), "running", 1, "2026-12-12T00:00:00Z");
            running.push(("r".to_string(), sha));
        }
        // Counted, not timed: a time limit failed on loaded CI boxes twice (193 ms against 150, run
        // 3803; 5x for 80 runs against 8, run 3814). One read of the repo's notes serves every run.
        let before = crate::git::NOTES_READS.with(|n| n.get());
        let v = drain_view(&f.forge, false, running.clone()).unwrap();
        let reads = crate::git::NOTES_READS.with(|n| n.get()) - before;
        // The answer is the same: every run is still going, none is a runner-only one.
        assert_eq!(v["running"].as_array().unwrap().len(), 80, "{v}");
        assert!(v["on_runners"].as_array().unwrap().is_empty(), "{v}");
        assert_eq!(reads, 1, "80 running runs of one repo read its notes {reads} times");
    }

    fn http_get(addr: std::net::SocketAddr, path: &str) -> (u16, String) {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        // Only a guard against hanging: a loaded CI box answered in 2.6 s (mf-z4j6).
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        let code = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        let body = out.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
        (code, body)
    }

    #[test]
    fn a_token_that_cannot_be_checked_is_a_503_not_an_unknown_one() {
        let f = crate::testfx::fx();
        let tok = f.forge.root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let srv = serve_for_test(f.forge.clone());
        let code = |path: &str, auth: &str| match ureq::get(&format!("http://{}{path}", srv.addr)).set("Authorization", auth).call() {
            Ok(r) => r.status(),
            Err(ureq::Error::Status(c, _)) => c,
            Err(e) => panic!("{e}"),
        };
        let (good, jwt) = (format!("Bearer {tok}"), "Bearer e30.e30.e30");
        assert_eq!((code("/api/repos", &good), code("/api/repos", jwt)), (200, 401));
        crate::store::open(&f.forge.root.dir).unwrap().execute_batch("ALTER TABLE tokens RENAME TO aside; CREATE TABLE tokens (x)").unwrap();
        for path in ["/api/repos", "/git/r.git/info/refs?service=git-upload-pack"] {
            assert_eq!((code(path, &good), code(path, jwt)), (503, 503), "{path}");
        }
        assert_eq!(http_get(srv.addr, "/api/repos").0, 401, "no token at all is still that");
    }

    fn serve_for_test(forge: Arc<Forge>) -> crate::http::Server {
        serve_for_test_io(forge, Duration::from_secs(5))
    }

    fn serve_for_test_io(forge: Arc<Forge>, io: Duration) -> crate::http::Server {
        let f = forge.clone();
        crate::http::serve(
            "127.0.0.1:0",
            None,
            crate::http::Timeouts { header: Duration::from_secs(5), io, max_conns: 16, anon_per_ip: crate::http::ANON_PER_IP },
            Arc::new(move |req| dispatch(&f, req)),
        )
        .unwrap()
    }

    #[test]
    fn healthz_goes_through_the_requests_slots_and_is_unhealthy_when_they_are_full() {
        // mf-78k: /healthz used to bypass dispatch, so it said ok while every request was 503.
        use std::io::Write;
        let f = crate::testfx::fx();
        let mut forge = Arc::into_inner(f.forge).unwrap();
        forge.limits.max_requests = 1;
        let forge = Arc::new(forge);
        let srv = serve_for_test(forge.clone());
        assert_eq!(http_get(srv.addr, "/healthz"), (200, "ok\n".into()), "healthy when a slot is free");
        // The answer is sent before the slot is given back: without waiting, that request's slot
        // would pass for the slow one's below, and the slow one be refused for it.
        let busy_becomes = |n: usize, what: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while forge.busy.load(Ordering::SeqCst) != n {
                assert!(std::time::Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        busy_becomes(0, "the first request gave its slot back");
        // One request holding the only slot (waiting for its body).
        // (An authenticated request: an anonymous body is read before it takes a slot, mf-ooya.)
        let tok = forge.root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let mut slow = std::net::TcpStream::connect(srv.addr).unwrap();
        write!(slow, "POST /api/repos HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {tok}\r\nContent-Length: 100\r\n\r\n").unwrap();
        slow.flush().unwrap();
        busy_becomes(1, "the slow request took a slot");
        let (code, body) = http_get(srv.addr, "/healthz");
        assert_eq!(code, 503, "healthz sees the server is full: {body}");
        assert!(body.contains("mf is busy"), "{body}");
        assert_eq!(http_get(srv.addr, "/livez"), (200, "ok\n".into()), "liveness answers outside the request slots");
        drop(slow);
    }

    /// A server whose handler counts the requests that reached dispatch, with `body_total` as the
    /// anonymous body deadline and `max_requests` slots.
    ///
    /// Its mf.db is set up first, as a running server's is: the fixture never opens it, and the
    /// first open in a process creates it and its schema, which took 2.6 s on a loaded CI box and is
    /// what made /healthz late in merge-queue batch 8637 (mf-z4j6). The TempDir is returned to
    /// keep the fixture's files.
    fn serve_counting(body_total: Duration, max_requests: usize) -> (tempfile::TempDir, Arc<Forge>, crate::http::Server, Arc<std::sync::atomic::AtomicUsize>) {
        let f = crate::testfx::fx();
        let dir = f.d;
        let mut forge = Arc::into_inner(f.forge).unwrap();
        forge.limits.max_requests = max_requests;
        forge.root.users().unwrap();
        let forge = Arc::new(forge);
        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (fc, n) = (forge.clone(), entered.clone());
        let srv = crate::http::serve(
            "127.0.0.1:0",
            None,
            crate::http::Timeouts { header: Duration::from_secs(30), io: Duration::from_secs(120), max_conns: 64, anon_per_ip: crate::http::ANON_PER_IP },
            Arc::new(move |req| {
                n.fetch_add(1, Ordering::SeqCst);
                dispatch_within(&fc, req, body_total)
            }),
        )
        .unwrap();
        (dir, forge, srv, entered)
    }

    /// Opens a connection that promises a 100-byte body for an anonymous route and sends one byte.
    fn slow_body(addr: std::net::SocketAddr) -> std::net::TcpStream {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        write!(s, "POST /api/signin/finish HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n{{").unwrap();
        s.flush().unwrap();
        s
    }

    /// Waits until `n` requests have reached dispatch. Ordered by that event, not by a sleep: on a
    /// loaded box the requests may take seconds to get there (mf-z4j6).
    fn await_entered(entered: &std::sync::atomic::AtomicUsize, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while entered.load(Ordering::SeqCst) < n {
            assert!(std::time::Instant::now() < deadline, "only {} of {n} requests reached dispatch", entered.load(Ordering::SeqCst));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn slow_anonymous_bodies_never_hold_the_request_slots() {
        use std::io::{Read, Write};
        // mf-z4j6: this asserted that /healthz answered within 1 s of the slow senders, a wall-clock
        // deadline that failed on a loaded CI box (2.6 s, merge-queue batch 8637): the time was
        // /healthz creating mf.db, its first open in the process, not the slow senders. What the
        // test means is that a legitimate request is served while more slow bodies than there are
        // slots are all pending: so it is ordered by events, under a body deadline far past any
        // load delay, and asserts no time.
        let (_dir, forge, srv, entered) = serve_counting(Duration::from_secs(600), 4);
        // More slow senders than there are slots: each promises a body and trickles nothing useful.
        let slow: Vec<std::net::TcpStream> = (0..12).map(|_| slow_body(srv.addr)).collect();
        await_entered(&entered, 12);
        assert_eq!(forge.busy.load(Ordering::SeqCst), 0, "a slow body holds a request slot");
        // Had they taken slots, 12 would fill the 4 and this would be 503 at once (healthz is a request
        // like any other, mf-78k), however long it took to answer.
        let (code, body) = http_get(srv.addr, "/healthz");
        assert_eq!(code, 200, "a request is served while they dribble: {body}");
        // ...and they were all still pending when it was: none had an answer.
        for s in &slow {
            s.set_nonblocking(true).unwrap();
            let mut buf = [0u8; 1];
            let r = (&*s).read(&mut buf);
            assert!(matches!(&r, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "a slow request was answered before healthz: {r:?}");
        }
        assert_eq!(forge.busy.load(Ordering::SeqCst), 0, "a slow body holds a request slot");
        // A body that arrives in time is still handled.
        let mut ok = std::net::TcpStream::connect(srv.addr).unwrap();
        write!(ok, "POST /api/signin/finish HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
        let mut out = String::new();
        ok.read_to_string(&mut out).unwrap();
        assert!(!out.starts_with("HTTP/1.1 408") && out.starts_with("HTTP/1.1 "), "{out}");
        drop(slow);
    }

    #[test]
    fn an_anonymous_body_that_never_finishes_is_refused_at_the_total_deadline() {
        use std::io::Read;
        // One that never finishes its body is refused once the total deadline passes. Only that it
        // is refused is asserted, not how soon (mf-z4j6).
        let (_dir, _forge, srv, entered) = serve_counting(Duration::from_millis(200), 4);
        let mut slow = slow_body(srv.addr);
        await_entered(&entered, 1);
        let mut buf = [0u8; 64];
        slow.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let n = slow.read(&mut buf).unwrap();
        let out = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(out.starts_with("HTTP/1.1 408"), "{out}");
    }

    #[test]
    fn many_slow_anonymous_clients_of_one_address_cannot_fill_every_connection() {
        use std::io::{Read, Write};
        let f = crate::testfx::fx();
        let forge = f.forge;
        let max_conns = 16 + 8;
        let f2 = forge.clone();
        let srv = crate::http::serve(
            "127.0.0.1:0",
            None,
            crate::http::Timeouts { header: Duration::from_secs(60), io: Duration::from_secs(60), max_conns, anon_per_ip: 16 },
            Arc::new(move |req| dispatch(&f2, req)),
        )
        .unwrap();
        // From one address, far more clients than max_conns connect and send nothing.
        let slow: Vec<std::net::TcpStream> = (0..max_conns * 3).map(|_| std::net::TcpStream::connect(srv.addr).unwrap()).collect();
        // Another address still connects and is served at once.
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.bind("127.0.0.2:0".parse().unwrap()).expect("bind 127.0.0.2");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let std_s = rt.block_on(async { sock.connect(srv.addr).await.unwrap().into_std().unwrap() });
        let mut other = std_s;
        other.set_nonblocking(false).unwrap();
        other.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        write!(other, "GET /livez HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        other.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        // The ones past the address's cap were closed at once; the rest are closed at the header deadline.
        // Closure is waited for as an event (EOF or reset) under a limit far past any load delay, not
        // judged after a fixed pause: on a loaded box the server may take seconds to get to them
        // (mf-qnur). The header deadline (60 s) is far past any load delay, so it cannot be what closed them: the
        // address's 16 under the cap are checked still open once all the others have been closed.
        let closed = |mut c: std::net::TcpStream, wait: Duration| {
            c.set_read_timeout(Some(wait)).unwrap();
            let mut b = [0u8; 8];
            loop {
                match c.read(&mut b) {
                    Ok(0) => return true,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return true,
                    Err(_) => return false,
                }
            }
        };
        let mut slow = slow;
        let past_cap = slow.split_off(16);
        let n_closed = past_cap.into_iter().filter(|c| closed(c.try_clone().unwrap(), Duration::from_secs(120))).count();
        assert_eq!(n_closed, max_conns * 3 - 16, "connections past the cap are closed");
        // The 16 under the cap are held open (nothing to read yet), not closed early.
        for c in &slow {
            let mut c = c.try_clone().unwrap();
            c.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
            let mut b = [0u8; 8];
            let r = c.read(&mut b);
            assert!(matches!(&r, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut), "a connection under the cap is held open: {r:?}");
        }
        assert_eq!(slow.len(), 16);
        // Closing them ends the test; their closure at the header deadline is not what is tested here.
        drop(slow);
    }

    #[test]
    fn healthz_is_unhealthy_when_the_store_cannot_be_read() {
        // mf-78k: the health answer also reads mf.db, so a broken store is not reported healthy.
        let f = crate::testfx::fx();
        let db = f.forge.root.dir.join(crate::store::FILE);
        let _ = std::fs::remove_file(&db);
        std::fs::create_dir(&db).unwrap();
        let srv = serve_for_test(f.forge);
        let (code, body) = http_get(srv.addr, "/healthz");
        assert_eq!(code, 503, "an unreadable store is unhealthy: {body}");
        assert!(body.contains("mf is unhealthy"), "{body}");
    }

    #[test]
    fn the_signed_cli_choice_skips_a_version_whose_claims_do_not_match() {
        use ring::signature::KeyPair;
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        let forge = Forge::new(root);
        let owner = Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "microforge").unwrap();
        let key = crate::release::keygen(&d.path().join("k.pem")).unwrap();
        let raw = key.public_key().as_ref().to_vec();
        let bytes = b"#!/bin/sh\necho mf\n";
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes));
        let upload = |version: &str, repo: &str, git_ref: &str, environment: &str, commit: &str| {
            let p = crate::release::Provenance { repo, commit, git_ref, workflow: ".mf/workflows/build.yml", run_id: 1, run_attempt: 1, environment };
            let sig = crate::release::sign(&key, "mf", &sha, &p, 1_800_000_000);
            let mut body = bytes.as_slice();
            forge.package_upload(&owner, "microforge", "mf-main", version, "mf", &mut body).unwrap();
            let mut body = sig.as_bytes();
            forge.package_upload(&owner, "microforge", "mf-main", version, "mf.sig", &mut body).unwrap();
        };
        let good = "0".repeat(40);
        upload(&good, "microforge", "refs/heads/main", "mf-ci", &good);
        let new_versions = ["1".repeat(40), "2".repeat(40), "3".repeat(40), "4".repeat(40)];
        upload(&new_versions[0], "wicket", "refs/heads/main", "mf-ci", &new_versions[0]);
        upload(&new_versions[1], "microforge", "refs/heads/other", "mf-ci", &new_versions[1]);
        upload(&new_versions[2], "microforge", "refs/heads/main", "other-ci", &new_versions[2]);
        upload(&new_versions[3], "microforge", "refs/heads/main", "mf-ci", &"9".repeat(40));
        let chosen = signed_cli(&forge, &raw, "mf-ci").unwrap().expect("the matching older version is chosen");
        assert_eq!(chosen.version, good, "newer versions with another repo, ref, environment or commit are skipped");
    }

    #[test]
    fn decodes_query() {
        assert_eq!(query_param("ref=agent%2Fmf-1-x&a=b", "ref").as_deref(), Some("agent/mf-1-x"));
        assert_eq!(query_param("ref=agent/x", "ref").as_deref(), Some("agent/x"));
        assert_eq!(query_param("x=1", "ref"), None);
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn a_reader_token_is_refused_every_write_route() {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path());
        root.ensure().unwrap();
        // A token kept as role = "reader" (older users.toml, or --role reader) is read-only (mf-gah.1).
        let reader = root.add_token("nodes", Role::Reader, &NewToken::default()).unwrap();
        let forge = Forge::new(root);
        let owner = Principal { user: "alex".into(), role: Role::Owner, agent: None, repos: None, read_repos: None, expires: None, read_only: false, push: None, no_merge: false };
        forge.repo_create(&owner, "w").unwrap();
        let url = serve_here(forge);
        let call = |method: &str, path: &str| -> u16 {
            let r = ureq::request(method, &format!("{url}{path}")).set("Authorization", &format!("Bearer {reader}")).set("content-type", "application/json").send_string("{}");
            match r {
                Ok(r) => r.status(),
                Err(ureq::Error::Status(code, _)) => code,
                Err(e) => panic!("{method} {path}: {e}"),
            }
        };
        assert_eq!(call("GET", "/api/queue?repo=w"), 200);
        for (m, p) in [
            ("POST", "/api/repos"),
            ("POST", "/api/repos/import"),
            ("POST", "/api/repos/w/approve"),
            ("POST", "/api/repos/w/ci/run"),
            ("POST", "/api/repos/w/merge"),
            ("POST", "/api/repos/w/merge-queue"),
            ("POST", "/api/repos/w/request"),
            ("POST", "/api/repos/w/review"),
            ("POST", "/api/repos/w/tags"),
            ("POST", "/api/tokens"),
            ("POST", "/api/ci/drain"),
            ("DELETE", "/api/tokens/0123456789ab"),
            ("DELETE", "/api/repos/w/packages/p/v1"),
            ("PUT", "/api/repos/w/packages/p/v1/f.tar.gz"),
            ("POST", "/git/w.git/git-receive-pack"),
            ("GET", "/git/w.git/info/refs?service=git-receive-pack"),
        ] {
            assert_eq!(call(m, p), 403, "{m} {p}");
        }
        // Reads still work.
        assert_eq!(call("GET", "/api/whoami"), 200);
    }

    #[test]
    fn a_verdict_naming_its_commit_is_recorded_only_while_the_branch_is_there() {
        use crate::config::{NewToken, Role};
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), ".mf/config.toml", "reviewers = [\"rev1\"]\n");
        let read = f.commit("agent/x", Some("main"), "read.txt");
        let head = f.commit("agent/x", None, "pushed-since.txt");
        let rev = f.forge.root.add_token("alex", Role::Agent, &NewToken { agent: Some("rev1".into()), ..Default::default() }).unwrap();
        let url = serve_here(Forge::new(f.forge.root.clone()));
        let post = |path: &str, body: Value| match ureq::post(&format!("{url}/api/repos/r/{path}")).set("Authorization", &format!("Bearer {rev}")).send_json(body) {
            Ok(r) => (r.status(), r.into_json::<Value>().unwrap()),
            Err(ureq::Error::Status(c, r)) => (c, r.into_json::<Value>().unwrap()),
            Err(e) => panic!("{e}"),
        };
        let verdict = |commit: Value| post("review", json!({ "ref": "agent/x", "verdict": "approve", "commit": commit }));
        let when_green = || crate::store::open(&f.forge.root.dir).unwrap().query_row("SELECT count(*) FROM when_green", [], |r| r.get::<_, i64>(0)).unwrap_or(0); // no table until the first request
        let (code, said) = verdict(json!(read));
        assert_eq!((code, &said["sha"], &said["expected"]), (409, &json!(head), &json!(read)), "{said}");
        assert_eq!(post("approve", json!({ "ref": "agent/x", "commit": read })).0, 409);
        // Named in the query it guards the same, and it can't disagree with the body.
        for route in ["approve", "review"] {
            let asked = format!("{route}?ref=agent/x&verdict=approve&commit={read}");
            assert_eq!(post(&asked, json!({})).0, 409, "{route}");
            assert_eq!(post(&asked, json!({ "commit": head })).0, 400, "{route}");
        }
        // A guard mf can't use is never taken for none.
        for bad in [json!(""), json!(&head[..12]), json!(7), json!(head.to_uppercase())] {
            assert_eq!(verdict(bad.clone()).0, 400, "{bad}");
        }
        assert!(f.forge.reviews(&f.bare, &read).unwrap().is_empty() && f.forge.reviews(&f.bare, &head).unwrap().is_empty());
        assert_eq!(when_green(), 0);
        let (code, said) = verdict(json!(head));
        assert_eq!((code, &said["sha"]), (200, &json!(head)), "{said}");
        assert_eq!((f.forge.reviews(&f.bare, &head).unwrap().len(), when_green()), (1, 1));
    }

    #[test]
    fn a_developer_token_answers_threads_but_never_settles_them_over_http() {
        use crate::config::{NewToken, Role};
        let f = crate::testfx::fx();
        let root = f.forge.root.clone();
        let owner = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let dev = root
            .add_token("alex", Role::Agent, &NewToken { agent: Some("dev1".into()), repos: Some(vec!["r".into()]), push: Some(vec!["agent/*".into()]), no_merge: true, ..Default::default() })
            .unwrap();
        let rev = root
            .add_token("alex", Role::Agent, &NewToken { agent: Some("rev1".into()), repos: Some(vec!["r".into()]), push: Some(vec!["agent/*".into()]), ..Default::default() })
            .unwrap();
        let alex_person = root.add_token("alex", Role::Agent, &NewToken { repos: Some(vec!["r".into()]), ..Default::default() }).unwrap();
        let person = root.add_token("carol", Role::Agent, &NewToken { repos: Some(vec!["r".into()]), ..Default::default() }).unwrap();
        let reader = root.add_token("alex", Role::Reader, &NewToken { repos: Some(vec!["r".into()]), ..Default::default() }).unwrap();
        let url = serve_here(Forge::new(root));
        for (branch, file) in [("agent/dev", "dev.txt"), ("agent/rev", "rev.txt"), ("agent/owner", "owner.txt"), ("agent/person", "person.txt"), ("agent/reader", "reader.txt")] {
            f.commit(branch, Some("main"), file);
        }
        let post_to = |token: &str, path: &str, body: &Value| -> (u16, String) {
            let r = ureq::post(&format!("{url}{path}")).set("Authorization", &format!("Bearer {token}")).set("content-type", "application/json").send_string(&body.to_string());
            match r {
                Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
                Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
                Err(e) => panic!("POST {path}: {e}"),
            }
        };
        let act = |token: &str, branch: &str, act: &str, thread: &str| -> (u16, String) {
            let mut body = json!({ "ref": branch, "act": act });
            if act == "open" {
                body["body"] = json!("a point");
            } else {
                body["thread"] = json!(thread);
                if matches!(act, "reply" | "dismiss") {
                    body["body"] = json!("something to say");
                }
            }
            post_to(token, "/api/repos/r/review/threads", &body)
        };
        let open = |token: &str, branch: &str| -> String {
            let (code, body) = act(token, branch, "open", "");
            assert_eq!(code, 200, "open by {branch}: {body}");
            let v: Value = serde_json::from_str(&body).unwrap();
            v["thread"]["id"].as_str().unwrap().to_string()
        };
        let code_of = |o: &(u16, String)| o.0;
        let says = |o: &(u16, String), needle: &str| assert!(o.1.contains(needle), "expected {needle:?} in: {}", o.1);

        // The developer opens, replies and marks addressed: on its own thread and on a reviewer's.
        let t = open(&dev, "agent/dev");
        assert_eq!(code_of(&act(&dev, "agent/dev", "reply", &t)), 200);
        assert_eq!(code_of(&act(&dev, "agent/dev", "addressed", &t)), 200);
        // It may not settle any thread, even one it opened; the refusal names the new list.
        for verb in ["resolve", "dismiss", "reopen"] {
            let o = act(&dev, "agent/dev", verb, &t);
            assert_eq!(o.0, 403, "{verb}: {}", o.1);
            says(&o, "may open, reply to or mark a review thread addressed");
        }
        // Another agent of the same person may not settle the developer's thread.
        let o = act(&rev, "agent/dev", "resolve", &t);
        assert_ne!(o.0, 200, "{}", o.1);
        says(&o, "only they or an owner resolve it");
        // Another person may not settle it either.
        let o = act(&person, "agent/dev", "resolve", &t);
        assert_ne!(o.0, 200, "{}", o.1);
        says(&o, "only they or an owner resolve it");
        // The opener's person's own token still may settle it.
        assert_eq!(code_of(&act(&alex_person, "agent/dev", "resolve", &t)), 200);
        assert_eq!(code_of(&act(&alex_person, "agent/dev", "reopen", &t)), 200);
        assert_eq!(code_of(&act(&alex_person, "agent/dev", "dismiss", &t)), 200);

        // Every act with a reviewer agent (maintain, not --no-merge); the developer's reply and
        // addressed work on the reviewer's thread too.
        let t = open(&rev, "agent/rev");
        assert_eq!(code_of(&act(&dev, "agent/rev", "reply", &t)), 200);
        assert_eq!(code_of(&act(&dev, "agent/rev", "addressed", &t)), 200);
        assert_eq!(code_of(&act(&rev, "agent/rev", "reply", &t)), 200);
        assert_eq!(code_of(&act(&rev, "agent/rev", "resolve", &t)), 200);
        assert_eq!(code_of(&act(&rev, "agent/rev", "reopen", &t)), 200);
        assert_eq!(code_of(&act(&rev, "agent/rev", "dismiss", &t)), 200);

        // Every act with the owner's own (person) token.
        let t = open(&owner, "agent/owner");
        assert_eq!(code_of(&act(&owner, "agent/owner", "reply", &t)), 200);
        assert_eq!(code_of(&act(&owner, "agent/owner", "addressed", &t)), 200);
        assert_eq!(code_of(&act(&owner, "agent/owner", "resolve", &t)), 200);
        assert_eq!(code_of(&act(&owner, "agent/owner", "reopen", &t)), 200);
        assert_eq!(code_of(&act(&owner, "agent/owner", "dismiss", &t)), 200);

        // Every act with another person's own token (not an owner).
        let t = open(&person, "agent/person");
        assert_eq!(code_of(&act(&person, "agent/person", "reply", &t)), 200);
        assert_eq!(code_of(&act(&person, "agent/person", "addressed", &t)), 200);
        assert_eq!(code_of(&act(&person, "agent/person", "resolve", &t)), 200);
        assert_eq!(code_of(&act(&person, "agent/person", "reopen", &t)), 200);
        assert_eq!(code_of(&act(&person, "agent/person", "dismiss", &t)), 200);

        // Every act with a read-only token is refused before the handler.
        let t = open(&owner, "agent/reader");
        for verb in ["open", "reply", "addressed", "resolve", "dismiss", "reopen"] {
            let o = act(&reader, "agent/reader", verb, &t);
            assert_eq!(o.0, 403, "{verb}: {}", o.1);
            says(&o, "read-only");
        }

        // The token's other refusals name the new list.
        let o = post_to(&dev, "/api/repos/r/merge", &json!({ "ref": "agent/dev" }));
        assert_eq!(o.0, 403, "{}", o.1);
        says(&o, "--no-merge");
        says(&o, "review threads");
        says(&o, "owns its own branch's queue failure");
    }

    #[test]
    fn unqueue_requires_queue_authority_and_a_reason_over_http() {
        use crate::config::{NewToken, Role};
        let f = crate::testfx::fx();
        let root = f.forge.root.clone();
        let dev = root.add_token("alex", Role::Agent, &NewToken { agent: Some("dev1".into()), repos: Some(vec!["r".into()]), no_merge: true, ..Default::default() }).unwrap();
        let reviewer = root.add_token("alex", Role::Agent, &NewToken { agent: Some("rev1".into()), repos: Some(vec!["r".into()]), ..Default::default() }).unwrap();
        f.commit("agent/a", Some("main"), "a.txt");
        crate::merge_queue::add(&f.forge, &f.owner, "r", &["agent/a".into()], true).unwrap();
        let url = serve_here(Forge::new(root));
        let request = |token: &str, why: &str| {
            match ureq::post(&format!("{url}/api/repos/r/merge-queue/unqueue"))
                .set("Authorization", &format!("Bearer {token}"))
                .send_json(json!({ "ref": "agent/a", "why": why }))
            {
                Ok(r) | Err(ureq::Error::Status(_, r)) => (r.status(), r.into_string().unwrap()),
                Err(e) => panic!("unqueue request: {e}"),
            }
        };
        assert_eq!(request(&dev, "not yet").0, 403);
        assert_eq!(request(&reviewer, "  ").0, 400);
        let (status, body) = request(&reviewer, "not yet");
        assert_eq!(status, 200, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["by"], "rev1");
        assert_eq!(body["removed_entry"], true);
        assert_eq!(request(&reviewer, "again").0, 409);
    }

    #[test]
    fn a_developer_token_may_own_only_its_own_branchs_queue_failure_over_http() {
        use crate::config::{NewToken, Role};
        let f = crate::testfx::fx();
        let root = f.forge.root.clone();
        let owner_tok = root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let dev = root
            .add_token("alex", Role::Agent, &NewToken { agent: Some("dev1".into()), repos: Some(vec!["r".into()]), push: Some(vec!["agent/*".into()]), no_merge: true, ..Default::default() })
            .unwrap();
        let rev = root
            .add_token("alex", Role::Agent, &NewToken { agent: Some("rev1".into()), repos: Some(vec!["r".into()]), push: Some(vec!["agent/*".into()]), ..Default::default() })
            .unwrap();
        for (branch, file, author) in [("agent/own", "own.txt", "dev1"), ("agent/other", "other.txt", "dev1"), ("agent/notmine", "notmine.txt", "dev2")] {
            f.commit(branch, Some("main"), file);
            let c = crate::store::open(&root.dir).unwrap();
            crate::store::set_branch_owner(&c, "r", &format!("refs/heads/{branch}"), author).unwrap();
            crate::merge_queue::add(&f.forge, &f.owner, "r", &[branch.to_string()], true).unwrap();
        }
        let url = serve_here(Forge::new(root));
        let own = |token: &str, branch: &str| -> (u16, String) {
            let body = json!({ "ref": branch, "why": "this failure is the branch's" });
            let r = ureq::post(&format!("{url}/api/repos/r/merge-queue/own")).set("Authorization", &format!("Bearer {token}")).set("content-type", "application/json").send_string(&body.to_string());
            match r {
                Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
                Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
                Err(e) => panic!("own {branch}: {e}"),
            }
        };
        // Its branch's author is the developer's actor: the developer token may own it.
        let (code, body) = own(&dev, "agent/own");
        assert_eq!(code, 200, "{body}");
        // Another agent (not the author/queuer, not an owner) is refused by the existing check.
        let (code, body) = own(&rev, "agent/other");
        assert_eq!(code, 400, "{body}");
        assert!(body.contains("only they or an owner may own its failure"), "{body}");
        // A developer token can't own another actor's branch either.
        let (code, body) = own(&dev, "agent/notmine");
        assert_eq!(code, 400, "{body}");
        assert!(body.contains("only they or an owner may own its failure"), "{body}");
        // The owner still owns what is left.
        let (code, body) = own(&owner_tok, "agent/other");
        assert_eq!(code, 200, "{body}");
    }

    /// A `git-upload-pack` POST body asking for `sha`, then done (protocol v0 stateless RPC).
    fn upload_body(sha: &str) -> String {
        let pkt = |s: &str| format!("{:04x}{s}", s.len() + 4);
        format!("{}0000{}", pkt(&format!("want {sha}\n")), pkt("done\n"))
    }

    /// A raw POST to `/git/r.git/git-upload-pack` over a socket the test can hold or drop.
    fn upload_request(addr: std::net::SocketAddr, token: &str, body: &str) -> std::net::TcpStream {
        use std::io::Write as _;
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        write!(
            c,
            "POST /git/r.git/git-upload-pack HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        c.flush().unwrap();
        c
    }

    fn read_upload(mut c: std::net::TcpStream) -> Vec<u8> {
        use std::io::Read as _;
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut out = Vec::new();
        let _ = c.read_to_end(&mut out);
        out
    }

    fn upload_ok(out: &[u8]) -> bool {
        out.starts_with(b"HTTP/1.1 200")
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A commit on main with an 8 MiB incompressible blob: its pack is larger than the server's
    /// response channel and the socket buffer, so an unread clone keeps upload-pack running.
    fn add_big_blob(f: &crate::testfx::Fx) -> String {
        let path = f.d.path().join("w/big.bin");
        let mut bytes = Vec::with_capacity(8 * 1024 * 1024);
        let mut x = 0x9e3779b97f4a7c15u64;
        for _ in 0..8 * 1024 * 1024 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            bytes.push((x >> 33) as u8);
        }
        std::fs::write(&path, bytes).unwrap();
        f.git(&["add", "-A"]);
        f.git(&["commit", "-q", "-m", "big"]);
        f.publish("main")
    }

    fn forge_with_upload_wait(f: crate::testfx::Fx, wait: Duration) -> (tempfile::TempDir, Arc<Forge>) {
        let mut forge = Arc::into_inner(f.forge).unwrap();
        forge.upload_wait = wait;
        (f.d, Arc::new(forge))
    }

    #[test]
    fn a_fifth_clone_waits_for_a_slot_and_then_succeeds() {
        let f = crate::testfx::fx();
        let sha = add_big_blob(&f);
        let token = f.forge.root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let (_d, forge) = forge_with_upload_wait(f, Duration::from_secs(10));
        let srv = serve_for_test_io(forge.clone(), Duration::from_secs(30));
        let body = upload_body(&sha);
        let mut held: Vec<_> = (0..crate::clone_gate::CLONE_SIDE_MAX).map(|_| upload_request(srv.addr, &token, &body)).collect();
        wait_until("four clones running", || forge.clones.active() == crate::clone_gate::CLONE_SIDE_MAX);
        let mut fifth = upload_request(srv.addr, &token, &body);
        wait_until("fifth clone waiting for a slot", || forge.clones.waiting() == 1);
        assert_eq!(forge.clones.active(), crate::clone_gate::CLONE_SIDE_MAX);
        // No response headers have reached the fifth client while it waits.
        use std::io::Read as _;
        fifth.set_nonblocking(true).unwrap();
        let mut b = [0u8; 1];
        let r = fifth.read(&mut b);
        assert!(matches!(&r, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "fifth answered while four clones ran: {r:?}");
        fifth.set_nonblocking(false).unwrap();
        // Taking one clone's response ends it and frees its slot; the fifth then runs and succeeds.
        let one = held.pop().unwrap();
        let out = read_upload(one);
        assert!(upload_ok(&out), "first clone answered: {}", String::from_utf8_lossy(&out[..out.len().min(200)]));
        assert!(out.len() > 1_000_000, "full pack came back: {}", out.len());
        wait_until("fifth clone got a slot", || forge.clones.waiting() == 0 && forge.clones.active() == crate::clone_gate::CLONE_SIDE_MAX);
        let out = read_upload(fifth);
        assert!(upload_ok(&out), "fifth clone answered: {}", String::from_utf8_lossy(&out[..out.len().min(200)]));
        assert!(out.len() > 1_000_000, "fifth clone got its pack: {}", out.len());
        for c in held {
            let out = read_upload(c);
            assert!(upload_ok(&out), "held clone answered: {}", String::from_utf8_lossy(&out[..out.len().min(200)]));
        }
        wait_until("slots freed", || forge.clones.active() == 0);
    }

    #[test]
    fn a_clone_past_the_wait_bound_gets_a_503_with_retry_after() {
        let f = crate::testfx::fx();
        let sha = add_big_blob(&f);
        let token = f.forge.root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let (_d, forge) = forge_with_upload_wait(f, Duration::from_millis(300));
        let srv = serve_for_test_io(forge.clone(), Duration::from_secs(30));
        let body = upload_body(&sha);
        let held: Vec<_> = (0..crate::clone_gate::CLONE_SIDE_MAX).map(|_| upload_request(srv.addr, &token, &body)).collect();
        wait_until("four clones running", || forge.clones.active() == crate::clone_gate::CLONE_SIDE_MAX);
        let started = std::time::Instant::now();
        let r = ureq::post(&format!("http://{}/git/r.git/git-upload-pack", srv.addr))
            .set("Authorization", &format!("Bearer {token}"))
            .set("content-type", "application/x-git-upload-pack-request")
            .send_string(&body);
        match r {
            Err(ureq::Error::Status(503, resp)) => {
                assert_eq!(resp.header("Retry-After"), Some("5"));
                let text = resp.into_string().unwrap();
                assert!(text.contains("too many git fetches"), "{text}");
            }
            Ok(resp) => panic!("fifth clone answered {}: {}", resp.status(), resp.into_string().unwrap_or_default()),
            Err(e) => panic!("fifth clone failed: {e}"),
        }
        assert!(started.elapsed() >= Duration::from_millis(200), "clone was refused before its wait bound: {:?}", started.elapsed());
        assert_eq!(forge.clones.active(), crate::clone_gate::CLONE_SIDE_MAX, "a refused clone takes no slot");
        for c in held {
            let out = read_upload(c);
            assert!(upload_ok(&out), "held clone answered: {}", String::from_utf8_lossy(&out[..out.len().min(200)]));
        }
        wait_until("slots freed", || forge.clones.active() == 0);
    }

    #[test]
    fn a_client_that_goes_away_frees_its_clone_slot() {
        let f = crate::testfx::fx();
        let sha = add_big_blob(&f);
        let token = f.forge.root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let (_d, forge) = forge_with_upload_wait(f, Duration::from_secs(10));
        let srv = serve_for_test_io(forge.clone(), Duration::from_secs(30));
        let body = upload_body(&sha);
        let mut held: Vec<_> = (0..crate::clone_gate::CLONE_SIDE_MAX).map(|_| upload_request(srv.addr, &token, &body)).collect();
        wait_until("four clones running", || forge.clones.active() == crate::clone_gate::CLONE_SIDE_MAX);
        let fifth = upload_request(srv.addr, &token, &body);
        wait_until("fifth clone waiting for a slot", || forge.clones.waiting() == 1);
        // One client goes away without reading its response.
        drop(held.pop().unwrap());
        wait_until("fifth clone got the gone client's slot", || forge.clones.waiting() == 0 && forge.clones.active() == crate::clone_gate::CLONE_SIDE_MAX);
        let out = read_upload(fifth);
        assert!(upload_ok(&out), "fifth clone answered: {}", String::from_utf8_lossy(&out[..out.len().min(200)]));
        assert!(out.len() > 1_000_000, "fifth clone got its pack: {}", out.len());
        for c in held {
            let out = read_upload(c);
            assert!(upload_ok(&out), "held clone answered: {}", String::from_utf8_lossy(&out[..out.len().min(200)]));
        }
        wait_until("slots freed", || forge.clones.active() == 0);
    }

    #[test]
    fn clones_waiting_for_a_slot_do_not_hold_request_slots() {
        let f = crate::testfx::fx();
        let sha = add_big_blob(&f);
        let token = f.forge.root.add_token("alex", Role::Owner, &NewToken::default()).unwrap();
        let mut forge = Arc::into_inner(f.forge).unwrap();
        forge.upload_wait = Duration::from_secs(10);
        forge.limits.max_requests = 1;
        let d = f.d;
        let forge = Arc::new(forge);
        let srv = serve_for_test_io(forge.clone(), Duration::from_secs(30));
        let body = upload_body(&sha);
        let mut held = Vec::new();
        for i in 1..=crate::clone_gate::CLONE_SIDE_MAX {
            held.push(upload_request(srv.addr, &token, &body));
            wait_until("clone running", || forge.clones.active() == i);
            wait_until("upload handler released its request slot", || forge.busy.load(Ordering::SeqCst) == 0);
        }
        // With one request slot, a waiting clone must not hold it: two can queue and /healthz works.
        let one = upload_request(srv.addr, &token, &body);
        wait_until("first waiting clone", || forge.clones.waiting() == 1);
        let two = upload_request(srv.addr, &token, &body);
        wait_until("second waiting clone", || forge.clones.waiting() == 2);
        assert_eq!(http_get(srv.addr, "/healthz"), (200, "ok\n".into()), "API not held up by waiting clones");
        drop((one, two));
        for c in held {
            let out = read_upload(c);
            assert!(upload_ok(&out), "held clone answered: {}", String::from_utf8_lossy(&out[..out.len().min(200)]));
        }
        wait_until("clones and waiters done", || forge.clones.active() == 0 && forge.clones.waiting() == 0);
        drop(d);
    }
}
