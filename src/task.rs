use crate::Bytes;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// The largest value of one named output, and of the image references a report echoes.
pub(crate) const MAX_OUTPUT_VALUE: Bytes = Bytes::kib(64);
const MAX_OUTPUTS: usize = 128;
const MAX_OUTPUT_NAME: Bytes = Bytes::new(128);
/// The largest structured result a service can return.
pub(crate) const MAX_RESULT_DATA: Bytes = Bytes::mib(8);
const MAX_FAILURE_MESSAGE: Bytes = Bytes::kib(4);
/// The output key holding a text service's stdout.
#[cfg(feature = "executor")]
pub(crate) const TEXT_RESULT: &str = "result";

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
                        serde_json::to_vec(data)?.len() <= MAX_RESULT_DATA.get(),
                        "task result exceeds {MAX_RESULT_DATA}"
                    );
                }
                outputs
            }
            WireReport::Failure { message, outputs } => {
                ensure!(
                    !message.trim().is_empty() && message.len() <= MAX_FAILURE_MESSAGE.get(),
                    "invalid failure message"
                );
                outputs
            }
        };
        ensure!(
            outputs.len() <= MAX_OUTPUTS,
            "task report exceeds {MAX_OUTPUTS} outputs"
        );
        for (key, value) in outputs {
            ensure!(
                !key.is_empty() && key.len() <= MAX_OUTPUT_NAME.get(),
                "invalid task output name"
            );
            ensure!(
                value.len() <= MAX_OUTPUT_VALUE.get(),
                "task output exceeds {MAX_OUTPUT_VALUE}"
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
