//! mf wakes agents through wicket instead of their polling `mf wait` (mf-7b2.4): on each branch's
//! CI result, review verdict and merge, mf sends a signed event to a wicket webhook trigger, whose
//! `work` routes it to the run that owns the branch's issue (wicket's claim_work, wk-856).
//!
//! `[wake]` in mf.toml names two files, never their contents (the trigger's URL carries its token):
//!
//! ```toml
//! [wake]
//! url_file = "/run/secrets/mf-wake-url"        # https://<intake>/hook/<trigger>/<token>
//! secret_file = "/run/secrets/mf-wake-secret"  # the trigger's hmac_sha256 verify secret
//! ```
//!
//! Each delivery is a flat JSON object, as wicket's generic webhook source reads one: `kind`
//! (`ci`, `review` or `merged`), `repo`, `branch`, `issue`, `work` (`<repo>#<issue>`, Wicket's key
//! format), `sha`, and per kind `status`, `summary` and `run` (ci), `verdict` and `by` (review),
//! `by` (merged). It is signed as wicket's how-to says: `X-Wicket-Timestamp`, `X-Wicket-Delivery`
//! and `X-Wicket-Signature-256: sha256=<hex>`, the HMAC-SHA256 of `v1:<timestamp>:<length of the
//! id>:<id>:` and the body. A trigger turns it into a message to the work's owner, e.g.:
//!
//! ```yaml
//! trigger: mf-wakes
//! source: { webhook: { verify: { hmac_sha256: mf-wake-secret } } }
//! action:
//!   work: '{{ event.work }}'
//!   message: { to: owner, body: "mf: {{ event.kind }} on {{ event.branch }} at {{ event.sha }}: {{ event.status }}{{ event.verdict }} {{ event.summary }}" }
//! ```
//!
//! Best effort, off the request path: a delivery that fails is logged, and a branch naming no issue
//! sends nothing.

use crate::forge::Forge;
use anyhow::{Context, Result, bail};
use std::time::Duration;

/// `[wake]`: the trigger URL and its secret, read from their files.
fn config(forge: &Forge) -> Option<(String, Vec<u8>)> {
    let v = crate::config::optional_section(&forge.root.config, "wake").ok().flatten()?;
    let read = |k: &str| v.get(k).and_then(|p| p.as_str()).and_then(|p| std::fs::read(p).ok());
    let url = String::from_utf8(read("url_file")?).ok()?.trim().to_string();
    let secret = read("secret_file")?;
    let secret = secret.strip_suffix(b"\n").unwrap_or(&secret).to_vec();
    (!url.is_empty() && !secret.is_empty()).then_some((url, secret))
}

/// The signature wicket's generic webhook source checks.
pub fn signature(secret: &[u8], timestamp: u64, id: &str, body: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    let mut msg = format!("v1:{timestamp}:{}:{id}:", id.len()).into_bytes();
    msg.extend_from_slice(body);
    format!("sha256={}", hex::encode(ring::hmac::sign(&key, &msg).as_ref()))
}

fn send(url: &str, secret: &[u8], id: &str, event: &serde_json::Value) -> Result<()> {
    let body = serde_json::to_vec(event)?;
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).context("the clock")?.as_secs();
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build();
    match agent
        .post(url)
        .set("content-type", "application/json")
        .set("X-Wicket-Timestamp", &ts.to_string())
        .set("X-Wicket-Delivery", id)
        .set("X-Wicket-Signature-256", &signature(secret, ts, id, &body))
        .send_bytes(&body)
    {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, r)) => bail!("HTTP {code}: {}", r.into_string().unwrap_or_default()),
        Err(e) => Err(e.into()),
    }
}

/// Sends an event about `full_ref` (with `fields` beside the common ones) in the background, if
/// `[wake]` is set and the branch names an issue. `id` names the delivery, so a resend is dropped.
pub fn event(forge: &Forge, kind: &str, repo: &str, full_ref: &str, sha: &str, id_tail: &str, fields: serde_json::Value) {
    let Some(issue) = crate::forge::issue_of(full_ref) else { return };
    let Some((url, secret)) = config(forge) else { return };
    let mut ev = serde_json::json!({
        "kind": kind, "repo": repo, "branch": full_ref.trim_start_matches("refs/heads/"), "issue": issue,
        "work": format!("{repo}#{issue}"), "sha": sha,
    });
    if let (Some(e), Some(f)) = (ev.as_object_mut(), fields.as_object()) {
        for (k, v) in f {
            e.insert(k.clone(), v.clone());
        }
    }
    let id = format!("mf:{repo}:{kind}:{}:{id_tail}", &sha[..12.min(sha.len())]);
    std::thread::spawn(move || {
        if let Err(e) = send(&url, &secret, &id, &ev) {
            eprintln!("mf: waking {} ({id}): {e:#}", ev["work"].as_str().unwrap_or("?"));
        }
    });
}
