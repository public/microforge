//! Recover an unclear spawn from wicket's delegation ledger. An absence or unreadable answer is
//! not evidence that the spawn never happened: the caller keeps looking until its deadline.

use anyhow::{Result, bail};
use serde_json::Value;

/// Do not derive Debug: these are gateway-returned identities, not log text.
#[allow(dead_code)]
pub(super) struct Identity {
    pub principal: String,
    pub run: String,
    pub delegation: String,
}

/// Find exactly one delegation for a reserved name. Reject duplicates, partial identity fields
/// and invalid answers without echoing the gateway response. Binding separately rechecks that no
/// identity contains a feed secret and atomically pins it to the reserved attempt.
#[allow(dead_code)]
pub(super) fn delegation(raw: &str, name: &str) -> Result<Option<Identity>> {
    let doc: Value = serde_json::from_str(raw).map_err(|_| anyhow::anyhow!("unreadable reviewer delegation list"))?;
    let list = doc.get("delegations").and_then(Value::as_array).ok_or_else(|| anyhow::anyhow!("unreadable reviewer delegation list"))?;
    let mut found = None;
    for item in list.iter().filter(|v| v.get("name").and_then(Value::as_str) == Some(name)) {
        if found.is_some() { bail!("ambiguous reviewer delegation name"); }
        let field = |key| item.get(key).and_then(Value::as_str).filter(|v| !v.trim().is_empty())
            .map(str::to_owned).ok_or_else(|| anyhow::anyhow!("incomplete reviewer delegation"));
        found = Some(Identity { principal: field("principal")?, run: field("run")?, delegation: field("delegation")? });
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lookup_requires_one_complete_matching_delegation() {
        let one = json!({"delegations": [
            {"name":"other", "principal":"p0", "run":"r0", "delegation":"d0"},
            {"name":"review-1", "principal":"p1", "run":"r1", "delegation":"d1", "state":"reported"}
        ]}).to_string();
        let id = delegation(&one, "review-1").unwrap().unwrap();
        assert_eq!((&*id.principal, &*id.run, &*id.delegation), ("p1", "r1", "d1"));
        assert!(delegation(&one, "absent").unwrap().is_none());
        assert!(delegation("{}", "review-1").is_err());
        assert!(delegation("invalid", "review-1").is_err());
        let partial = json!({"delegations":[{"name":"review-1", "principal":"p1", "run":"", "delegation":"d1"}]}).to_string();
        assert!(delegation(&partial, "review-1").is_err());
        let duplicate = json!({"delegations":[
            {"name":"review-1", "principal":"p1", "run":"r1", "delegation":"d1"},
            {"name":"review-1", "principal":"p2", "run":"r2", "delegation":"d2"}
        ]}).to_string();
        assert!(delegation(&duplicate, "review-1").is_err());
    }
}
