//! OpenShell is the only execution backend. Only the admitted profile can construct argv.
use crate::RunError as Fault;
use crate::capture::{Capture, Progress};
use crate::{
    Bytes, ExecutionOutput, Outputs, Report, WorkspaceExport,
    policy::{
        CreateRetry, DirectSource, Entrypoint, Isolation, Launch, LaunchSource, OutputFormat,
    },
    task::TEXT_RESULT,
};
use crate::{deadline::Deadline, protocol};
use anyhow::{Context, Result, ensure};

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

/// Where worker images keep the rootfs archives a profile can select.
const ROOTFS_DIR: &str = "/usr/local/share/playlet";
/// The policy and image archive a sandbox is created from, in its staging directory.
const POLICY_FILE: &str = "policy.json";
const IMAGE_ARCHIVE: &str = "workload.tar.gz";
/// How long OpenShell has to answer a gateway info or deletion request.
const DELETE_TIMEOUT: Duration = Duration::from_secs(30);

/// Stdout a service command may transfer, including progress records the host consumes.
fn service_transfer_limit(format: OutputFormat) -> Bytes {
    match format {
        OutputFormat::Text => Bytes::mib(1),
        // A report carries up to its structured result plus outputs and framing.
        OutputFormat::Report => Bytes::mib(9),
    }
}

/// Stdout an image invocation may transfer, including its checkpoint frames.
fn image_transfer_limit(export: WorkspaceExport) -> Bytes {
    match export {
        WorkspaceExport::Discard => Bytes::mib(1),
        WorkspaceExport::Archive => Bytes::mib(32),
    }
}

#[derive(Clone)]
pub(crate) struct OpenShell {
    pub binary: PathBuf,
    pub target: crate::GatewayTarget,
}

fn result(format: OutputFormat, bytes: Vec<u8>) -> Result<Report> {
    match format {
        OutputFormat::Text => Report::success(Outputs::from([(
            TEXT_RESULT.into(),
            String::from_utf8(bytes)?,
        )])),
        OutputFormat::Report => Ok(serde_json::from_slice(&bytes)?),
    }
}

fn bounded_command(cmd: &mut Command, deadline: Deadline) -> &mut Command {
    cmd.args([
        "/bin/sh",
        "-c",
        include_str!("direct-deadline.sh"),
        "playlet",
    ])
    .arg(deadline.unix_ms.to_string())
}

impl OpenShell {
    pub(crate) fn cli(&self) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.kill_on_drop(true)
            .env_remove("OPENSHELL_GATEWAY")
            .env_remove("OPENSHELL_GATEWAY_INSECURE")
            .env("OPENSHELL_GATEWAY_ENDPOINT", self.target.endpoint())
            .env("OPENSHELL_WORKSPACE", self.target.workspace())
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    fn command(&self, operation: &str) -> Command {
        let mut cmd = self.cli();
        cmd.args(["sandbox", operation]);
        cmd
    }

    fn create(
        &self,
        name: &str,
        policy: &Path,
        launch: &Launch,
        deadline: Deadline,
        source: &str,
    ) -> Command {
        let conf = &launch.settings;
        let mut cmd = self.command("create");
        cmd.args(["--name", name, "--policy"]).arg(policy).args([
            "--no-auto-providers",
            "--no-tty",
            "--restart-policy=never",
        ]);
        cmd.arg(source);
        if let Some(t) = conf.provision_timeout_seconds {
            cmd.arg(format!("--timeout={}", t.get().min(deadline.seconds)));
        }
        match conf.create_retry {
            Some(CreateRetry::Disabled) => {
                cmd.arg("--no-create-retry");
            }
            Some(CreateRetry::TimeoutSeconds(n)) => {
                cmd.arg(format!("--create-retry-timeout={n}"));
            }
            None => {}
        }
        for (flag, value) in [("cpu", &conf.cpu), ("memory", &conf.memory)] {
            if let Some(value) = value {
                cmd.arg(format!("--{flag}={value}"));
            }
        }
        if let Some(mode) = conf.approval_mode {
            cmd.arg(format!("--approval-mode={}", mode.as_str()));
        }
        if let Some(n) = conf.gpu {
            cmd.arg(format!("--gpu={n}"));
        }
        if let Some(driver) = &conf.driver_config {
            cmd.arg(format!("--driver-config-json={driver}"));
        }
        for p in &conf.providers {
            cmd.arg(format!("--provider={p}"));
        }
        for (flag, map) in [
            ("label", &launch.labels),
            ("annotation", &conf.annotations),
            ("env", &conf.environment),
        ] {
            for (k, v) in map {
                cmd.arg(format!("--{flag}={k}={v}"));
            }
        }
        if matches!(launch.source, LaunchSource::Registered { .. }) {
            // Attach to the canonical process. OpenShell exec needs a shell in the
            // workload filesystem even when --no-login-shell is requested.
            cmd.arg("--")
                .arg(&launch.entry.program)
                .arg(deadline.unix_ms.to_string())
                .stderr(Stdio::inherit());
        } else {
            cmd.args(["--detach", "--no-keep", "--"]);
            bounded_command(&mut cmd, deadline).args(["/bin/sleep", "infinity"]);
        }
        cmd.stdout(Stdio::null());
        cmd
    }

