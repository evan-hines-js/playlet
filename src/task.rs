use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) const MAX_OUTPUT_BYTES: usize = 64 * 1024;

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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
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
            WireReport::Success { outputs, data } => {
                if let Some(data) = data {
                    ensure!(
                        serde_json::to_vec(data)?.len() <= 8 << 20,
                        "task result exceeds 8 MiB"
                    );
                }
                outputs
            }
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
            ensure!(
                value.len() <= MAX_OUTPUT_BYTES,
                "task output exceeds 64 KiB"
            );
        }
        Ok(Self(wire))
    }
}

impl Report {
    pub fn success(outputs: Outputs) -> Result<Self> {
        WireReport::Success {
            outputs,
            data: None,
        }
        .try_into()
    }

    pub fn failure(message: String, outputs: Outputs) -> Result<Self> {
        WireReport::Failure { message, outputs }.try_into()
    }

    /// Structured result returned by a service that speaks the task report protocol.
    pub fn data(&self) -> Option<&Value> {
        match &self.0 {
            WireReport::Success { data, .. } => data.as_ref(),
            WireReport::Failure { .. } => None,
        }
    }

    pub fn outputs(&self) -> &Outputs {
        match &self.0 {
            WireReport::Success { outputs, .. } | WireReport::Failure { outputs, .. } => outputs,
        }
    }

    pub fn failure_message(&self) -> Option<&str> {
        match &self.0 {
            WireReport::Success { .. } => None,
            WireReport::Failure { message, .. } => Some(message),
        }
    }
}
