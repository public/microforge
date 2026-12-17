//! Seam capabilities and per-repo adapter choices (mf-01i.3).
//!
//! Each seam adapter says what it guarantees (`Capabilities`). A repo's `[repo.<name>]` table in
//! mf.toml names its adapter per seam; without one, mf's own adapters are used, as before. mf
//! reports the checks a repo loses where an adapter doesn't guarantee them, and refuses a config
//! only when it would ask for a rule its adapters cannot keep.

use crate::approvals::{Approvals, MfApprovals};
use crate::change_requests::{ChangeRequests, MfChangeRequests};
use crate::ci_results::{CiNotes, CiResults};
use crate::config::Root;
use crate::refs::{BareRefs, Refs};
use crate::reviews::{RepoReviews, Reviews};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// What an adapter guarantees. A field is false where the adapter cannot keep that check.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Bad pushes are refused by a gate before they land (mf's update hook).
    pub gates_pushes: bool,
    /// Only mf's landing path can move main and protected refs.
    pub only_we_land: bool,
    /// An approval carries a proof anyone can check again, not just a click.
    pub proof: bool,
}

/// One named adapter a seam can choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterSpec {
    pub name: String,
    pub capabilities: Capabilities,
}

impl AdapterSpec {
    pub fn new(name: &str, capabilities: Capabilities) -> Self {
        Self { name: name.to_string(), capabilities }
    }
}

/// The adapters each seam offers. Production has mf's own; tests swap in fakes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    pub refs: Vec<AdapterSpec>,
    pub ci: Vec<AdapterSpec>,
    pub reviews: Vec<AdapterSpec>,
    pub changes: Vec<AdapterSpec>,
    pub approvals: Vec<AdapterSpec>,
}

