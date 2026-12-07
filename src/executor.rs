use crate::{
    Attempt, CheckpointArchive, Report, SandboxId, UnixSeconds, WorkloadProgress, WorkspaceExport,
    deadline::Deadline,
    policy::{Governance, Launch, Registration},
    sandbox::{Observer, OpenShell, Prepared},
};
use anyhow::{Result, ensure};
use std::{num::NonZeroU32, path::PathBuf, sync::Arc};
use tokio::sync::{mpsc, oneshot};

/// A refused task has not been dispatched. An unconfirmed outcome needs reconciliation before retry.
#[derive(Debug, thiserror::Error)]
pub enum ExecutionError<T = ExecutionOutput> {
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
        outcome: Box<Result<T, RunError>>,
        #[source]
        source: anyhow::Error,
    },
}

/// Failures possible after admission, before requesting deletion.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The supervisor confirmed termination of this command on its own channel.
    #[error("sandbox command timed out and its termination was confirmed")]
    CommandTimedOut,
    #[error("sandbox command canceled and its termination was confirmed")]
    CommandCanceled,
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
    /// Whether to return the archive produced by this invocation.
    pub export: WorkspaceExport,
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
        progress: WorkloadProgress,
    },
}

impl Invocation<'_> {
    pub(crate) fn encode(&self, task_id: &str) -> Result<Vec<u8>> {
        use crate::protocol::{Envelope, ImageInput, WorkspaceTransfer};
        let task_id = task_id.to_owned();
        match self {
            Self::Service(input) => Envelope { task_id, input }.encode(),
            Self::Image {
                command,
                variables,
                workspace,
                progress,
            } => Envelope {
                task_id,
                input: ImageInput {
                    task: *command,
                    variables: *variables,
                    progress: *progress,
                    workspace: WorkspaceTransfer {
                        restore: workspace.restore.cloned(),
                        export: workspace.export,
                    },
                },
            }
            .encode_image_frame(),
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
        target: crate::GatewayTarget,
    ) -> Result<Self> {
        ensure!(governance.has_worker(&profile), "unknown worker profile");
        Ok(Self {
            governance: Arc::new(governance),
            profile,
            constraints: Default::default(),
            timeout,
            gateway: OpenShell {
                binary: openshell,
                target,
            },
        })
    }

    pub fn policy_assignments(&self) -> Result<crate::policy::Admission> {
        self.governance.admit(&self.profile)
    }

    /// Operator view of this profile's base OpenShell policy and matching rules.
    /// The serialized admission receipt stays limited to the decision and expiry.
    pub fn policy_preview(&self) -> Result<serde_json::Value> {
        self.governance.policy_preview(&self.profile)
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
            id: SandboxId::allocate(self.gateway.target.clone()),
        }
    }

    fn expiry(&self, launch: &Launch) -> Option<UnixSeconds> {
        self.constraints
            .expires_at
            .into_iter()
            .chain(launch.expires_at)
            .min()
    }

    /// Retry a deletion against the same gateway and workspace as the attempt.
    pub async fn request_deletion(&self, sandbox: &SandboxId) -> Result<()> {
        self.gateway.request_deletion(sandbox).await
    }

    pub(crate) async fn run(
        &self,
        name: SandboxId,
        service: &str,
        task_id: &str,
        invocation: Invocation<'_>,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<ExecutionOutput, ExecutionError> {
        let body = invocation
            .encode(task_id)
            .map_err(ExecutionError::Refused)?;
        let launch = self
            .admit(
                service,
                match invocation {
                    Invocation::Image {
                        command, workspace, ..
                    } => Some(Registration {
                        image: &command.spec().image,
                        export: workspace.export,
                    }),
                    Invocation::Service(_) => None,
                },
            )
            .map_err(ExecutionError::Refused)?;
        self.with_sandbox(
            name,
            task_id,
            launch,
            progress,
            move |sandbox, observe| async move { sandbox.once(body, &*observe).await },
        )
        .await
    }

    pub(crate) fn admit(
        &self,
        service: &str,
        registration: Option<Registration<'_>>,
    ) -> Result<Launch> {
        self.governance
            .launch(&self.profile, service, &self.constraints, registration)
    }

    pub(crate) async fn with_sandbox<T, F>(
        &self,
        name: SandboxId,
        task_id: &str,
        launch: Launch,
        progress: impl Fn(&str) + Send + Sync + 'static,
        run: impl FnOnce(Prepared, Observer) -> F + Send + 'static,
    ) -> Result<T, ExecutionError<T>>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, RunError>> + Send + 'static,
    {
        let deadline =
            Deadline::new(self.timeout, self.expiry(&launch)).map_err(ExecutionError::Refused)?;
        let progress: Observer = Arc::new(observe(progress));
        let task_id = task_id.to_owned();
        let gateway = self.gateway.clone();
        // The sandbox owner survives cancellation of the caller until it has requested deletion.
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let mut work = tokio::task::JoinSet::new();
            let (execution_gateway, sandbox_name) = (gateway.clone(), name.as_str().to_owned());
            let observer = progress.clone();
            work.spawn(async move {
                let sandbox = execution_gateway
                    .prepare(&sandbox_name, launch, deadline, observer.clone())
                    .await?;
                run(sandbox, observer).await
            });
            let outcome = tokio::select! {
                _ = tx.closed() => Err(RunError::Unconfirmed(anyhow::anyhow!("caller cancelled"))),
                _ = tokio::time::sleep_until(deadline.host) => Err(RunError::Unconfirmed(anyhow::anyhow!("reached execution deadline"))),
                result = work.join_next() => match result {
                    Some(Ok(result)) => result,
                    _ => Err(RunError::Unconfirmed(anyhow::anyhow!("sandbox operation ended without an outcome"))),
                },
            };
            work.shutdown().await;
            progress("Releasing sandbox");
            let cleanup = gateway.request_deletion(&name).await;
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

/// Progress messages queued for a slow callback. Further messages are dropped.
const PROGRESS_BACKLOG: usize = 64;

// User callbacks may block or panic. Only the observer waits for them. The owner
// continues to enforce deadlines, drain the guest and request deletion.
fn observe(
    callback: impl Fn(&str) + Send + Sync + 'static,
) -> impl Fn(&str) + Send + Sync + 'static {
    let (tx, mut rx) = mpsc::channel::<String>(PROGRESS_BACKLOG);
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
