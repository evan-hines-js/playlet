use crate::CheckpointArchive;
use crate::{Attempt, Report, SandboxId, policy::Governance, sandbox::OpenShell};
use anyhow::{Result, ensure};
use std::{num::NonZeroU32, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};

/// A refused task has not been dispatched. An unconfirmed outcome needs reconciliation before retry.
#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error("task refused: {0:#}")]
    Refused(#[source] anyhow::Error),
    #[error(transparent)]
    Run(#[from] RunError),
    /// Deletion can be retried independently. A validated report, when available,
    /// remains available to the host even if the gateway lost the delete reply.
    #[error("task {task_id}, sandbox {sandbox}: deletion request unconfirmed: {source:#}")]
    Cleanup {
        task_id: String,
        sandbox: SandboxId,
        outcome: Box<Result<ExecutionOutput, RunError>>,
        #[source]
        source: anyhow::Error,
    },
}

/// Failures possible after admission, before requesting deletion.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("sandbox provisioning failed: {0:#}")]
    Provision(#[source] anyhow::Error),
    #[error("sandbox dispatch failed: {0:#}")]
    Dispatch(#[source] anyhow::Error),
    #[error("sandbox outcome unconfirmed: {0:#}")]
    Unconfirmed(#[source] anyhow::Error),
    #[error("invalid task output: {0:#}")]
    Output(#[source] anyhow::Error),
}

/// Workspace transfer for one image invocation. The host owns both archives.
#[derive(Clone, Copy, Default)]
pub struct Workspace<'a> {
    /// Compressed archive to deliver to the guest. Omit to start fresh.
    pub restore: Option<&'a CheckpointArchive>,
    /// Request the archive produced by this invocation.
    pub capture: bool,
}

/// Validated workload output, also available inside a cleanup error.
pub struct ExecutionOutput {
    pub report: Report,
    pub checkpoint: Option<CheckpointArchive>,
}

impl std::fmt::Debug for ExecutionOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionOutput")
            .field("success", &self.report.failure_message().is_none())
            .field(
                "checkpoint_bytes",
                &self.checkpoint.as_ref().map(|c| c.as_bytes().len()),
            )
            .finish_non_exhaustive()
    }
}

/// Select a profile-owned service or supply a trusted registration for an image slot.
#[derive(Clone, Copy)]
pub enum Invocation<'a> {
    Service(&'a serde_json::Value),
    Image {
        command: &'a crate::ImageCommand,
        variables: Option<&'a serde_json::Value>,
        workspace: Workspace<'a>,
        progress: bool,
    },
}

impl Invocation<'_> {
    fn encode(&self, task_id: &str) -> Result<Vec<u8>> {
        use crate::protocol::{Checkpoint, Envelope, ImageInput};
        let task_id = task_id.to_owned();
        match self {
            Self::Service(input) => Envelope {
                task_id,
                input,
                checkpoint: None,
            }
            .encode(),
            Self::Image {
                command,
                variables,
                workspace,
                progress,
            } => {
                let checkpoint =
                    (workspace.capture || workspace.restore.is_some()).then(|| Checkpoint {
                        archive: workspace.restore.cloned(),
                        save: workspace.capture,
                    });
                Envelope {
                    task_id,
                    checkpoint,
                    input: ImageInput {
                        task: *command,
                        variables: *variables,
                        progress: *progress,
                    },
                }
                .encode_image_frame()
            }
        }
    }
}

#[derive(Clone)]
pub struct Executor {
    governance: Arc<Governance>,
    profile: String,
    constraints: crate::constraints::Constraints,
    timeout: NonZeroU32,
    gateway: OpenShell,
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
        })
    }

    pub fn policy_assignments(&self) -> Result<serde_json::Value> {
        self.governance.assignments(&self.profile)
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn constrained(mut self, constraints: crate::constraints::Constraints) -> Result<Self> {
        self.constraints = self.constraints.combine(constraints)?;
        Ok(self)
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

    fn execution_window(&self, policy_expiry: Option<i64>) -> Result<Duration, ExecutionError> {
        let timeout = Duration::from_secs(self.timeout.get().into());
        let Some(end) = self
            .constraints
            .expires_at
            .into_iter()
            .chain(policy_expiry)
            .min()
        else {
            return Ok(timeout);
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| ExecutionError::Refused(e.into()))?;
        let remaining = Duration::from_secs(end.try_into().unwrap_or(0)).saturating_sub(now);
        if remaining.is_zero() {
            return Err(ExecutionError::Refused(anyhow::anyhow!(
                "admission expired"
            )));
        }
        Ok(timeout.min(remaining))
    }

    pub(crate) async fn run(
        &self,
        name: SandboxId,
        service: &str,
        task_id: &str,
        invocation: Invocation<'_>,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<ExecutionOutput, ExecutionError> {
        let launch = self
            .governance
            .launch(&self.profile, service, &self.constraints, &invocation)
            .map_err(ExecutionError::Refused)?;
        let body = invocation
            .encode(task_id)
            .map_err(ExecutionError::Refused)?;
        let window = self.execution_window(launch.expires_at)?;
        let deadline = tokio::time::Instant::now() + window;
        let seconds = window.as_secs_f64().ceil() as u32;
        let progress = observe(progress);
        let task_id = task_id.to_owned();
        let gateway = self.gateway.clone();
        // The sandbox owner survives cancellation of the caller until it has requested deletion.
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let execution = gateway.execute(name.as_str(), launch, body, seconds, &progress);
            let outcome = tokio::select! {
                _ = tx.closed() => Err(RunError::Unconfirmed(anyhow::anyhow!("caller cancelled"))),
                result = tokio::time::timeout_at(deadline, execution) => result.unwrap_or_else(|_| {
                    Err(RunError::Unconfirmed(anyhow::anyhow!("reached {seconds}s deadline")))
                }),
            };
            progress("Releasing sandbox");
            let cleanup = gateway.request_deletion(name.as_str()).await;
            let outcome = outcome.map_err(|e| match e {
                RunError::Unconfirmed(e) => {
                    RunError::Unconfirmed(e.context(format!("task {task_id}, sandbox {name}")))
                }
                other => other,
            });
            let result = match cleanup {
                Ok(()) => outcome.map_err(ExecutionError::Run),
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
            RunError::Unconfirmed(anyhow::anyhow!("sandbox owner ended without an outcome"))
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
