//! A host can persist a cleanup address before dispatching an invocation.
use crate::{ExecutionError, ExecutionOutput, Executor, Workspace};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct SandboxId(String);

impl SandboxId {
    pub(crate) fn allocate() -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        Self(format!("pl-{}", &id[16..]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SandboxId {
    type Error = anyhow::Error;

    fn try_from(name: String) -> Result<Self> {
        ensure!(
            name.strip_prefix("pl-")
                .is_some_and(|suffix| suffix.len() == 16
                    && suffix
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))),
            "invalid Playlet sandbox name"
        );
        Ok(Self(name))
    }
}

impl fmt::Display for SandboxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A fresh, single-use attempt. Only the cleanup address can be deserialized.
pub struct Attempt<'a> {
    pub(crate) executor: &'a Executor,
    pub(crate) id: SandboxId,
}

impl Attempt<'_> {
    pub fn sandbox_id(&self) -> &SandboxId {
        &self.id
    }

    pub async fn execute(
        self,
        service: &str,
        task_id: &str,
        input: &serde_json::Value,
        workspace: Workspace<'_>,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<ExecutionOutput, ExecutionError> {
        self.executor
            .run(self.id, service, task_id, input, workspace, progress)
            .await
    }
}
