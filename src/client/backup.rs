//! `mf backup status` asked of the server.

use super::Client;
use anyhow::{Context, Result};

impl Client {
    pub fn backup_status(&self) -> Result<()> {
        if self.json {
            println!("{}", serde_json::to_string_pretty(&self.get(PATH)?)?);
        } else {
            print!("{}", self.backup_status_text()?);
        }
        Ok(())
    }

    /// The server's answer, in the words it prints on its own machine.
    pub(crate) fn backup_status_text(&self) -> Result<String> {
        let st: crate::scrub::BackupStatus = serde_json::from_value(self.get(PATH)?).context("reading the server's backup status")?;
        Ok(st.text())
    }
}

const PATH: &str = "/api/backup/status";
