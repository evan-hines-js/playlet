//! OpenShell is the only execution backend. Only the admitted profile can construct argv.
use crate::RunError as Fault;
use crate::capture::{Capture, Progress};
use crate::{
    ExecutionOutput, Outputs, Report,
    policy::{DirectSource, Entrypoint, Launch, LaunchSource, OutputFormat},
};
use crate::{deadline::Deadline, protocol};
use anyhow::{Context, Result, ensure};

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

#[derive(Clone)]
pub(crate) struct OpenShell {
    pub binary: PathBuf,
    pub target: crate::GatewayTarget,
}

fn result(format: OutputFormat, bytes: Vec<u8>) -> Result<Report> {
    match format {
        OutputFormat::Text => Report::success(Outputs::from([(
            "result".into(),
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
        match conf.create_retry_seconds {
            Some(0) => {
                cmd.arg("--no-create-retry");
            }
            Some(n) => {
                cmd.arg(format!("--create-retry-timeout={n}"));
            }
            None => {}
        }
        for (flag, value) in [
            ("cpu", &conf.cpu),
            ("memory", &conf.memory),
            ("approval-mode", &conf.approval_mode),
        ] {
            if let Some(value) = value {
                cmd.arg(format!("--{flag}={value}"));
            }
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

    pub(crate) async fn prepare(
        &self,
        name: &str,
        launch: Launch,
        deadline: Deadline,
        progress: Observer,
    ) -> Result<Prepared, Fault> {
        let dir = tempfile::tempdir().map_err(|e| Fault::Provision(e.into()))?;
        let policy = dir.path().join("policy.json");
        let bytes =
            serde_json::to_vec(&launch.settings.policy).map_err(|e| Fault::Provision(e.into()))?;
        std::fs::write(&policy, bytes).map_err(|e| Fault::Provision(e.into()))?;
        let mut create = match &launch.source {
            LaunchSource::Registered { image, capture } => {
                progress("Preparing image filesystem");
                let archive = dir.path().join("workload.tar.gz");
                crate::image::stage(image.as_str(), &archive)
                    .await
                    .map_err(Fault::Provision)?;
                let source = format!("--from={}", archive.display());
                let create = self.create(name, &policy, &launch, deadline, &source);
                progress("Starting sandbox");
                return Ok(Prepared::Image {
                    command: Box::new(create),
                    capture: *capture,
                    staging: dir,
                });
            }
            LaunchSource::Direct(source) => {
                let flag = match source {
                    DirectSource::Image(image) => format!("--from={}", image.as_str()),
                    DirectSource::Template(name) => format!("--template={name}"),
                    DirectSource::RootfsArchive(file) => {
                        format!("--from=/usr/local/share/playlet/{file}")
                    }
                };
                self.create(name, &policy, &launch, deadline, &flag)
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
        Ok(Prepared::Service(Box::new(ServiceSession {
            supervisor: crate::supervisor::Supervisor::connect(self, name)
                .await
                .map_err(Fault::Provision)?,
            entry: launch.entry,
            commands: Mutex::new(CommandState::Open(0)),
            deadline,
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
        let status = tokio::time::timeout(Duration::from_secs(30), delete.status())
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
        capture: bool,
        staging: tempfile::TempDir,
    },
    Service(Box<ServiceSession>),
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
                capture,
                staging,
            } => {
                let output = image_exchange(*command, body, capture, progress).await;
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

/// A single admitted service in a live sandbox. Concurrent commands share its workspace,
/// entrypoint and lifetime. Losing a command receipt closes the session to further dispatch.
pub struct ServiceSession {
    supervisor: crate::supervisor::Supervisor,
    entry: Entrypoint,
    commands: Mutex<CommandState>,
    deadline: Deadline,
    progress: Observer,
}

enum CommandState {
    Open(usize),
    Unconfirmed,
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

impl ServiceSession {
    pub(crate) fn available(&self) -> bool {
        matches!(*self.commands.lock().unwrap(), CommandState::Open(0))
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
        let deadline = self.deadline.limit(timeout).map_err(Fault::Dispatch)?;
        self.dispatch(body, deadline, cancel).await
    }

    async fn dispatch(
        &self,
        body: Vec<u8>,
        deadline: Deadline,
        cancel: impl Future<Output = ()> + Send,
    ) -> Result<ExecutionOutput, Fault> {
        let mut pending = {
            let mut state = self.commands.lock().unwrap();
            let CommandState::Open(active) = &mut *state else {
                return Err(Fault::Unconfirmed(anyhow::anyhow!(
                    "prior sandbox command has no confirmed outcome"
                )));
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
        let (notify, limit) = match entry.output {
            OutputFormat::Text => (None, 1 << 20),
            OutputFormat::Report => (Some(&*self.progress), 9 << 20),
        };
        let bytes = self
            .supervisor
            .execute(
                entry,
                body,
                Capture::new(limit, notify),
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
    capture: bool,
    progress: Progress<'_>,
) -> Result<ExecutionOutput, Fault> {
    let max = if capture { 32 << 20 } else { 1 << 20 };
    let output = exchange(cmd, body, Some(progress), max).await?;
    image_output(&output, capture).map_err(Fault::Output)
}

fn image_output(output: &[u8], capture: bool) -> Result<ExecutionOutput> {
    let mut archive = Vec::new();
    let mut report = None;
    for line in output.split(|&b| b == b'\n') {
        if let Some(frame) = line.strip_prefix(protocol::RESULT.as_bytes()) {
            ensure!(report.is_none(), "duplicate image result");
            report = Some(serde_json::from_slice(frame)?);
        } else if let Some(chunk) = line.strip_prefix(protocol::STATE.as_bytes()) {
            ensure!(capture && report.is_none(), "unexpected checkpoint frame");
            let chunk = chunk.trim_ascii_end();
            ensure!(!chunk.is_empty(), "empty checkpoint frame");
            archive.extend_from_slice(chunk);
        }
    }
    Ok(ExecutionOutput {
        report: report.context("missing image result")?,
        checkpoint: capture
            .then(|| crate::CheckpointArchive::decode(&archive))
            .transpose()?,
    })
}

async fn exchange(
    mut cmd: Command,
    body: Vec<u8>,
    progress: Option<Progress<'_>>,
    max: usize,
) -> Result<Vec<u8>, Fault> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Fault::Dispatch(e.into()))?;
    let mut stdin = child.stdin.take().expect("configured piped stdin");
    let mut stdout = child.stdout.take().expect("configured piped stdout");
    let mut output = Capture::new(max, progress);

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
            image_output(stream.as_bytes(), false).is_ok(),
            complete && len == 1,
            "{stream}"
        );
        assert_eq!(
            image_output(stream.as_bytes(), true).is_ok(),
            complete && len > 1,
            "{stream}"
        );
    }

    #[tokio::test]
    async fn progress_cannot_hide_a_truncated_transfer() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'PLAYLET_PROGRESS hello\\n'; printf '%080d' 1"]);
        let result = exchange(command, vec![], Some(&|_| {}), 64).await;
        assert!(matches!(result, Err(Fault::Output(_))));
    }
}
