use crate::{Attempt, Report, SandboxId, policy::Governance, sandbox::OpenShell};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{num::NonZeroU32, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};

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
    /// Deletion can be retried independently. A validated report, when available,
    /// remains available to the host even if the gateway lost the delete reply.
    #[error("task {task_id}, sandbox {sandbox}: deletion request unconfirmed: {source:#}")]
    Cleanup {
        task_id: String,
        sandbox: SandboxId,
        outcome: Box<Result<ExecutionOutput, ExecutionError>>,
        #[source]
        source: anyhow::Error,
    },
    #[error("invalid task output: {0:#}")]
    Output(#[source] anyhow::Error),
}

/// Workspace transfer for one image invocation. The host owns both archives.
#[derive(Clone, Copy, Default)]
pub struct Workspace<'a> {
    /// Compressed archive to deliver to the guest. An empty slice starts fresh.
    pub restore: &'a [u8],
    /// Request the archive produced by this invocation.
    pub capture: bool,
}

/// Validated workload output, also available inside a cleanup error.
pub struct ExecutionOutput {
    pub report: Report,
    pub checkpoint: Option<Vec<u8>>,
}

impl std::fmt::Debug for ExecutionOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionOutput")
            .field("success", &self.report.failure_message().is_none())
            .field("checkpoint_bytes", &self.checkpoint.as_ref().map(Vec::len))
            .finish_non_exhaustive()
    }
}

pub(crate) const MAX_CHECKPOINT_BYTES: usize = 20 << 20;

#[derive(Clone)]
pub struct Executor {
    governance: Arc<Governance>,
    profile: String,
    constraints: crate::constraints::Constraints,
    timeout: NonZeroU32,
    gateway: OpenShell,
    registered_image: Option<String>,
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

    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn constrained(mut self, constraints: crate::constraints::Constraints) -> Self {
        self.constraints = constraints;
        self
    }

    /// Allocate an address before dispatch, for hosts that recover after restart.
    pub fn attempt(&self) -> Attempt<'_> {
        Attempt {
            executor: self,
            id: SandboxId::allocate(),
        }
    }

    /// Retry a deletion against the same gateway and workspace as the attempt.
    pub async fn request_deletion(&self, sandbox: &SandboxId) -> Result<()> {
        self.gateway.request_deletion(sandbox.as_str()).await
    }

    /// Admit a service and execute its configured command. Only the task ID and input are passed on stdin.
    pub async fn execute(
        &self,
        service: &str,
        task_id: &str,
        input: &serde_json::Value,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Report, ExecutionError> {
        Ok(self
            .execute_with_workspace(service, task_id, input, Workspace::default(), progress)
            .await?
            .report)
    }

    /// Execute with invocation-local workspace input and output. The host chooses
    /// whether to persist a returned checkpoint, including on a task failure report.
    pub async fn execute_with_workspace(
        &self,
        service: &str,
        task_id: &str,
        input: &serde_json::Value,
        workspace: Workspace<'_>,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<ExecutionOutput, ExecutionError> {
        self.attempt()
            .execute(service, task_id, input, workspace, progress)
            .await
    }

    fn request_body(
        &self,
        task_id: &str,
        input: &serde_json::Value,
        workspace: Workspace<'_>,
    ) -> Result<Vec<u8>, ExecutionError> {
        let mut envelope = serde_json::json!({"task_id":task_id,"input":input});
        if workspace.capture || !workspace.restore.is_empty() {
            if self.registered_image.is_none() {
                return Err(ExecutionError::Refused(anyhow::anyhow!(
                    "workspace transfer requires the registered image launcher"
                )));
            }
            if workspace.restore.len() > MAX_CHECKPOINT_BYTES {
                return Err(ExecutionError::Refused(anyhow::anyhow!(
                    "workspace archive exceeds 20 MiB"
                )));
            }
            envelope["checkpoint"] = serde_json::json!({"save":workspace.capture,"archive":STANDARD.encode(workspace.restore)});
        }
        serde_json::to_vec(&envelope).map_err(|e| ExecutionError::Refused(e.into()))
    }

    fn seconds_remaining(&self) -> Result<u32, ExecutionError> {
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
        Ok(seconds)
    }

    pub(crate) async fn run(
        &self,
        name: SandboxId,
        service: &str,
        task_id: &str,
        input: &serde_json::Value,
        workspace: Workspace<'_>,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<ExecutionOutput, ExecutionError> {
        let mut launch = self
            .governance
            .launch(&self.profile, service, &self.constraints.labels)
            .map_err(ExecutionError::Refused)?;
        self.constraints
            .apply(&mut launch.settings.policy)
            .map_err(ExecutionError::Refused)?;
        let launcher = self
            .registered_image
            .as_deref()
            .filter(|_| launch.entry.program == "/playlet-task");
        if let Some(image) = launcher {
            crate::image::validate_input(input, image).map_err(ExecutionError::Refused)?;
        }
        let body = self.request_body(task_id, input, workspace)?;
        if launcher.is_some() && body.len() > 36 << 20 {
            return Err(ExecutionError::Refused(anyhow::anyhow!(
                "image launcher input exceeds 36 MiB"
            )));
        }
        let seconds = self.seconds_remaining()?;
        let progress = observe(progress);
        let task_id = task_id.to_owned();
        let gateway = self.gateway.clone();
        let image = self.registered_image.clone();
        let capture = workspace.capture;
        // The sandbox owner survives cancellation of the caller until it has requested deletion.
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let deadline = Duration::from_secs(seconds.into());
            let execution = gateway.execute(
                name.as_str(),
                launch,
                body,
                seconds,
                image.as_deref(),
                capture,
                &progress,
            );
            let outcome = tokio::select! {
                _ = tx.closed() => Err(ExecutionError::Unconfirmed(anyhow::anyhow!("caller cancelled"))),
                result = tokio::time::timeout(deadline, execution) => result.unwrap_or_else(|_| {
                    Err(ExecutionError::Unconfirmed(anyhow::anyhow!("reached {seconds}s deadline")))
                }),
            };
            progress("Releasing sandbox");
            let cleanup = gateway.request_deletion(name.as_str()).await;
            let outcome = outcome.map_err(|e| match e {
                ExecutionError::Unconfirmed(e) => ExecutionError::Unconfirmed(
                    e.context(format!("task {task_id}, sandbox {name}")),
                ),
                other => other,
            });
            let result = match cleanup {
                Ok(()) => outcome,
                Err(source) => Err(ExecutionError::Cleanup {
                    task_id,
                    sandbox: name,
                    outcome: Box::new(outcome),
                    source,
                }),
            };
            if let Err(Err(error @ ExecutionError::Cleanup { .. })) = tx.send(result) {
                eprintln!("{error}");
            }
        });
        rx.await.map_err(|_| {
            ExecutionError::Unconfirmed(anyhow::anyhow!("sandbox owner ended without an outcome"))
        })?
    }
}

// User callbacks may block or panic. Only the observer waits for them. The owner
// continues to enforce deadlines, drain the guest and request deletion.
fn observe(
    callback: impl Fn(&str) + Send + Sync + 'static,
) -> impl Fn(&str) + Send + Sync + 'static {
    let (tx, mut rx) = mpsc::channel::<String>(64);
    tokio::spawn(async move {
        let mut callback = callback;
        while let Some(message) = rx.recv().await {
            let delivered = tokio::task::spawn_blocking(move || {
                callback(&message);
                callback
            })
            .await;
            let Ok(next) = delivered else { break };
            callback = next;
        }
    });
    move |message| {
        let _ = tx.try_send(message.to_owned());
    }
}
