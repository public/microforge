//! Tags: `mf tag create` and `mf tag list`.

use super::{Client, enc};
use anyhow::Result;
use serde_json::json;

impl Client {
    pub fn tag_list(&self, repo: &str) -> Result<()> {
        let v = self.get(&format!("/api/repos/{}/tags", enc(repo)))?;
        self.print(&v, |v| {
            let tags = v.as_array().cloned().unwrap_or_default();
            if tags.is_empty() {
                return "no tags".to_string();
            }
            tags.iter()
                .map(|t| {
                    let sha = t["sha"].as_str().unwrap_or("");
                    format!("{} {} {}", t["tag"].as_str().unwrap_or(""), &sha[..12.min(sha.len())], t["message"].as_str().unwrap_or("")).trim_end().to_string()
                })
                .collect::<Vec<_>>()
                .join("\n")
        });
        Ok(())
    }

    pub fn tag_create(&self, repo: &str, name: &str, rev: Option<&str>, message: Option<&str>) -> Result<()> {
        let v = self.post(&format!("/api/repos/{}/tags", enc(repo)), json!({ "name": name, "rev": rev, "message": message }))?;
        self.print(&v, |v| {
            let sha = v["sha"].as_str().unwrap_or("");
            let mut out = format!("tagged {} at {}", v["tag"].as_str().unwrap_or(""), &sha[..12.min(sha.len())]);
            if let Some(why) = v["chosen"].as_str() {
                out.push_str(&format!(" ({why})"));
            }
            for r in v["released"].as_array().into_iter().flatten() {
                out.push_str(&format!("\nreleased {} {}: {} {}'s files, unchanged ({})", r["package"].as_str().unwrap_or("?"), r["version"].as_str().unwrap_or("?"), r["from"]["package"].as_str().unwrap_or("?"), &r["from"]["version"].as_str().unwrap_or("?")[..12.min(r["from"]["version"].as_str().unwrap_or("").len())], r["files"].as_array().into_iter().flatten().filter_map(|f| f.as_str()).collect::<Vec<_>>().join(", ")));
            }
            out
        });
        Ok(())
    }
}