    /// The isolation this gateway's compute driver provides. A gateway runs
    /// every sandbox on its one driver.
    async fn isolation(&self) -> Result<Isolation> {
        let mut info = self.cli();
        info.args(["gateway", "info", "--output", "json"])
            .stdout(Stdio::piped());
        let output = tokio::time::timeout(DELETE_TIMEOUT, info.output())
            .await
            .context("OpenShell gateway info timed out")?
            .context("run OpenShell gateway info")?;
        ensure!(
            output.status.success(),
            "OpenShell gateway info exited with {}",
            output.status
        );
        let info: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let drivers = info["compute_drivers"]
            .as_array()
            .context("gateway info names no compute driver")?;
        let [driver] = drivers.as_slice() else {
            anyhow::bail!("gateway runs {} compute drivers, not one", drivers.len());
        };
        let name = driver["name"].as_str().unwrap_or_default();
        Isolation::of_driver(name).with_context(|| {
            format!("compute driver {name:?} provides no isolation Playlet admits")
        })
    }

    pub(crate) async fn prepare(
        &self,
        name: &str,
        launch: Launch,
        lifetime: Deadline,
        progress: Observer,
    ) -> Result<Prepared, Fault> {
        let provided = self.isolation().await.map_err(Fault::Provision)?;
        if provided != launch.settings.isolation {
            return Err(Fault::Provision(anyhow::anyhow!(
                "the profile requires {} isolation; this gateway provides {provided}",
                launch.settings.isolation
            )));
        }
        let dir = tempfile::tempdir().map_err(|e| Fault::Provision(e.into()))?;
        let policy = dir.path().join(POLICY_FILE);
        let bytes =
            serde_json::to_vec(&launch.settings.policy).map_err(|e| Fault::Provision(e.into()))?;
        std::fs::write(&policy, bytes).map_err(|e| Fault::Provision(e.into()))?;
        let mut create = match &launch.source {
            LaunchSource::Registered { image, export } => {
                progress("Preparing image filesystem");
                let archive = dir.path().join(IMAGE_ARCHIVE);
                crate::image::stage(image.as_str(), &archive)
                    .await
                    .map_err(Fault::Provision)?;
                let source = format!("--from={}", archive.display());
                let create = self.create(name, &policy, &launch, lifetime, &source);
                progress("Starting sandbox");
                return Ok(Prepared::Image {
                    command: Box::new(create),
                    export: *export,
                    staging: dir,
                });
            }
            LaunchSource::Direct(source) => {
                let flag = match source {
                    DirectSource::Image(image) => format!("--from={}", image.as_str()),
                    DirectSource::Template(name) => format!("--template={name}"),
                    DirectSource::RootfsArchive(file) => {
                        format!("--from={ROOTFS_DIR}/{file}")
                    }
                };
                self.create(name, &policy, &launch, lifetime, &flag)
            }
        };
        let status = create
            .status()
            .await
            .map_err(|e| Fault::Provision(e.into()))?;
        if !status.success() {
            return Err(Fault::Provision(anyhow::anyhow!(
                "OpenShell create exited with {status}"
            )));
        }
        Ok(Prepared::Service(Box::new(ServiceSandbox {
            supervisor: crate::supervisor::Supervisor::connect(self, name)
                .await
                .map_err(Fault::Provision)?,
            entry: launch.entry,
            commands: Mutex::new(CommandState::Open(0)),
            deadline: lifetime,
            progress,
        })))
    }

    /// A successful CLI exit acknowledges that OpenShell owns deletion, including pending cleanup.
    pub async fn request_deletion(&self, sandbox: &crate::SandboxId) -> Result<()> {
        ensure!(
            sandbox.target() == &self.target,
            "sandbox belongs to a different gateway or workspace"
        );
        let mut delete = self.command("delete");
        delete.arg(sandbox.as_str()).stdout(Stdio::null());
        let status = tokio::time::timeout(DELETE_TIMEOUT, delete.status())
            .await
            .context("OpenShell delete timed out")?
            .context("run OpenShell delete")?;
        ensure!(status.success(), "OpenShell delete exited with {status}");
        Ok(())
    }
}

