//! Command selected by the trusted host for the registered-image launcher.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct ImageCommand {
    pub image: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    pub workdir: String,
}

impl ImageCommand {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.command.first().is_some_and(|exe| !exe.is_empty())
                && self.command.iter().all(|arg| !arg.contains('\0')),
            "image command needs an executable and valid arguments"
        );
        ensure!(
            !self.workdir.is_empty() && !self.workdir.contains('\0'),
            "invalid image working directory"
        );
        for entry in &self.env {
            ensure!(
                entry
                    .split_once('=')
                    .is_some_and(|(name, _)| !name.is_empty())
                    && !entry.contains('\0'),
                "invalid image environment entry"
            );
        }
        Ok(())
    }
}
