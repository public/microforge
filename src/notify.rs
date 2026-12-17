//! Notifications: run the command in `MF_ROOT/notify.toml` when something
//! needs the owner. The message is the command's stdin; details are in its
//! environment. Delivery is best-effort and never blocks the request.
//!
//! ```toml
//! # e.g. ntfy: curl reads the message from stdin
//! command = ["curl", "-fsS", "-H", "Title: microforge", "-d", "@-", "https://ntfy.example/topic"]
//! ```

use crate::config::Root;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NotifyConfig {
    command: Vec<String>,
}

pub struct Event<'a> {
    /// review_requested | ci_failed
    pub kind: &'a str,
    pub repo: &'a str,
    pub git_ref: &'a str,
    pub issue: Option<&'a str>,
    pub message: String,
}

fn load(root: &Root) -> Result<Option<NotifyConfig>> {
    let p = root.dir.join("notify.toml");
    match std::fs::read_to_string(&p) {
        Ok(s) => Ok(Some(toml::from_str(&s).with_context(|| format!("parsing {}", p.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// The command to run for `ev`, with the event in its environment.
fn command(cfg: &NotifyConfig, ev: &Event<'_>) -> Command {
    let mut cmd = Command::new(&cfg.command[0]);
    cmd.args(&cfg.command[1..])
        .env("MF_EVENT", ev.kind)
        .env("MF_REPO", ev.repo)
        .env("MF_REF", ev.git_ref)
        .env("MF_ISSUE", ev.issue.unwrap_or(""))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

/// Run `cmd`, write the message to its stdin, and wait for it (at most 15 seconds).
fn deliver(mut cmd: Command, message: String) -> Result<()> {
    let mut run = || -> Result<()> {
        let mut child = cmd.spawn().context("starting notify command")?;
        child.stdin.take().unwrap().write_all(message.as_bytes())?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(st) = child.try_wait()? {
                if !st.success() {
                    anyhow::bail!("notify command exited with {st}");
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                child.kill().ok();
                anyhow::bail!("notify command timed out");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    run()
}

fn ready(root: &Root) -> Option<NotifyConfig> {
    match load(root) {
        Ok(Some(c)) if !c.command.is_empty() => Some(c),
        Ok(_) => None,
        Err(e) => {
            eprintln!("mf notify: {e:#}");
            None
        }
    }
}

/// Fire and forget: runs in its own thread, logs failures, kills the
/// command after 15 seconds.
pub fn send(root: &Root, ev: Event<'_>) {
    let Some(cfg) = ready(root) else { return };
    let cmd = command(&cfg, &ev);
    let message = ev.message;
    std::thread::spawn(move || {
        if let Err(e) = deliver(cmd, message) {
            eprintln!("mf notify: {e:#}");
        }
    });
}

/// The same notification, run now and waited for (at most 15 seconds): for a command whose process
/// ends at once, such as `mf backup scrub`, which must not lose its alert when it exits.
pub fn send_wait(root: &Root, ev: Event<'_>) {
    let Some(cfg) = ready(root) else { return };
    let cmd = command(&cfg, &ev);
    let message = ev.message;
    if let Err(e) = deliver(cmd, message) {
        eprintln!("mf notify: {e:#}");
    }
}
