//! The reviewer manifest is an ordinary wicket manifest read only from the repo's main tree.
//! It carries no mf-specific instruction or secret; the task and per-attempt feed are supplied
//! separately when starting the child.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{path::Path, time::Duration};

const PATH: &str = ".mf/reviewer.yaml";

pub(super) struct Manifest {
    pub zone: Value,
    pub agent: Value,
    pub image: Option<String>,
    /// The same bounded timeout wicket will enforce for this child, for its attempt deadline.
    pub timeout: Duration,
}

impl Manifest {
    /// No manifest means no automatic reviewer. Broken main's manifest is an error, not a default.
    #[cfg(test)]
    pub(super) fn load(repo: &Path) -> Result<Option<Self>> {
        Self::load_at(repo, crate::base::MAIN)
    }

    pub(super) fn load_at(repo: &Path, main: &str) -> Result<Option<Self>> {
        let Some(text) = crate::git::read_blob(repo, &format!("{main}:{PATH}"))? else { return Ok(None) };
        Self::parse(&text).with_context(|| format!("reading {PATH} from main")).map(Some)
    }

    fn parse(text: &str) -> Result<Self> {
        let doc: Value = serde_yaml::from_str(text).context("parsing reviewer manifest")?;
        let zone = doc.get("zone").filter(|v| v.is_object()).context("reviewer manifest needs a zone")?.clone();
        let agent = doc.get("agent").filter(|v| v.is_object()).context("reviewer manifest needs an agent")?.clone();
        if zone.get("inject").is_some() || zone.get("delegate_inject").is_some() {
            bail!("reviewer zone cannot inject or delegate credentials");
        }
        let timeout = zone.get("limits").and_then(|v| v.get("timeout")).and_then(Value::as_str)
            .and_then(parse_timeout).context("reviewer zone needs a positive, bounded limits.timeout")?;
        let image = match doc.get("image") {
            Some(v) => Some(v.as_str().context("reviewer image must be a string")?.to_owned()),
            None => None,
        };
        Ok(Self { zone, agent, image, timeout })
    }
}

/// Wicket durations use Go's duration syntax. Parse the positive subset into nanoseconds;
/// rejecting values outside Go's signed-duration range also prevents an unbounded attempt.
fn parse_timeout(input: &str) -> Option<Duration> {
    let mut rest = input.strip_prefix('+').unwrap_or(input);
    let mut total = 0u128;
    while !rest.is_empty() {
        let n = rest.bytes().take_while(|c| c.is_ascii_digit()).count();
        let whole = if n == 0 { 0 } else { rest[..n].parse::<u128>().ok()? };
        rest = &rest[n..];
        let mut fraction = 0u128;
        let mut denominator = 1u128;
        let mut digits = 0usize;
        if let Some(after_dot) = rest.strip_prefix('.') {
            digits = after_dot.bytes().take_while(|c| c.is_ascii_digit()).count();
            let kept = digits.min(18);
            if kept != 0 {
                fraction = after_dot[..kept].parse().ok()?;
                denominator = 10u128.pow(kept as u32);
            }
            rest = &after_dot[digits..];
        }
        if n == 0 && digits == 0 { return None; }
        let (unit, value) = [("ns", 1u128), ("us", 1_000), ("µs", 1_000), ("μs", 1_000),
            ("ms", 1_000_000), ("s", 1_000_000_000), ("m", 60_000_000_000), ("h", 3_600_000_000_000)]
            .into_iter().find(|(unit, _)| rest.starts_with(unit))?;
        rest = &rest[unit.len()..];
        total = total.checked_add(whole.checked_mul(value)?.checked_add(fraction.checked_mul(value)? / denominator)?)?;
        if total > i64::MAX as u128 { return None; }
    }
    (total != 0).then(|| Duration::from_nanos(total as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_cannot_replace_mains_manifest() {
        let f = crate::testfx::fx();
        f.commit_file("main", Some("main"), PATH, "zone: {limits: {timeout: 1h}}\nagent: {harness: acp}\n");
        f.commit_file("agent/x", Some("main"), PATH, "zone: {inject: [secret]}\nagent: {}\n");
        let m = Manifest::load(&f.bare).unwrap().unwrap();
        assert_eq!(m.agent["harness"], "acp");
        assert!(m.zone.get("inject").is_none());
    }

    #[test]
    fn manifest_preserves_wicket_fields_and_never_delegates_credentials() {
        let good = "image: example/reviewer\nzone:\n  reach: [{host: index.crates.io, methods: [GET, HEAD]}]\n  limits: {timeout: 1h}\nagent:\n  harness: acp\n  models: [anthropic/claude-sonnet-5-6]\n";
        let m = Manifest::parse(good).unwrap();
        assert_eq!(m.image.as_deref(), Some("example/reviewer"));
        assert_eq!(m.zone["limits"]["timeout"], "1h");
        assert_eq!(m.agent["models"][0], "anthropic/claude-sonnet-5-6");
        assert_eq!(m.timeout, Duration::from_secs(3600));
        assert!(Manifest::parse("zone: {}\nagent: {}\n").is_err());
        assert!(Manifest::parse("zone: {limits: {timeout: 1h}, inject: []}\nagent: {}\n").is_err());
        assert!(Manifest::parse("zone: {limits: {timeout: 1h}, delegate_inject: []}\nagent: {}\n").is_err());
        assert!(Manifest::parse("zone: []\nagent: {}\n").is_err());
        assert!(Manifest::parse("zone: {}\n").is_err());
        assert!(Manifest::parse("zone: [unterminated").is_err());
    }

    #[test]
    fn timeout_is_required_positive_and_within_wicket_duration_range() {
        for (s, expected) in [("1h", 3_600_000_000_000), ("1h30m", 5_400_000_000_000),
            ("+1.5s", 1_500_000_000), (".5s", 500_000_000), ("1ms", 1_000_000),
            ("1µs", 1_000), ("1ns", 1), ("2562047h47m16.854775807s", i64::MAX as u64)] {
            assert_eq!(parse_timeout(s), Some(Duration::from_nanos(expected)), "{s}");
        }
        for s in ["", "0", "0s", "-1s", "1", "1d", "1 h", "1.2.3s", "2562047h47m16.854775808s", "9999999999999999999999999999999999999999h"] {
            assert_eq!(parse_timeout(s), None, "{s}");
        }
        for timeout in ["0s", "-1s", "1d", "9999999999999999999999999999999999999999h"] {
            let text = format!("zone: {{limits: {{timeout: {timeout}}}}}\nagent: {{}}\n");
            assert!(Manifest::parse(&text).is_err());
        }
        assert!(Manifest::parse("zone: {limits: {timeout: 10}}\nagent: {}\n").is_err());
    }
}
