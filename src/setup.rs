//! `mf setup` (mf-tj0.3): one command that readies a clone of an mf repo for an agent session,
//! like `bd setup` but for mf and Beads together. Idempotent; `--check` only reports (exit 1 if
//! anything is missing); `--remove` undoes what it set. Run inside the clone. It:
//!
//! - points git's credential helper for the forge at `mf git-credential`, so no token goes in a
//!   URL (and git trusts `MF_CA_FILE` when that's set);
//! - on a clone whose origin is an mf forge, checks git-lfs is installed, sets its filters in the
//!   clone (`git lfs install --local`) and asks the repo's LFS endpoint a batch for no objects
//!   with the clone's token (mf-1l2.7);
//! - checks the repo's Beads config is there (`.beads/metadata.json`, from main) and that Beads'
//!   own files are ignored by git;
//! - writes Claude Code's `.claude/settings.local.json`: SessionStart and PreCompact hooks that
//!   run `mf prime`, and, for an agent token, `BEADS_ACTOR` set to the agent, so `bd` and
//!   `mf prime` agree on whose issues are whose;
//! - installs the microforge skill (`.claude/skills/microforge/SKILL.md`).
//!
//! The files under `.claude/` it writes are kept out of git through `.git/info/exclude`.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

const SKILL: &str = include_str!("../skills/microforge/SKILL.md");
const SKILL_PATH: &str = ".claude/skills/microforge/SKILL.md";
const SETTINGS_PATH: &str = ".claude/settings.local.json";
const EXCLUDES: [&str; 2] = ["/.claude/settings.local.json", "/.claude/skills/microforge/"];
const HOOK_EVENTS: [&str; 2] = ["SessionStart", "PreCompact"];

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Apply,
    Check,
    Remove,
}

fn git(dir: &Path, args: &[&str]) -> Result<Option<String>> {
    let o = Command::new("git").arg("-C").arg(dir).args(args).output().context("running git")?;
    Ok(o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()))
}

/// What one run found or did, line by line, and whether all is in place.
pub struct Report {
    pub lines: Vec<String>,
    pub ok: bool,
}

impl Report {
    fn note(&mut self, good: bool, what: String) {
        self.ok &= good;
        self.lines.push(format!("{} {what}", if good { "ok     " } else { "missing" }));
    }

    fn did(&mut self, line: String) {
        self.lines.push(line);
    }
}

/// What the clone should have: where it is, the forge, the command that runs mf, and the agent
/// (None for a person's own token).
pub struct Want {
    pub top: PathBuf,
    pub server: String,
    pub mf: String,
    pub token_file: Option<PathBuf>,
    pub ca_file: Option<PathBuf>,
    /// This clone's token, for the LFS endpoint check: MF_TOKEN, MF_TOKEN_FILE, or None when the
    /// box's egress adds it (MF_TOKEN_INJECTED).
    pub token: Option<String>,
    pub agent: Option<String>,
}

fn helper(w: &Want) -> String {
    match &w.token_file {
        Some(f) => format!("!{} git-credential --token-file {}", w.mf, f.display()),
        None => format!("!{} git-credential", w.mf),
    }
}

fn prime_cmd(w: &Want) -> String {
    format!("{} prime", w.mf)
}

/// Whether a hook command is one mf setup wrote (any mf binary's `prime`).
fn is_ours(cmd: &str) -> bool {
    cmd.ends_with(" prime") && cmd.rsplit(' ').nth(1).is_some_and(|exe| exe == "mf" || exe.ends_with("/mf"))
}

