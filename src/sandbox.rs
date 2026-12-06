//! OpenShell is the only execution backend. Only the admitted profile can construct argv.
use crate::ExecutionError as Fault;
use crate::{
    ExecutionOutput, Outputs, Report,
    policy::{ImageSource, Launch, OutputFormat},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};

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
pub(crate) struct OpenShell(pub PathBuf);

fn result(format: OutputFormat, bytes: Vec<u8>) -> Result<Report> {
    match format {
        OutputFormat::Text => Report::success(Outputs::from([(
            "result".into(),
            String::from_utf8(bytes)?,
        )])),
        OutputFormat::Report => Ok(serde_json::from_slice(&bytes)?),
    }
}

impl OpenShell {
    fn command(&self, operation: &str) -> Command {
        let mut cmd = Command::new(&self.0);
        cmd.kill_on_drop(true)
            .args(["sandbox", operation])
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    fn create(&self, name: &str, policy: &Path, launch: &Launch, seconds: u32) -> Result<Command> {
        let conf = &launch.settings;
        let mut cmd = self.command("create");
        cmd.args(["--name", name, "--policy"]).arg(policy).args([
            "--no-auto-providers",
            "--no-tty",
            "--restart-policy=never",
        ]);
        cmd.arg(match &launch.source {
            ImageSource::RegisteredImage => anyhow::bail!("Image slot has no pinned revision"),
            ImageSource::StagedImage(path) => format!("--from={}", path.display()),
            ImageSource::Image(image) => format!("--from={image}"),
            ImageSource::Template(name) => format!("--template={name}"),
            ImageSource::RootfsArchive(file) => format!("--from=/usr/local/share/playlet/{file}"),
        });
        if let Some(t) = conf.provision_timeout_seconds {
            cmd.arg(format!("--timeout={}", t.get().min(seconds)));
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
        if matches!(launch.source, ImageSource::StagedImage(_)) {
            // Attach to the canonical process. OpenShell exec needs a shell in the
            // workload filesystem even when --no-login-shell is requested.
            cmd.arg("--")
                .arg(&launch.entry.program)
                .args(&launch.entry.args)
                .stderr(Stdio::inherit());
        } else {
            cmd.args([
                "--detach",
                "--no-keep",
                "--",
                "/bin/sleep",
                &seconds.to_string(),
            ]);
        }
        cmd.stdout(Stdio::null());
        Ok(cmd)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn execute(
        &self,
        name: &str,
        mut launch: Launch,
        body: Vec<u8>,
        seconds: u32,
        image: Option<&str>,
        capture: bool,
        progress: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<ExecutionOutput, Fault> {
        let dir = tempfile::tempdir().map_err(|e| Fault::Provision(e.into()))?;
        let policy = dir.path().join("policy.json");
        let bytes =
            serde_json::to_vec(&launch.settings.policy).map_err(|e| Fault::Provision(e.into()))?;
        std::fs::write(&policy, bytes).map_err(|e| Fault::Provision(e.into()))?;
        if let Some(reference) = image {
            progress("Preparing image filesystem");
            let archive = dir.path().join("workload.tar.gz");
            crate::image::stage(reference, &archive)
                .await
                .map_err(Fault::Provision)?;
            launch.source = ImageSource::StagedImage(archive);
        }
        let mut create = self
            .create(name, &policy, &launch, seconds)
            .map_err(Fault::Provision)?;
        if image.is_some() {
            progress("Starting sandbox");
            return image_exchange(create, body, capture, progress).await;
        }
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
            &seconds.to_string(),
            "--",
        ])
        .arg(&launch.entry.program)
        .args(&launch.entry.args);
        let bytes = exchange(cmd, body, None, 1 << 20).await?;
        Ok(ExecutionOutput {
            report: result(launch.entry.output, bytes).map_err(Fault::Output)?,
            checkpoint: None,
        })
    }

    /// A successful CLI exit acknowledges that OpenShell owns deletion, including pending cleanup.
    pub async fn request_deletion(&self, name: &str) -> Result<()> {
        let mut delete = self.command("delete");
        delete.arg(name).stdout(Stdio::null());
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
    let mut results = output
        .split(|b| *b == b'\n')
        .filter_map(|line| line.strip_prefix(b"PLAYLET_RESULT "));
    let report = match (results.next(), results.next()) {
        (Some(line), None) => serde_json::from_slice(line).map_err(|e| Fault::Output(e.into()))?,
        _ => {
            return Err(Fault::Output(anyhow::anyhow!(
                "expected one result from the image process"
            )));
        }
    };
    let checkpoint = if capture {
        Some(read_checkpoint(&output)?)
    } else {
        None
    };
    Ok(ExecutionOutput { report, checkpoint })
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
            match stdin.write_all(&body).await {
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
                if output[offset..].trim_ascii() == b"PLAYLET_STARTED"
                    && let Some(notify) = progress
                {
                    notify("Running image command");
                } else if let Some(payload) = output[offset..].strip_prefix(b"PLAYLET_PROGRESS ")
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

fn read_checkpoint(output: &[u8]) -> Result<Vec<u8>, Fault> {
    use crate::executor::MAX_CHECKPOINT_BYTES;
    let mut archive = Vec::new();
    for chunk in output
        .split(|b| *b == b'\n')
        .filter_map(|line| line.strip_prefix(b"PLAYLET_STATE "))
    {
        archive.extend_from_slice(chunk.trim_ascii_end());
    }
    if archive.is_empty() || archive.len() > MAX_CHECKPOINT_BYTES.div_ceil(3) * 4 {
        return Err(Fault::Output(anyhow::anyhow!(
            "missing or oversized workspace checkpoint"
        )));
    }
    let bytes = STANDARD
        .decode(archive)
        .map_err(|e| Fault::Output(e.into()))?;
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err(Fault::Output(anyhow::anyhow!("workspace exceeds 20 MiB")));
    }
    Ok(bytes)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn progress_cannot_hide_a_truncated_transfer() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'PLAYLET_PROGRESS hello\\n'; printf '%080d' 1"]);
        let result = exchange(command, vec![], Some(&|_| {}), 64).await;
        assert!(matches!(result, Err(Fault::Output(_))));
    }
}