pub(crate) type Observer = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) enum Prepared {
    Image {
        command: Box<Command>,
        export: WorkspaceExport,
        staging: tempfile::TempDir,
    },
    Service(Box<ServiceSandbox>),
}

impl Prepared {
    pub(crate) async fn once(
        self,
        body: Vec<u8>,
        progress: Progress<'_>,
    ) -> Result<ExecutionOutput, Fault> {
        match self {
            Self::Image {
                command,
                export,
                staging,
            } => {
                let output = image_exchange(*command, body, export, progress).await;
                drop(staging);
                output
            }
            Self::Service(session) => {
                session
                    .dispatch(body, session.deadline, std::future::pending())
                    .await
            }
        }
    }
}

/// A handle to the admitted service in a live sandbox, valid until the host's work
/// returns. Clones share one session. Concurrent commands share its workspace,
/// entrypoint and lifetime. Losing a command receipt closes the session to further
/// dispatch, and so does the end of the host's work.
#[derive(Clone)]
pub struct ServiceSession(Arc<ServiceSandbox>);

impl ServiceSession {
    pub(crate) fn open(sandbox: ServiceSandbox) -> Self {
        Self(Arc::new(sandbox))
    }

    /// End the session. True when every command it dispatched has a confirmed outcome.
    pub(crate) fn close(&self) -> bool {
        let mut state = self.0.commands.lock().unwrap();
        let confirmed = matches!(*state, CommandState::Open(0));
        *state = CommandState::Closed;
        confirmed
    }

    /// Run one command, bounded by both the supplied timeout and the sandbox lifetime.
    pub async fn execute(
        &self,
        task_id: &str,
        input: &serde_json::Value,
        timeout: std::num::NonZeroU32,
    ) -> Result<ExecutionOutput, Fault> {
        self.execute_until(task_id, input, timeout, std::future::pending())
            .await
    }

    /// Request termination when `cancel` resolves. Keep polling this call to receive
    /// the supervisor's exit receipt. Dropping it leaves the outcome unconfirmed.
    pub async fn execute_until(
        &self,
        task_id: &str,
        input: &serde_json::Value,
        timeout: std::num::NonZeroU32,
        cancel: impl Future<Output = ()> + Send,
    ) -> Result<ExecutionOutput, Fault> {
        let body = crate::Invocation::Service(input)
            .encode(task_id)
            .map_err(Fault::Dispatch)?;
        let deadline = self.0.deadline.limit(timeout).map_err(Fault::Dispatch)?;
        self.0.dispatch(body, deadline, cancel).await
    }
}

/// The admitted service in a live sandbox, before and while a session holds it.
pub(crate) struct ServiceSandbox {
    supervisor: crate::supervisor::Supervisor,
    entry: Entrypoint,
    commands: Mutex<CommandState>,
    deadline: Deadline,
    progress: Observer,
}

enum CommandState {
    Open(usize),
    Unconfirmed,
    Closed,
}

// The receipt belongs to the dispatch future. Dropping the future after it starts
// may leave a remote process running, even when another channel has a clean exit.
struct PendingCommand<'a> {
    commands: &'a Mutex<CommandState>,
    confirmed: bool,
}

impl Drop for PendingCommand<'_> {
    fn drop(&mut self) {
        let mut state = self.commands.lock().unwrap();
        if let CommandState::Open(active) = &mut *state {
            if self.confirmed {
                *active -= 1;
            } else {
                *state = CommandState::Unconfirmed;
            }
        }
    }
}

impl ServiceSandbox {
    async fn dispatch(
        &self,
        body: Vec<u8>,
        deadline: Deadline,
        cancel: impl Future<Output = ()> + Send,
    ) -> Result<ExecutionOutput, Fault> {
        let mut pending = {
            let mut state = self.commands.lock().unwrap();
            let active = match &mut *state {
                CommandState::Open(active) => active,
                CommandState::Unconfirmed => {
                    return Err(Fault::Unconfirmed(anyhow::anyhow!(
                        "prior sandbox command has no confirmed outcome"
                    )));
                }
                CommandState::Closed => {
                    return Err(Fault::Dispatch(anyhow::anyhow!(
                        "service session closed when its work returned"
                    )));
                }
            };
            *active += 1;
            PendingCommand {
                commands: &self.commands,
                confirmed: false,
            }
        };
        let output = self.run_command(&self.entry, body, deadline, cancel).await;
        pending.confirmed = matches!(
            output,
            Ok(_) | Err(Fault::CommandTimedOut | Fault::CommandCanceled)
        );
        output
    }