fn read_settings(top: &Path) -> Result<Value> {
    match std::fs::read_to_string(top.join(SETTINGS_PATH)) {
        Ok(s) if s.trim().is_empty() => Ok(json!({})),
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("{SETTINGS_PATH} isn't JSON")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

/// `settings` with our hooks and BEADS_ACTOR set (`want`) or taken out (`!want`), anything
/// else in it as it was.
fn settings_with(mut s: Value, w: &Want, want: bool) -> Value {
    if !s.is_object() {
        s = json!({});
    }
    let hooks = s.as_object_mut().unwrap().entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    for ev in HOOK_EVENTS {
        let list = hooks.as_object_mut().unwrap().entry(ev).or_insert_with(|| json!([]));
        let mut entries: Vec<Value> = list.as_array().cloned().unwrap_or_default();
        // Drop ours (from any mf binary), keep everyone else's.
        entries.retain(|e| !e["hooks"].as_array().is_some_and(|hs| hs.iter().any(|h| h["command"].as_str().is_some_and(is_ours))));
        if want {
            entries.push(json!({ "hooks": [{ "type": "command", "command": prime_cmd(w) }] }));
        }
        *list = Value::Array(entries);
    }
    let obj = s.as_object_mut().unwrap();
    for ev in HOOK_EVENTS {
        if obj["hooks"][ev].as_array().is_some_and(Vec::is_empty) {
            obj["hooks"].as_object_mut().unwrap().remove(ev);
        }
    }
    if obj["hooks"].as_object().is_some_and(|h| h.is_empty()) {
        obj.remove("hooks");
    }
    let env = obj.entry("env").or_insert_with(|| json!({}));
    if !env.is_object() {
        *env = json!({});
    }
    match (&w.agent, want) {
        (Some(a), true) => {
            env["BEADS_ACTOR"] = json!(a);
        }
        _ => {
            env.as_object_mut().unwrap().remove("BEADS_ACTOR");
        }
    }
    if obj["env"].as_object().is_some_and(|e| e.is_empty()) {
        obj.remove("env");
    }
    s
}

fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("mf-setup.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn exclude_path(top: &Path) -> Result<PathBuf> {
    let common = git(top, &["rev-parse", "--git-common-dir"])?.context("not a git clone")?;
    let common = if Path::new(&common).is_absolute() { PathBuf::from(common) } else { top.join(common) };
    Ok(common.join("info").join("exclude"))
}

/// Beads over HTTP (mf-z75.3): when the repo's .beads/metadata.json says backend "http", each
/// clone names its server once with `bd connect <url>` (.beads/http_target.json, never tracked),
/// and bd in a worktree uses its main checkout's. None when the repo's Beads isn't over HTTP.
fn beads_http(top: &Path) -> Result<Option<(bool, String)>> {
    let meta: Value = match std::fs::read_to_string(top.join(".beads/metadata.json")) {
        Ok(t) => serde_json::from_str(&t).unwrap_or(Value::Null),
        Err(_) => return Ok(None),
    };
    if meta["backend"] != "http" {
        return Ok(None);
    }
    // The main checkout: the directory holding the common .git (this one, outside a worktree).
    let common = exclude_path(top)?.parent().and_then(Path::parent).map(Path::to_path_buf);
    let main = match common {
        Some(c) if c.file_name().is_some_and(|n| n == ".git") => c.parent().map(Path::to_path_buf).unwrap_or_else(|| top.to_path_buf()),
        _ => top.to_path_buf(),
    };
    let good = main.join(".beads/http_target.json").is_file();
    Ok(Some((good, format!("Beads server named for this clone (.beads/http_target.json in {}; else run bd connect <url> there once, deploy/wicket/beads/README.md)", main.display()))))
}

/// Whether git-lfs is there to run (`git lfs version`).
fn git_lfs_installed(top: &Path) -> bool {
    Command::new("git").arg("-C").arg(top).args(["lfs", "version"]).output().is_ok_and(|o| o.status.success())
}

/// Whether this clone's own git config has git-lfs's filters: what `git lfs install --local`
/// sets, and what a global install doesn't (setup adds the clone's own so the clone is ready by
/// itself).
fn lfs_filters(top: &Path) -> bool {
    ["filter.lfs.clean", "filter.lfs.smudge", "filter.lfs.process", "filter.lfs.required"]
        .iter()
        .all(|k| git(top, &["config", "--local", "--get", k]).is_ok_and(|v| v.is_some()))
}

fn run_git_lfs(top: &Path, args: &[&str]) -> Result<()> {
    let o = Command::new("git").arg("-C").arg(top).args(["lfs"]).args(args).output().context("running git lfs")?;
    if !o.status.success() {
        bail!("git lfs {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(())
}

/// The mf server and repo this clone's origin names, when the origin is an mf forge. A clone
/// with another remote has no mf LFS endpoint to check.
fn mf_origin(top: &Path) -> Result<Option<(String, String)>> {
    Ok(git(top, &["remote", "get-url", "origin"])?.and_then(|u| crate::client::mf_remote(&u)))
}

/// What the remote's LFS endpoint said to a batch for no objects.
enum LfsEndpoint {
    Ready,
    Off(String),
    Missing(String),
}

/// Ask the repo's LFS endpoint a batch for no objects, with this clone's token: an mf server with
/// [lfs] answers it, one without says LFS is off, and any other answer is what the clone lacks.
fn lfs_endpoint(w: &Want, repo: &str) -> LfsEndpoint {
    let url = format!("{}/git/{repo}.git/info/lfs/objects/batch", w.server.trim_end_matches('/'));
    // The same agent client commands use, so MF_CA_FILE and a box's egress proxy work here too.
    let req = crate::client::agent(&w.server)
        .post(&url)
        .set("Accept", "application/vnd.git-lfs+json")
        .set("Content-Type", "application/vnd.git-lfs+json")
        .timeout(std::time::Duration::from_secs(20));
    let req = match &w.token {
        Some(t) => req.set("Authorization", &format!("Bearer {t}")),
        None => req,
    };
    let json_of = |r: ureq::Response| r.into_json::<Value>().unwrap_or(Value::Null);
    // The batch's own content type, not send_json's application/json: it is what git-lfs sends.
    let body = json!({ "operation": "download", "objects": [] }).to_string();
    match req.send_string(&body) {
        Ok(r) => {
            let v = json_of(r);
            if v["objects"].is_array() { LfsEndpoint::Ready } else { LfsEndpoint::Missing(format!("it answered without a batch: {v}")) }
        }
        Err(ureq::Error::Status(501, r)) => {
            let v = json_of(r);
            LfsEndpoint::Off(v["message"].as_str().unwrap_or("LFS is not enabled on this server").to_string())
        }
        Err(ureq::Error::Status(code, r)) => {
            let v = json_of(r);
            let why = v["message"].as_str().or_else(|| v["error"].as_str()).unwrap_or("");
            LfsEndpoint::Missing(format!("{url}: HTTP {code}{}", if why.is_empty() { String::new() } else { format!(": {why}") }))
        }
        Err(e) => LfsEndpoint::Missing(format!("{url}: {e}")),
    }
}

pub fn run(w: &Want, mode: Mode) -> Result<Report> {
    let mut r = Report { lines: vec![], ok: true };
    let top = &w.top;

    // The credential helper (and the CA), in this clone's own git config.
    let key = format!("credential.{}.helper", w.server);
    let ca_key = format!("http.{}/.sslCAInfo", w.server);
    // What git will use, from any scope: a helper set globally counts.
    let have = git(top, &["config", "--get", &key])?;
    let have_ca = git(top, &["config", "--get", &ca_key])?;
    match mode {
        Mode::Remove => {
            // This clone's own setting only: a global one is the person's.
            if git(top, &["config", "--local", "--unset-all", &key])?.is_some() {
                r.did(format!("removed  git's credential helper for {}", w.server));
            }
            git(top, &["config", "--local", "--unset-all", &ca_key])?;
        }
        _ => {
            let want = helper(w);
            let want_ca = w.ca_file.as_ref().map(|p| p.display().to_string());
            // Any mf's git-credential will do (one set globally, another binary).
            let is_mf_helper = |h: &str| {
                let mut words = h.trim_start_matches('!').split_whitespace();
                words.next().is_some_and(|exe| exe == "mf" || exe.ends_with("/mf")) && words.next() == Some("git-credential")
            };
            let good = have.as_deref().is_some_and(is_mf_helper) && (want_ca.is_none() || have_ca == want_ca);
            if !good && mode == Mode::Apply {
                git(top, &["config", "--local", "--replace-all", &key, &want])?.context("setting git's credential helper")?;
                if let Some(ca) = &want_ca {
                    git(top, &["config", "--local", &ca_key, ca])?.context("setting git's CA file")?;
                }
                r.did(format!("set      git's credential helper for {} (mf git-credential)", w.server));
            } else {
                r.note(good, format!("git's credential helper for {} is mf git-credential{}", w.server, if want_ca.is_some() { ", trusting MF_CA_FILE" } else { "" }));
            }
        }
    }

    // Git LFS (mf-1l2.7): on a clone of an mf forge, git-lfs with its filters in this clone, and
    // the repo's LFS endpoint answering this clone's token. An mf server with no [lfs] is a note:
    // the clone is ready to push pointers, which stay pointers because LFS is off there.
    if let Some((_, repo)) = mf_origin(top)? {
        if mode == Mode::Remove {
            if git_lfs_installed(top) && lfs_filters(top) {
                run_git_lfs(top, &["uninstall", "--local"])?;
                r.did("removed  git-lfs's filters for this clone (git lfs uninstall --local)".into());
            }
        } else if !git_lfs_installed(top) {
            r.note(false, "git-lfs (install it, e.g. apt install git-lfs; without it LFS files stay pointers)".into());
        } else {
            r.note(true, "git-lfs is installed (git lfs version)".into());
            if mode == Mode::Apply && !lfs_filters(top) {
                // A clone whose hooks path isn't a directory (CI's image sets core.hooksPath to
                // /dev/null) makes git lfs install report the hook it couldn't write after it has
                // set the filters. The filters are what setup needs, so that failure isn't one.
                if let Err(e) = run_git_lfs(top, &["install", "--local"])
                    && !lfs_filters(top) {
                        return Err(e);
                    }
                r.did("set      git-lfs's filters for this clone (git lfs install --local)".into());
            } else {
                r.note(lfs_filters(top), "this clone has git-lfs's filters (git lfs install --local)".into());
            }
            match lfs_endpoint(w, &repo) {
                LfsEndpoint::Ready => r.note(true, format!("LFS endpoint access at {} with this clone's token", w.server)),
                LfsEndpoint::Off(why) => r.note(true, format!("Git LFS is off on this server ({why}); LFS files stay pointers")),
                LfsEndpoint::Missing(why) => r.note(false, format!("LFS endpoint access at {} with this clone's token ({why})", w.server)),
            }
        }
    }

    // Beads: its config comes from main; mf setup only checks it.
    if mode != Mode::Remove {
        r.note(top.join(".beads/metadata.json").is_file(), "Beads config .beads/metadata.json (from main; bd init if this repo has none)".into());
        let ignored = git(top, &["check-ignore", "-q", ".beads/dolt/x"])?.is_some() && git(top, &["check-ignore", "-q", ".beads/embeddeddolt/x"])?.is_some();
        r.note(ignored, "Beads' databases are ignored by git (.beads/.gitignore)".into());
        if let Some(note) = beads_http(top)? {
            r.note(note.0, note.1);
        }
    }

    // .claude/ files, kept out of git.
    let excl = exclude_path(top)?;
    let text = std::fs::read_to_string(&excl).unwrap_or_default();
    let missing: Vec<&str> = EXCLUDES.iter().copied().filter(|e| !text.lines().any(|l| l.trim() == *e)).collect();
    match mode {
        Mode::Remove => {
            let kept: Vec<&str> = text.lines().filter(|l| !EXCLUDES.contains(&l.trim())).collect();
            if kept.len() != text.lines().count() {
                write_atomic(&excl, format!("{}\n", kept.join("\n")).trim_start().as_bytes())?;
            }
        }
        Mode::Apply if !missing.is_empty() => {
            let mut t = text.clone();
            if !t.is_empty() && !t.ends_with('\n') {
                t.push('\n');
            }
            for m in &missing {
                t.push_str(m);
                t.push('\n');
            }
            write_atomic(&excl, t.as_bytes())?;
            r.did("set      .git/info/exclude keeps mf setup's .claude files out of git".into());
        }
        _ => r.note(missing.is_empty(), "mf setup's .claude files are kept out of git (.git/info/exclude)".into()),
    }

    // Claude Code's hooks and BEADS_ACTOR.
    let cur = read_settings(top)?;
    let want_s = settings_with(cur.clone(), w, mode != Mode::Remove);
    match mode {
        Mode::Check => r.note(cur == want_s, format!("{SETTINGS_PATH}: SessionStart and PreCompact run mf prime{}", w.agent.as_ref().map(|a| format!(", BEADS_ACTOR={a}")).unwrap_or_default())),
        _ if cur == want_s => r.note(true, format!("{SETTINGS_PATH} as wanted")),
        _ => {
            if want_s.as_object().is_some_and(|o| o.is_empty()) {
                let _ = std::fs::remove_file(top.join(SETTINGS_PATH));
            } else {
                write_atomic(&top.join(SETTINGS_PATH), format!("{}\n", serde_json::to_string_pretty(&want_s)?).as_bytes())?;
            }
            r.did(format!("{} {SETTINGS_PATH}", if mode == Mode::Remove { "removed " } else { "set     " }));
        }
    }

    // The skill.
    let skill = top.join(SKILL_PATH);
    let have_skill = std::fs::read_to_string(&skill).ok();
    match mode {
        Mode::Remove => {
            if have_skill.is_some() {
                std::fs::remove_file(&skill)?;
                // Directories left empty go too (remove_dir leaves one that isn't).
                for d in [".claude/skills/microforge", ".claude/skills", ".claude"] {
                    let _ = std::fs::remove_dir(top.join(d));
                }
                r.did(format!("removed  {SKILL_PATH}"));
            }
        }
        Mode::Apply if have_skill.as_deref() != Some(SKILL) => {
            write_atomic(&skill, SKILL.as_bytes())?;
            r.did(format!("set      {SKILL_PATH} (this mf's microforge skill)"));
        }
        _ => r.note(have_skill.as_deref() == Some(SKILL), format!("{SKILL_PATH} is this mf's microforge skill")),
    }

    Ok(r)
}

/// The clone this runs in, and what it needs: from git, the environment and the server.
pub fn want(agent: Option<String>) -> Result<Want> {
    let here = std::env::current_dir()?;
    let top = PathBuf::from(git(&here, &["rev-parse", "--show-toplevel"])?.context("mf setup runs inside a clone of an mf repo")?);
    let server = match std::env::var("MF_URL") {
        Ok(u) if !u.is_empty() => u.trim_end_matches('/').to_string(),
        _ => match crate::client::url_from_origin() {
            Some(u) => u,
            None => bail!("this clone's origin isn't an mf repo (…/git/<repo>.git) and MF_URL isn't set"),
        },
    };
    // The path mf was run by, when that's absolute (`~/.local/bin/mf`, a link that follows mf's
    // deploys), so the hooks keep calling the current mf; else the binary's own path.
    let exe = match std::env::args_os().next().map(PathBuf::from) {
        Some(p) if p.is_absolute() && p.exists() => p,
        _ => std::env::current_exe().context("finding mf's own path")?,
    };
    Ok(Want {
        top,
        server,
        mf: exe.display().to_string(),
        token_file: std::env::var_os("MF_TOKEN_FILE").map(PathBuf::from),
        ca_file: std::env::var_os("MF_CA_FILE").map(PathBuf::from),
        // A box whose egress adds the token has no token of its own; the request goes without one.
        token: crate::client::token_from_env().ok().flatten(),
        agent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn clone_with_beads() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let t = d.path();
        assert!(Command::new("git").args(["init", "-q"]).arg(t).status().unwrap().success());
        std::fs::create_dir_all(t.join(".beads")).unwrap();
        std::fs::write(t.join(".beads/metadata.json"), "{}").unwrap();
        std::fs::write(t.join(".beads/.gitignore"), "dolt/\nembeddeddolt/\n").unwrap();
        d
    }

    fn want(top: &Path, agent: Option<&str>) -> Want {
        Want { top: top.into(), server: "https://forge.example:8443".into(), mf: "/opt/mf/mf".into(), token_file: Some("/home/a/.config/microforge/token".into()), ca_file: Some("/home/a/ca.pem".into()), token: None, agent: agent.map(str::to_string) }
    }

    #[test]
    fn beads_over_http_needs_the_main_checkout_connected_and_worktrees_share_it() {
        let d = clone_with_beads();
        let t = d.path();
        // Not over HTTP: nothing to say.
        assert!(beads_http(t).unwrap().is_none());
        std::fs::write(t.join(".beads/metadata.json"), r#"{"backend":"http","project_id":"p"}"#).unwrap();
        assert_eq!(beads_http(t).unwrap().map(|n| n.0), Some(false));
        assert!(!run(&want(t, None), Mode::Check).unwrap().ok);
        // A worktree of it, before and after the main checkout is connected.
        let g = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(t).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).status().unwrap().success());
        g(&["add", "-A"]);
        g(&["commit", "-qm", "x"]);
        let wt = tempfile::tempdir().unwrap();
        let wp = wt.path().join("wt");
        g(&["worktree", "add", "-q", wp.to_str().unwrap()]);
        assert_eq!(beads_http(&wp).unwrap().map(|n| n.0), Some(false));
        std::fs::write(t.join(".beads/http_target.json"), "{}").unwrap();
        assert_eq!(beads_http(t).unwrap().map(|n| n.0), Some(true));
        assert_eq!(beads_http(&wp).unwrap().map(|n| n.0), Some(true));
    }

    #[test]
    fn the_skill_and_design_describe_the_agent_work_loop_and_no_old_one() {
        let design = include_str!("../DESIGN.md");
        let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let skill_lc = flat(SKILL);
        let design_lc = flat(design);
        for needle in [
            "mf update",
            "bd ready --assignee",
            "--claim",
            "commit message is the review notes",
            "hibernate",
            "ci_finished",
            "behind_main",
            "queue_dropped",
            "merged",
            "lane empty",
            "never end your session while you hold an open bead",
            "mf watch",
        ] {
            assert!(skill_lc.contains(&needle.to_lowercase()), "the microforge skill is missing {needle:?}");
        }
        for needle in [
            "developer (standing",
            "reviewer (standing",
            "bd ready --assignee <me> --claim",
            "mf update",
            "commit message is the review notes",
            "hibernate",
            "ci_finished",
            "behind_main",
            "queue_dropped",
            "merged",
            "lane empty",
            "never ends its session while it holds an open bead",
            "mf watch",
        ] {
            assert!(design_lc.contains(&needle.to_lowercase()), "DESIGN.md is missing {needle:?}");
        }
        // The loop replaces the old coordinator workflow; the skill no longer tells agents to
        // wait on CI or close their own bead by hand.
        for old in ["bd close <id>", "`mf ci wait <branch>`", "`mf wait <branch>` for the verdict"] {
            assert!(!SKILL.contains(old), "the skill still names the old workflow {old:?}");
        }
        // The per-wake sweep is the safety net for events missed while the box sleeps; mf watch
        // is a low-latency addition while awake, never its replacement (mf-83s review).
        for sweep in ["on every wake, run `mf queue`", "on every wake, run `mf queue --needs-review`"] {
            assert!(skill_lc.contains(sweep), "the skill dropped the per-wake sweep {sweep:?}");
        }
    }

    #[test]
    fn setup_then_check_then_remove_leaves_the_clone_as_it_was() {
        let d = clone_with_beads();
        let t = d.path();
        // Someone else's hook and setting stay through all of it.
        std::fs::create_dir_all(t.join(".claude")).unwrap();
        let theirs = json!({ "model": "x", "hooks": { "SessionStart": [{ "hooks": [{ "type": "command", "command": "echo hi" }] }] } });
        std::fs::write(t.join(SETTINGS_PATH), serde_json::to_string(&theirs).unwrap()).unwrap();
        let w = want(t, Some("builder"));
        assert!(!run(&w, Mode::Check).unwrap().ok);
        run(&w, Mode::Apply).unwrap();
        let r = run(&w, Mode::Check).unwrap();
        assert!(r.ok, "{:?}", r.lines);
        // Idempotent: a second apply changes nothing.
        let before = std::fs::read_to_string(t.join(SETTINGS_PATH)).unwrap();
        run(&w, Mode::Apply).unwrap();
        assert_eq!(std::fs::read_to_string(t.join(SETTINGS_PATH)).unwrap(), before);
        let s: Value = serde_json::from_str(&before).unwrap();
        assert_eq!(s["env"]["BEADS_ACTOR"], "builder");
        assert_eq!(s["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        assert_eq!(s["hooks"]["PreCompact"][0]["hooks"][0]["command"], "/opt/mf/mf prime");
        assert_eq!(git(t, &["config", "--local", "--get", "credential.https://forge.example:8443.helper"]).unwrap().as_deref(), Some("!/opt/mf/mf git-credential --token-file /home/a/.config/microforge/token"));
        assert_eq!(git(t, &["config", "--local", "--get", "http.https://forge.example:8443/.sslCAInfo"]).unwrap().as_deref(), Some("/home/a/ca.pem"));
        assert_eq!(std::fs::read_to_string(t.join(SKILL_PATH)).unwrap(), SKILL);
        assert!(git(t, &["check-ignore", "-q", SETTINGS_PATH]).unwrap().is_some() && git(t, &["check-ignore", "-q", SKILL_PATH]).unwrap().is_some());
        // A newer mf binary elsewhere replaces the hook, not adds a second.
        let w2 = Want { mf: "/usr/local/bin/mf".into(), ..want(t, Some("builder")) };
        assert!(!run(&w2, Mode::Check).unwrap().ok);
        run(&w2, Mode::Apply).unwrap();
        let s: Value = serde_json::from_str(&std::fs::read_to_string(t.join(SETTINGS_PATH)).unwrap()).unwrap();
        assert_eq!(s["hooks"]["PreCompact"].as_array().unwrap().len(), 1);
        // Remove: back to theirs alone.
        run(&w2, Mode::Remove).unwrap();
        let s: Value = serde_json::from_str(&std::fs::read_to_string(t.join(SETTINGS_PATH)).unwrap()).unwrap();
        assert_eq!(s, theirs);
        assert!(!t.join(SKILL_PATH).exists() && !t.join(".claude/skills").exists());
        assert!(git(t, &["config", "--local", "--get", "credential.https://forge.example:8443.helper"]).unwrap().is_none());
        assert!(git(t, &["check-ignore", "-q", SETTINGS_PATH]).unwrap().is_none());
    }

    /// A clone whose origin is an mf forge at `server`: what the LFS checks need.
    fn clone_with_origin(server: &str) -> tempfile::TempDir {
        let d = clone_with_beads();
        let o = Command::new("git").arg("-C").arg(d.path()).args(["remote", "add", "origin", &format!("{server}/git/r.git")]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        d
    }

    /// A stand-in LFS endpoint: `status` is what it answers every batch with, and `seen` records
    /// each request's path, Authorization and body.
    fn lfs_server(status: Arc<AtomicUsize>, seen: Arc<Mutex<Vec<(String, String, String)>>>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let auth = req.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str().to_string()).unwrap_or_default();
                let mut body = String::new();
                std::io::Read::read_to_string(req.as_reader(), &mut body).unwrap();
                seen.lock().unwrap().push((req.url().to_string(), auth, body));
                let code = status.load(Ordering::SeqCst) as u16;
                let body = match code {
                    200 => json!({ "transfer": "basic", "objects": [] }),
                    501 => json!({ "message": "Git LFS is not enabled on this server" }),
                    _ => json!({ "message": "this token may not use the repo" }),
                };
                let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/vnd.git-lfs+json"[..]).unwrap();
                let _ = req.respond(tiny_http::Response::from_string(body.to_string()).with_status_code(code).with_header(header));
            }
        });
        url
    }

    fn lfs_want(top: &Path, server: &str, token: Option<&str>) -> Want {
        Want { server: server.into(), ca_file: None, token: token.map(str::to_string), ..want(top, None) }
    }

    #[test]
    fn setup_installs_git_lfs_and_checks_the_endpoint_with_the_clone_token() {
        // They drive the real git-lfs; CI's image gets it with this branch's Dockerfile change,
        // and until that image is built they say so and stop.
        if !git_lfs_installed(Path::new(".")) {
            eprintln!("SKIP: git-lfs is not installed here");
            return;
        }
        let status = Arc::new(AtomicUsize::new(200));
        let seen = Arc::new(Mutex::new(vec![]));
        let server = lfs_server(status, seen.clone());
        let d = clone_with_origin(&server);
        let t = d.path();
        // CI's image points hooks at /dev/null: git lfs install still writes the filters, and
        // setup must set them up there too.
        git(t, &["config", "--local", "core.hooksPath", "/dev/null"]).unwrap();
        let w = lfs_want(t, &server, Some("the-clone-token"));
        // Before Apply the clone has no git-lfs filters of its own: Check says so.
        let before = run(&w, Mode::Check).unwrap();
        assert!(!before.ok, "{:?}", before.lines);
        assert!(before.lines.iter().any(|l| l.starts_with("missing") && l.contains("git-lfs's filters")), "{:?}", before.lines);
        // Apply sets them, and asks the endpoint with this clone's token.
        let applied = run(&w, Mode::Apply).unwrap();
        assert!(applied.ok, "{:?}", applied.lines);
        assert_eq!(git(t, &["config", "--local", "--get", "filter.lfs.process"]).unwrap().as_deref(), Some("git-lfs filter-process"));
        let r = run(&w, Mode::Check).unwrap();
        assert!(r.ok, "{:?}", r.lines);
        assert!(r.lines.iter().any(|l| l.starts_with("ok") && l.contains("git-lfs is installed")), "{:?}", r.lines);
        assert!(r.lines.iter().any(|l| l.starts_with("ok") && l.contains("LFS endpoint access") && l.contains("this clone's token")), "{:?}", r.lines);
        let seen = seen.lock().unwrap();
        let (url, auth, body) = seen.last().unwrap_or_else(|| panic!("no batch POST"));
        assert_eq!(url, "/git/r.git/info/lfs/objects/batch");
        assert_eq!(auth, "Bearer the-clone-token");
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["operation"], "download");
        assert_eq!(v["objects"].as_array().map(Vec::len), Some(0));
        drop(seen);
        // Remove takes the filters back out, as it undoes the rest of what setup set.
        run(&w, Mode::Remove).unwrap();
        assert!(git(t, &["config", "--local", "--get", "filter.lfs.process"]).unwrap().is_none());
    }

    #[test]
    fn lfs_off_is_a_note_not_a_failure_and_a_refused_endpoint_is_missing() {
        // They drive the real git-lfs; CI's image gets it with this branch's Dockerfile change,
        // and until that image is built they say so and stop.
        if !git_lfs_installed(Path::new(".")) {
            eprintln!("SKIP: git-lfs is not installed here");
            return;
        }
        let status = Arc::new(AtomicUsize::new(501));
        let seen = Arc::new(Mutex::new(vec![]));
        let server = lfs_server(status.clone(), seen);
        let d = clone_with_origin(&server);
        let t = d.path();
        let w = lfs_want(t, &server, Some("tok"));
        run(&w, Mode::Apply).unwrap();
        let off = run(&w, Mode::Check).unwrap();
        assert!(off.ok, "{:?}", off.lines);
        assert!(off.lines.iter().any(|l| l.starts_with("ok") && l.contains("LFS is off") && l.contains("stay pointers")), "{:?}", off.lines);
        // A server that refuses the token: setup says what the endpoint said, and Check fails.
        status.store(403, Ordering::SeqCst);
        let refused = run(&w, Mode::Check).unwrap();
        assert!(!refused.ok, "{:?}", refused.lines);
        assert!(refused.lines.iter().any(|l| l.starts_with("missing") && l.contains("this token may not use the repo")), "{:?}", refused.lines);
    }

    #[test]
    fn a_persons_own_token_sets_no_actor_and_missing_beads_config_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path();
        assert!(Command::new("git").args(["init", "-q"]).arg(t).status().unwrap().success());
        let w = want(t, None);
        run(&w, Mode::Apply).unwrap();
        let r = run(&w, Mode::Check).unwrap();
        assert!(!r.ok);
        assert!(r.lines.iter().any(|l| l.starts_with("missing") && l.contains(".beads/metadata.json")), "{:?}", r.lines);
        let s: Value = serde_json::from_str(&std::fs::read_to_string(t.join(SETTINGS_PATH)).unwrap()).unwrap();
        assert!(s.get("env").is_none(), "{s}");
    }
}
