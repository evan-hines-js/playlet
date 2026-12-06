use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type Outputs = BTreeMap<String, String>;

/// A terminal report that satisfies the same contract on receipt and on replay.
#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "WireReport")]
pub struct Report(WireReport);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum WireReport {
    Success {
        outputs: Outputs,
    },
    Failure {
        message: String,
        #[serde(default)]
        outputs: Outputs,
    },
}

impl TryFrom<WireReport> for Report {
    type Error = anyhow::Error;

    fn try_from(wire: WireReport) -> Result<Self> {
        let outputs = match &wire {
            WireReport::Success { outputs } => outputs,
            WireReport::Failure { message, outputs } => {
                ensure!(
                    !message.trim().is_empty() && message.len() <= 4096,
                    "invalid failure message"
                );
                outputs
            }
        };
        ensure!(outputs.len() <= 128, "task report exceeds 128 outputs");
        for (key, value) in outputs {
            ensure!(
                !key.is_empty() && key.len() <= 128,
                "invalid task output name"
            );
            ensure!(value.len() <= 64 * 1024, "task output exceeds 64 KiB");
        }
        Ok(Self(wire))
    }
}

impl Report {
    pub fn success(outputs: Outputs) -> Result<Self> {
        WireReport::Success { outputs }.try_into()
    }

    pub fn failure(message: String, outputs: Outputs) -> Result<Self> {
        WireReport::Failure { message, outputs }.try_into()
    }

    pub fn outputs(&self) -> &Outputs {
        match &self.0 {
            WireReport::Success { outputs } | WireReport::Failure { outputs, .. } => outputs,
        }
    }

    pub fn failure_message(&self) -> Option<&str> {
        match &self.0 {
            WireReport::Success { .. } => None,
            WireReport::Failure { message, .. } => Some(message),
        }
    }
}
