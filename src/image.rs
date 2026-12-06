//! Prepare one guest filesystem from a pinned registry manifest. The VM driver
//! owns the boot kernel, disk cache, and overlay. The host never unpacks layers.
use anyhow::{Context, Result, ensure};
use std::{path::Path, process::Stdio};
use tokio::{process::Command, sync::Semaphore};
static EXPORTS: Semaphore = Semaphore::const_new(2);

pub(crate) async fn stage(reference: &str, archive: &Path) -> Result<()> {
    let _permit = EXPORTS.acquire().await?;
    let crane = std::env::var_os("PLAYLET_CRANE").unwrap_or_else(|| "crane".into());
    let packer =
        std::env::var_os("PLAYLET_ROOTFS_TOOL").unwrap_or_else(|| "playlet-image-rootfs".into());
    let launcher = std::env::var_os("PLAYLET_GUEST_LAUNCHER")
        .unwrap_or_else(|| "/usr/local/libexec/playlet/playlet-task".into());
    let limit = std::env::var("PLAYLET_IMAGE_MAX_BYTES").unwrap_or_else(|_| "2147483648".into());
    let mut exporter = Command::new(crane)
        .args(["export", "--platform", "linux/amd64", "--", reference, "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Start OCI filesystem export")?;
    let stream: Stdio = exporter
        .stdout
        .take()
        .context("Missing OCI export stream")?
        .try_into()?;
    let target = std::fs::File::create_new(archive)?;
    let mut pack = Command::new(packer)
        .arg(launcher)
        .arg(limit)
        .stdin(stream)
        .stdout(target)
        .kill_on_drop(true)
        .spawn()
        .context("Start image archive writer")?;
    let (exported, packed) = tokio::try_join!(exporter.wait(), pack.wait())?;
    ensure!(
        exported.success() && packed.success(),
        "Preparing {reference} failed (registry {exported}, archive writer {packed})"
    );
    Ok(())
}

/// Check the guest protocol before performing registry or gateway I/O.
pub(crate) fn validate_input(input: &serde_json::Value, reference: &str) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Invocation {
        handle: String,
        task: crate::ImageCommand,
        #[serde(default, rename = "progress")]
        _progress: bool,
    }
    use serde::Deserialize;
    let invocation = Invocation::deserialize(input)
        .map_err(|_| anyhow::anyhow!("invalid image launcher input"))?;
    ensure!(
        invocation.handle.len() <= 64 * 1024,
        "image handle exceeds report limit"
    );
    ensure!(
        invocation.task.image == reference,
        "launcher image differs from the registered digest"
    );
    invocation.task.validate()
}