    async fn run_command(
        &self,
        entry: &Entrypoint,
        body: Vec<u8>,
        deadline: Deadline,
        cancel: impl Future<Output = ()> + Send,
    ) -> Result<ExecutionOutput, Fault> {
        let notify = match entry.output {
            OutputFormat::Text => None,
            OutputFormat::Report => Some(&*self.progress),
        };
        let bytes = self
            .supervisor
            .execute(
                entry,
                body,
                Capture::new(service_transfer_limit(entry.output), notify),
                deadline,
                self.deadline,
                cancel,
            )
            .await?;
        Ok(ExecutionOutput {
            report: result(entry.output, bytes).map_err(Fault::Output)?,
            checkpoint: None,
        })
    }
}

async fn image_exchange(
    cmd: Command,
    body: Vec<u8>,
    export: WorkspaceExport,
    progress: Progress<'_>,
) -> Result<ExecutionOutput, Fault> {
    let output = exchange(cmd, body, Some(progress), image_transfer_limit(export)).await?;
    image_output(&output, export).map_err(Fault::Output)
}

fn image_output(output: &[u8], export: WorkspaceExport) -> Result<ExecutionOutput> {
    let archived = export == WorkspaceExport::Archive;
    let mut archive = Vec::new();
    let mut report = None;
    for line in output.split(|&b| b == b'\n') {
        if let Some(frame) = line.strip_prefix(protocol::RESULT.as_bytes()) {
            ensure!(report.is_none(), "duplicate image result");
            report = Some(serde_json::from_slice(frame)?);
        } else if let Some(chunk) = line.strip_prefix(protocol::STATE.as_bytes()) {
            ensure!(archived && report.is_none(), "unexpected checkpoint frame");
            let chunk = chunk.trim_ascii_end();
            ensure!(!chunk.is_empty(), "empty checkpoint frame");
            archive.extend_from_slice(chunk);
        }
    }
    Ok(ExecutionOutput {
        report: report.context("missing image result")?,
        checkpoint: archived
            .then(|| crate::CheckpointArchive::decode(&archive))
            .transpose()?,
    })
}

async fn exchange(
    mut cmd: Command,
    body: Vec<u8>,
    progress: Option<Progress<'_>>,
    limit: Bytes,
) -> Result<Vec<u8>, Fault> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Fault::Dispatch(e.into()))?;
    let mut stdin = child.stdin.take().expect("configured piped stdin");
    let mut stdout = child.stdout.take().expect("configured piped stdout");
    let mut output = Capture::new(limit, progress);

    tokio::try_join!(
        async move {
            let write = stdin.write_all(&body).await;
            drop(stdin);
            match write {
                Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
                other => other,
            }
        },
        async {
            let mut buffer = [0; 8192];
            loop {
                let count = stdout.read(&mut buffer).await?;
                if count == 0 {
                    break;
                }
                output.push(&buffer[..count]);
            }
            Ok(())
        }
    )
    .map_err(|e| Fault::Unconfirmed(e.into()))?;
    let status = child
        .wait()
        .await
        .map_err(|e| Fault::Unconfirmed(e.into()))?;
    if !status.success() {
        // The CLI uses the same exit channel for transport errors and guest failures.
        return Err(Fault::Unconfirmed(anyhow::anyhow!(
            "OpenShell exec exited with {status}"
        )));
    }
    output.finish()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn image_frame_histories_accept_exactly_one_terminal_result() {
        // Three-byte chunks concatenate without padding.
        for len in 0..=4 {
            for bits in 0..1usize << len {
                check_frame_history(len, bits);
            }
        }
    }

    fn check_frame_history(len: usize, bits: usize) {
        let result = "PLAYLET_RESULT {\"status\":\"success\",\"outputs\":{}}";
        let frames: Vec<_> = (0..len)
            .map(|i| {
                if bits & (1 << i) == 0 {
                    result
                } else {
                    "PLAYLET_STATE bmV3"
                }
            })
            .collect();
        let stream = frames.join("\n");
        let complete =
            frames.last() == Some(&result) && frames.iter().filter(|&&f| f == result).count() == 1;
        assert_eq!(
            image_output(stream.as_bytes(), WorkspaceExport::Discard).is_ok(),
            complete && len == 1,
            "{stream}"
        );
        assert_eq!(
            image_output(stream.as_bytes(), WorkspaceExport::Archive).is_ok(),
            complete && len > 1,
            "{stream}"
        );
    }

    #[tokio::test]
    async fn progress_cannot_hide_a_truncated_transfer() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'PLAYLET_PROGRESS hello\\n'; printf '%080d' 1"]);
        let result = exchange(command, vec![], Some(&|_| {}), Bytes::new(64)).await;
        assert!(matches!(result, Err(Fault::Output(_))));
    }
}