impl Catalog {
    /// mf's own adapters: the first and only ones in this lane.
    pub fn mf() -> Self {
        let proof = <MfApprovals<'static> as Approvals>::capabilities();
        Self {
            refs: vec![AdapterSpec::new("mf", <BareRefs as Refs>::capabilities())],
            ci: vec![AdapterSpec::new("mf", <CiNotes<'static> as CiResults>::capabilities())],
            reviews: vec![AdapterSpec::new("mf", <RepoReviews as Reviews>::capabilities())],
            changes: vec![AdapterSpec::new("mf", <MfChangeRequests<'static> as ChangeRequests>::capabilities())],
            approvals: vec![AdapterSpec::new("mf-passkey", proof), AdapterSpec::new("mf", proof)],
        }
    }
}

/// A repo's `[repo.<name>]` table in mf.toml. Omitted fields mean mf's adapter.
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepoAdaptersConfig {
    #[serde(default)]
    pub refs: Option<String>,
    #[serde(default)]
    pub ci: Option<String>,
    #[serde(default)]
    pub reviews: Option<String>,
    #[serde(default)]
    pub changes: Option<String>,
    #[serde(default)]
    pub approvals: Option<String>,
    /// A click by a person is enough for human-only paths; without this a non-proof approvals
    /// adapter is refused.
    #[serde(default)]
    pub click_is_enough: bool,
}

/// What one repo's seams resolved to, with the checks it loses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoAdapters {
    pub repo: String,
    pub refs: String,
    pub ci: String,
    pub reviews: String,
    pub changes: String,
    pub approvals: String,
    pub click_is_enough: bool,
    pub capabilities: Capabilities,
    /// Checks mf's own push gate/approvals would keep that these adapters cannot.
    pub losses: Vec<String>,
}

/// The checks a capability set loses.
pub fn losses(c: Capabilities) -> Vec<String> {
    let mut out = Vec::new();
    if !c.gates_pushes {
        out.push("push-time branch scopes".into());
        out.push("LFS pointer check at push".into());
        if !c.only_we_land {
            out.push("only mf lands to main".into());
        }
    }
    if !c.proof {
        out.push("verifiable approval proof".into());
    }
    out
}

fn pick<'a>(repo: &str, seam: &str, chosen: Option<&str>, default: &str, offered: &'a [AdapterSpec]) -> Result<(&'a str, Capabilities)> {
    let name = chosen.unwrap_or(default);
    match offered.iter().find(|a| a.name == name) {
        Some(a) => Ok((a.name.as_str(), a.capabilities)),
        None => bail!(
            "repo {repo}: {seam} adapter {name:?} is not available (known: {})",
            offered.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Resolve one repo's adapter config against a catalog, refusing a rule its adapters can't keep.
pub fn resolve(repo: &str, cfg: &RepoAdaptersConfig, catalog: &Catalog) -> Result<RepoAdapters> {
    let (refs, refs_caps) = pick(repo, "refs", cfg.refs.as_deref(), "mf", &catalog.refs)?;
    let (ci, _) = pick(repo, "ci", cfg.ci.as_deref(), "mf", &catalog.ci)?;
    let (reviews, _) = pick(repo, "reviews", cfg.reviews.as_deref(), "mf", &catalog.reviews)?;
    let (changes, _) = pick(repo, "changes", cfg.changes.as_deref(), "mf", &catalog.changes)?;
    let (approvals, approvals_caps) = pick(repo, "approvals", cfg.approvals.as_deref(), "mf-passkey", &catalog.approvals)?;
    let capabilities = Capabilities {
        gates_pushes: refs_caps.gates_pushes,
        only_we_land: refs_caps.only_we_land,
        proof: approvals_caps.proof,
    };
    // Every repo's policy holds human-only paths: .mf/policy.toml itself is always human-only.
    // Without a proof-giving approvals adapter, keeping that rule needs an explicit click-is-enough.
    if !capabilities.proof && !cfg.click_is_enough {
        bail!(
            "repo {repo}: approvals adapter {approvals:?} gives no verifiable proof, but main's policy has human-only paths (at least .mf/policy.toml); use a proof-giving approvals adapter or set click_is_enough = true"
        );
    }
    Ok(RepoAdapters {
        repo: repo.to_string(),
        refs: refs.to_string(),
        ci: ci.to_string(),
        reviews: reviews.to_string(),
        changes: changes.to_string(),
        approvals: approvals.to_string(),
        click_is_enough: cfg.click_is_enough,
        capabilities,
        losses: losses(capabilities),
    })
}

/// Every `[repo.<name>]` table in the server config, parsed and keyed by repo name.
pub fn tables(path: &Path) -> Result<BTreeMap<String, RepoAdaptersConfig>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let Some(v) = crate::config::serve::optional_section(path, "repo")? else { return Ok(BTreeMap::new()) };
    let table = v.as_table().with_context(|| format!("{}: [repo] must be a table of [repo.<name>]", path.display()))?;
    let mut out = BTreeMap::new();
    for (repo, v) in table {
        crate::config::valid_repo_name(repo).with_context(|| format!("{}: [repo.{repo}]", path.display()))?;
        let cfg: RepoAdaptersConfig = v.clone().try_into().with_context(|| format!("{}: [repo.{repo}]", path.display()))?;
        out.insert(repo.clone(), cfg);
    }
    Ok(out)
}

/// Resolve one repo's config against `catalog` (no table means mf's adapters for every seam).
pub fn for_repo(root: &Root, repo: &str, catalog: &Catalog) -> Result<RepoAdapters> {
    let all = tables(&root.config)?;
    let cfg = all.get(repo).cloned().unwrap_or_default();
    resolve(repo, &cfg, catalog)
}

/// Validate every configured repo table against `catalog` and list what each loses.
pub fn load(root: &Root, catalog: &Catalog) -> Result<Vec<RepoAdapters>> {
    let repos: Vec<String> = tables(&root.config)?.into_keys().collect();
    repos.iter().map(|repo| for_repo(root, repo, catalog)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_with(text: Option<&str>) -> (tempfile::TempDir, Root) {
        let d = tempfile::tempdir().unwrap();
        if let Some(text) = text {
            std::fs::write(d.path().join("mf.toml"), text).unwrap();
        }
        let root = Root::new(d.path());
        (d, root)
    }

    #[test]
    fn default_uses_mf_adapters_and_loses_nothing() {
        let (_d, root) = root_with(None);
        let r = for_repo(&root, "r", &Catalog::mf()).unwrap();
        assert_eq!(r.refs, "mf");
        assert_eq!(r.ci, "mf");
        assert_eq!(r.reviews, "mf");
        assert_eq!(r.changes, "mf");
        assert_eq!(r.approvals, "mf-passkey");
        assert!(r.capabilities.gates_pushes && r.capabilities.only_we_land && r.capabilities.proof);
        assert!(r.losses.is_empty(), "{:?}", r.losses);
    }

    #[test]
    fn a_valid_mixed_config_resolves_and_lists_what_the_repo_loses() {
        let text = r#"
[serve]
listen = "127.0.0.1:0"

[repo.r]
refs = "plain"
ci = "mf"
reviews = "other"
changes = "other"
approvals = "passkey"
"#;
        let (_d, root) = root_with(Some(text));
        let mut catalog = Catalog::mf();
        catalog.refs.push(AdapterSpec::new("plain", Capabilities::default()));
        catalog.reviews.push(AdapterSpec::new("other", Capabilities::default()));
        catalog.changes.push(AdapterSpec::new("other", Capabilities::default()));
        catalog.approvals.push(AdapterSpec::new("passkey", Capabilities { proof: true, ..Default::default() }));
        let all = load(&root, &catalog).unwrap();
        assert_eq!(all.len(), 1);
        let r = &all[0];
        assert_eq!(r.repo, "r");
        assert_eq!((r.refs.as_str(), r.reviews.as_str(), r.changes.as_str(), r.approvals.as_str()), ("plain", "other", "other", "passkey"));
        assert_eq!(r.losses, vec!["push-time branch scopes", "LFS pointer check at push", "only mf lands to main"]);
        assert_eq!(r.capabilities, Capabilities { gates_pushes: false, only_we_land: false, proof: true });
    }

    #[test]
    fn a_click_approval_is_refused_unless_click_is_enough() {
        let text = r#"
[serve]
listen = "127.0.0.1:0"

[repo.r]
approvals = "click"
"#;
        let (_d, root) = root_with(Some(text));
        let mut catalog = Catalog::mf();
        catalog.approvals.push(AdapterSpec::new("click", Capabilities::default()));
        let err = load(&root, &catalog).unwrap_err().to_string();
        assert!(err.contains("no verifiable proof") && err.contains("click_is_enough = true"), "{err}");
        let ok = r#"
[serve]
listen = "127.0.0.1:0"

[repo.r]
approvals = "click"
click_is_enough = true
"#;
        let (_d2, root) = root_with(Some(ok));
        let r = for_repo(&root, "r", &catalog).unwrap();
        assert!(r.click_is_enough);
        assert_eq!(r.losses, vec!["verifiable approval proof"]);
    }

    #[test]
    fn an_unknown_adapter_is_refused() {
        let text = r#"
[serve]
listen = "127.0.0.1:0"

[repo.r]
refs = "github"
"#;
        let (_d, root) = root_with(Some(text));
        let err = load(&root, &Catalog::mf()).unwrap_err().to_string();
        assert!(err.contains("refs adapter \"github\" is not available") && err.contains("known: mf"), "{err}");
    }
}
