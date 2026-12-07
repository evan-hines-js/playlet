//! Prepare one guest filesystem from a pinned registry manifest. The VM driver
//! owns the boot kernel, disk cache, and overlay. The host never unpacks layers.
use crate::Bytes;
use anyhow::{Context, Result, ensure};
use std::{path::Path, process::Stdio};
use tokio::{process::Command, sync::Semaphore};

/// Image exports that may stream from registries at once.
const CONCURRENT_EXPORTS: usize = 2;
static EXPORTS: Semaphore = Semaphore::const_new(CONCURRENT_EXPORTS);
/// The platform of every guest filesystem.
const PLATFORM: &str = "linux/amd64";
/// The largest unpacked image filesystem, unless the host sets `PLAYLET_IMAGE_MAX_BYTES`.
const DEFAULT_IMAGE_LIMIT: Bytes = Bytes::mib(2048);
const DEFAULT_GUEST_LAUNCHER: &str = "/usr/local/libexec/playlet/playlet-task";

pub(crate) async fn stage(reference: &str, archive: &Path) -> Result<()> {
    let _permit = EXPORTS.acquire().await?;
    let crane = std::env::var_os("PLAYLET_CRANE").unwrap_or_else(|| "crane".into());
    let packer =
        std::env::var_os("PLAYLET_ROOTFS_TOOL").unwrap_or_else(|| "playlet-image-rootfs".into());
    let launcher =
        std::env::var_os("PLAYLET_GUEST_LAUNCHER").unwrap_or_else(|| DEFAULT_GUEST_LAUNCHER.into());
    let limit = match std::env::var("PLAYLET_IMAGE_MAX_BYTES") {
        Ok(value) => Bytes::new(
            value
                .parse()
                .context("PLAYLET_IMAGE_MAX_BYTES must be a byte count")?,
        ),
        Err(std::env::VarError::NotPresent) => DEFAULT_IMAGE_LIMIT,
        Err(error) => return Err(error.into()),
    };
    let mut exporter = Command::new(crane)
        .args(["export", "--platform", PLATFORM, "--", reference, "-"])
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
        .arg(limit.get().to_string())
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
