use crate::{Report, policy::Governance, sandbox::OpenShell};
use anyhow::{Result, ensure};
use std::{num::NonZeroU32, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::oneshot;

/// A refused task has not been dispatched. An unconfirmed outcome needs reconciliation before retry.
#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error("task refused: {0:#}")]
    Refused(#[source] anyhow::Error),
    #[error("sandbox provisioning failed: {0:#}")]
    Provision(#[source] anyhow::Error),
    #[error("sandbox dispatch failed: {0:#}")]
    Dispatch(#[source] anyhow::Error),
    #[error("sandbox outcome unconfirmed: {0:#}")]
    Unconfirmed(#[source] anyhow::Error),
    #[error("invalid task output: {0:#}")]
    Output(#[source] anyhow::Error),
}

#[derive(Clone)]
pub struct Executor {
    governance: Arc<Governance>,
    profile: String,
    constraints: crate::constraints::Constraints,
    timeout: NonZeroU32,
    gateway: OpenShell,
    registered_image: Option<String>,
    checkpoint: Option<crate::sandbox::Checkpoint>,
}

impl Executor {
    /// Configure an executor from a trusted host profile.
    pub fn new(
        governance: Governance,
        profile: String,
        timeout: NonZeroU32,
        openshell: PathBuf,
    ) -> Result<Self> {
        ensure!(governance.has_worker(&profile), "unknown worker profile");
        Ok(Self {
            governance: Arc::new(governance),
            profile,
            constraints: Default::default(),
            timeout,
            gateway: OpenShell(openshell),
            registered_image: None,
            checkpoint: None,
        })
    }

    pub fn policy_assignments(&self) -> Result<serde_json::Value> {
        self.governance.assignments(&self.profile)
    }

    /// Create a task-local binding. Shared profiles and other concurrent jobs are untouched.
    pub fn with_image(&self, image: &str, paths: &[&str]) -> Result<Self> {
        let mut bound = self.clone();
        Arc::make_mut(&mut bound.governance).bind_image(&bound.profile, image, paths)?;
        bound.registered_image = Some(image.into());
        Ok(bound)
    }

    pub fn with_checkpoint(mut self, data: Arc<std::sync::Mutex<String>>, save: bool) -> Self {
        self.checkpoint = Some(crate::sandbox::Checkpoint { data, save });
        self
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn constrained(mut self, constraints: crate::constraints::Constraints) -> Self {
        self.constraints = constraints;
        self
    }

    /// Admit a service and execute its configured command. Only the task ID and input are passed on stdin.
    pub async fn execute(
        &self,
        service: &str,
        task_id: &str,
        input: &serde_json::Value,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Report, ExecutionError> {
        let mut launch = self
            .governance
            .admit(&self.profile)
            .and_then(|admission| admission.into_launch(service))
            .map_err(ExecutionError::Refused)?;
        self.constraints
            .apply(&mut launch.settings.policy)
            .map_err(ExecutionError::Refused)?;
        launch.labels.extend(self.constraints.labels.clone());
        let body = serde_json::to_vec(&serde_json::json!({"task_id":task_id,"input":input}))
            .map_err(|e| ExecutionError::Refused(e.into()))?;
        let mut seconds = self.timeout.get();
        if let Some(expires) = self.constraints.expires_at {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let remaining = u64::try_from(expires)
                .unwrap_or_default()
                .saturating_sub(now);
            seconds = remaining.min(u64::from(seconds)) as u32;
            if seconds == 0 {
                return Err(ExecutionError::Refused(anyhow::anyhow!(
                    "admission expired"
                )));
            }
        }
        let name = OpenShell::sandbox_name();
        let task_id = task_id.to_owned();
        let gateway = self.gateway.clone();
        let image = self.registered_image.clone();
        let checkpoint = self.checkpoint.clone();
        // The sandbox owner survives cancellation of the caller until it has requested deletion.
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let result = tokio::select! {
                _ = tx.closed() => None,
                res = tokio::time::timeout(Duration::from_secs(seconds.into()),
                    gateway.execute(&name, launch, body, seconds, image.as_deref(), checkpoint.as_ref(), &progress)) => Some(res),
            };
            progress("Releasing sandbox");
            if !gateway.request_deletion(&name).await {
                let error =
                    anyhow::anyhow!("task {task_id}, sandbox {name}: deletion request unconfirmed");
                eprintln!("{error}");
                let _ = tx.send(Err(ExecutionError::Unconfirmed(error)));
                return;
            }
            let Some(result) = result else { return };
            let outcome = result.unwrap_or_else(|_| {
                Err(ExecutionError::Unconfirmed(anyhow::anyhow!(
                    "reached {seconds}s deadline"
                )))
            });
            let outcome = outcome.map_err(|e| match e {
                ExecutionError::Unconfirmed(e) => ExecutionError::Unconfirmed(
                    e.context(format!("task {task_id}, sandbox {name}")),
                ),
                other => other,
            });
            let _ = tx.send(outcome);
        });
        rx.await.map_err(|_| {
            ExecutionError::Unconfirmed(anyhow::anyhow!("sandbox owner ended without an outcome"))
        })?
    }
}
