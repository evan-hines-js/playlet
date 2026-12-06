//! A host can persist a cleanup address before dispatching an invocation.
use crate::{ExecutionError, ExecutionOutput, Executor, Invocation};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The physical gateway and workspace authorized by the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "TargetFields")]
pub struct GatewayTarget {
    endpoint: String,
    workspace: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetFields {
    endpoint: String,
    workspace: String,
}

impl TryFrom<TargetFields> for GatewayTarget {
    type Error = anyhow::Error;

    fn try_from(fields: TargetFields) -> Result<Self> {
        Self::new(&fields.endpoint, &fields.workspace)
    }
}

impl GatewayTarget {
    pub fn new(endpoint: &str, workspace: &str) -> Result<Self> {
        let url = url::Url::parse(endpoint).context("invalid gateway endpoint")?;
        ensure!(
            (endpoint.starts_with("http://") || endpoint.starts_with("https://"))
                && !endpoint
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "expected a gateway HTTP(S) endpoint without credentials, query or fragment"
        );
        ensure!(
            workspace.len() <= 19
                && workspace.split('-').all(|part| !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
            "invalid OpenShell workspace"
        );
        Ok(Self {
            // OpenShell matches TLS metadata by URL, including an explicit default port.
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            workspace: workspace.to_owned(),
        })
    }

    pub fn from_env() -> Result<Self> {
        let endpoint = std::env::var("OPENSHELL_GATEWAY_ENDPOINT")
            .context("set OPENSHELL_GATEWAY_ENDPOINT to the registered gateway URL")?;
        let workspace = match std::env::var("OPENSHELL_WORKSPACE") {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => "default".into(),
            Err(error) => return Err(error.into()),
        };
        Self::new(&endpoint, &workspace)
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
    pub fn workspace(&self) -> &str {
        &self.workspace
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxId {
    target: GatewayTarget,
    name: SandboxName,
}

impl SandboxId {
    pub(crate) fn allocate(target: GatewayTarget) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        Self {
            target,
            name: SandboxName(format!("pl-{}", &id[16..])),
        }
    }

    pub fn target(&self) -> &GatewayTarget {
        &self.target
    }
    pub fn as_str(&self) -> &str {
        &self.name.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
struct SandboxName(String);

impl TryFrom<String> for SandboxName {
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
        write!(
            f,
            "{}/{}/{}",
            self.target.endpoint(),
            self.target.workspace(),
            self.as_str()
        )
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
        invocation: Invocation<'_>,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<ExecutionOutput, ExecutionError> {
        self.executor
            .run(self.id, service, task_id, invocation, progress)
            .await
    }
}
