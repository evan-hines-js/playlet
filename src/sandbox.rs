//! OpenShell is the only execution backend. Only the admitted profile can construct argv.
use crate::RunError as Fault;
use crate::{
    ExecutionOutput, Outputs, Report,
    policy::{DirectSource, Launch, LaunchSource, OutputFormat},
};
use crate::{deadline::Deadline, protocol};
use anyhow::{Context, Result, ensure};

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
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
    fn command(&self, operation: &str) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.kill_on_drop(true)
            .env_remove("OPENSHELL_GATEWAY")
            .env_remove("OPENSHELL_GATEWAY_INSECURE")
            .env("OPENSHELL_GATEWAY_ENDPOINT", self.target.endpoint())
            .env("OPENSHELL_WORKSPACE", self.target.workspace())
            .args(["sandbox", operation])
            .stdin(Stdio::null())
            .stderr(Stdio::null());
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

    pub async fn execute(
        &self,
        name: &str,
        launch: Launch,
        body: Vec<u8>,
        deadline: Deadline,
        progress: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<ExecutionOutput, Fault> {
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
                return image_exchange(create, body, *capture, progress).await;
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
        let mut cmd = self.command("exec");
        cmd.args([
            "--name",
            name,
            "--no-login-shell",
            "--no-tty",
            "--timeout",
            &deadline.seconds.to_string(),
            "--",
        ]);
        bounded_command(&mut cmd, deadline)
            .arg(&launch.entry.program)
            .args(&launch.entry.args);
        let (notify, limit) = match launch.entry.output {
            OutputFormat::Text => (None, 1 << 20),
            OutputFormat::Report => (Some(progress), 9 << 20),
        };
        let bytes = exchange(cmd, body, notify, limit).await?;
        Ok(ExecutionOutput {
            report: result(launch.entry.output, bytes).map_err(Fault::Output)?,
            checkpoint: None,
        })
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

type Progress<'a> = &'a (dyn Fn(&str) + Send + Sync);
async fn exchange(
    mut cmd: Command,
    body: Vec<u8>,
    progress: Option<Progress<'_>>,
    max: u64,
) -> Result<Vec<u8>, Fault> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Fault::Dispatch(e.into()))?;
    let mut stdin = child.stdin.take().expect("configured piped stdin");
    let mut stdout = child.stdout.take().expect("configured piped stdout");
    let mut output = Vec::new();
    let mut received = 0u64;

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
            let mut stream = BufReader::new((&mut stdout).take(max + 1));
            loop {
                let offset = output.len();
                let count = stream.read_until(b'\n', &mut output).await?;
                received += count as u64;
                if count == 0 || received > max {
                    break;
                }
                if output[offset..].trim_ascii() == protocol::STARTED.as_bytes()
                    && let Some(notify) = progress
                {
                    notify("Running image command");
                    output.truncate(offset);
                } else if let Some(payload) =
                    output[offset..].strip_prefix(protocol::PROGRESS.as_bytes())
                    && let Some(notify) = progress
                    && let Ok(message) = std::str::from_utf8(payload.trim_ascii_end())
                {
                    notify(&format!("Workload progress {message}"));
                    output.truncate(offset);
                }
            }
            if received > max {
                // Keep draining so that a full pipe cannot hide the terminal exit.
                tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await?;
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
    if received > max {
        return Err(Fault::Output(anyhow::anyhow!(
            "sandbox output exceeded its transfer limit"
        )));
    }
    Ok(output)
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
